use openidea_plugin::{MarkdownDecoration, Position, Range};
use serde::Deserialize;
use std::collections::BTreeMap;

/// Keychain secret names holding each host's API token.
pub const TOKEN_GH: &str = "gh";
pub const TOKEN_GITCODE: &str = "gitcode";

/// Which hosting platform the git remote points at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Host {
    GitHub,
    GitCode,
}

impl Host {
    pub(crate) fn api_base(self) -> &'static str {
        match self {
            Host::GitHub => "https://api.github.com",
            Host::GitCode => "https://api.gitcode.com/api/v5",
        }
    }
    pub(crate) fn gitcode_v4_base(self) -> &'static str {
        "https://api.gitcode.com/api/v4"
    }
    pub(crate) fn web_base(self) -> &'static str {
        match self {
            Host::GitHub => "https://github.com",
            Host::GitCode => "https://gitcode.com",
        }
    }
    pub(crate) fn label(self) -> &'static str {
        match self {
            Host::GitHub => "GitHub",
            Host::GitCode => "GitCode",
        }
    }
    pub(crate) fn secret(self) -> &'static str {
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
    /// Token from the URL used right now (a git remote or a pasted Set source
    /// URL). In memory only: stripped before the source is persisted.
    pub url_token: Option<String>,
    /// Name of the plugin secret (`source/<id>`) holding the token supplied
    /// for this source, scoped to the project and repository. Only this name
    /// is persisted with the stripped source; the token itself stays in the
    /// keychain and reaches requests as `{{secret:<name>}}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_secret: Option<String>,
}

impl RemoteInfo {
    /// Base URL of this repository's API endpoints on the host.
    pub(crate) fn api_repo(&self) -> String {
        format!("{}/repos/{}/{}", self.host.api_base(), self.owner, self.repo)
    }
    /// Web page of the PR on the host.
    pub(crate) fn web_pr_url(&self, pr: u32) -> String {
        format!("{}/{}/{}/pull/{pr}", self.host.web_base(), self.owner, self.repo)
    }
    /// Web page listing the PR's conversation comments.
    pub(crate) fn web_pr_discuss_url(&self, pr: u32) -> String {
        match self.host {
            Host::GitHub => self.web_pr_url(pr),
            Host::GitCode => format!("{}/discuss", self.web_pr_url(pr)),
        }
    }
    /// Permalink of one GitCode discussion thread (GitCode has no per-comment
    /// URL; the browser anchors each thread as `#discussion_<id>`).
    pub(crate) fn gitcode_discussion_url(&self, pr: u32, discussion_id: &str) -> String {
        format!("{}/{}/{}/pull/{pr}/diffs#discussion_{discussion_id}", self.host.web_base(), self.owner, self.repo)
    }
}

/// Raw parts of a parsed git remote URL.
struct ParsedRemote {
    host: Host,
    path: String,
    /// Only https userinfo can carry a token; SSH `git@` is never a token.
    url_token: Option<String>,
}

fn host_from_name(name: &str) -> Option<Host> {
    match name.to_ascii_lowercase().as_str() {
        "github.com" | "ssh.github.com" => Some(Host::GitHub),
        "gitcode.com" => Some(Host::GitCode),
        _ => None,
    }
}

/// Parse a git remote URL into host + `owner/repo[/...]` path + optional token.
/// Understands https, ssh://, git+ssh://, ssh+git://, git:// and scp-like
/// `[user@]host:owner/repo` forms. Host names are matched case-insensitively
/// and an optional `:port` is accepted on scheme URLs.
fn parse_remote(raw: &str) -> Option<ParsedRemote> {
    let r = raw.trim();
    if let Some((scheme, rest)) = r.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        let is_https = scheme == "https";
        let is_git_transport =
            is_https || matches!(scheme.as_str(), "ssh" | "git+ssh" | "ssh+git" | "git");
        if !is_git_transport {
            return None;
        }
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        // Userinfo precedes the host: `oauth2:TOKEN@gitcode.com`. Split at the
        // last `@` so the host and the credential use the same boundary.
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((userinfo, hostport)) => (Some(userinfo), hostport),
            None => (None, authority),
        };
        let (host_name, port) = match hostport.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (hostport, None),
        };
        if port.is_some_and(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
            return None;
        }
        let host = host_from_name(host_name)?;
        let url_token = if is_https { userinfo.and_then(extract_https_token) } else { None };
        let path = rest.get(authority_end..).unwrap_or("");
        return Some(ParsedRemote { host, path: path.to_owned(), url_token });
    }
    // SCP-like `[user@]host:owner/repo(.git)`.
    let (hostpart, path) = r.split_once(':')?;
    let host_name = hostpart.rsplit('@').next().unwrap_or(hostpart);
    let host = host_from_name(host_name)?;
    Some(ParsedRemote { host, path: path.to_owned(), url_token: None })
}

/// Parse a git remote into a platform + owner/repo + URL-embedded token.
/// Handles https (with optional `oauth2:TOKEN@` userinfo), ssh:// (including
/// the credential-stripped `ssh://ssh.github.com:443/...` form the host
/// returns) and scp-like `git@host:owner/repo` forms.
pub fn remote_info(remote: &str) -> Option<RemoteInfo> {
    let parsed = parse_remote(remote)?;
    build_info(parsed.host, &parsed.path, parsed.url_token)
}

fn extract_https_token(userinfo: &str) -> Option<String> {
    // `oauth2:TOKEN` or a bare `TOKEN`; the host only treats https userinfo
    // as a credential (SSH `git@` is a user name, not a token).
    let token = userinfo.rsplit(':').next().unwrap_or(userinfo);
    if token.is_empty() { None } else { Some(token.to_owned()) }
}

fn build_info(host: Host, path: &str, url_token: Option<String>) -> Option<RemoteInfo> {
    let path = path.split(['?', '#']).next().unwrap_or("");
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).trim_matches('/');
    let mut it = path.split('/');
    let owner = it.next().filter(|s| !s.is_empty())?.to_owned();
    let repo = it.next().filter(|s| !s.is_empty())?.to_owned();
    Some(RemoteInfo { host, owner, repo, url_token, token_secret: None })
}

/// Parse a user-supplied source: a repo URL or a PR URL. Returns the repo info
/// and, when the URL points at a specific PR, its number. Understands:
///   https://github.com/o/r/pull/123
///   https://gitcode.com/o/r/pulls/123   (also /pull/123)
///   https://oauth2:TOKEN@gitcode.com/o/r.git
///   ssh://git@github.com/o/r/pull/123 and scp-like git@github.com:o/r.git
pub fn parse_source_url(text: &str) -> Option<(RemoteInfo, Option<u32>)> {
    let parsed = parse_remote(text)?;
    let path = parsed.path.split(['?', '#']).next().unwrap_or("");
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).trim_matches('/');
    let mut parts = path.split('/');
    let owner = parts.next().filter(|s| !s.is_empty())?.to_owned();
    let repo = parts.next().filter(|s| !s.is_empty())?.to_owned();
    let mut pr = None;
    while let Some(seg) = parts.next() {
        if seg == "pull" || seg == "pulls" {
            pr = parts.next().and_then(|n| n.trim_end_matches('/').parse::<u32>().ok());
            break;
        }
    }
    Some((RemoteInfo { host: parsed.host, owner, repo, url_token: parsed.url_token, token_secret: None }, pr))
}

/// Candidate head-repo owners for `branch`, most likely first: the remote the
/// branch tracks (from `RepositoryInfo.upstream`), `origin`, the configured
/// base/source owner, then any other remotes on the same host. Owners are
/// de-duplicated case-insensitively because GitHub owner names are
/// case-insensitive. Used to build GitHub `head={owner}:{branch}` filters —
/// filtering by the base owner alone misses every fork PR.
pub fn head_owner_candidates(
    info: &RemoteInfo,
    upstream: Option<&str>,
    remotes: &[(String, String)],
) -> Vec<String> {
    fn push(out: &mut Vec<String>, owner: &str) {
        let owner = owner.trim();
        if owner.is_empty()
            || owner.chars().any(|c| c.is_control() || c.is_whitespace() || c == ':')
            || out.iter().any(|o| o.eq_ignore_ascii_case(owner))
        {
            return;
        }
        out.push(owner.to_owned());
    }
    fn remote_owner(url: &str, host: Host) -> Option<String> {
        remote_info(url).filter(|r| r.host == host).map(|r| r.owner)
    }
    let mut out = Vec::new();
    if let Some(upstream) = upstream.map(|u| u.strip_prefix("refs/remotes/").unwrap_or(u)) {
        // Upstream is a short remote-tracking name (`remote/branch`), and
        // remote names may themselves contain '/': match the longest prefix.
        let tracking = remotes
            .iter()
            .filter(|(name, url)| {
                !name.is_empty()
                    && (upstream == name
                        || upstream.strip_prefix(name.as_str()).is_some_and(|rest| rest.starts_with('/')))
                    && remote_owner(url, info.host).is_some()
            })
            .max_by_key(|(name, _)| name.len());
        if let Some(owner) = tracking.and_then(|(_, url)| remote_owner(url, info.host)) {
            push(&mut out, &owner);
        }
    }
    if let Some((_, url)) = remotes.iter().find(|(name, _)| name == "origin")
        && let Some(owner) = remote_owner(url, info.host)
    {
        push(&mut out, &owner);
    }
    push(&mut out, &info.owner);
    for (_, url) in remotes {
        if let Some(owner) = remote_owner(url, info.host) {
            push(&mut out, &owner);
        }
    }
    out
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
    /// Replies in the same review thread (GitHub lists them in the comments
    /// response; GitCode's are filled from v4 discussions).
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

/// Extract a PR number from a branch name (`pull/123`, `pr/123`, `pr-123`,
/// `pr_123`; also the `refs/pull/123/head` form after stripping `refs/`).
pub fn pr_from_branch(branch: &str) -> Option<u32> {
    let b = branch.trim().trim_start_matches("refs/");
    let candidates = [
        b.strip_prefix("pull/").or_else(|| b.strip_prefix("pr/")),
        b.strip_prefix("pr-").or_else(|| b.strip_prefix("pr_")),
    ];
    for c in candidates.into_iter().flatten() {
        let digits: String = c.chars().take_while(|ch| ch.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u32>()
            && n > 0
        {
            return Some(n);
        }
    }
    None
}

/// Parse `owner/repo` from a git remote URL (any form understood by [`remote_info`]).
pub fn owner_repo(remote: &str) -> Option<(String, String)> {
    remote_info(remote).map(|r| (r.owner, r.repo))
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
    group_gh_comments(items)
}

/// Turn GitHub review-comment items (all pages merged) into standalone
/// comments with their replies attached. GitHub lists replies in the same
/// response with `in_reply_to_id` set; group them under their parent so the
/// detail view shows the whole thread. A reply is never a standalone row.
fn group_gh_comments(items: Vec<GhComment>) -> Vec<Comment> {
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

/// Parse all pages of GitHub review comments at once so replies can be matched
/// to parents that appeared on an earlier page. Each page is parsed as its own
/// JSON array: an empty or malformed page contributes zero items. (Splicing the
/// raw page text used to turn a trailing empty page into `[{...},]`, an invalid
/// document that silently dropped every inline comment.)
pub fn parse_comments_pages(pages: &[String]) -> Vec<Comment> {
    let mut items: Vec<GhComment> = Vec::new();
    for page in pages {
        if let Ok(mut page_items) = serde_json::from_str::<Vec<GhComment>>(page) {
            items.append(&mut page_items);
        }
    }
    group_gh_comments(items)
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

/// GitCode's `diff_file` is documented as a string but some responses wrap it
/// in an object (`{"path": ...}`); accept both.
fn diff_file<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(match v {
        serde_json::Value::String(s) => Some(s),
        serde_json::Value::Object(m) => m
            .get("path")
            .or_else(|| m.get("new_path"))
            .and_then(|s| s.as_str())
            .map(str::to_owned),
        _ => None,
    })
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
    #[serde(default, rename = "diff_file", deserialize_with = "diff_file")]
    diff_file: Option<String>,
    #[serde(default, rename = "diff_position")]
    diff_position: Option<GcPosition>,
    #[serde(default, rename = "is_outdated")]
    is_outdated: bool,
    #[serde(default)]
    resolved: bool,
    #[serde(default, rename = "created_at")]
    created_at: String,
}

#[derive(Debug, Deserialize)]
struct GcPosition {
    #[serde(default, rename = "start_new_line")]
    start_new_line: Option<u32>,
}

/// Single-comment detail (`GET /pulls/comments/{id}`) is the fallback when
/// the list endpoint omits `diff_file`/`diff_position`.
#[derive(Debug, Deserialize)]
struct GcDetail {
    #[serde(default)]
    user: GcUser,
    #[serde(default)]
    position: Option<GcDetailPosition>,
    #[serde(default, rename = "is_outdated")]
    is_outdated: Option<bool>,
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
/// line comments. Where the list carries `diff_file`/`diff_position`, path and
/// line are filled immediately; otherwise `path` stays empty and
/// `api::enrich_gitcode_comments` resolves it from the per-comment detail
/// endpoint. `pr_comment` items are ordinary PR discussion notes, kept as
/// general comments.
pub fn parse_gitcode_comments(json: &str) -> Vec<Comment> {
    let items: Vec<GcComment> = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    items
        .into_iter()
        .map(|c| {
            let is_line = c.comment_type == "diff_comment";
            // Some deployments include diff_file/diff_position in the list;
            // prefer them over an N+1 detail lookup when available.
            let mut path = String::new();
            let mut line = 0u32;
            if is_line
                && let (Some(p), Some(l)) =
                    (c.diff_file.as_ref(), c.diff_position.as_ref().and_then(|p| p.start_new_line))
            {
                path = p.clone();
                line = l;
            }
            Comment {
                path,
                line,
                author: if c.user.login.is_empty() { "unknown".into() } else { c.user.login },
                body: c.body,
                html_url: String::new(),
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

/// One non-system note of a GitCode v4 discussion.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcNote {
    pub id: u64,
    pub author: String,
    pub body: String,
}

/// One GitCode v4 discussion with its non-system notes in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcDiscussion {
    pub id: String,
    pub notes: Vec<GcNote>,
}

/// Parse one v4 discussion value. Malformed discussions and notes are skipped
/// individually instead of failing the whole page; explicit JSON nulls in
/// optional fields (system notes, deleted users, null bodies) are tolerated.
/// A discussion whose `notes` field is missing or not an array is dropped:
/// treating it as an empty thread would silently wipe cached replies.
fn parse_gc_discussion(v: &serde_json::Value) -> Option<GcDiscussion> {
    let obj = v.as_object()?;
    let id = match obj.get("id") {
        Some(serde_json::Value::String(s)) if !s.is_empty() => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => return None,
    };
    let notes = obj.get("notes")?.as_array()?.iter().filter_map(parse_gc_note).collect();
    Some(GcDiscussion { id, notes })
}

fn parse_gc_note(v: &serde_json::Value) -> Option<GcNote> {
    let obj = v.as_object()?;
    if obj.get("system").and_then(|s| s.as_bool()).unwrap_or(false) {
        return None;
    }
    let id = match obj.get("id")? {
        serde_json::Value::Number(n) => n.as_u64()?,
        serde_json::Value::String(s) => s.parse().ok()?,
        _ => return None,
    };
    let author = obj.get("author").and_then(|a| a.as_object());
    let field = |k: &str| author.and_then(|a| a.get(k)).and_then(|s| s.as_str()).filter(|s| !s.is_empty());
    let author = field("username").or_else(|| field("name")).unwrap_or("unknown").to_owned();
    let body = obj.get("body").and_then(|b| b.as_str()).unwrap_or_default().to_owned();
    Some(GcNote { id, author, body })
}

/// One parsed GitCode v4 discussions page: the parsed discussions, the
/// `(end_id, end_system_id)` cursor for the next page, and the raw number of
/// entries in the page payload (before malformed entries were dropped, so
/// pagination can still tell a full page from the last page).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcDiscussionsPage {
    pub discussions: Vec<GcDiscussion>,
    pub cursor: Option<(u64, u64)>,
    pub raw_count: usize,
}

/// Parse one page of GitCode's v4 `merge_requests/{n}/discussions` response.
/// GitCode ignores the `page` query parameter on this endpoint; the next page
/// is requested with the `(end_id, end_system_id)` cursor returned alongside
/// `data`. Accepts `{data: [...]}` or a bare array. Returns `None` when the
/// body is not a discussions payload (including error envelopes whose `data`
/// is null or not an array).
pub fn parse_gitcode_discussions_page(json: &str) -> Option<GcDiscussionsPage> {
    let root: serde_json::Value = serde_json::from_str(json).ok()?;
    let num = |v: Option<&serde_json::Value>| {
        v.and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
    };
    if let Some(items) = root.as_array() {
        let discussions = items.iter().filter_map(parse_gc_discussion).collect();
        return Some(GcDiscussionsPage { discussions, cursor: None, raw_count: items.len() });
    }
    let obj = root.as_object()?;
    // An error envelope ({"error_msg": ...}) is not a discussions page, even
    // when it carries a `data` field holding null or an error object.
    let items = obj.get("data")?.as_array()?;
    let discussions = items.iter().filter_map(parse_gc_discussion).collect();
    let cursor = num(obj.get("end_id")).zip(num(obj.get("end_system_id")));
    Some(GcDiscussionsPage { discussions, cursor, raw_count: items.len() })
}

impl Comment {
    /// Apply a GitCode single-comment detail response (`GET /pulls/comments/{id}`)
    /// to this comment. Returns true when the detail carried a diff position
    /// (path + line); author/outdated/created_at are refreshed when present.
    /// Nothing is mutated unless the detail yields a usable position, so a
    /// partial or positionless detail never corrupts the list-endpoint data.
    pub(crate) fn apply_gitcode_detail(&mut self, detail: &str) -> bool {
        let Ok(d) = serde_json::from_str::<GcDetail>(detail) else { return false };
        let Some(p) = d.position else { return false };
        let Some(path) = p.new_path.or(p.old_path) else { return false };
        let Some(line) = p.new_line else { return false };
        if !d.user.login.is_empty() {
            self.author = d.user.login;
        }
        // `outdated` means "line moved by a later commit" — independent of the
        // thread's resolved state (which came from the list endpoint). Only
        // overwrite it when the detail actually carries the field.
        if let Some(outdated) = d.is_outdated {
            self.outdated = outdated;
        }
        if !d.created_at.is_empty() {
            self.created_at = d.created_at;
        }
        self.path = path;
        self.line = line;
        true
    }
}

/// Compare a review-comment path (repo-relative) with the editor's document
/// path (absolute in the IDE). Normalise separators and match the suffix.
pub fn same_file(comment_path: &str, doc_path: &str) -> bool {
    fn norm(s: &str) -> String {
        s.replace('\\', "/").trim_start_matches('/').to_lowercase()
    }
    let a = norm(comment_path);
    if a.is_empty() {
        return false;
    }
    let b = norm(doc_path);
    b == a || b.strip_suffix(&a).is_some_and(|prefix| prefix.ends_with('/'))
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
pub fn decorations<'a, I>(comments: I, path: &str, max: usize) -> Vec<MarkdownDecoration>
where
    I: IntoIterator<Item = &'a Comment>,
{
    let mut by_line: BTreeMap<u32, Vec<&Comment>> = BTreeMap::new();
    let take = if max == 0 { usize::MAX } else { max };
    for c in comments.into_iter().filter(|c| same_file(&c.path, path)).take(take) {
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

