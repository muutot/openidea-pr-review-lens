//! PR Review Lens for OpenIDEA.
//!
//! Resolves a PR from the checked-out branch name, pulls its review comments,
//! and draws each one at its line as a line-end annotation with a Markdown
//! hover (author, body, file, permalink). Both GitHub and GitCode are
//! supported; the backend is chosen from the git remote's host.
//!
//! GitHub: REST v3, `line` / `original_line`, token in keychain (`gh`).
//! GitCode: REST v5; the list endpoint omits file paths, so each line comment
//! is resolved through `GET /pulls/comments/{id}` to read `position.new_path`
//! and `new_line`. The token is read from the remote URL first
//! (`https://oauth2:TOKEN@gitcode.com/...`), falling back to the `gitcode`
//! keychain secret.
//!
//! Branch forms understood: `pr-123`, `pull/456`, `refs/pull/789/head`,
//! `pr/12-fix-login`. When the name has no number, the branch is looked up
//! through the host's PR-list endpoint.

use openidea_plugin::language_features::{Document, GutterAction, LanguageFeatures};
use openidea_plugin::views::{Body, View, ViewEvent, Views};
use openidea_plugin::{Error, Event, Invocation, MarkdownDecoration, Plugin, Position, Range, host, register_plugin};
use serde::Deserialize;
use std::collections::BTreeMap;

mod detail_html;
mod list_html;

const SET: &str = "pr-review-lens";
const TOKEN_GH: &str = "gh";
const TOKEN_GITCODE: &str = "gitcode";
const STATE: &str = "state";

/// Which hosting platform the git remote points at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Host {
    GitHub,
    GitCode,
}

impl Host {
    fn api_base(self) -> &'static str {
        match self {
            Host::GitHub => "https://api.github.com",
            Host::GitCode => "https://api.gitcode.com/api/v5",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Host::GitHub => "GitHub",
            Host::GitCode => "GitCode",
        }
    }
    fn secret(self) -> &'static str {
        match self {
            Host::GitHub => TOKEN_GH,
            Host::GitCode => TOKEN_GITCODE,
        }
    }
}

/// Everything needed to talk to the host: platform, owner/repo and an optional
/// token embedded in the remote URL (GitCode remotes often carry one).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemoteInfo {
    pub host: Host,
    pub owner: String,
    pub repo: String,
    pub url_token: Option<String>,
}

/// Parse a git remote into a platform + owner/repo + URL-embedded token.
/// Handles https (with optional `oauth2:TOKEN@` userinfo) and git@ SSH forms.
pub fn remote_info(remote: &str) -> Option<RemoteInfo> {
    let r = remote.trim();
    let (host, rest) = if let Some(rest) = r.strip_prefix("git@github.com:") {
        (Host::GitHub, rest)
    } else if let Some(rest) = r.strip_prefix("git@gitcode.com:") {
        (Host::GitCode, rest)
    } else if let Some(rest) = r.strip_prefix("https://") {
        // userinfo precedes the host: `oauth2:TOKEN@gitcode.com/owner/repo`
        let (url_token, rest) = extract_userinfo(rest);
        let (host, path) = rest
            .strip_prefix("github.com/")
            .map(|s| (Host::GitHub, s))
            .or_else(|| rest.strip_prefix("gitcode.com/").map(|s| (Host::GitCode, s)))?;
        return build_info(host, path, url_token);
    } else {
        return None;
    };
    build_info(host, rest, None)
}

fn extract_userinfo(path: &str) -> (Option<String>, &str) {
    // `oauth2:TOKEN@owner/repo` or `TOKEN@owner/repo`
    if let Some(at) = path.find('@') {
        let user = &path[..at];
        let token = user.rsplit(':').next().unwrap_or(user).to_owned();
        (if token.is_empty() { None } else { Some(token) }, &path[at + 1..])
    } else {
        (None, path)
    }
}

fn build_info(host: Host, path: &str, url_token: Option<String>) -> Option<RemoteInfo> {
    let path = path.trim_end_matches(".git").trim_end_matches('/').trim_start_matches('/');
    let mut it = path.split('/');
    Some(RemoteInfo { host, owner: it.next()?.to_owned(), repo: it.next()?.to_owned(), url_token })
}

/// Parse a user-supplied source: a repo URL or a PR URL. Returns the repo info
/// and, when the URL points at a specific PR, its number. Understands:
///   https://github.com/o/r/pull/123
///   https://gitcode.com/o/r/pulls/123   (also /pull/123)
///   https://oauth2:TOKEN@gitcode.com/o/r.git
pub fn parse_source_url(text: &str) -> Option<(RemoteInfo, Option<u32>)> {
    let t = text.trim();
    let (host, path, tok) = if let Some(rest) = t.strip_prefix("https://") {
        let (tok, rest) = extract_userinfo(rest);
        let (h, path) = rest
            .strip_prefix("github.com/")
            .map(|s| (Host::GitHub, s))
            .or_else(|| rest.strip_prefix("gitcode.com/").map(|s| (Host::GitCode, s)))?;
        (h, path.to_owned(), tok)
    } else if let Some(rest) = t.strip_prefix("git@github.com:") {
        (Host::GitHub, rest.to_owned(), None)
    } else if let Some(rest) = t.strip_prefix("git@gitcode.com:") {
        (Host::GitCode, rest.to_owned(), None)
    } else {
        return None;
    };
    let path = path.trim_end_matches(".git").trim_end_matches('/');
    let mut parts = path.split('/');
    let owner = parts.next()?.to_owned();
    let repo = parts.next()?.to_owned();
    let mut pr = None;
    while let Some(seg) = parts.next() {
        if seg == "pull" || seg == "pulls" {
            pr = parts.next().and_then(|n| n.trim_end_matches('/').parse::<u32>().ok());
            break;
        }
    }
    Some((RemoteInfo { host, owner, repo, url_token: tok }, pr))
}

/// A reply in a review thread (GitHub comments carry `in_reply_to_id`).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Reply {
    pub author: String,
    pub body: String,
    /// Host note id of this reply (GitCode v4 note id). Used to label
    /// nested replies; the host API posts them flat into the same thread.
    #[serde(default)]
    pub note_id: u64,
}

/// A parsed review comment ready to show.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Comment {
    pub path: String,
    pub line: u32,
    pub author: String,
    pub body: String,
    pub html_url: String,
    /// The commented line was moved by a later commit (GitCode `is_outdated`,
    /// GitHub `outdated`). Independent of whether the thread is resolved.
    pub outdated: bool,
    /// The review thread was marked resolved (GitCode `resolved`). Independent
    /// of `outdated`.
    #[serde(default)]
    pub resolved: bool,
    /// IDs needed to reply / resolve through the host API.
    #[serde(default)]
    pub discussion_id: String,
    #[serde(default)]
    pub comment_id: u64,
    /// Replies in the same review thread (GitHub only; GitCode hides them behind
    /// a browser-only API).
    #[serde(default)]
    pub replies: Vec<Reply>,
    /// ISO creation timestamp, used by the "Time" sort.
    #[serde(default)]
    pub created_at: String,
    /// True for ordinary PR conversation comments (no file/line), as opposed
    /// to inline review comments attached to a diff line.
    #[serde(default)]
    pub is_general: bool,
}

/// Extract a PR number from a branch name. Several common conventions.
pub fn pr_from_branch(branch: &str) -> Option<u32> {
    let b = branch.trim().trim_start_matches("refs/");
    let candidates = [
        b.strip_prefix("pull/").or_else(|| b.strip_prefix("pr/")),
        b.strip_prefix("pr-").or_else(|| b.strip_prefix("pr_")),
    ];
    for c in candidates.into_iter().flatten() {
        let digits: String = c.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u32>() {
            if n > 0 {
                return Some(n);
            }
        }
    }
    // refs/pull/123/head
    if let Some(rest) = b.strip_prefix("pull/") {
        let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u32>() {
            if n > 0 {
                return Some(n);
            }
        }
    }
    None
}

/// Parse `owner/repo` from a git remote URL (https or git@ssh).
pub fn owner_repo(remote: &str) -> Option<(String, String)> {
    let r = remote.trim();
    let path = if let Some(rest) = r.strip_prefix("git@github.com:") {
        rest
    } else if let Some(rest) = r.strip_prefix("https://github.com/") {
        rest
    } else {
        return None;
    };
    let path = path.trim_end_matches(".git").trim_end_matches('/');
    let mut it = path.split('/');
    Some((it.next()?.to_owned(), it.next()?.to_owned()))
}

#[derive(Debug, Deserialize)]
struct GhComment {
    #[serde(default)]
    id: u64,
    #[serde(default, rename = "in_reply_to_id")]
    in_reply_to_id: Option<u64>,
    path: Option<String>,
    line: Option<u32>,
    original_line: Option<u32>,
    #[serde(default)]
    user: GhUser,
    body: Option<String>,
    html_url: Option<String>,
    #[serde(default)]
    outdated: bool,
    #[serde(default, rename = "created_at")]
    created_at: String,
}

#[derive(Debug, Default, Deserialize)]
struct GhUser {
    login: Option<String>,
}

/// Parse the GitHub `GET /pulls/{n}/comments` response body.
pub fn parse_comments(json: &str) -> Vec<Comment> {
    let items: Vec<GhComment> = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    // GitHub lists replies in the same response with `in_reply_to_id` set;
    // group them under their parent so the detail view shows the whole thread.
    let mut replies_by_parent: std::collections::HashMap<u64, Vec<Reply>> = std::collections::HashMap::new();
    for c in items.iter().filter(|c| c.in_reply_to_id.is_some()) {
        let parent = c.in_reply_to_id.unwrap();
        replies_by_parent.entry(parent).or_default().push(Reply {
            author: c.user.login.clone().unwrap_or_else(|| "unknown".into()),
            body: c.body.clone().unwrap_or_default(),
            note_id: c.id,
        });
    }
    items
        .into_iter()
        .filter_map(|c| {
            // A reply is not a standalone comment row.
            if c.in_reply_to_id.is_some() {
                return None;
            }
            let path = c.path?;
            let line = c.line.or(c.original_line)?;
            Some(Comment {
                path,
                line,
                author: c.user.login.unwrap_or_else(|| "unknown".into()),
                body: c.body.unwrap_or_default(),
                html_url: c.html_url.unwrap_or_default(),
                outdated: c.outdated,
                resolved: false,
                discussion_id: String::new(),
                comment_id: c.id,
                replies: replies_by_parent.remove(&c.id).unwrap_or_default(),
                created_at: c.created_at,
                is_general: false,
            })
        })
        .collect()
}

/// Parse ordinary PR conversation comments (`GET /issues/{n}/comments`).
/// Same JSON shape as GhComment but without `path`/`line`; they become
/// global comments the user can still read in the list and detail view.
pub fn parse_general_comments(json: &str) -> Vec<Comment> {
    let items: Vec<GhComment> = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    items
        .into_iter()
        .map(|c| Comment {
            path: String::new(),
            line: 0,
            author: c.user.login.unwrap_or_else(|| "unknown".into()),
            body: c.body.unwrap_or_default(),
            html_url: c.html_url.unwrap_or_default(),
            outdated: false,
            resolved: false,
            discussion_id: String::new(),
            comment_id: c.id,
            replies: Vec::new(),
            created_at: c.created_at,
            is_general: true,
        })
        .collect()
}

/// Parse PR-level review verdicts (`GET /pulls/{n}/reviews`). A review with a
/// body is a top-level review comment (e.g. "Changes requested: ..."); reviews
/// with an empty body are just approve/submit events and are skipped.
pub fn parse_reviews(json: &str) -> Vec<Comment> {
    let items: Vec<serde_json::Value> = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|r| {
            let body = r.get("body").and_then(|b| b.as_str()).unwrap_or("").trim();
            if body.is_empty() {
                return None;
            }
            let state = r.get("state").and_then(|s| s.as_str()).unwrap_or("");
            let tagged = if state.is_empty() { body.to_owned() } else { format!("[{state}] {body}") };
            let id = r.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
            Some(Comment {
                path: String::new(),
                line: 0,
                author: r
                    .get("user")
                    .and_then(|u| u.get("login"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("unknown")
                    .to_owned(),
                body: tagged,
                html_url: r.get("html_url").and_then(|s| s.as_str()).unwrap_or("").to_owned(),
                outdated: false,
                resolved: false,
                discussion_id: String::new(),
                comment_id: id,
                replies: Vec::new(),
                created_at: r.get("submitted_at").and_then(|s| s.as_str()).unwrap_or("").to_owned(),
                is_general: true,
            })
        })
        .collect()
}

/// Parse ordinary (non-inline) comments from GitCode's v4 discussions API.
/// The response is `{data: [{notes: [...]}]}`; a note is a normal PR comment
/// when it has no `position` and is not a `system` note. Line-level notes have
/// a `position` and are already fetched from the v5 pulls/comments endpoint.
pub fn parse_general_comments_gitcode(json: &str) -> Vec<Comment> {
    let root: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let discussions = match root.get("data").and_then(|d| d.as_array()) {
        Some(d) => d,
        None => return Vec::new(),
    };
    let mut out = Vec::new();
    for disc in discussions {
        let notes = match disc.get("notes").and_then(|n| n.as_array()) {
            Some(n) => n,
            None => continue,
        };
        for n in notes {
            // Skip system notes and line-level (diff) notes (already fetched
            // from v5). Replies without a diff position are ordinary thread
            // replies; keep them so human replies in a discussion are visible.
            if n.get("system").and_then(|s| s.as_bool()).unwrap_or(false) {
                continue;
            }
            if n.get("position").is_some() {
                continue;
            }
            let id = n.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
            if id == 0 {
                continue;
            }
            let author = n
                .get("author")
                .and_then(|a| a.get("username"))
                .and_then(|s| s.as_str())
                .unwrap_or("unknown")
                .to_owned();
            let body = n.get("body").and_then(|s| s.as_str()).unwrap_or("").to_owned();
            let created_at = n.get("created_at").and_then(|s| s.as_str()).unwrap_or("").to_owned();
            let discussion_id = disc.get("id").and_then(|s| s.as_str()).unwrap_or("").to_owned();
            out.push(Comment {
                path: String::new(),
                line: 0,
                author,
                body,
                html_url: String::new(),
                outdated: false,
                resolved: false,
                discussion_id,
                comment_id: id,
                replies: Vec::new(),
                created_at,
                is_general: true,
            });
        }
    }
    out
}

#[derive(Debug, Deserialize)]
struct GcComment {
    #[serde(default)]
    id: u64,
    #[serde(default, rename = "discussion_id")]
    discussion_id: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    user: GcUser,
    #[serde(default, rename = "comment_type")]
    comment_type: String,
    #[serde(default, rename = "is_outdated")]
    is_outdated: bool,
    #[serde(default)]
    resolved: bool,
    #[serde(default, rename = "created_at")]
    created_at: String,
}

/// Single-comment detail (`GET /pulls/comments/{id}`) carries the file path and
/// the authoritative line in `position`. The list endpoint omits both.
#[derive(Debug, Deserialize)]
struct GcDetail {
    #[serde(default)]
    position: Option<GcDetailPosition>,
    #[serde(default, rename = "is_outdated")]
    is_outdated: bool,
    #[serde(default, rename = "created_at")]
    created_at: String,
}

#[derive(Debug, Deserialize)]
struct GcDetailPosition {
    #[serde(default, rename = "new_path")]
    new_path: Option<String>,
    #[serde(default, rename = "old_path")]
    old_path: Option<String>,
    #[serde(default, rename = "new_line")]
    new_line: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
struct GcUser {
    #[serde(default)]
    login: String,
}

/// Parse the GitCode `GET /pulls/{n}/comments` list. `diff_comment` items are
/// line comments (no path in the list — `parse_gitcode_detail` fills it later);
/// `pr_comment` items are ordinary PR discussion notes, kept as general
/// comments. Both are returned so nothing is silently dropped.
pub fn parse_gitcode_comments(json: &str) -> Vec<Comment> {
    let items: Vec<GcComment> = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    items
        .into_iter()
        .map(|c| {
            let is_line = c.comment_type == "diff_comment";
            Comment {
                // `id` is stored in html_url as a marker so `load` can fetch
                // detail for line comments.
                path: String::new(),
                line: 0,
                author: if c.user.login.is_empty() { "unknown".into() } else { c.user.login },
                body: c.body,
                html_url: if is_line { format!("id:{}", c.id) } else { String::new() },
                // `outdated` carries the thread's resolved state (what the
                // UI shows as open/outdated). Do NOT OR in `is_outdated`: a
                // comment whose line moved by a later commit is still an
                // unresolved thread and must stay in the unresolved filter.
                outdated: c.is_outdated,
                resolved: c.resolved,
                discussion_id: c.discussion_id,
                comment_id: c.id,
                replies: Vec::new(),
                created_at: c.created_at,
                is_general: !is_line,
            }
        })
        .collect()
}

impl Comment {
    fn from_gitcode_detail(mut self, detail: &str, owner: &str, repo: &str, pr: u32) -> Option<Self> {
        let d: GcDetail = serde_json::from_str(detail).ok()?;
        let p = d.position?;
        self.path = p.new_path.or(p.old_path)?;
        self.line = p.new_line?;
        // `outdated` means "line moved by a later commit" — independent of the
        // thread's resolved state (which came from the list endpoint).
        self.outdated = d.is_outdated;
        if !d.created_at.is_empty() {
            self.created_at = d.created_at;
        }
        // GitCode's API cannot enumerate replies (browser-only web-api), so give
        // the user a link to the discussion page where the full thread lives.
        if self.html_url.starts_with("id:") {
            self.html_url =
                format!("https://gitcode.com/{owner}/{repo}/pull/{pr}/diffs#discussion_{}", self.discussion_id);
        }
        Some(self)
    }
}

/// Extract a comment id from the marker used by `parse_gitcode_comments`.
pub fn gitcode_comment_id(c: &Comment) -> Option<u64> {
    c.html_url.strip_prefix("id:")?.parse().ok()
}

/// Compare a review-comment path (repo-relative) with the editor's document
/// path (absolute in the IDE). Normalise separators and match the suffix.
pub fn same_file(comment_path: &str, doc_path: &str) -> bool {
    fn norm(s: &str) -> String {
        s.replace('\\', "/").trim_start_matches('/').to_lowercase()
    }
    let a = norm(comment_path);
    let b = norm(doc_path);
    !a.is_empty() && (b == a || b.ends_with(&format!("/{a}")))
}

/// Parse comments for a given host.
pub fn parse_comments_for(host: Host, json: &str) -> Vec<Comment> {
    match host {
        Host::GitHub => parse_comments(json),
        Host::GitCode => parse_gitcode_comments(json),
    }
}

/// A comment's Markdown hover card.
pub fn hover(c: &Comment) -> String {
    let mut s = format!("**{}** commented on line {}:\n\n{}", c.author, c.line, c.body.trim());
    if c.outdated {
        s.push_str("\n\n_outdated_");
    }
    if !c.html_url.is_empty() {
        s.push_str(&format!("\n\n[View comment]({})", c.html_url));
    }
    s
}

/// Build one Markdown decoration per comment line (0-based lines).
pub fn decorations(comments: &[Comment], path: &str, max: usize) -> Vec<MarkdownDecoration> {
    let mut by_line: BTreeMap<u32, Vec<&Comment>> = BTreeMap::new();
    for c in comments.iter().filter(|c| same_file(&c.path, path)) {
        if max > 0 && by_line.values().map(|v| v.len()).sum::<usize>() >= max {
            break;
        }
        by_line.entry(c.line.saturating_sub(1)).or_default().push(c);
    }
    by_line
        .into_iter()
        .map(|(line, group)| {
            let mut text = group.iter().map(|c| format!("@{}", c.author)).collect::<Vec<_>>().join(", ");
            text.push_str(&format!(" · {} comment{}", group.len(), if group.len() == 1 { "" } else { "s" }));
            let body = group.iter().map(|c| hover(c)).collect::<Vec<_>>().join("\n\n---\n\n");
            let pos = Position::new(line, 0);
            MarkdownDecoration {
                range: Range::new(pos, pos),
                style: "info".into(),
                hover: Some(format!("{} review comments", group.len())),
                after: Some(format!("  💬 {}", text)),
                markdown_hover: Some(body),
            }
        })
        .collect()
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct SavedState {
    pr: Option<u32>,
    repo: Option<String>,
    /// Cached comments (JSON of Vec<Comment>), so opening a file doesn't refetch.
    comments: Option<String>,
    /// Source chosen explicitly with the `set-source` command; overrides the
    /// repo inferred from the git remote when present.
    source: Option<RemoteInfo>,
    /// PR number pinned by `set-source` (from a PR URL), if any.
    forced_pr: Option<u32>,
    /// Current user's GitCode login, for labelling replies posted by the plugin.
    #[serde(default)]
    me: Option<String>,
    /// Project root this cache belongs to. Comments are per-PR/per-project;
    /// when the IDE switches projects the cache must not leak across.
    #[serde(default)]
    repo_root: Option<String>,
    /// Branch the cached comments/PR were loaded for. A checkout switch must
    /// invalidate the cache: comments belong to a PR, and a PR belongs to a
    /// branch. Without this, switching branches silently shows stale comments.
    #[serde(default)]
    branch: Option<String>,
    /// PR-head diff lines cached by Reload, used for the "+" gutter button.
    #[serde(default)]
    diff: Option<DiffCache>,
}

/// Current project root, when the call has a project context.
fn current_root() -> Option<String> {
    host::invoking_project().and_then(|p| p.root().ok())
}

/// Storage key is scoped to the project root, so each project keeps its own
/// cache across window/project switches. No project context (a bare render)
/// falls back to the legacy global key.
fn state_key() -> String {
    match current_root() {
        Some(root) => format!("{STATE}:{}", stable_hash(&root)),
        None => STATE.to_owned(),
    }
}

/// Small stable FNV-1a hash — deterministic across runs (unlike DefaultHasher).
fn stable_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn load_state() -> SavedState {
    host::storage::get(&state_key()).ok().flatten().and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default()
}

fn save_state(s: &SavedState) {
    if let Ok(v) = serde_json::to_string(s) {
        let _ = host::storage::set(&state_key(), &v);
    }
}

/// Column layout is a UI preference shared across projects, so it uses a
/// fixed key (storage is already scoped to this plugin).
fn layout_key() -> String {
    "columns.layout".to_owned()
}
fn load_layout() -> String {
    host::storage::get(&layout_key()).ok().flatten().unwrap_or_default()
}
fn save_layout(json: &str) {
    let _ = host::storage::set(&layout_key(), json);
}

/// True when the checked-out branch differs from the branch the cached
/// comments were loaded for. Synchronous (no network) — safe in handle_events.
fn branch_changed_since_cache() -> bool {
    let state = load_state();
    let Some(cached) = state.branch.as_ref() else { return false }; // legacy state: no baseline
    let current = host::invoking_project()
        .and_then(|p| p.vcs_repository_at(".").ok().flatten())
        .and_then(|r| r.branch)
        .unwrap_or_default();
    !current.is_empty() && cached != &current
}

fn bool_setting(key: &str, default: bool) -> bool {
    host::setting_bool(key).unwrap_or(default)
}

fn usize_setting(key: &str, default: usize) -> usize {
    host::setting_number(key).and_then(|n| (0.0..=10000.0).contains(&n).then_some(n as usize)).unwrap_or(default)
}

/// Changed lines of the PR head, cached during Reload so gutter actions and
/// comment validation stay offline.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct DiffCache {
    host: Host,
    repo: String,
    pr: u32,
    head_sha: String,
    files: Vec<ChangedFile>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ChangedFile {
    path: String,
    /// 1-based line numbers on the new (PR head) side.
    lines: Vec<u32>,
}

/// Collect added lines from a unified diff, keyed by the new-side path.
fn parse_unified_diff(diff: &str) -> BTreeMap<String, Vec<u32>> {
    let mut files: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    let mut path: Option<String> = None;
    let mut new_line: Option<u32> = None;
    for raw in diff.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("+++ ") {
            let name = rest.split('\t').next().unwrap_or(rest).trim();
            let name = name.strip_prefix("b/").unwrap_or(name);
            path = (name != "/dev/null").then(|| name.trim_matches('"').to_owned());
            new_line = None;
            continue;
        }
        if line.starts_with("@@") {
            if let Some(hunk) = line.split("@@").nth(1) {
                let parts: Vec<&str> = hunk.trim().split_whitespace().collect();
                new_line = parts
                    .get(1)
                    .and_then(|s| s.strip_prefix('+'))
                    .and_then(|s| s.split(',').next())
                    .and_then(|s| s.parse::<u32>().ok());
            }
            continue;
        }
        if !line.starts_with([' ', '+', '-']) || new_line.is_none() {
            continue;
        }
        let Some(n) = new_line.as_mut() else { continue };
        match line.as_bytes().first() {
            Some(b'+') => {
                if let Some(p) = &path {
                    let lines = files.entry(p.clone()).or_default();
                    if !lines.contains(n) {
                        lines.push(*n);
                    }
                }
                *n += 1;
            }
            Some(b'-') => {}
            _ => *n += 1,
        }
    }
    files
}

/// GitCode's PR files endpoint returns per-file `patch` objects with `diff`
/// and `new_path` fields.
fn parse_gitcode_files(json: &str) -> BTreeMap<String, Vec<u32>> {
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(json) else {
        return BTreeMap::new();
    };
    let mut files = BTreeMap::new();
    for item in items {
        let Some(patch) = item.get("patch") else { continue };
        let Some(diff) = patch.get("diff").and_then(|d| d.as_str()) else { continue };
        if patch.get("deleted_file").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let path = patch
            .get("new_path")
            .or_else(|| item.get("filename"))
            .and_then(|p| p.as_str())
            .unwrap_or_default();
        if path.is_empty() {
            continue;
        }
        let parsed = parse_unified_diff(&format!("+++ b/{path}\n{diff}"));
        let lines: Vec<u32> = parsed.into_values().flatten().collect();
        files.entry(path.to_owned()).or_insert_with(Vec::new).extend(lines);
    }
    files
}

/// Build the platform-specific JSON body for a new inline review comment.
fn new_comment_payload(host: Host, head_sha: &str, path: &str, line: u32, body: &str) -> String {
    let value = match host {
        Host::GitHub => serde_json::json!({
            "body": body,
            "commit_id": head_sha,
            "path": path,
            "line": line,
            "side": "RIGHT",
        }),
        Host::GitCode => serde_json::json!({
            "body": body,
            "path": path,
            "position": line,
            "position_type": "text",
        }),
    };
    value.to_string()
}

fn parse_head_sha(json: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()?
        .get("head")?
        .get("sha")?
        .as_str()
        .map(str::to_owned)
}

/// Authors listed in the `ignoredAuthors` setting (comma-separated logins)
/// are hidden from the review list. Exact, case-insensitive match — no
/// guessing from a name: the host APIs give no reliable bot flag.
fn is_ignored_author(author: &str) -> bool {
    let Some(list) = host::setting_string("ignoredAuthors") else { return false };
    let a = author.trim().to_ascii_lowercase();
    list.split(',').any(|n| n.trim().to_ascii_lowercase() == a)
}

/// Comments whose body contains any configured phrase (comma-separated in
/// `ignoredPhrases`) are hidden — e.g. `/lgtm`, `/approve`, `compile`. No
/// phrases are built in; an empty setting hides nothing.
fn is_ignored_body(body: &str) -> bool {
    let Some(list) = host::setting_string("ignoredPhrases") else { return false };
    let b = body.trim().to_ascii_lowercase();
    list.split(',').any(|p| {
        let p = p.trim().to_ascii_lowercase();
        !p.is_empty() && b == p
    })
}

/// GET a host API endpoint. A URL-embedded token (GitCode) takes precedence;
/// otherwise the host's keychain secret is used when set.
fn api_get(url: &str, remote_token: Option<&str>, info: &RemoteInfo) -> Result<String, Error> {
    api_get_accept(url, remote_token, info, "application/json")
}

fn api_get_accept(url: &str, remote_token: Option<&str>, info: &RemoteInfo, accept: &str) -> Result<String, Error> {
    let mut req = openidea_plugin::HttpRequest::get(url);
    if let Some(tok) = remote_token {
        // GitCode accepts PRIVATE-TOKEN and Bearer; use Bearer, which the API
        // documents for both hosts.
        req = req.header("Authorization", &format!("Bearer {tok}"));
    } else if host::secret_is_set(info.host.secret()) {
        req = req.header("Authorization", &format!("Bearer {{{{secret:{}}}}}", info.host.secret()));
    }
    req = req.header("Accept", accept);
    let resp = host::fetch(&req)?;
    if resp.status != 200 {
        return Err(Error::Invalid(format!("{} returned {}", info.host.label(), resp.status)));
    }
    Ok(resp.text())
}

/// Fetch the PR head diff so gutter "+" actions only appear on changed lines.
fn fetch_diff_cache(info: &RemoteInfo, pr: u32) -> Result<DiffCache, Error> {
    let base = format!("{}/repos/{}/{}/pulls/{pr}", info.host.api_base(), info.owner, info.repo);
    let detail = api_get(&base, info.url_token.as_deref(), info)?;
    let head_sha = parse_head_sha(&detail).ok_or_else(|| Error::Invalid("PR has no head commit".into()))?;
    let parsed = match info.host {
        Host::GitHub => {
            let diff = api_get_accept(&base, info.url_token.as_deref(), info, "application/vnd.github.diff")?;
            parse_unified_diff(&diff)
        }
        Host::GitCode => {
            let files = api_get(&format!("{base}/files"), info.url_token.as_deref(), info)?;
            parse_gitcode_files(&files)
        }
    };
    Ok(DiffCache {
        host: info.host,
        repo: format!("{}/{}", info.owner, info.repo),
        pr,
        head_sha,
        files: parsed
            .into_iter()
            .map(|(path, lines)| ChangedFile { path, lines })
            .collect(),
    })
}

fn api_post_json(url: &str, info: &RemoteInfo, body: &str) -> Result<String, Error> {
    let mut req = openidea_plugin::HttpRequest::post(url, body.to_owned());
    if let Some(tok) = info.url_token.as_deref() {
        req = req.header("Authorization", &format!("Bearer {tok}"));
    } else if host::secret_is_set(info.host.secret()) {
        req = req.header("Authorization", &format!("Bearer {{{{secret:{}}}}}", info.host.secret()));
    }
    req = req.header("Accept", "application/json").header("Content-Type", "application/json");
    let resp = host::fetch(&req)?;
    if !(200..300).contains(&resp.status) {
        return Err(Error::Invalid(format!(
            "{} returned {}: {}",
            info.host.label(),
            resp.status,
            resp.text().chars().take(200).collect::<String>()
        )));
    }
    Ok(resp.text())
}

/// Resolve the PR number from a branch name, falling back to the host's
/// PR-list endpoint (matching `head.ref`).
pub fn resolve_pr(branch: &str, info: &RemoteInfo) -> Result<Option<u32>, Error> {
    if let Some(n) = pr_from_branch(branch) {
        return Ok(Some(n));
    }
    // Match by head.ref alone — a PR is usually opened from a fork
    // (muutot:feature → l0ng-ai:main), so filtering `head=<base owner>:<branch>`
    // misses it. Same branch match for both hosts.
    let url = format!("{}/repos/{}/{}/pulls?state=all&per_page=100", info.host.api_base(), info.owner, info.repo);
    let body = api_get(&url, info.url_token.as_deref(), info)?;
    let pulls: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap_or_default();
    Ok(pulls
        .iter()
        .find(|p| p.get("head").and_then(|h| h.get("ref")).and_then(|r| r.as_str()) == Some(branch))
        .and_then(|p| p.get("number").and_then(|n| n.as_u64()))
        .and_then(|n| u32::try_from(n).ok()))
}

#[derive(Default)]
pub struct PrReviewLens {
    /// File whose comments the native view currently shows.
    showing_path: Option<String>,
    /// 1-based line whose comments the view shows (None = all comments in the file).
    showing_line: Option<u32>,
    /// Comment being shown in detail mode (None = list mode).
    showing_comment: Option<u64>,
    /// Draft reply text from the form field.
    reply_draft: String,
    /// When true, the list hides outdated/resolved comments.
    open_only: bool,
    /// Last reply error, shown in the detail view's status so it is visible.
    reply_error: Option<String>,
    /// Column sort chosen by clicking a table header (path / time / author).
    sort: Option<openidea_plugin::views::TableSort>,
}

impl PrReviewLens {
    /// All comments for the HTML list (path/line context + ignored filters),
    /// without the open_only filter — the HTML panel applies its own dropdown.
    fn listed_comments_for_html(&self) -> Vec<Comment> {
        let state = load_state();
        let comments: Vec<Comment> =
            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        comments
            .into_iter()
            .filter(|c| match self.showing_path.as_deref() {
                Some(path) => same_file(&c.path, path) && self.showing_line.is_none_or(|l| c.line == l),
                None => true,
            })
            .filter(|c| !is_ignored_author(&c.author))
            .filter(|c| !is_ignored_body(&c.body))
            .collect()
    }

    /// The comments currently listed, using the exact same filter as render().
    /// Both the table and the double-click handler go through this so the row
    /// index always maps to the comment the user sees.
    fn listed_comments(&self) -> Vec<Comment> {
        let state = load_state();
        let comments: Vec<Comment> =
            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        let mut listed: Vec<Comment> = comments
            .into_iter()
            .filter(|c| match self.showing_path.as_deref() {
                Some(path) => same_file(&c.path, path) && self.showing_line.is_none_or(|l| c.line == l),
                None => true,
            })
            .filter(|c| !self.open_only || (!c.is_general && !c.resolved))
            .filter(|c| !is_ignored_author(&c.author))
            .filter(|c| !is_ignored_body(&c.body))
            .collect();
        // Columns: 1=Author, 2=Path, 3=Line, 4=Time. Default is path+line.
        // Path and Line both sort by the composite (path, line) key: the line
        // is a numeric secondary key that stays ascending within a file even
        // when the path direction is reversed — "path + line" as one location.
        let (column, descending) = match self.sort {
            Some(s) => (s.column, s.descending),
            None => (2, false),
        };
        listed.sort_by(|a, b| match column {
            // 0 = Comment: sort by the one-line body shown in the table.
            0 => {
                let ord = a.body.cmp(&b.body).then_with(|| a.path.cmp(&b.path)).then_with(|| a.line.cmp(&b.line));
                if descending { ord.reverse() } else { ord }
            }
            1 => {
                let ord = a.author.cmp(&b.author).then_with(|| a.path.cmp(&b.path)).then_with(|| a.line.cmp(&b.line));
                if descending { ord.reverse() } else { ord }
            }
            4 => {
                let ord = a.created_at.cmp(&b.created_at).then_with(|| a.path.cmp(&b.path));
                if descending { ord.reverse() } else { ord }
            }
            // 5 = Status: unresolved before resolved (or reversed).
            5 => {
                let ord =
                    a.resolved.cmp(&b.resolved).then_with(|| a.path.cmp(&b.path)).then_with(|| a.line.cmp(&b.line));
                if descending { ord.reverse() } else { ord }
            }
            // 6 = Replies: thread reply count.
            6 => {
                let ord = a
                    .replies
                    .len()
                    .cmp(&b.replies.len())
                    .then_with(|| a.path.cmp(&b.path))
                    .then_with(|| a.line.cmp(&b.line));
                if descending { ord.reverse() } else { ord }
            }
            // Path (2) and Line (3): one location key, line always ascending.
            _ => {
                let path_ord = a.path.cmp(&b.path);
                let path_ord = if descending { path_ord.reverse() } else { path_ord };
                path_ord.then_with(|| a.line.cmp(&b.line))
            }
        });
        listed
    }

    /// Fetch review-thread replies from GitCode's v4 discussions endpoint.
    /// The v5 comment list hides replies (they live under a discussion), but
    /// v4 `merge_requests/{n}/discussions` returns each discussion's full
    /// `notes` array. Map the main comment's id to its remaining notes.
    /// Note: the host is `api.gitcode.com/api/v4` (NOT `gitcode.com/api/v4`).
    fn gitcode_replies(
        &self,
        info: &RemoteInfo,
        pr: u32,
        comments: &[Comment],
        own_task: bool,
    ) -> (std::collections::HashMap<u64, Vec<Reply>>, Option<String>) {
        // Paging serially over v4 discussions also shares the 5s call budget.
        // Callers inside load() already hold a task — don't nest a second one.
        let task = if own_task { Some(host::begin_task("Loading review replies", true)) } else { None };
        // v4 discussion.id == v5 comment.discussion_id (40-char hash). Match by
        // that, NOT by notes[0].id — the latter only hits some comments and
        // silently drops replies on the rest.
        let did_to_id: std::collections::HashMap<&str, u64> = comments
            .iter()
            .filter(|c| !c.discussion_id.is_empty())
            .map(|c| (c.discussion_id.as_str(), c.comment_id))
            .collect();
        let mut out = std::collections::HashMap::new();
        let mut last_error: Option<String> = None;
        for page in 1..=10 {
            if task.as_ref().is_some_and(|t| t.is_cancelled()) {
                last_error = Some("cancelled".into());
                break;
            }
            if let Some(t) = &task {
                t.report(page, None, None);
            }
            let url = format!(
                "https://api.gitcode.com/api/v4/projects/{}%2F{}/merge_requests/{}/discussions?per_page=100&page={}",
                info.owner, info.repo, pr, page
            );
            let raw = match api_get(&url, info.url_token.as_deref(), info) {
                Ok(r) => r,
                Err(e) => {
                    last_error = Some(format!("page {page}: {e}"));
                    break;
                }
            };
            // v4 wraps the list in {"data": [...], "end_id": ...}.
            let parsed: Option<Vec<serde_json::Value>> = serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .and_then(|v| v.get("data").and_then(|d| d.as_array()).cloned())
                .or_else(|| serde_json::from_str(&raw).ok());
            let Some(discussions) = parsed else { break };
            let count = discussions.len();
            for disc in discussions {
                // Each v4 discussion has `notes`: [main comment, replies...].
                // The first note whose id matches a main comment is the parent;
                // the rest are replies to that thread.
                let notes = match disc.get("notes").and_then(|n| n.as_array()) {
                    Some(n) => n,
                    None => continue,
                };
                if notes.len() < 2 {
                    continue;
                }
                let entries: Vec<(u64, Reply)> = notes
                    .iter()
                    .filter_map(|n| {
                        // GitCode auto-generates "changed this line on [commit]"
                        // system notes when code changes; they are not human
                        // replies — hide them (author field is misleading).
                        if n.get("system").and_then(|s| s.as_bool()).unwrap_or(false) {
                            return None;
                        }
                        let id = n.get("id")?.as_u64()?;
                        let author = n
                            .get("author")
                            .and_then(|a| a.get("username").or_else(|| a.get("name")))
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_owned();
                        let body = n.get("body").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                        Some((id, Reply { author, body, note_id: id }))
                    })
                    .collect();
                if let Some(parent) =
                    disc.get("id").and_then(|v| v.as_str()).and_then(|did| did_to_id.get(did)).copied()
                {
                    let replies: Vec<Reply> = entries.iter().skip(1).map(|(_, r)| r.clone()).collect();
                    if !replies.is_empty() {
                        out.insert(parent, replies);
                    }
                }
            }
            if count < 100 {
                break;
            }
        }
        (out, last_error)
    }

    /// Load comments for the current branch/repo and draw them on all open editors.
    fn load(&self) -> Result<String, Error> {
        // All plugin entry points share a 5s wasm deadline (types.rs:483-508);
        // only an open task extends it to 60s. Loading does 1+N serial HTTP
        // requests, so renew the budget before the first one.
        let task = host::begin_task("Loading review comments", true);
        let state = load_state();
        let project = host::invoking_project().ok_or_else(|| Error::Invalid("no invoking project".into()))?;
        // vcs_status() walks the whole worktree just for `changed_files`, which
        // we never read. vcs_repository_at gives branch + remotes in one call.
        let repo = project.vcs_repository_at(".")?.ok_or_else(|| Error::Invalid("no git repository".into()))?;
        let branch = repo.branch.unwrap_or_default();
        // Branch switch: drop the stale PR/comments and re-resolve from the
        // new branch. Keep the `source` (host/repo) only if the repo did not
        // change; a different remote is handled by set-source explicitly.
        let mut state = state;
        if let Some(cached) = state.branch.as_ref() {
            if !branch.is_empty() && cached != &branch {
                state.comments = None;
                state.pr = None;
                state.forced_pr = None;
                state.branch = None;
                state.diff = None;
            }
        }
        let info = match state.source.clone() {
            Some(src) => src,
            None => {
                let origin = repo
                    .remotes
                    .iter()
                    .find(|(name, _)| name == "origin")
                    .or_else(|| repo.remotes.first())
                    .map(|(_, url)| url.clone())
                    .ok_or_else(|| Error::Invalid("no git remote".into()))?;
                remote_info(&origin).ok_or_else(|| Error::Invalid("remote is not GitHub or GitCode".into()))?
            }
        };
        if task.is_cancelled() {
            return Err(Error::Invalid("cancelled".into()));
        }
        let pr = match state.forced_pr {
            Some(n) => n,
            None => resolve_pr(&branch, &info)?
                .ok_or_else(|| Error::Invalid(format!("no PR found for branch {branch:?}")))?,
        };
        // Changed lines are needed for the "+" gutter action. A diff failure is
        // non-fatal: comments still load, just without new-comment buttons.
        let diff = match fetch_diff_cache(&info, pr) {
            Ok(d) => Some(d),
            Err(e) => {
                host::notify(
                    openidea_plugin::NotificationLevel::Warning,
                    "PR Review Lens",
                    &format!("Could not load PR diff: {e}"),
                );
                None
            }
        };
        // Fetch every page of review comments (not just the first 100).
        let mut comments: Vec<Comment> = Vec::new();
        for page in 1..=20 {
            let url = format!(
                "{}/repos/{}/{}/pulls/{}/comments?per_page=100&page={page}",
                info.host.api_base(),
                info.owner,
                info.repo,
                pr
            );
            let body = api_get(&url, info.url_token.as_deref(), &info)?;
            let page_count = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.as_array().map(|a| a.len()))
                .unwrap_or(0);
            comments.extend(parse_comments_for(info.host, &body));
            task.report(page, None, None);
            if page_count < 100 {
                break;
            }
        }
        let mut detail_failures = 0usize;
        if info.host == Host::GitCode {
            // The list endpoint omits the file path. Each comment's detail has
            // `position.new_path` / `new_line`; resolve them before showing.
            let total = comments.len() as u32;
            let mut resolved = Vec::with_capacity(comments.len());
            for (i, c) in comments.into_iter().enumerate() {
                if task.is_cancelled() {
                    return Err(Error::Invalid("cancelled".into()));
                }
                task.report(i as u32, Some(total), None);
                if let Some(id) = gitcode_comment_id(&c) {
                    let detail_url =
                        format!("{}/repos/{}/{}/pulls/comments/{}", info.host.api_base(), info.owner, info.repo, id);
                    match api_get(&detail_url, info.url_token.as_deref(), &info)
                        .ok()
                        .and_then(|d| c.clone().from_gitcode_detail(&d, &info.owner, &info.repo, pr))
                    {
                        Some(full) => resolved.push(full),
                        // Keep the comment rather than silently dropping it:
                        // a missing path is better than a vanished review note.
                        None => {
                            detail_failures += 1;
                            resolved.push(c);
                        }
                    }
                } else {
                    resolved.push(c);
                }
            }
            comments = resolved;
        }
        // Ordinary PR conversation comments (not attached to a diff line) live
        // on different endpoints per host:
        //   GitHub: GET /repos/{o}/{r}/issues/{n}/comments
        //   GitCode: /issues/{n}/comments returns 404 — use v4 discussions and
        //            take only non-system notes without a diff `position`.
        match info.host {
            Host::GitHub => {
                for page in 1..=20 {
                    let url = format!(
                        "{}/repos/{}/{}/issues/{}/comments?per_page=100&page={page}",
                        info.host.api_base(),
                        info.owner,
                        info.repo,
                        pr
                    );
                    let body = match api_get(&url, info.url_token.as_deref(), &info) {
                        Ok(b) => b,
                        Err(_) => break,
                    };
                    let page_count = serde_json::from_str::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|v| v.as_array().map(|a| a.len()))
                        .unwrap_or(0);
                    comments.extend(parse_general_comments(&body));
                    task.report(page, None, None);
                    if page_count < 100 {
                        break;
                    }
                }
                // PR-level review verdicts (e.g. "Changes requested: ...") are
                // neither issue comments nor inline comments — separate endpoint.
                let url = format!(
                    "{}/repos/{}/{}/pulls/{}/reviews?per_page=100",
                    info.host.api_base(),
                    info.owner,
                    info.repo,
                    pr
                );
                if let Ok(body) = api_get(&url, info.url_token.as_deref(), &info) {
                    comments.extend(parse_reviews(&body));
                }
            }
            // GitCode's v5 /pulls/{n}/comments already returns BOTH diff_comment
            // and pr_comment items (parse_gitcode_comments keeps both), so no
            // separate general-comment fetch is needed — v4 discussions would
            // duplicate them. Thread replies are loaded by `load-replies`.
            Host::GitCode => {}
        }
        // Reloading replaces comments with freshly parsed ones (empty replies),
        // which would wipe replies fetched earlier by load-replies. Carry them
        // over by comment id so the detail view keeps the full thread.
        let old: Vec<Comment> =
            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        let old_replies: std::collections::HashMap<u64, Vec<Reply>> =
            old.into_iter().filter(|c| !c.replies.is_empty()).map(|c| (c.comment_id, c.replies)).collect();
        // The current login is resolved below; upgrade legacy locally-appended
        // replies labelled "you" to the real name so a reload self-heals them.
        let real_me = state.me.clone().or_else(|| {
            if info.host == Host::GitCode {
                api_get(&format!("{}/user", info.host.api_base()), info.url_token.as_deref(), &info)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                    .and_then(|v| v.get("login").and_then(|s| s.as_str()).map(str::to_owned))
            } else {
                None
            }
        });
        for c in &mut comments {
            if c.replies.is_empty() {
                if let Some(rs) = old_replies.get(&c.comment_id) {
                    c.replies = rs
                        .iter()
                        .map(|r| {
                            let mut r = r.clone();
                            if r.author == "you" {
                                if let Some(me) = &real_me {
                                    r.author = me.clone();
                                }
                            }
                            r
                        })
                        .collect();
                }
            }
        }
        // Auto-refresh thread replies on every reload so the Replies column
        // and detail view stay in sync with the server. Use the same paginated
        // fetch as the load-replies command (verified against GitCode), not a
        // single-page inline copy that silently drops replies on later pages.
        let mut reloaded_replies = 0usize;
        if info.host == Host::GitCode {
            let (fresh, rerr) = self.gitcode_replies(&info, pr, &comments, false);
            for c in &mut comments {
                if let Some(rs) = fresh.get(&c.comment_id) {
                    if !rs.is_empty() {
                        reloaded_replies += 1;
                    }
                    c.replies = rs.clone();
                }
            }
            if let Some(e) = rerr {
                host::notify(
                    openidea_plugin::NotificationLevel::Warning,
                    "PR Review Lens",
                    &format!("Reply refresh: {e}"),
                );
            }
        }
        // General comments need a web link too (the detail view's "open in
        // browser" button). GitHub/GitCode review comments already carry one;
        // GitCode pr_comment items from v5 don't, so point them at the PR's
        // discussion page.
        for c in &mut comments {
            if c.is_general && c.html_url.is_empty() {
                c.html_url = match info.host {
                    Host::GitHub => format!("https://github.com/{}/{}/pull/{}", info.owner, info.repo, pr),
                    Host::GitCode => format!("https://gitcode.com/{}/{}/pull/{}/discuss", info.owner, info.repo, pr),
                };
            }
        }
        // Never persist a URL-embedded PAT to the unencrypted storage file.
        // Migrate it into the plugin's secret store, then strip it from the
        // source we save (the in-memory `info` still uses it this session).
        let mut saved_info = info.clone();
        if let Some(tok) = saved_info.url_token.take() {
            let _ = host::secret_set(info.host.secret(), &tok);
        }
        // Reuse the login resolved above for the "you" → real-name upgrade.
        let me = real_me;
        save_state(&SavedState {
            pr: Some(pr),
            repo: Some(format!("{}/{}", info.owner, info.repo)),
            comments: serde_json::to_string(&comments).ok(),
            // Persist the resolved source even when it was inferred from the
            // git remote (not pinned by set-source) — post_reply needs it.
            source: Some(saved_info),
            forced_pr: state.forced_pr,
            me,
            repo_root: state.repo_root.clone(),
            branch: Some(branch),
            diff,
        });

        let max = usize_setting("maxComments", 200);
        let show_resolved = bool_setting("showResolved", true);
        let mut per_file: BTreeMap<String, Vec<Comment>> = BTreeMap::new();
        for c in comments {
            if !show_resolved && c.resolved {
                continue;
            }
            per_file.entry(c.path.clone()).or_default().push(c);
        }
        let show_inline = bool_setting("showInline", false);
        if show_inline {
            for (path, list) in &per_file {
                let items = decorations(&list, path, max);
                let _ = host::set_markdown_decorations(path, SET, &items);
            }
        }
        let count = per_file.values().map(Vec::len).sum::<usize>();
        let reply_note =
            if reloaded_replies > 0 { format!(" + {reloaded_replies} reply threads") } else { String::new() };
        if detail_failures > 0 {
            Ok(format!(
                "Loaded {count} review comments{reply_note} from PR #{pr} ({detail_failures} detail lookups failed; paths may be missing)"
            ))
        } else {
            Ok(format!("Loaded {count} review comments{reply_note} from PR #{pr}"))
        }
    }

    /// Re-apply cached comments to one file without touching the network.
    fn apply_cached(&self, path: &str) {
        let state = load_state();
        let Some(json) = state.comments.as_deref() else { return };
        let Ok(comments) = serde_json::from_str::<Vec<Comment>>(json) else { return };
        // Line-end markers are off by default. Calling set_markdown_decorations
        // on the event path even with an empty list is an IPC round-trip that
        // can stall past the host's 5s event deadline → crash loop. Skip it
        // entirely when inline markers are disabled.
        if !bool_setting("showInline", false) {
            return;
        }
        let max = usize_setting("maxComments", 200);
        let show_resolved = bool_setting("showResolved", true);
        let visible: Vec<Comment> = comments.into_iter().filter(|c| show_resolved || !c.resolved).collect();
        let items = decorations(&visible, path, max);
        let _ = host::set_markdown_decorations(path, SET, &items);
    }

    /// Reply to the comment currently shown in detail mode. GitCode only:
    /// GitHub review replies need a different endpoint and are not wired here.
    fn post_reply(&self) -> Result<(), Error> {
        let id = self.showing_comment.ok_or_else(|| Error::Invalid("no comment selected".into()))?;
        let state = load_state();
        let source = state.source.clone().ok_or_else(|| Error::Invalid("no source repository".into()))?;
        if source.host != Host::GitCode {
            return Err(Error::Invalid("reply is only supported for GitCode".into()));
        }
        let comments: Vec<Comment> =
            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        let c = comments
            .into_iter()
            .find(|c| c.comment_id == id)
            .ok_or_else(|| Error::Invalid("comment not found".into()))?;
        if c.discussion_id.is_empty() {
            return Err(Error::Invalid("comment has no discussion id".into()));
        }
        if self.reply_draft.trim().is_empty() {
            return Err(Error::Invalid("write a reply first".into()));
        }
        let (owner, repo) = (source.owner, source.repo);
        let pr = state.pr.ok_or_else(|| Error::Invalid("no PR".into()))?;
        let url = format!(
            "{}/repos/{}/{}/pulls/{}/discussions/{}/comments",
            source.host.api_base(),
            owner,
            repo,
            pr,
            c.discussion_id
        );
        let body = serde_json::json!({ "body": self.reply_draft.trim() }).to_string();
        let mut req = openidea_plugin::HttpRequest::post(&url, body);
        if let Some(tok) = source.url_token.as_deref() {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        } else if host::secret_is_set(TOKEN_GITCODE) {
            req = req.header("Authorization", &format!("Bearer {{{{secret:{TOKEN_GITCODE}}}}}"));
        }
        req = req.header("Accept", "application/json").header("Content-Type", "application/json");
        let resp = host::fetch(&req)?;
        if !(200..300).contains(&resp.status) {
            return Err(Error::Invalid(format!(
                "GitCode returned {}: {}",
                resp.status,
                resp.text().chars().take(200).collect::<String>()
            )));
        }
        Ok(())
    }

    /// Edit the currently open comment when the local user is its author.
    /// GitCode v5: PATCH /repos/{o}/{r}/pulls/comments/{id} {"body": "..."}.
    fn edit_comment(&mut self, body: &str) {
        let state = load_state();
        let source = match state.source.clone() {
            Some(s) => s,
            None => {
                self.reply_error = Some("no source repository".into());
                host::refresh_view("comments");
                return;
            }
        };
        if source.host != Host::GitCode {
            self.reply_error = Some("editing is only supported for GitCode".into());
            host::refresh_view("comments");
            return;
        }
        let id = match self.showing_comment {
            Some(id) => id,
            None => return,
        };
        let comments: Vec<Comment> =
            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        let c = match comments.iter().find(|c| c.comment_id == id) {
            Some(c) => c,
            None => return,
        };
        let is_mine = state.me.as_ref().is_some_and(|me| me.eq_ignore_ascii_case(&c.author));
        if !is_mine {
            self.reply_error = Some("you can only edit your own comments".into());
            host::refresh_view("comments");
            return;
        }
        if body.trim().is_empty() {
            self.reply_error = Some("comment body cannot be empty".into());
            host::refresh_view("comments");
            return;
        }
        let url = format!(
            "{}/repos/{}/{}/pulls/comments/{}",
            source.host.api_base(),
            source.owner,
            source.repo,
            c.comment_id
        );
        let payload = serde_json::json!({ "body": body.trim() }).to_string();
        let mut req = openidea_plugin::HttpRequest {
            method: "PATCH".into(),
            url,
            body: Some(payload.into_bytes()),
            ..Default::default()
        };
        if let Some(tok) = source.url_token.as_deref() {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        } else if host::secret_is_set(TOKEN_GITCODE) {
            req = req.header("Authorization", &format!("Bearer {{{{secret:{TOKEN_GITCODE}}}}}"));
        }
        req = req.header("Accept", "application/json").header("Content-Type", "application/json");
        match host::fetch(&req) {
            Ok(resp) if (200..300).contains(&resp.status) => {
                if let Some(json) = state.comments.as_deref() {
                    if let Ok(mut cs) = serde_json::from_str::<Vec<Comment>>(json) {
                        if let Some(cc) = cs.iter_mut().find(|x| x.comment_id == id) {
                            cc.body = body.trim().to_owned();
                        }
                        let mut saved = state.clone();
                        saved.comments = serde_json::to_string(&cs).ok();
                        save_state(&saved);
                    }
                }
                self.reply_error = None;
                host::refresh_view("comments");
            }
            Ok(resp) => {
                self.reply_error = Some(format!(
                    "GitCode returned {}: {}",
                    resp.status,
                    resp.text().chars().take(200).collect::<String>()
                ));
                host::refresh_view("comments");
            }
            Err(e) => {
                self.reply_error = Some(format!("edit failed: {e}"));
                host::refresh_view("comments");
            }
        }
    }

    /// Mark the currently open comment's discussion as resolved via GitCode's
    /// public v5 endpoint: PUT /pulls/{n}/comments/{discussion_id} {"resolved":true}
    fn set_resolved(&mut self, resolved: bool) -> bool {
        let state = load_state();
        let source = match state.source.clone() {
            Some(s) => s,
            None => return false,
        };
        if source.host != Host::GitCode {
            return false;
        }
        let id = match self.showing_comment {
            Some(id) => id,
            None => return false,
        };
        let comments: Vec<Comment> =
            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        let c = match comments.iter().find(|c| c.comment_id == id) {
            Some(c) => c,
            None => return false,
        };
        if c.discussion_id.is_empty() {
            return false;
        }
        let pr = match state.pr {
            Some(n) => n,
            None => return false,
        };
        let url = format!(
            "{}/repos/{}/{}/pulls/{}/comments/{}",
            source.host.api_base(),
            source.owner,
            source.repo,
            pr,
            c.discussion_id
        );
        let body = format!(r#"{{"resolved":{}}}"#, resolved);
        let mut req = openidea_plugin::HttpRequest {
            method: "PUT".into(),
            url: url.clone(),
            body: Some(body.into_bytes()),
            ..Default::default()
        };
        if let Some(tok) = source.url_token.as_deref() {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        } else if host::secret_is_set(TOKEN_GITCODE) {
            req = req.header("Authorization", &format!("Bearer {{{{secret:{TOKEN_GITCODE}}}}}"));
        }
        req = req.header("Accept", "application/json").header("Content-Type", "application/json");
        match host::fetch(&req) {
            Ok(resp) if (200..300).contains(&resp.status) => {
                self.finish_resolved(id, resolved, None);
                self.reply_error = None;
                true
            }
            Ok(resp) => {
                let error =
                    format!("GitCode returned {}: {}", resp.status, resp.text().chars().take(200).collect::<String>());
                self.finish_resolved(id, resolved, Some(error.clone()));
                self.reply_error = Some(error);
                true
            }
            Err(e) => {
                let error = e.to_string();
                self.finish_resolved(id, resolved, Some(error.clone()));
                self.reply_error = Some(error);
                true
            }
        }
    }

    fn notify_unavailable(&self, action: &str) {
        let message = serde_json::json!({
            "type": "resolved",
            "resolved": false,
            "error": format!("Cannot {action}: no selected GitCode discussion"),
        });
        let _ = host::post_view_message("comments", &message.to_string());
    }

    /// Apply a resolve result to the cached thread and tell the detail frame
    /// what to change. A view refresh would reload the sandboxed iframe and
    /// flash the whole panel, so the frame patches its own DOM instead.
    fn finish_resolved(&self, id: u64, resolved: bool, error: Option<String>) {
        if error.is_none() {
            let state = load_state();
            if let Some(json) = state.comments.as_deref() {
                if let Ok(mut cs) = serde_json::from_str::<Vec<Comment>>(json) {
                    if let Some(cc) = cs.iter_mut().find(|x| x.comment_id == id) {
                        cc.resolved = resolved;
                    }
                    let mut s = state.clone();
                    s.comments = serde_json::to_string(&cs).ok();
                    save_state(&s);
                }
            }
        }
        let message = serde_json::json!({
            "type": "resolved",
            "resolved": resolved,
            "error": error,
        });
        let _ = host::post_view_message("comments", &message.to_string());
    }

    /// Post the current draft, append it to the cached thread, and refresh the
    /// detail view. Shared by the native Reply button and the HTML panel.
    fn submit_reply(&mut self) {
        if let Err(e) = self.post_reply() {
            self.reply_error = Some(e.to_string());
            host::refresh_view("comments");
            return;
        }
        // Append to the cached thread directly — no reload (which would fire
        // 1+N HTTP requests inside the 5s view-event deadline and crash).
        let posted = self.reply_draft.clone();
        let mut state = load_state();
        if let (Some(id), Some(json)) = (self.showing_comment, state.comments.as_deref()) {
            if let Ok(mut comments) = serde_json::from_str::<Vec<Comment>>(json) {
                if let Some(c) = comments.iter_mut().find(|c| c.comment_id == id) {
                    let author = state.me.clone().unwrap_or_else(|| "you".into());
                    c.replies.push(Reply { author, body: posted, note_id: 0 });
                }
                state.comments = serde_json::to_string(&comments).ok();
                save_state(&state);
            }
        }
        self.reply_error = None;
        self.reply_draft.clear();
        // Stay on the detail view so the just-posted reply is visible.
        // The frame is rebuilt with an empty draft from self.reply_draft.
        host::refresh_view("comments");
    }

    /// Post a new review comment on a line changed in the cached PR head diff.
    fn add_comment(&mut self, arg: Option<&str>, ctx: &Invocation) -> Result<String, Error> {
        let line = arg
            .and_then(|a| a.parse::<u32>().ok())
            .ok_or_else(|| Error::Invalid("no PR line selected".into()))?;
        let path = ctx
            .editor()
            .map(|e| e.path())
            .filter(|p| !p.is_empty())
            .ok_or_else(|| Error::Invalid("no editor file".into()))?;
        let state = load_state();
        let source = state.source.clone().ok_or_else(|| Error::Invalid("no source repository".into()))?;
        let pr = state.pr.ok_or_else(|| Error::Invalid("no PR loaded (run Reload first)".into()))?;
        let diff = state.diff.as_ref().ok_or_else(|| Error::Invalid("no PR diff cached (run Reload first)".into()))?;
        if diff.host != source.host || diff.pr != pr || diff.repo != format!("{}/{}", source.owner, source.repo) {
            return Err(Error::Invalid("cached diff does not match this PR (run Reload first)".into()));
        }
        let file = diff
            .files
            .iter()
            .find(|f| same_file(&f.path, &path))
            .ok_or_else(|| Error::Invalid("file is not changed in this PR".into()))?;
        if !file.lines.contains(&line) {
            return Err(Error::Invalid("line is not changed in this PR".into()));
        }
        let Some(text) = host::input_multiline(&format!("Review comment on line {line}"), None)? else {
            return Ok("Cancelled.".into());
        };
        let body = text.trim();
        if body.is_empty() {
            return Err(Error::Invalid("comment body cannot be empty".into()));
        }
        let url = format!(
            "{}/repos/{}/{}/pulls/{}/comments",
            source.host.api_base(),
            source.owner,
            source.repo,
            pr
        );
        let payload = new_comment_payload(source.host, &diff.head_sha, &file.path, line, body);
        let response = api_post_json(&url, &source, &payload)?;
        // Append a local copy so the comment is visible without another reload.
        let mut comment = Comment {
            path: file.path.clone(),
            line,
            author: state.me.clone().unwrap_or_else(|| "you".into()),
            body: body.to_owned(),
            html_url: serde_json::from_str::<serde_json::Value>(&response)
                .ok()
                .and_then(|v| v.get("html_url").and_then(|s| s.as_str()).map(str::to_owned))
                .unwrap_or_default(),
            ..Comment::default()
        };
        comment.comment_id = serde_json::from_str::<serde_json::Value>(&response)
            .ok()
            .and_then(|v| v.get("id").and_then(|n| n.as_u64()).and_then(|n| u64::try_from(n).ok()))
            .unwrap_or(0);
        let mut comments: Vec<Comment> =
            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        comments.push(comment);
        save_state(&SavedState { comments: serde_json::to_string(&comments).ok(), ..state });
        host::refresh_view("comments");
        host::notify(
            openidea_plugin::NotificationLevel::Info,
            "PR Review Lens",
            &format!("Comment posted on line {line}."),
        );
        Ok(format!("Comment posted on line {line}."))
    }

    fn clear(&self) {
        let _ = host::clear_decorations(SET);
        save_state(&SavedState::default());
    }
}

impl Plugin for PrReviewLens {
    fn run_command(&mut self, id: &str, _ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        match id {
            "reload" => self.load().map(Some),
            "clear" => {
                self.clear();
                Ok(Some("Cleared PR review comments.".into()))
            }
            "set-token" => Ok(Some(
                "Set `gh` (GitHub) or `gitcode` (GitCode) in Settings › Plugins › PR Review Lens › Secrets. GitCode tokens in the remote URL are used automatically.".into(),
            )),
            "load-replies" => {
                // Explicit command only: v4 discussions pagination is slow and
                // must never run on the event/startup path (5s deadline).
                let state = load_state();
                let source = state.source.clone().ok_or_else(|| Error::Invalid("no source repository".into()))?;
                let pr = state.pr.ok_or_else(|| Error::Invalid("no PR".into()))?;
                let mut comments: Vec<Comment> =
                    state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
                let (replies, error) = self.gitcode_replies(&source, pr, &comments, true);
                // Fetch the current user's login so locally-appended replies
                // show the real GitCode name instead of "you". Best-effort.
                let me = if source.host == Host::GitCode {
                    let url = format!("{}/user", source.host.api_base());
                    api_get(&url, source.url_token.as_deref(), &source)
                        .ok()
                        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                        .and_then(|v| v.get("login").and_then(|s| s.as_str()).map(str::to_owned))
                } else {
                    None
                };
                let mut n = 0;
                for c in &mut comments {
                    if let Some(rs) = replies.get(&c.comment_id) {
                        c.replies = rs.clone();
                        n += 1;
                    }
                }
                save_state(&SavedState {
                    comments: serde_json::to_string(&comments).ok(),
                    me: me.or_else(|| state.me.clone()),
                    ..state
                });
                match error {
                    Some(e) => Ok(Some(format!("Loaded replies for {n} comment(s); stopped early: {e}"))),
                    None => Ok(Some(format!("Loaded replies for {n} comment(s)."))),
                }
            }
            "set-source" => {
                let current = load_state().source.map(|s| format!("{}/{}", s.owner, s.repo)).unwrap_or_default();
                let entered = host::input(
                    "Source repo or PR URL\n(e.g. https://github.com/o/r/pull/123)",
                    Some(&current),
                )?;
                let Some(text) = entered else { return Ok(Some("Cancelled.".into())) };
                let (info, pr) = parse_source_url(&text)
                    .ok_or_else(|| Error::Invalid("not a GitHub/GitCode repo or PR URL".into()))?;
                let label = format!(
                    "{} {}/{} PR {}",
                    info.host.label(),
                    info.owner,
                    info.repo,
                    pr.map(|n| format!("#{n}")).unwrap_or_else(|| "(from branch)".into())
                );
                let mut saved = info.clone();
                if let Some(tok) = saved.url_token.take() {
                    let _ = host::secret_set(info.host.secret(), &tok);
                }
                save_state(&SavedState {
                    source: Some(saved),
                    forced_pr: pr,
                    branch: host::invoking_project()
                        .and_then(|p| p.vcs_repository_at(".").ok().flatten())
                        .and_then(|r| r.branch),
                    ..SavedState::default()
                });
                // Load with the newly pinned source.
                let result = self.load()?;
                Ok(Some(format!("Source set to {label}. {result}")))
            }
            "add-comment" => self.add_comment(_arg, _ctx).map(Some),
            "show-comments" => {
                let (path, line) = if let Some(arg) = _arg {
                    // Gutter click passes the line number as its argument.
                    let ln = arg.parse::<u32>().ok();
                    let p = _ctx.editor().map(|e| e.path()).unwrap_or_default();
                    (if p.is_empty() { None } else { Some(p) }, ln)
                } else {
                    let p = _ctx.editor().map(|e| e.path()).unwrap_or_default();
                    let ln = _ctx.editor().and_then(|e| e.selections().ok())
                        .and_then(|s| s.first().map(|r| r.start.line + 1));
                    (if p.is_empty() { None } else { Some(p) }, ln)
                };
                // Leaving detail mode: a gutter click must always show the
                // comments for that line, not stay stuck on the old detail.
                self.showing_comment = None;
                self.showing_path = path;
                self.showing_line = line;
                // A gutter click with exactly one comment on the line: go
                // straight into its detail view instead of a one-row list.
                if _arg.is_some() {
                    if let (Some(p), Some(l)) = (&self.showing_path, self.showing_line) {
                        let state = load_state();
                        let all: Vec<Comment> = state.comments.as_deref()
                            .and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
                        let on_line: Vec<&Comment> = all.iter()
                            .filter(|c| same_file(&c.path, p) && c.line == l)
                            .collect();
                        if on_line.len() == 1 {
                            self.showing_comment = Some(on_line[0].comment_id);
                        }
                        // Move the editor caret to the annotated line.
                        let _ = host::open_location(p, l.saturating_sub(1), 0);
                    }
                }
                host::refresh_view("comments");
                host::reveal_view("comments")?;
                Ok(None)
            }
            _ => Err(Error::NotFound(format!("command {id}"))),
        }
    }

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        // Every plugin entry point (events AND commands) shares the same 5s
        // wasm deadline — long loads use host::begin_task to extend it. Never
        // do network I/O here: events get no task renewal. IDE restores several
        // editor tabs at once → many FileOpened events in one batch; only the
        // last path matters (each apply_cached writes decorations over IPC).
        // Caches are keyed per project root now (see state_key), so switching
        // projects reads that project's own persisted cache — no invalidation
        // needed here. A stale showing_comment is cleared by render() when the
        // new project's comment list no longer contains it.
        // A checkout (branch switch) must reload the PR's comments for the
        // new branch. `vcs-changed` covers commit/checkout/fetch; compare the
        // branch first so ordinary commits don't trigger a needless refetch.
        // load() opens its own task, so network I/O here stays within budget.
        let vcs_event = events.iter().any(|e| match e {
            Event::VcsChanged(_) => true,
            Event::Other { kind, .. } => kind == "vcs-changed",
            _ => false,
        });
        if vcs_event && branch_changed_since_cache() {
            let _ = self.load();
            host::refresh_view("comments");
        }
        let last = events.iter().rev().find_map(|e| match e {
            Event::FileOpened(path) | Event::EditorFocused(Some(path)) => Some(path.as_str()),
            _ => None,
        });
        if let Some(path) = last {
            self.apply_cached(path);
        }
    }
}

impl LanguageFeatures for PrReviewLens {
    /// Gutter actions: existing comments, plus a "+" on PR-head changed lines.
    fn gutter_actions(&mut self, doc: &Document) -> Vec<GutterAction> {
        let state = load_state();
        let mut actions = Vec::new();
        let comments: Vec<Comment> = state
            .comments
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok())
            .unwrap_or_default();
        // Review comments use repo-relative paths; `doc.path` may be absolute.
        let mut lines: Vec<u32> =
            comments.into_iter().filter(|c| same_file(&c.path, &doc.path)).map(|c| c.line).collect();
        lines.sort_unstable();
        lines.dedup();
        actions.extend(lines.into_iter().map(|line| GutterAction {
            // Comment lines are 1-based; GutterAction.line is 0-based.
            line: line.saturating_sub(1),
            icon: Some("icons/comment.svg".into()),
            tooltip: "Review comments on this line".into(),
            command: "show-comments".into(),
            argument: Some(line.to_string()),
        }));
        if let Some(diff) = state.diff {
            if let Some(file) = diff.files.iter().find(|f| same_file(&f.path, &doc.path)) {
                let mut changed = file.lines.clone();
                changed.sort_unstable();
                changed.dedup();
                actions.extend(changed.into_iter().map(|line| GutterAction {
                    line: line.saturating_sub(1),
                    icon: Some("icons/plus.svg".into()),
                    tooltip: "Add review comment on this PR line".into(),
                    command: "add-comment".into(),
                    argument: Some(line.to_string()),
                }));
            }
        }
        actions
    }
}

impl Views for PrReviewLens {
    fn render(
        &mut self,
        view: &str,
        _viewport: Option<openidea_plugin::views::Viewport>,
        _ctx: &Invocation,
    ) -> Result<View, Error> {
        if view != "comments" {
            return Err(Error::NotFound(view.into()));
        }
        let state = load_state();
        // Detect a branch switch synchronously (no network): never show the
        // previous branch's comments as if they belonged to the current one.
        let current_branch = host::invoking_project()
            .and_then(|p| p.vcs_repository_at(".").ok().flatten())
            .and_then(|r| r.branch)
            .unwrap_or_default();
        let branch_changed = state.branch.as_ref().is_some_and(|b| !current_branch.is_empty() && b != &current_branch);
        if branch_changed {
            let html = format!(
                "<style>body{{font-family:var(--openidea-font-ui,system-ui);color:var(--openidea-fg);padding:16px}}</style>\
                 <div>Branch changed to <b>{}</b>. Click <b>Reload</b> to load this branch's PR comments.</div>",
                current_branch.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
            );
            return Ok(View::new(Body::Html(html)).status("branch changed · reload to refresh"));
        }
        let comments: Vec<Comment> =
            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();

        // Detail mode: one comment with full body + thread replies + reply box.
        if let Some(id) = self.showing_comment {
            if let Some(c) = comments.iter().find(|c| c.comment_id == id) {
                // Posting replies is only wired for GitCode. GitHub users get
                // no reply box — the browser link in the panel is the way.
                let can_reply = state.source.as_ref().is_some_and(|s| s.host == Host::GitCode);
                // Only GitCode line-level comments can be resolved through the
                // public v5 API (general PR comments are rejected by the host).
                let can_resolve = state.source.as_ref().is_some_and(|s| s.host == Host::GitCode)
                    && !c.is_general
                    && !c.discussion_id.is_empty();
                // The badge in the card already shows resolved/open; keep the
                // status line for the reply count only (empty = host hides it).
                let status = if c.replies.is_empty() { String::new() } else { format!("{} reply", c.replies.len()) };
                // Only the author may edit their own comment. `me` is resolved
                // from GET /user on reload and cached in state.
                let is_mine = state.me.as_ref().is_some_and(|me| me.eq_ignore_ascii_case(&c.author));
                let html = detail_html::detail_html(
                    c,
                    can_reply,
                    can_resolve,
                    is_mine,
                    host::setting_bool("showVersion").unwrap_or(false),
                    host::setting_bool("showRuler").unwrap_or(false),
                    &self.reply_draft,
                    self.reply_error.as_deref(),
                );
                return Ok(View::new(Body::Html(html)).status(status.as_str()));
            }
            self.showing_comment = None;
        }

        let all = self.showing_path.is_none() && self.showing_line.is_none();
        let shown = self.listed_comments_for_html();
        let comments_json = serde_json::to_string(&shown).unwrap_or_else(|_| "[]".into());
        let title = if all {
            "All review comments".to_owned()
        } else {
            match (self.showing_path.as_deref(), self.showing_line) {
                (Some(p), Some(l)) => format!("{}:{}", p, l),
                (Some(p), None) => p.to_owned(),
                _ => "Review comments".to_owned(),
            }
        };
        let status = format!("{} comment(s) · {}", shown.len(), title);
        let layout = load_layout();
        let html = list_html::list_html(
            &comments_json,
            &title,
            !all,
            &layout,
            host::setting_bool("showVersion").unwrap_or(false),
        );
        Ok(View::new(Body::Html(html)).status(status.as_str()))
    }

    fn handle(&mut self, view: &str, event: ViewEvent, _ctx: &Invocation) -> Result<(), Error> {
        if view != "comments" {
            return Ok(());
        }
        match event {
            ViewEvent::Button(id) if id == "all" => {
                self.showing_path = None;
                self.showing_line = None;
                host::refresh_view("comments");
            }
            ev @ ViewEvent::Other { .. } if ev.sort().is_some() => {
                self.sort = ev.sort();
                host::refresh_view("comments");
            }
            ViewEvent::Button(id) if id == "reload" => {
                match self.load() {
                    Ok(msg) => host::set_status_item(
                        "pr-review-lens",
                        &openidea_plugin::StatusItem { text: msg.clone(), tooltip: Some(msg), command: None },
                    ),
                    Err(e) => host::notify(
                        openidea_plugin::NotificationLevel::Error,
                        "PR Review Lens",
                        &format!("Reload failed: {e}"),
                    ),
                }
                host::refresh_view("comments");
            }
            ev @ ViewEvent::Other { .. } if ev.table_activate().is_some() => {
                // Double-click a table row → detail for that comment.
                let row = ev.table_activate().unwrap() as usize;
                if let Some(c) = self.listed_comments().get(row) {
                    self.showing_comment = Some(c.comment_id);
                    self.reply_draft.clear();
                    self.reply_error = None;
                    host::refresh_view("comments");
                }
            }
            ViewEvent::Button(id) if id == "toggle-open" => {
                self.open_only = !self.open_only;
                host::refresh_view("comments");
            }
            ViewEvent::Button(id) if id == "back" => {
                self.showing_comment = None;
                host::refresh_view("comments");
            }
            ViewEvent::Button(id) if id == "goto-line" => {
                let state = load_state();
                let comments: Vec<Comment> =
                    state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
                if let Some(c) = self.showing_comment.and_then(|id| comments.iter().find(|c| c.comment_id == id)) {
                    // Comment lines are 1-based; open_location takes 0-based.
                    if let Err(e) = host::open_location(&c.path, c.line.saturating_sub(1), 0) {
                        host::notify(
                            openidea_plugin::NotificationLevel::Error,
                            "PR Review Lens",
                            &format!("Could not open {}:{}: {e}", c.path, c.line),
                        );
                    }
                }
            }
            ViewEvent::Button(id) if id == "open-url" => {
                let state = load_state();
                let comments: Vec<Comment> =
                    state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
                if let Some(c) = self.showing_comment.and_then(|id| comments.iter().find(|c| c.comment_id == id)) {
                    if !c.html_url.is_empty() {
                        if let Err(e) = host::open_url(&c.html_url) {
                            host::notify(
                                openidea_plugin::NotificationLevel::Error,
                                "PR Review Lens",
                                &format!("Could not open browser: {e}"),
                            );
                        }
                    }
                }
            }
            ViewEvent::Field(key, value) if key == "reply" => {
                self.reply_draft = value;
                // Refresh so the Reply button's enabled state follows the draft.
                // The textarea commits on blur, so this does not interrupt typing.
                host::refresh_view("comments");
            }
            ViewEvent::Button(id) if id == "reply" => self.submit_reply(),
            ViewEvent::Message(text) => {
                // HTML detail panel talks to us through JSON messages.
                #[derive(serde::Deserialize)]
                struct Msg {
                    #[serde(rename = "type")]
                    kind: String,
                    #[serde(default)]
                    text: String,
                }
                let Ok(msg) = serde_json::from_str::<Msg>(&text) else { return Ok(()) };
                match msg.kind.as_str() {
                    // Do NOT refresh here: reloading the iframe would drop the
                    // caret and lose focus. The HTML panel toggles its own
                    // button state as the user types.
                    "layout" => {
                        // Column order/widths from the HTML list. Persist
                        // without refreshing — a reload would rebuild the
                        // iframe and lose scroll position / focus.
                        save_layout(&msg.text);
                    }
                    "draft" => self.reply_draft = msg.text,
                    "reply" => {
                        self.reply_draft = msg.text;
                        self.submit_reply();
                    }
                    "edit" => self.edit_comment(&msg.text),
                    "back" => {
                        // Detail → all comments (not just this line).
                        self.showing_comment = None;
                        self.showing_path = None;
                        self.showing_line = None;
                        host::refresh_view("comments");
                    }
                    "goto" => {
                        let state = load_state();
                        let comments: Vec<Comment> =
                            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
                        if let Some(c) =
                            self.showing_comment.and_then(|id| comments.iter().find(|c| c.comment_id == id))
                        {
                            if let Err(e) = host::open_location(&c.path, c.line.saturating_sub(1), 0) {
                                host::notify(
                                    openidea_plugin::NotificationLevel::Error,
                                    "PR Review Lens",
                                    &format!("Could not open {}:{}: {e}", c.path, c.line),
                                );
                            }
                        }
                    }
                    "open-url" => {
                        let state = load_state();
                        let comments: Vec<Comment> =
                            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
                        if let Some(c) =
                            self.showing_comment.and_then(|id| comments.iter().find(|c| c.comment_id == id))
                        {
                            if !c.html_url.is_empty() {
                                let _ = host::open_url(&c.html_url);
                            }
                        }
                    }
                    "open-link" => {
                        // A link inside the comment body was clicked in the
                        // sandbox frame; open it through the IDE.
                        let url = msg.text;
                        if url.starts_with("http://") || url.starts_with("https://") {
                            let _ = host::open_url(&url);
                        }
                    }
                    "resolve" => {
                        if !self.set_resolved(true) {
                            self.notify_unavailable("mark as resolved");
                        }
                    }
                    "unresolve" => {
                        if !self.set_resolved(false) {
                            self.notify_unavailable("mark as unresolved");
                        }
                    }
                    "open" => {
                        // Row clicked in the HTML list → open that comment's detail.
                        if let Ok(id) = msg.text.parse::<u64>() {
                            self.showing_comment = Some(id);
                            host::refresh_view("comments");
                        }
                    }
                    "reload" => {
                        // The HTML list posts this message; unlike the native
                        // button, it does not refresh the view on its own.
                        // Save the freshly loaded comments and re-render so
                        // the embedded `__COMMENTS__` JSON is rebuilt — the
                        // iframe's script only reads it once at startup.
                        match self.load() {
                            Ok(msg) => host::set_status_item(
                                "pr-review-lens",
                                &openidea_plugin::StatusItem { text: msg.clone(), tooltip: Some(msg), command: None },
                            ),
                            Err(e) => host::notify(
                                openidea_plugin::NotificationLevel::Error,
                                "PR Review Lens",
                                &format!("Reload failed: {e}"),
                            ),
                        }
                        host::refresh_view("comments");
                    }
                    "filter" => {
                        // The HTML panel applies its own dropdown filter; keep
                        // the native state in sync for the detail view.
                        self.open_only = msg.text == "unresolved";
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }
}

register_plugin!(PrReviewLens, views, language_features);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    #[test]
    fn parses_unified_diff_changed_lines() {
        let diff = concat!(
            "diff --git a/src/one.rs b/src/one.rs\n",
            "--- a/src/one.rs\n",
            "+++ b/src/one.rs\n",
            "@@ -1,4 +1,5 @@\n",
            " context\n",
            "-old\n",
            "+new\n",
            "+another\n",
            "@@ -20,2 +21,2 @@\n",
            "-removed\n",
            "+replacement\n",
        );
        let files = parse_unified_diff(diff);
        assert_eq!(files.get("src/one.rs"), Some(&vec![2, 3, 21]));
    }

    #[test]
    fn parses_gitcode_files_patch_objects() {
        let json = serde_json::json!([{
          "filename":"a.rs",
          "patch":{
            "diff":concat!("@@ -1,1 +1,2 @@\n", " old\n", "+added\n"),
            "new_path":"a.rs","old_path":"a.rs"
          }
        }, {
          "filename":"gone.rs",
          "patch":{"diff":"@@ -1,1 +0,0 @@\n-old\n","new_path":"gone.rs","deleted_file":true}
        }, {"filename":"bin.rs","patch":null}]).to_string();
        let files = parse_gitcode_files(&json);
        assert_eq!(files.get("a.rs"), Some(&vec![2]));
        assert_eq!(files.get("gone.rs"), None);
    }

    #[test]
    fn new_comment_payloads_match_each_host() {
        let gh: serde_json::Value =
            serde_json::from_str(&new_comment_payload(Host::GitHub, "abc123", "src/a.rs", 42, "  nit  ")).unwrap();
        assert_eq!(gh["body"], "  nit  ");
        assert_eq!(gh["commit_id"], "abc123");
        assert_eq!(gh["path"], "src/a.rs");
        assert_eq!(gh["line"], 42);
        assert_eq!(gh["side"], "RIGHT");
        assert!(gh.get("position").is_none());

        let gc: serde_json::Value =
            serde_json::from_str(&new_comment_payload(Host::GitCode, "ignored", "src/a.rs", 42, "nit")).unwrap();
        assert_eq!(gc["position"], 42);
        assert_eq!(gc["position_type"], "text");
        assert_eq!(gc["path"], "src/a.rs");
        assert!(gc.get("commit_id").is_none());
    }

    #[test]
    fn parses_pr_head_sha() {
        assert_eq!(parse_head_sha(r#"{"head":{"sha":"abc123"}}"#).as_deref(), Some("abc123"));
        assert_eq!(parse_head_sha("{}"), None);
    }

    fn bearer_of(req: &openidea_plugin::HttpRequest) -> Option<&str> {
        req.headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .and_then(|(_, value)| value.strip_prefix("Bearer "))
    }

    #[test]
    fn raw_keychain_tokens_are_sent_with_bearer_scheme() {
        // P2 regression: the host fills `{{secret:...}}` with the PAT verbatim;
        // without this prefix a raw PAT is rejected by both host APIs.
        let mock = MockHost::install().with_capabilities(&["secrets", "net:api.github.com", "net:api.gitcode.com"]);
        mock.set_secret(TOKEN_GH, "gh_pat");
        mock.set_secret(TOKEN_GITCODE, "gitcode_pat");
        mock.on_fetch(|_| {
            Ok(openidea_plugin::HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: b"[]".to_vec(),
            })
        });
        let info = RemoteInfo {
            host: Host::GitHub,
            owner: "o".into(),
            repo: "r".into(),
            url_token: None,
        };
        api_get("https://api.github.com/repos/o/r/pulls/42/comments", None, &info).unwrap();
        assert_eq!(bearer_of(&mock.requests()[0]), Some("gh_pat"));

        let gc = RemoteInfo { host: Host::GitCode, ..info };
        api_get("https://api.gitcode.com/api/v5/repos/o/r/pulls/42/comments", None, &gc).unwrap();
        assert_eq!(bearer_of(&mock.requests()[1]), Some("gitcode_pat"));
    }

    #[test]
    fn set_source_migrated_url_token_is_sent_with_bearer_scheme() {
        // P2 regression: set-source moves a URL token into the keychain and
        // clears url_token before reload; that reload must still authenticate.
        let mock = MockHost::install().with_capabilities(&[
            "storage",
            "secrets",
            "net:api.gitcode.com",
            "project.read",
            "vcs.read",
        ]);
        mock.declare_secret(TOKEN_GITCODE);
        mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
            root: "/project".into(),
            branch: Some("pr-42".into()),
            remotes: vec![("origin".into(), "https://gitcode.com/o/r.git".into())],
            ..Default::default()
        }]);
        mock.on_fetch(|req| {
            let auth = req
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .map(|(_, value)| value.as_str())
                .unwrap_or("");
            if auth == "Bearer SYNTHETIC_TOKEN" {
                Ok(openidea_plugin::HttpResponse { status: 200, headers: Vec::new(), body: b"[]".to_vec() })
            } else {
                Ok(openidea_plugin::HttpResponse { status: 401, headers: Vec::new(), body: b"[]".to_vec() })
            }
        });
        mock.answer_next_prompt(Some(&["https://oauth2:SYNTHETIC_TOKEN@gitcode.com/o/r/pulls/42"]));

        let mut plugin = PrReviewLens::default();
        let result = plugin.run_command("set-source", &mock.invocation(), None).unwrap().unwrap();
        assert!(result.contains("Source set to"), "{result}");
        assert!(result.contains("Loaded 0 review comments"), "{result}");
        assert!(!result.contains("returned 401"), "{result}");
        let saved: SavedState =
            serde_json::from_str(mock.storage().get(&state_key()).unwrap().as_str()).unwrap();
        assert_eq!(saved.source.as_ref().unwrap().url_token, None);
        assert!(mock.requests().iter().all(|req| bearer_of(req) == Some("SYNTHETIC_TOKEN")));
    }

    #[test]
    fn parses_branch_forms() {
        assert_eq!(pr_from_branch("pr-123"), Some(123));
        assert_eq!(pr_from_branch("pull/456"), Some(456));
        assert_eq!(pr_from_branch("refs/pull/789/head"), Some(789));
        assert_eq!(pr_from_branch("pr/12-fix-login"), Some(12));
        assert_eq!(pr_from_branch("main"), None);
    }

    #[test]
    fn matches_relative_comment_paths_to_absolute_doc_paths() {
        assert!(same_file("pyproject.toml", "B:/Program/Project/Ascend/torchtitan-ascend/pyproject.toml"));
        assert!(same_file("docs/features/mxfp8.md", "B:\\repo\\docs\\features\\mxfp8.md"));
        assert!(!same_file("pyproject.toml", "B:/repo/other.toml"));
    }

    #[test]
    fn parses_remotes() {
        let gh = remote_info("git@github.com:l0ng-ai/openidea.git").unwrap();
        assert_eq!(
            (gh.host, gh.owner.as_str(), gh.repo.as_str(), gh.url_token.is_none()),
            (Host::GitHub, "l0ng-ai", "openidea", true)
        );
        let gc = remote_info("https://oauth2:SECRET@gitcode.com/cann/cann-ops.git").unwrap();
        assert_eq!((gc.host, gc.owner.as_str(), gc.repo.as_str()), (Host::GitCode, "cann", "cann-ops"));
        assert_eq!(gc.url_token.as_deref(), Some("SECRET"));
        let gc2 = remote_info("git@gitcode.com:Muuyo/repo.git").unwrap();
        assert_eq!((gc2.host, gc2.owner.as_str(), gc2.repo.as_str()), (Host::GitCode, "Muuyo", "repo"));
        assert!(remote_info("https://gitlab.com/a/b.git").is_none());
    }

    #[test]
    fn cached_decorations_match_absolute_event_paths() {
        // P2 regression: FileOpened/EditorFocused pass an absolute editor path,
        // cached comments carry a repo-relative path. `decorations` must use
        // `same_file` so the annotation set never silently drops to zero.
        let comments = vec![Comment {
            path: "src/a.rs".into(),
            line: 2,
            author: "alice".into(),
            body: "hi".into(),
            ..Comment::default()
        }];
        assert_eq!(decorations(&comments, "/project/src/a.rs", 200).len(), 1);
        assert_eq!(decorations(&comments, "src/a.rs", 200).len(), 1);
        assert_eq!(decorations(&comments, "/project/src/b.rs", 200).len(), 0);
    }

    #[test]
    fn saved_source_never_contains_url_token() {
        // P2 regression: token from a source URL must be stripped (moved to the
        // keychain secret) before the source metadata is persisted to storage.
        let (mut info, _pr) = parse_source_url("https://oauth2:SYNTHETIC_TOKEN@gitcode.com/o/r/pulls/42").unwrap();
        assert_eq!(info.url_token.as_deref(), Some("SYNTHETIC_TOKEN"));
        let _ = info.url_token.take(); // what set-source/load do before save_state
        let saved = SavedState { source: Some(info), ..SavedState::default() };
        let json = serde_json::to_string(&saved).unwrap();
        assert!(!json.contains("SYNTHETIC_TOKEN"), "token leaked into persisted state: {json}");
        assert!(!json.contains("url_token\":\""), "empty token field should be omitted or null: {json}");
    }

    #[test]
    fn parses_source_urls() {
        let (gh, pr) = parse_source_url("https://github.com/l0ng-ai/openidea/pull/8153").unwrap();
        assert_eq!(
            (gh.host, gh.owner.as_str(), gh.repo.as_str(), pr),
            (Host::GitHub, "l0ng-ai", "openidea", Some(8153))
        );

        let (gc, pr) = parse_source_url("https://gitcode.com/cann/cann-ops/pulls/42").unwrap();
        assert_eq!((gc.host, gc.owner.as_str(), gc.repo.as_str(), pr), (Host::GitCode, "cann", "cann-ops", Some(42)));

        let (gc, pr) = parse_source_url("https://oauth2:SECRET@gitcode.com/cann/ops.git").unwrap();
        assert_eq!(
            (gc.host, gc.owner.as_str(), gc.repo.as_str(), gc.url_token.as_deref(), pr),
            (Host::GitCode, "cann", "ops", Some("SECRET"), None)
        );

        assert!(parse_source_url("not a url").is_none());
    }

    #[test]
    fn parses_gitcode_comments_and_detail() {
        // Real GitCode list: no diff_file, only id/body/user/position.
        let json = r#"[
          {"id":206066722,"body":"fix this","user":{"login":"alice"},"comment_type":"diff_comment",
           "diff_position":{"start_new_line":12,"end_new_line":12},"is_outdated":false},
          {"id":2,"body":"general note","user":{"login":"bob"},"comment_type":"pr_comment"},
          {"id":3,"body":"stale","user":{"login":"carol"},"comment_type":"diff_comment",
           "diff_position":{"start_new_line":7},"is_outdated":true}
        ]"#;
        let cs = parse_gitcode_comments(json);
        assert_eq!(cs.len(), 3, "both diff_comment and pr_comment are kept");
        assert_eq!(gitcode_comment_id(&cs[0]), Some(206066722));
        assert_eq!(cs[0].author, "alice");
        assert!(cs[0].path.is_empty(), "path comes from the detail endpoint");
        assert!(cs[1].is_general, "pr_comment becomes a general comment");
        assert_eq!(cs[1].body, "general note");

        // Real detail response: position.new_path / new_line / is_outdated.
        let detail = r#"{"id":206066722,"comment_type":"DiffNote","is_outdated":true,
          "position":{"new_path":"docs/features/mxfp8.md","old_path":"docs/features/mxfp8.md",
          "new_line":10,"position_type":"text"}}"#;
        let full = cs[0].clone().from_gitcode_detail(detail, "Ascend", "torchtitan-ascend", 345).unwrap();
        assert_eq!(full.path, "docs/features/mxfp8.md");
        assert_eq!(full.line, 10);
        assert!(full.outdated);
        assert!(full.html_url.starts_with("https://gitcode.com/Ascend/torchtitan-ascend/pull/345/diffs#discussion_"));
    }

    #[test]
    fn parses_github_comments() {
        let json = r#"[
          {"path":"src/a.rs","line":12,"user":{"login":"alice"},"body":"  fix this  ","html_url":"https://github.com/o/r/pull/1#discussion_r1","outdated":false},
          {"path":"src/b.rs","original_line":7,"user":{"login":"bob"},"body":"old","html_url":"","outdated":true},
          {"path":"src/c.rs","line":null,"user":{},"body":"no line"}
        ]"#;
        let cs = parse_comments(json);
        assert_eq!(cs.len(), 2);
        assert_eq!((cs[0].path.as_str(), cs[0].line, cs[0].author.as_str()), ("src/a.rs", 12, "alice"));
        assert_eq!(cs[1].line, 7);
        assert!(cs[1].outdated);
    }

    #[test]
    fn groups_github_replies_under_their_parent() {
        let json = r#"[
          {"id":1,"path":"src/a.rs","line":12,"user":{"login":"alice"},"body":"review","html_url":"u1"},
          {"id":2,"in_reply_to_id":1,"path":null,"line":null,"user":{"login":"bob"},"body":"fixed"}
        ]"#;
        let cs = parse_comments(json);
        assert_eq!(cs.len(), 1, "a reply is not a standalone row");
        assert_eq!(cs[0].comment_id, 1);
        assert_eq!(cs[0].replies.len(), 1);
        assert_eq!(cs[0].replies[0].author, "bob");
        assert_eq!(cs[0].replies[0].body, "fixed");
    }

    #[test]
    fn renders_markdown_hover_and_line_end_label() {
        let c = Comment {
            path: "src/a.rs".into(),
            line: 12,
            author: "alice".into(),
            body: "fix this".into(),
            html_url: "https://github.com/o/r/pull/1#d".into(),
            outdated: false,
            resolved: false,
            ..Default::default()
        };
        let d = decorations(std::slice::from_ref(&c), "src/a.rs", 200);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].range, Range::new(Position::new(11, 0), Position::new(11, 0)));
        assert!(d[0].after.as_deref().unwrap().contains("alice"));
        let h = d[0].markdown_hover.as_deref().unwrap();
        assert!(h.contains("**alice**"));
        assert!(h.contains("[View comment]"));
    }

    #[test]
    fn groups_multiple_comments_on_one_line() {
        let cs = vec![
            Comment {
                path: "a.rs".into(),
                line: 3,
                author: "a".into(),
                body: "x".into(),
                html_url: "".into(),
                outdated: false,
                resolved: false,
                ..Default::default()
            },
            Comment {
                path: "a.rs".into(),
                line: 3,
                author: "b".into(),
                body: "y".into(),
                html_url: "".into(),
                outdated: false,
                resolved: false,
                ..Default::default()
            },
        ];
        let d = decorations(&cs, "a.rs", 200);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].after.as_deref().unwrap(), "  💬 @a, @b · 2 comments");
    }
}
