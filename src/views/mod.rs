//! Sandboxed HTML views and the typed snapshot protocol that keeps them live.
//!
//! Rust owns all view state. On render it embeds a [`ViewSnapshot`] in the
//! document (`window.__VIEW__`); every later update posts a newer snapshot to
//! the frame, and every user action comes back as a typed [`ViewMessage`].
//! The iframe only projects the latest snapshot — it never filters or sorts.

pub mod detail;
pub mod list;

use serde::{Deserialize, Serialize};

use crate::model::Comment;

/// JSON safe to embed inside an inline `<script>`: escaping `<` (as `\u003c`)
/// and the JS line separators keeps a review body containing `</script>` from
/// terminating the script block or injecting code through the frame bridge.
pub(crate) fn json_for_script(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(c),
        }
    }
    out
}

/// List filter options (the dropdown in the list toolbar). Resolved/outdated
/// only apply to inline comments: general PR-conversation comments have no
/// resolved state and are excluded by those filters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ListFilter {
    #[default]
    All,
    Unresolved,
    Resolved,
    NotOutdated,
}

impl ListFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            ListFilter::All => "all",
            ListFilter::Unresolved => "unresolved",
            ListFilter::Resolved => "resolved",
            ListFilter::NotOutdated => "not-outdated",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "all" => Some(ListFilter::All),
            "unresolved" => Some(ListFilter::Unresolved),
            "resolved" => Some(ListFilter::Resolved),
            "not-outdated" => Some(ListFilter::NotOutdated),
            _ => None,
        }
    }
    pub fn matches(self, c: &Comment) -> bool {
        match self {
            ListFilter::All => true,
            ListFilter::Unresolved => !c.is_general && !c.resolved,
            ListFilter::Resolved => !c.is_general && c.resolved,
            ListFilter::NotOutdated => !c.is_general && !c.outdated,
        }
    }
}

/// Sortable list columns. Path and Line share one location key (path, then
/// line ascending within a file even when the path direction is reversed).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
    Body,
    Author,
    Path,
    Line,
    CreatedAt,
    Resolved,
    Replies,
}

impl SortKey {
    pub fn as_str(self) -> &'static str {
        match self {
            SortKey::Body => "body",
            SortKey::Author => "author",
            SortKey::Path => "path",
            SortKey::Line => "line",
            SortKey::CreatedAt => "created_at",
            SortKey::Resolved => "resolved",
            SortKey::Replies => "replies",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "body" => SortKey::Body,
            "author" => SortKey::Author,
            "path" => SortKey::Path,
            "line" => SortKey::Line,
            "created_at" => SortKey::CreatedAt,
            "resolved" => SortKey::Resolved,
            "replies" => SortKey::Replies,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortSpec {
    pub key: SortKey,
    pub descending: bool,
}

/// One list row — the compact projection the table renders.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRow {
    pub id: u64,
    pub path: String,
    pub line: u32,
    pub author: String,
    /// One-line body preview for the Comment column.
    pub body: String,
    pub created_at: String,
    pub resolved: bool,
    pub outdated: bool,
    pub is_general: bool,
    pub reply_count: usize,
}

/// Snapshot for the list document. `rows` are already filtered, sorted and
/// scope-limited by Rust; the iframe renders them in order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListSnapshot {
    pub rev: u64,
    pub title: String,
    pub has_back: bool,
    pub filter: ListFilter,
    pub sort: Option<SortSpec>,
    /// Sanitized column layout (`{order, widths}`); always a JSON object.
    pub layout: serde_json::Value,
    pub rows: Vec<ListRow>,
    pub show_version: bool,
}

/// One reply rendered in the detail thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyView {
    /// Stable key for the reply (host note id, or index for local replies).
    pub key: String,
    pub author: String,
    pub html: String,
}

/// Which detail action produced the current error. The iframe uses this to
/// end only the request that actually failed (a failed Resolve must not
/// re-enable a pending Reply, and a failed Edit must not leave a stale
/// "saving" flag behind).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorSource {
    Reply,
    Edit,
    Resolve,
    Other,
}

/// Snapshot for the detail document. `rev` + `comment_id` address the thread:
/// the iframe ignores snapshots for another comment or an older revision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DetailSnapshot {
    pub rev: u64,
    pub comment_id: u64,
    pub body_html: String,
    pub raw_body: String,
    pub replies: Vec<ReplyView>,
    pub resolved: bool,
    pub can_reply: bool,
    pub can_resolve: bool,
    pub is_mine: bool,
    pub has_url: bool,
    pub is_general: bool,
    pub error: Option<String>,
    /// Set together with `error` to identify the failed action.
    pub error_source: Option<ErrorSource>,
    /// One-shot: clear the reply draft when this snapshot is applied.
    pub clear_draft: bool,
    pub show_ruler: bool,
    pub show_version: bool,
}

/// Host → iframe: the full state of the visible view.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "view", rename_all = "kebab-case")]
pub enum ViewSnapshot {
    List(ListSnapshot),
    Detail(DetailSnapshot),
}

/// Iframe → host: a typed user action. Targets carry the comment id so a
/// stale frame can never act on a comment that is no longer selected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ViewMessage {
    Open { id: u64 },
    Back,
    Reload,
    SetFilter { filter: String },
    SetSort { key: String, descending: bool },
    SaveLayout { layout: serde_json::Value },
    Reply { comment_id: u64, body: String },
    Edit { comment_id: u64, body: String },
    SetResolved { comment_id: u64, resolved: bool },
    GotoLine { comment_id: u64 },
    OpenUrl { comment_id: u64 },
    OpenExternal { url: String },
}

/// Decode a raw frame message. Unknown or malformed messages are ignored.
pub fn decode_view_message(raw: &str) -> Option<ViewMessage> {
    serde_json::from_str(raw).ok()
}

/// Branch-changed notice with a working Reload button (sends `{"type":"reload"}`).
pub(crate) fn notice_html(branch: &str) -> String {
    let shown = if branch.is_empty() { "(detached HEAD)".to_owned() } else { detail::esc(branch) };
    format!(
        "<style>body{{margin:0;font-family:var(--openidea-font-ui,system-ui,sans-serif);font-size:13px;color:var(--openidea-fg)}}\
         .wrap{{padding:16px;display:flex;flex-direction:column;gap:10px;align-items:flex-start}}\
         .btn{{background:transparent;border:1px solid var(--openidea-border);color:var(--openidea-fg);border-radius:6px;padding:4px 10px;font:inherit;font-size:0.9em;cursor:pointer}}\
         .btn:hover{{background:var(--openidea-bg-hover)}}</style>\
         <div class=\"wrap\"><div>Branch changed to <b>{shown}</b>. Click <b>Reload</b> to load this branch's PR comments.</div>\
         <button id=\"reload\" class=\"btn\">Reload</button></div>\
         <script>(function(){{var b=document.getElementById(\"reload\");if(b)b.addEventListener(\"click\",function(){{openidea.postMessage(JSON.stringify({{type:\"reload\"}}));}});}})();</script>"
    )
}
