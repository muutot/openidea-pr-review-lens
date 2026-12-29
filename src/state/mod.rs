//! Persistence and view-state types.
//!
//! Persisted state is split into three keys per project scope so hot paths
//! (branch checks, view metadata) never parse the diff or the comment list:
//! - `meta:<scope>` — [`Meta`]: PR number, source, branch, login.
//! - `comments:<scope>` — typed `Vec<Comment>`.
//! - `diff:<scope>` — [`DiffCache`].
//!
//! A pre-split `state:<scope>` blob is migrated once on first access and then
//! deleted. [`Store`] is the session cache in front of these keys; it loads
//! each entry lazily at most once and writes through on mutation.

use openidea_plugin::host;

use crate::diff::DiffCache;
use crate::model::{Comment, RemoteInfo};
use crate::views::{ErrorSource, ListFilter, SortSpec};

const META: &str = "meta";
const COMMENTS: &str = "comments";
const DIFF: &str = "diff";
const LEGACY: &str = "state";
const LAYOUT: &str = "columns.layout";
const GLOBAL_SCOPE: &str = "global";

/// Project-scoped identity and cache-validity metadata (`meta:<scope>`).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Meta {
    /// PR number the cached comments/diff belong to.
    pub pr: Option<u32>,
    /// Source repository used for the last load. Persisted with any URL token
    /// stripped (tokens live in the keychain secret store).
    pub source: Option<RemoteInfo>,
    /// True when the source was chosen explicitly with `set-source` (or
    /// migrated from the legacy combined state). A pinned source survives
    /// checkouts and overrides the git remote; an inferred source is
    /// re-derived from the remote on every load so a changed remote URL (new
    /// repo or rotated URL token) takes effect.
    #[serde(default = "default_true")]
    pub source_pinned: bool,
    /// True when the pinned source's token was supplied by a Set source URL
    /// carrying a token; such a token wins over the git remote. False when
    /// the token was harvested from the remote URL, which keeps re-deriving
    /// on every load so rotation or removal takes effect.
    #[serde(default)]
    pub source_token_explicit: bool,
    /// Credential scoping ruleset [`Meta::source`] was resolved under (see
    /// [`CREDENTIAL_EPOCH`]). Missing in pre-1.3.1 state, so it reads as 0
    /// and writes stay disabled until one Reload re-resolves the source.
    #[serde(default)]
    pub credential_epoch: u8,
    /// PR number pinned by `set-source` (from a PR URL), if any.
    pub forced_pr: Option<u32>,
    /// Current user's login, for labelling replies/edits.
    pub me: Option<String>,
    /// Branch the cached comments/PR/diff were loaded for.
    pub branch: Option<String>,
    /// Branch whose last automatic resolution failed (no PR or network error).
    /// Suppresses repeated probe/fallback scans from `vcs-changed` events
    /// while the same branch stays checked out; manual Reload still retries.
    pub failed_branch: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Credential scoping ruleset the persisted source was resolved under.
/// - 0: pre-1.3.1. The source has no `token_secret`; authorization fell back
///   to the plugin-wide `gh`/`gitcode` secret, which 1.3.0 (and earlier)
///   also overwrote with URL tokens from other projects.
/// - 1: per project + source `source/<entry>` entries, plus the explicit
///   Settings fallback. Write commands on epoch-0 state require one Reload
///   first so the credential is re-derived instead of reusing that fallback.
pub const CREDENTIAL_EPOCH: u8 = 1;

impl Default for Meta {
    fn default() -> Self {
        Self {
            pr: None,
            source: None,
            source_pinned: true,
            source_token_explicit: false,
            credential_epoch: CREDENTIAL_EPOCH,
            forced_pr: None,
            me: None,
            branch: None,
            failed_branch: None,
        }
    }
}

/// Pre-split persisted shape (`state:<scope>`), read once for migration.
#[derive(serde::Deserialize)]
struct LegacyState {
    #[serde(default)]
    pr: Option<u32>,
    #[serde(default)]
    comments: Option<String>,
    #[serde(default)]
    source: Option<RemoteInfo>,
    #[serde(default)]
    forced_pr: Option<u32>,
    #[serde(default)]
    me: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    failed_branch: Option<String>,
    #[serde(default)]
    diff: Option<DiffCache>,
}

/// Current project root, when the call has a project context.
pub fn current_root() -> Option<String> {
    host::invoking_project().and_then(|p| p.root().ok())
}

/// Small stable FNV-1a hash — deterministic across runs (unlike DefaultHasher).
pub fn stable_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Secret-group namespace holding the per-project, per-source URL tokens
/// (`[[contributes.secretGroups]] name = "source"` in `plugin.toml`).
pub const SOURCE_SECRET_GROUP: &str = "source";

/// Settings-visible entry id for a source credential:
/// `<host>-<owner>-<repo>-<hash>`, where the hash covers the project scope
/// and the normalized source, so the same repository in two projects gets two
/// entries and accounts never share a token. Always a valid secret-group
/// entry id (a-z, 0-9, '-', at most 64 chars).
pub fn source_secret_entry(scope: &str, info: &RemoteInfo) -> String {
    fn slug(value: &str, max: usize) -> String {
        let mut out = String::new();
        for ch in value.chars() {
            let c = ch.to_ascii_lowercase();
            let c = if c.is_ascii_lowercase() || c.is_ascii_digit() { c } else { '-' };
            if c == '-' && (out.is_empty() || out.ends_with('-')) {
                continue;
            }
            out.push(c);
        }
        let out = out.trim_end_matches('-');
        out.chars().take(max).collect::<String>().trim_end_matches('-').to_owned()
    }
    let host = info.host.label().to_ascii_lowercase();
    let owner = slug(&info.owner, 20);
    let repo = slug(&info.repo, 20);
    let owner = if owner.is_empty() { "owner".to_owned() } else { owner };
    let repo = if repo.is_empty() { "repo".to_owned() } else { repo };
    let key = format!("{scope}\n{host}\n{}\n{}", info.owner.to_ascii_lowercase(), info.repo.to_ascii_lowercase());
    let hash = stable_hash(&key);
    format!("{host}-{owner}-{repo}-{}", &hash[..8])
}

/// Full secret name (`source/<entry>`) for `host::secret_set`,
/// `host::secret_delete`, `host::secret_is_set` and `{{secret:<name>}}`.
pub fn source_secret_name(scope: &str, info: &RemoteInfo) -> String {
    format!("{SOURCE_SECRET_GROUP}/{}", source_secret_entry(scope, info))
}

/// Storage scope for the current project: a stable hash of the project root,
/// so each project keeps its own cache across window/project switches. No
/// project context (a bare render) falls back to a shared global scope.
pub fn state_scope() -> String {
    match current_root() {
        Some(root) => stable_hash(&root),
        None => GLOBAL_SCOPE.to_owned(),
    }
}

pub fn meta_key(scope: &str) -> String {
    format!("{META}:{scope}")
}
pub fn comments_key(scope: &str) -> String {
    format!("{COMMENTS}:{scope}")
}
pub fn diff_key(scope: &str) -> String {
    format!("{DIFF}:{scope}")
}
/// Legacy combined key: `state:<hash>` (or bare `state` without a project).
pub fn legacy_key(scope: &str) -> String {
    if scope == GLOBAL_SCOPE { LEGACY.to_owned() } else { format!("{LEGACY}:{scope}") }
}

/// Checked-out branch name, or `None` when HEAD is detached / not a repository.
pub fn current_branch() -> Option<String> {
    host::invoking_project()
        .and_then(|p| p.vcs_repository_at(".").ok().flatten())
        .and_then(|r| r.branch)
}

/// Session view of one project's persisted state. Each entry is read from
/// storage at most once per `Store`; every mutation writes through so other
/// sessions and the next session see the same data.
#[derive(Debug, Default)]
pub struct Store {
    scope: String,
    legacy_checked: bool,
    meta: Option<Meta>,
    comments: Option<Vec<Comment>>,
    diff_loaded: bool,
    diff: Option<DiffCache>,
}

impl Store {
    pub fn for_scope(scope: &str) -> Self {
        Self { scope: scope.to_owned(), ..Self::default() }
    }

    pub fn open() -> Self {
        Self::for_scope(&state_scope())
    }

    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// Metadata for this scope. Triggers the one-time legacy migration.
    pub fn meta(&mut self) -> &Meta {
        if self.meta.is_none() {
            self.migrate_legacy();
            let mut loaded = host::storage::get(&meta_key(&self.scope))
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str::<Meta>(&raw).ok())
                .unwrap_or_default();
            // 1.3.0's legacy migration could copy a raw URL token into `meta`.
            // Move it into this project + source's scoped entry (or drop it
            // when the host cannot store it) and rewrite the stored meta
            // without the raw token before any update can re-persist it.
            if let Some(src) = loaded.source.as_mut()
                && let Some(token) = src.url_token.take()
            {
                let name = source_secret_name(&self.scope, src);
                if host::secret_set(&name, &token).is_ok() {
                    src.token_secret = Some(name);
                    loaded.source_token_explicit = true;
                }
                if let Ok(raw) = serde_json::to_string(&loaded) {
                    let _ = host::storage::set(&meta_key(&self.scope), &raw);
                }
            }
            self.meta = Some(loaded);
        }
        self.meta.as_ref().expect("meta initialized above")
    }

    pub fn set_meta(&mut self, meta: Meta) {
        if let Ok(raw) = serde_json::to_string(&meta) {
            let _ = host::storage::set(&meta_key(&self.scope), &raw);
        }
        self.meta = Some(meta);
    }

    pub fn update_meta<R>(&mut self, f: impl FnOnce(&mut Meta) -> R) -> R {
        let mut meta = self.meta().clone();
        let out = f(&mut meta);
        self.set_meta(meta);
        out
    }

    /// Cached review comments for this scope.
    pub fn comments(&mut self) -> &[Comment] {
        if self.comments.is_none() {
            self.migrate_legacy();
            let loaded = host::storage::get(&comments_key(&self.scope))
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str::<Vec<Comment>>(&raw).ok())
                .unwrap_or_default();
            self.comments = Some(loaded);
        }
        self.comments.as_deref().unwrap_or(&[])
    }

    pub fn set_comments(&mut self, comments: Vec<Comment>) {
        if let Ok(raw) = serde_json::to_string(&comments) {
            let _ = host::storage::set(&comments_key(&self.scope), &raw);
        }
        self.comments = Some(comments);
    }

    pub fn update_comments<R>(&mut self, f: impl FnOnce(&mut Vec<Comment>) -> R) -> R {
        let mut comments = self.comments().to_vec();
        let out = f(&mut comments);
        self.set_comments(comments);
        out
    }

    /// Cached PR-head diff (gutter "+" lines), if any.
    pub fn diff(&mut self) -> Option<&DiffCache> {
        if !self.diff_loaded {
            self.migrate_legacy();
            self.diff = host::storage::get(&diff_key(&self.scope))
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str::<DiffCache>(&raw).ok());
            self.diff_loaded = true;
        }
        self.diff.as_ref()
    }

    pub fn set_diff(&mut self, diff: Option<DiffCache>) {
        match &diff {
            Some(d) => {
                if let Ok(raw) = serde_json::to_string(d) {
                    let _ = host::storage::set(&diff_key(&self.scope), &raw);
                }
            }
            None => {
                let _ = host::storage::delete(&diff_key(&self.scope));
            }
        }
        self.diff = diff;
        self.diff_loaded = true;
    }

    /// Branch switch: drop the previous branch's cached PR/comments/diff so no
    /// reader can pick up stale data. Explicit pins (`forced_pr`,
    /// `source_pinned`) survive a checkout.
    pub fn clear_branch_cache(&mut self) {
        let _ = host::storage::delete(&comments_key(&self.scope));
        self.comments = Some(Vec::new());
        self.set_diff(None);
        self.update_meta(|m| {
            m.pr = None;
            m.branch = None;
            m.failed_branch = None;
        });
    }

    /// Record the branch whose automatic resolution failed.
    pub fn remember_failed_branch(&mut self, branch: &str) {
        if branch.is_empty() {
            return;
        }
        if self.meta().failed_branch.as_deref() == Some(branch) {
            return;
        }
        self.update_meta(|m| m.failed_branch = Some(branch.to_owned()));
    }

    /// Remove everything this plugin stored for the scope.
    pub fn clear(&mut self) {
        let _ = host::storage::delete(&meta_key(&self.scope));
        let _ = host::storage::delete(&comments_key(&self.scope));
        let _ = host::storage::delete(&diff_key(&self.scope));
        let _ = host::storage::delete(&legacy_key(&self.scope));
        if self.scope != GLOBAL_SCOPE {
            sanitize_bare_legacy_state();
        }
        self.legacy_checked = true;
        self.meta = Some(Meta::default());
        self.comments = Some(Vec::new());
        self.diff = None;
        self.diff_loaded = true;
    }

    /// Move a legacy combined `state` blob into the split keys once. Existing
    /// split keys always win; the legacy blob is deleted afterwards.
    fn migrate_legacy(&mut self) {
        if self.legacy_checked {
            return;
        }
        self.legacy_checked = true;
        if self.scope != GLOBAL_SCOPE {
            // A v0.1.0 install wrote the bare `state` key before state was
            // split per project; project scopes never read it, so a raw URL
            // token there would otherwise stay in plugin storage forever.
            sanitize_bare_legacy_state();
        }
        let legacy = legacy_key(&self.scope);
        let Ok(Some(raw)) = host::storage::get(&legacy) else { return };
        let Ok(old) = serde_json::from_str::<LegacyState>(&raw) else {
            let _ = host::storage::delete(&legacy);
            return;
        };
        if host::storage::get(&meta_key(&self.scope)).ok().flatten().is_none() {
            // Persisted sources never carry a raw URL token: a pre-1.0 Set
            // source could still hold one in the legacy blob. Move it into
            // this project + source's entry in the `source` secret group when
            // the host accepts it; otherwise drop it (the user re-enters it)
            // rather than writing it into `meta`.
            let mut source = old.source;
            let mut source_token_explicit = false;
            if let Some(src) = source.as_mut()
                && let Some(token) = src.url_token.take()
            {
                let name = source_secret_name(&self.scope, src);
                if host::secret_set(&name, &token).is_ok() {
                    src.token_secret = Some(name);
                    source_token_explicit = true;
                }
            }
            let meta = Meta {
                pr: old.pr,
                source,
                // Keep a migrated source pinned: the legacy code always used
                // the saved source, which is what an explicit override expects.
                source_pinned: true,
                source_token_explicit,
                // Legacy state predates scoped credentials: one Reload must
                // re-resolve the source before writes are allowed.
                credential_epoch: 0,
                forced_pr: old.forced_pr,
                me: old.me,
                branch: old.branch,
                failed_branch: old.failed_branch,
            };
            if let Ok(encoded) = serde_json::to_string(&meta) {
                let _ = host::storage::set(&meta_key(&self.scope), &encoded);
            }
        }
        if host::storage::get(&comments_key(&self.scope)).ok().flatten().is_none() {
            let comments: Vec<Comment> =
                old.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
            if let Ok(encoded) = serde_json::to_string(&comments) {
                let _ = host::storage::set(&comments_key(&self.scope), &encoded);
            }
        }
        if host::storage::get(&diff_key(&self.scope)).ok().flatten().is_none()
            && let Some(diff) = old.diff
            && let Ok(encoded) = serde_json::to_string(&diff)
        {
            let _ = host::storage::set(&diff_key(&self.scope), &encoded);
        }
        let _ = host::storage::delete(&legacy);
    }
}

/// Strip a raw URL token from the bare `state` key written by v0.1.0 (before
/// state was scoped per project). No project owns that blob, so the token
/// cannot be attributed to a scoped entry; removing it from storage is the
/// only way to keep it out of the plugin's persisted state. Other legacy
/// fields are left intact for projectless (global-scope) reads.
fn sanitize_bare_legacy_state() {
    let Ok(Some(raw)) = host::storage::get(LEGACY) else { return };
    let Ok(mut blob) = serde_json::from_str::<serde_json::Value>(&raw) else {
        let _ = host::storage::delete(LEGACY);
        return;
    };
    let Some(token) = blob.get_mut("source").and_then(|s| s.get_mut("url_token")).filter(|t| !t.is_null()) else {
        return;
    };
    *token = serde_json::Value::Null;
    match serde_json::to_string(&blob) {
        Ok(encoded) => {
            if host::storage::set(LEGACY, &encoded).is_err() {
                let _ = host::storage::delete(LEGACY);
            }
        }
        Err(_) => {
            let _ = host::storage::delete(LEGACY);
        }
    }
}

/// Which view the comments panel shows. `Detail(id)` is the thread of one
/// comment; `List` is the filterable table (optionally scoped to a file/line).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    List,
    Detail(u64),
}

/// File/line the list is scoped to (from a gutter click or `show-comments`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    pub path: String,
    pub line: Option<u32>,
}

/// View state owned by Rust — the single state owner. The iframe holds only a
/// projection of the latest snapshot plus client-local UI (draft text, edit
/// buffer, column drag in progress).
#[derive(Clone, Debug, Default)]
pub struct UiState {
    pub mode: Mode,
    /// File/line scope of the list; `None` = all comments.
    pub scope: Option<Scope>,
    pub filter: ListFilter,
    /// User-chosen column sort; `None` = default (path, then line).
    pub sort: Option<SortSpec>,
    /// Monotonic snapshot revision. Every posted snapshot is `rev + 1`, and
    /// the iframe ignores snapshots that are not newer.
    pub rev: u64,
    /// Last action error shown in the detail view.
    pub error: Option<String>,
    /// Which action produced `error` (for request-scoped UI state).
    pub error_source: Option<ErrorSource>,
    /// One-shot flag: the next detail snapshot clears the client reply draft.
    pub clear_draft: bool,
}

/// Column layout is a UI preference shared across projects, so it uses a
/// fixed key (storage is already scoped to this plugin). Always returns a
/// JSON object (`{}` when nothing valid is stored).
pub fn load_layout() -> serde_json::Value {
    let raw = host::storage::get(LAYOUT).ok().flatten().unwrap_or_default();
    let mut value = serde_json::from_str::<serde_json::Value>(&raw).unwrap_or_else(|_| serde_json::json!({}));
    sanitize_layout(&mut value);
    value
}

pub fn save_layout(value: &serde_json::Value) {
    let mut value = value.clone();
    sanitize_layout(&mut value);
    if let Ok(sanitized) = serde_json::to_string(&value) {
        let _ = host::storage::set(LAYOUT, &sanitized);
    }
}

fn sanitize_layout(value: &mut serde_json::Value) {
    const KEYS: [&str; 7] = ["body", "author", "path", "line", "created_at", "resolved", "replies"];
    let Some(obj) = value.as_object_mut() else { *value = serde_json::json!({}); return };
    if let Some(order) = obj.get_mut("order").and_then(|v| v.as_array_mut()) {
        order.retain(|k| k.as_str().is_some_and(|k| KEYS.contains(&k)));
    } else {
        obj.insert("order".into(), serde_json::json!([]));
    }
    if let Some(widths) = obj.get_mut("widths").and_then(|v| v.as_object_mut()) {
        widths.retain(|k, w| KEYS.contains(&k.as_str()) && w.as_f64().is_some_and(|w| (40.0..=2000.0).contains(&w)));
    } else {
        obj.insert("widths".into(), serde_json::json!({}));
    }
}

/// True when the checked-out branch differs from the branch the cached
/// comments were loaded for. Synchronous (no network) — safe in handle_events.
pub fn branch_changed_since_cache() -> bool {
    let mut store = Store::open();
    let cached = store.meta().branch.clone();
    let current = current_branch().unwrap_or_default();
    cached.is_some_and(|b| b != current)
}

/// Whether a `vcs-changed` event should trigger an automatic load: the branch
/// differs from the cached one (a fresh cache loads on the first branch too)
/// and that branch has not already failed automatic resolution. Detached HEAD
/// without a pinned PR is skipped: there is nothing to resolve and retrying on
/// every event would just repeat the same failure. Manual Reload bypasses this
/// check and retries.
pub(crate) fn auto_reload_needed(meta: &Meta) -> bool {
    let current = current_branch().unwrap_or_default();
    if current.is_empty() && meta.forced_pr.is_none() {
        return false;
    }
    if meta.branch.as_deref() == Some(current.as_str()) {
        return false;
    }
    meta.failed_branch.as_deref() != Some(current.as_str())
}

pub fn bool_setting(key: &str, default: bool) -> bool {
    host::setting_bool(key).unwrap_or(default)
}

pub fn usize_setting(key: &str, default: usize) -> usize {
    host::setting_number(key).and_then(|n| (0.0..=10000.0).contains(&n).then_some(n as usize)).unwrap_or(default)
}
