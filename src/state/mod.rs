const STATE: &str = "state";

use openidea_plugin::host;

use crate::{diff::DiffCache, model::RemoteInfo};

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct SavedState {
    pub pr: Option<u32>,
    pub repo: Option<String>,
    /// Cached comments (JSON of Vec<Comment>), so opening a file doesn't refetch.
    pub comments: Option<String>,
    /// Source chosen explicitly with the `set-source` command; overrides the
    /// repo inferred from the git remote when present.
    pub source: Option<RemoteInfo>,
    /// PR number pinned by `set-source` (from a PR URL), if any.
    pub forced_pr: Option<u32>,
    /// Current user's GitCode login, for labelling replies posted by the plugin.
    #[serde(default)]
    pub me: Option<String>,
    /// Project root this cache belongs to. Comments are per-PR/per-project;
    /// when the IDE switches projects the cache must not leak across.
    #[serde(default)]
    pub repo_root: Option<String>,
    /// Branch the cached comments/PR were loaded for. A checkout switch must
    /// invalidate the cache: comments belong to a PR, and a PR belongs to a
    /// branch. Without this, switching branches silently shows stale comments.
    #[serde(default)]
    pub branch: Option<String>,
    /// Branch whose last automatic resolution failed (no PR or network error).
    /// Suppresses repeated full probe/fallback scans from `vcs-changed` events
    /// while the same branch stays checked out; manual Reload still retries.
    #[serde(default)]
    pub failed_branch: Option<String>,
    /// PR-head diff lines cached by Reload, used for the "+" gutter button.
    #[serde(default)]
    pub diff: Option<DiffCache>,
}

/// Current project root, when the call has a project context.
pub fn current_root() -> Option<String> {
    host::invoking_project().and_then(|p| p.root().ok())
}

/// Storage key is scoped to the project root, so each project keeps its own
/// cache across window/project switches. No project context (a bare render)
/// falls back to the legacy global key.
pub fn state_key() -> String {
    match current_root() {
        Some(root) => format!("{STATE}:{}", stable_hash(&root)),
        None => STATE.to_owned(),
    }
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

pub fn load_state() -> SavedState {
    host::storage::get(&state_key()).ok().flatten().and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default()
}

pub fn save_state(s: &SavedState) {
    if let Ok(v) = serde_json::to_string(s) {
        let _ = host::storage::set(&state_key(), &v);
    }
}

/// Column layout is a UI preference shared across projects, so it uses a
/// fixed key (storage is already scoped to this plugin).
fn layout_key() -> String {
    "columns.layout".to_owned()
}
pub fn load_layout() -> String {
    let raw = host::storage::get(&layout_key()).ok().flatten().unwrap_or_default();
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&raw) else { return String::new() };
    sanitize_layout(&mut value);
    serde_json::to_string(&value).unwrap_or_default()
}
pub fn save_layout(json: &str) {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(json) else { return };
    sanitize_layout(&mut value);
    if let Ok(sanitized) = serde_json::to_string(&value) {
        let _ = host::storage::set(&layout_key(), &sanitized);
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
        widths.retain(|k, w| KEYS.contains(&k.as_str()) && w.as_f64().is_some_and(|w| w >= 40.0 && w <= 2000.0));
    } else {
        obj.insert("widths".into(), serde_json::json!({}));
    }
}

/// True when the checked-out branch differs from the branch the cached
/// comments were loaded for. Synchronous (no network) — safe in handle_events.
pub fn branch_changed_since_cache() -> bool {
    let state = load_state();
    let Some(cached) = state.branch.as_ref() else { return false }; // legacy state: no baseline
    let current = host::invoking_project()
        .and_then(|p| p.vcs_repository_at(".").ok().flatten())
        .and_then(|r| r.branch)
        .unwrap_or_default();
    cached != &current
}

/// Whether a `vcs-changed` event should trigger an automatic load: the branch
/// changed since the cache, and that same branch has not already failed
/// automatic resolution. Manual Reload bypasses this check and retries.
pub(crate) fn auto_reload_needed() -> bool {
    let state = load_state();
    let Some(cached) = state.branch.as_ref() else { return false };
    let current = host::invoking_project()
        .and_then(|p| p.vcs_repository_at(".").ok().flatten())
        .and_then(|r| r.branch)
        .unwrap_or_default();
    cached != &current
        && (current.is_empty() || state.failed_branch.as_deref() != Some(current.as_str()))
}

/// Record the branch whose automatic resolution failed. Preserves the rest of
/// the cached state so a later checkout back still knows its baseline branch.
pub(crate) fn remember_failed_branch(branch: &str) {
    if branch.is_empty() {
        return;
    }
    let mut state = load_state();
    if state.failed_branch.as_deref() == Some(branch) {
        return;
    }
    state.failed_branch = Some(branch.to_owned());
    save_state(&state);
}

pub fn bool_setting(key: &str, default: bool) -> bool {
    host::setting_bool(key).unwrap_or(default)
}

pub fn usize_setting(key: &str, default: usize) -> usize {
    host::setting_number(key).and_then(|n| (0.0..=10000.0).contains(&n).then_some(n as usize)).unwrap_or(default)
}

