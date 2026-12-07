//! PR Review Lens for OpenIDEA.
//!
//! Resolves a PR from the checked-out branch name, pulls its review comments,
//! and draws each one at its line as a line-end annotation with a Markdown
//! hover (author, body, file, permalink). Both GitHub and GitCode are
//! supported; the backend is chosen from the git remote's host.
//!
//! GitHub: REST v3, `line` / `original_line`, token in keychain (`gh`).
//! GitCode: REST v5, `diff_file` + `diff_position.start_new_line`; the token is
//! read from the remote URL first (`https://oauth2:TOKEN@gitcode.com/...`),
//! falling back to the `gitcode` keychain secret.
//!
//! Branch forms understood: `pr-123`, `pull/456`, `refs/pull/789/head`,
//! `pr/12-fix-login`. When the name has no number, the branch is looked up
//! through the host's PR-list endpoint.

use openidea_plugin::{Error, Event, Invocation, MarkdownDecoration, Plugin, Position, Range, host, register_plugin};
use serde::Deserialize;
use std::collections::BTreeMap;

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

/// A parsed review comment ready to show.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Comment {
    pub path: String,
    pub line: u32,
    pub author: String,
    pub body: String,
    pub html_url: String,
    pub outdated: bool,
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
    path: Option<String>,
    line: Option<u32>,
    original_line: Option<u32>,
    #[serde(default)]
    user: GhUser,
    body: Option<String>,
    html_url: Option<String>,
    #[serde(default)]
    outdated: bool,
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
    items
        .into_iter()
        .filter_map(|c| {
            let path = c.path?;
            let line = c.line.or(c.original_line)?;
            Some(Comment {
                path,
                line,
                author: c.user.login.unwrap_or_else(|| "unknown".into()),
                body: c.body.unwrap_or_default(),
                html_url: c.html_url.unwrap_or_default(),
                outdated: c.outdated,
            })
        })
        .collect()
}

/// GitCode's `diff_file` is documented as a string but some responses wrap it
/// in an object; accept both.
fn diff_file<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(match v {
        serde_json::Value::String(s) => Some(s),
        serde_json::Value::Object(m) => m.get("path").and_then(|p| p.as_str()).map(str::to_owned),
        _ => None,
    })
}

#[derive(Debug, Deserialize)]
struct GcComment {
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
    #[serde(default, rename = "html_url")]
    html_url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct GcUser {
    #[serde(default)]
    login: String,
}

#[derive(Debug, Default, Deserialize)]
struct GcPosition {
    #[serde(default, rename = "start_new_line")]
    start_new_line: Option<u32>,
}

/// Parse the GitCode `GET /pulls/{n}/comments` response body. Only
/// `diff_comment` items with a `diff_file` + `start_new_line` are line comments;
/// plain PR comments have no position and are skipped.
pub fn parse_gitcode_comments(json: &str) -> Vec<Comment> {
    let items: Vec<GcComment> = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    items
        .into_iter()
        .filter(|c| c.comment_type == "diff_comment")
        .filter_map(|c| {
            let path = c.diff_file?;
            let line = c.diff_position?.start_new_line?;
            Some(Comment {
                path,
                line,
                author: if c.user.login.is_empty() { "unknown".into() } else { c.user.login },
                body: c.body,
                html_url: c.html_url.unwrap_or_default(),
                outdated: c.is_outdated,
            })
        })
        .collect()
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
    for c in comments.iter().filter(|c| c.path == path) {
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
}

fn load_state() -> SavedState {
    host::storage::get(STATE).ok().flatten().and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default()
}

fn save_state(s: &SavedState) {
    if let Ok(v) = serde_json::to_string(s) {
        let _ = host::storage::set(STATE, &v);
    }
}

fn bool_setting(key: &str, default: bool) -> bool {
    host::setting_bool(key).unwrap_or(default)
}

fn usize_setting(key: &str, default: usize) -> usize {
    host::setting_number(key).and_then(|n| (0.0..=10000.0).contains(&n).then_some(n as usize)).unwrap_or(default)
}

/// GET a host API endpoint. A URL-embedded token (GitCode) takes precedence;
/// otherwise the host's keychain secret is used when set.
fn api_get(url: &str, remote_token: Option<&str>, info: &RemoteInfo) -> Result<String, Error> {
    let mut req = openidea_plugin::HttpRequest::get(url);
    if let Some(tok) = remote_token {
        // GitCode accepts PRIVATE-TOKEN and Bearer; use Bearer, which the API
        // documents for both hosts.
        req = req.header("Authorization", &format!("Bearer {tok}"));
    } else if host::secret_is_set(info.host.secret()) {
        req = req.header("Authorization", &format!("{{{{secret:{}}}}}", info.host.secret()));
    }
    req = req.header("Accept", "application/json");
    let resp = host::fetch(&req)?;
    if resp.status != 200 {
        return Err(Error::Invalid(format!("{} returned {}", info.host.label(), resp.status)));
    }
    Ok(resp.text())
}

/// Resolve the PR number from a branch name, falling back to the host's
/// PR-list endpoint (matching `head.ref`).
pub fn resolve_pr(branch: &str, info: &RemoteInfo) -> Result<Option<u32>, Error> {
    if let Some(n) = pr_from_branch(branch) {
        return Ok(Some(n));
    }
    let url = match info.host {
        Host::GitHub => format!(
            "{}/repos/{}/{}/pulls?head={}:{}&state=open&per_page=10",
            info.host.api_base(),
            info.owner,
            info.repo,
            info.owner,
            branch
        ),
        Host::GitCode => {
            format!("{}/repos/{}/{}/pulls?state=all&per_page=100", info.host.api_base(), info.owner, info.repo)
        }
    };
    let body = api_get(&url, info.url_token.as_deref(), info)?;
    let pulls: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap_or_default();
    Ok(pulls
        .iter()
        .find(|p| match info.host {
            Host::GitHub => true, // GitHub's `head=` filter already narrowed it
            Host::GitCode => p.get("head").and_then(|h| h.get("ref")).and_then(|r| r.as_str()) == Some(branch),
        })
        .and_then(|p| p.get("number").and_then(|n| n.as_u64()))
        .and_then(|n| u32::try_from(n).ok()))
}

#[derive(Default)]
pub struct PrReviewLens;

impl PrReviewLens {
    /// Load comments for the current branch/repo and draw them on all open editors.
    fn load(&self) -> Result<String, Error> {
        let state = load_state();
        let project = host::invoking_project().ok_or_else(|| Error::Invalid("no invoking project".into()))?;
        let status = project.vcs_status()?.ok_or_else(|| Error::Invalid("no git repository".into()))?;
        let branch = status.branch.unwrap_or_default();
        let info = match state.source.clone() {
            Some(src) => src,
            None => {
                let remotes = project.vcs_remotes()?;
                let origin = remotes
                    .iter()
                    .find(|(name, _)| name == "origin")
                    .or_else(|| remotes.first())
                    .map(|(_, url)| url.clone())
                    .ok_or_else(|| Error::Invalid("no git remote".into()))?;
                remote_info(&origin).ok_or_else(|| Error::Invalid("remote is not GitHub or GitCode".into()))?
            }
        };
        let pr = match state.forced_pr {
            Some(n) => n,
            None => resolve_pr(&branch, &info)?
                .ok_or_else(|| Error::Invalid(format!("no PR found for branch {branch:?}")))?,
        };
        let url =
            format!("{}/repos/{}/{}/pulls/{}/comments?per_page=100", info.host.api_base(), info.owner, info.repo, pr);
        let body = api_get(&url, info.url_token.as_deref(), &info)?;
        let comments = parse_comments_for(info.host, &body);
        save_state(&SavedState {
            pr: Some(pr),
            repo: Some(format!("{}/{}", info.owner, info.repo)),
            comments: serde_json::to_string(&comments).ok(),
            source: state.source.clone(),
            forced_pr: state.forced_pr,
        });

        let max = usize_setting("maxComments", 200);
        let show_resolved = bool_setting("showResolved", false);
        let mut per_file: BTreeMap<String, Vec<Comment>> = BTreeMap::new();
        for c in comments {
            if !show_resolved && c.outdated {
                continue;
            }
            per_file.entry(c.path.clone()).or_default().push(c);
        }
        for (path, list) in &per_file {
            let items = decorations(&list, path, max);
            let _ = host::set_markdown_decorations(path, SET, &items);
        }
        Ok(format!("Loaded {} review comments from PR #{}", per_file.values().map(Vec::len).sum::<usize>(), pr))
    }

    /// Re-apply cached comments to one file without touching the network.
    fn apply_cached(&self, path: &str) {
        let state = load_state();
        let Some(json) = state.comments.as_deref() else { return };
        let Ok(comments) = serde_json::from_str::<Vec<Comment>>(json) else { return };
        let max = usize_setting("maxComments", 200);
        let show_resolved = bool_setting("showResolved", false);
        let visible: Vec<Comment> = comments.into_iter().filter(|c| show_resolved || !c.outdated).collect();
        let items = decorations(&visible, path, max);
        let _ = host::set_markdown_decorations(path, SET, &items);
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
                save_state(&SavedState {
                    source: Some(info),
                    forced_pr: pr,
                    ..SavedState::default()
                });
                // Load with the newly pinned source.
                let result = self.load()?;
                Ok(Some(format!("Source set to {label}. {result}")))
            }
            _ => Err(Error::NotFound(format!("command {id}"))),
        }
    }

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        // Auto-load once when the repository/branch first settles, and re-apply
        // decorations when the user opens a file. Failures are silent: an
        // anonymous rate limit or a missing PR must not break editing.
        for event in events {
            match event {
                // Clone / checkout / fetch: resolve PR from the (new) branch and
                // load its comments once. Silent on failure (no PR, rate limit).
                Event::VcsChanged(_) => {
                    let _ = self.load();
                }
                Event::FileOpened(path) | Event::EditorFocused(Some(path)) => {
                    self.apply_cached(path);
                }
                _ => {}
            }
        }
    }
}

register_plugin!(PrReviewLens);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_branch_forms() {
        assert_eq!(pr_from_branch("pr-123"), Some(123));
        assert_eq!(pr_from_branch("pull/456"), Some(456));
        assert_eq!(pr_from_branch("refs/pull/789/head"), Some(789));
        assert_eq!(pr_from_branch("pr/12-fix-login"), Some(12));
        assert_eq!(pr_from_branch("main"), None);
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
    fn parses_gitcode_comments() {
        let json = r#"[
          {"id":1,"body":"fix this","user":{"login":"alice"},"comment_type":"diff_comment",
           "diff_file":"src/a.rs","diff_position":{"start_new_line":12,"end_new_line":12},
           "is_outdated":false,"html_url":"https://gitcode.com/o/r/pull/1/discussions/1"},
          {"id":2,"body":"general note","user":{"login":"bob"},"comment_type":"pr_comment",
           "diff_file":null,"diff_position":null,"is_outdated":false},
          {"id":3,"body":"stale","user":{"login":"carol"},"comment_type":"diff_comment",
           "diff_file":"src/b.rs","diff_position":{"start_new_line":7},"is_outdated":true}
        ]"#;
        let cs = parse_gitcode_comments(json);
        assert_eq!(cs.len(), 2);
        assert_eq!((cs[0].path.as_str(), cs[0].line, cs[0].author.as_str()), ("src/a.rs", 12, "alice"));
        assert_eq!(cs[0].html_url, "https://gitcode.com/o/r/pull/1/discussions/1");
        assert_eq!((cs[1].path.as_str(), cs[1].line, cs[1].outdated), ("src/b.rs", 7, true));

        let wrapped = r#"[{"body":"x","user":{"login":"d"},"comment_type":"diff_comment",
          "diff_file":{"path":"src/wrapped.rs","new_path":"src/wrapped.rs"},
          "diff_position":{"start_new_line":9},"is_outdated":false}]"#;
        let cs2 = parse_gitcode_comments(wrapped);
        assert_eq!(cs2[0].path, "src/wrapped.rs");
        assert_eq!(cs2[0].line, 9);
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
    fn renders_markdown_hover_and_line_end_label() {
        let c = Comment {
            path: "src/a.rs".into(),
            line: 12,
            author: "alice".into(),
            body: "fix this".into(),
            html_url: "https://github.com/o/r/pull/1#d".into(),
            outdated: false,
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
            },
            Comment {
                path: "a.rs".into(),
                line: 3,
                author: "b".into(),
                body: "y".into(),
                html_url: "".into(),
                outdated: false,
            },
        ];
        let d = decorations(&cs, "a.rs", 200);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].after.as_deref().unwrap(), "  💬 @a, @b · 2 comments");
    }
}
