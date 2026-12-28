pub const TOKEN_GH: &str = "gh";
pub const TOKEN_GITCODE: &str = "gitcode";

use openidea_plugin::{Error, host};

use crate::{
    diff::{DiffCache, ChangedFile, parse_gitcode_files, parse_unified_diff},
    model::{Host, RemoteInfo, pr_from_branch},
};

/// Build the platform-specific JSON body for a new inline review comment.
pub fn new_comment_payload(host: Host, head_sha: &str, path: &str, line: u32, body: &str) -> String {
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

pub fn parse_head_sha(json: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()?
        .get("head")?
        .get("sha")?
        .as_str()
        .map(str::to_owned)
}

/// Parsed ignore filters, read once per list render instead of per comment.
#[derive(Default)]
pub struct IgnoreFilters {
    authors: Vec<String>,
    phrases: Vec<String>,
}

impl IgnoreFilters {
    pub fn load() -> Self {
        let authors = host::setting_string("ignoredAuthors")
            .map(|s| s.split(',').map(|n| n.trim().to_ascii_lowercase()).filter(|n| !n.is_empty()).collect())
            .unwrap_or_default();
        let phrases = host::setting_string("ignoredPhrases")
            .map(|s| s.split(',').map(|p| p.trim().to_ascii_lowercase()).filter(|p| !p.is_empty()).collect())
            .unwrap_or_default();
        Self { authors, phrases }
    }

    pub fn ignores_author(&self, author: &str) -> bool {
        if self.authors.is_empty() {
            return false;
        }
        let a = author.trim().to_ascii_lowercase();
        self.authors.iter().any(|n| n == &a)
    }

    pub fn ignores_body(&self, body: &str) -> bool {
        if self.phrases.is_empty() {
            return false;
        }
        let b = body.trim().to_ascii_lowercase();
        self.phrases.iter().any(|p| p == &b)
    }
}

/// Authors listed in the `ignoredAuthors` setting (comma-separated logins)
/// are hidden from the review list. Exact, case-insensitive match — no
/// guessing from a name: the host APIs give no reliable bot flag.
pub fn is_ignored_author(author: &str) -> bool {
    let Some(list) = host::setting_string("ignoredAuthors") else { return false };
    let a = author.trim().to_ascii_lowercase();
    list.split(',').any(|n| n.trim().to_ascii_lowercase() == a)
}

/// Comments whose body **equals** any configured phrase (comma-separated in
/// `ignoredPhrases`) are hidden — e.g. `/lgtm`, `/approve`, `compile`.
/// No phrases are built in; an empty setting hides nothing.
pub fn is_ignored_body(body: &str) -> bool {
    let Some(list) = host::setting_string("ignoredPhrases") else { return false };
    let b = body.trim().to_ascii_lowercase();
    list.split(',').any(|p| {
        let p = p.trim().to_ascii_lowercase();
        !p.is_empty() && b == p
    })
}

/// Attach the host's Bearer credential to a request. A URL-embedded token
/// (GitCode) takes precedence; otherwise the host's keychain secret is used
/// when set. This is the single place that knows the host's auth convention.
pub fn authorized(mut req: openidea_plugin::HttpRequest, info: &RemoteInfo, remote_token: Option<&str>) -> openidea_plugin::HttpRequest {
    if let Some(tok) = remote_token.or(info.url_token.as_deref()) {
        // Both hosts document Bearer; GitCode also accepts PRIVATE-TOKEN.
        req = req.header("Authorization", &format!("Bearer {tok}"));
    } else if host::secret_is_set(info.host.secret()) {
        req = req.header("Authorization", &format!("Bearer {{{{secret:{}}}}}", info.host.secret()));
    }
    req
}

/// GET a host API endpoint. A URL-embedded token (GitCode) takes precedence;
/// otherwise the host's keychain secret is used when set.
pub fn api_get(url: &str, remote_token: Option<&str>, info: &RemoteInfo) -> Result<String, Error> {
    api_get_accept(url, remote_token, info, "application/json")
}

fn api_get_accept(url: &str, remote_token: Option<&str>, info: &RemoteInfo, accept: &str) -> Result<String, Error> {
    let req = authorized(openidea_plugin::HttpRequest::get(url), info, remote_token).header("Accept", accept);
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

/// Fetch the PR head diff so gutter "+" actions only appear on changed lines.
pub fn fetch_diff_cache(info: &RemoteInfo, pr: u32) -> Result<DiffCache, Error> {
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

pub fn api_post_json(url: &str, info: &RemoteInfo, body: &str) -> Result<String, Error> {
    let req = authorized(openidea_plugin::HttpRequest::post(url, body.to_owned()), info, None)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json");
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

/// Maximum candidate head-owner `head=` probes per resolution. The tracking
/// remote, origin and base owner are ordered first, so this only bounds
/// unusual repos with many remotes.
pub(crate) const MAX_HEAD_OWNER_PROBES: usize = 4;
/// Maximum pages scanned by the unfiltered pull-list fallback (100 per page).
pub(crate) const MAX_PULL_LIST_PAGES: u32 = 5;

/// Percent-encode a URI query value (RFC 3986 unreserved bytes only). Branch
/// names may contain `#`, `&`, `+`, `%` and non-ASCII characters, all of which
/// must be encoded inside `head=owner:branch`.
pub fn encode_query_value(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
    }
    out
}

/// Pick the best match for `branch` from a single pulls-list JSON response,
/// returning `(is_open, number)`. Branch matching is case-sensitive (GitHub
/// refs are). Among matches prefer an open PR, then the highest number so API
/// ordering does not shift the result. A closed PR may have `head.repo == null`
/// after its fork was deleted, so only `head.ref` is required.
fn pick_pr_candidate(pulls: &[serde_json::Value], branch: &str) -> Option<(bool, u32)> {
    if branch.is_empty() {
        return None;
    }
    let mut best_open: Option<u32> = None;
    let mut best_any: Option<u32> = None;
    for p in pulls {
        let Some(head) = p.get("head") else { continue };
        if head.get("ref").and_then(|r| r.as_str()) != Some(branch) {
            continue;
        }
        let Some(number) = p.get("number").and_then(|n| n.as_u64()).and_then(|n| u32::try_from(n).ok())
        else {
            continue;
        };
        best_any = Some(best_any.map_or(number, |n| n.max(number)));
        if p.get("state").and_then(|s| s.as_str()) == Some("open") {
            best_open = Some(best_open.map_or(number, |n| n.max(number)));
        }
    }
    match best_open {
        Some(n) => Some((true, n)),
        None => best_any.map(|n| (false, n)),
    }
}

/// Pick the PR number for `branch` from a pulls-list JSON array. Prefer an open
/// PR, then the highest number; see [`pick_pr_candidate`].
pub fn pick_pr_number(pulls: &[serde_json::Value], branch: &str) -> Option<u32> {
    pick_pr_candidate(pulls, branch).map(|(_, number)| number)
}

fn parse_pulls_body(body: &str, info: &RemoteInfo) -> Result<Vec<serde_json::Value>, Error> {
    serde_json::from_str(body).map_err(|_| {
        Error::Invalid(format!(
            "{} returned an unexpected PR list: {}",
            info.host.label(),
            body.chars().take(120).collect::<String>()
        ))
    })
}

/// Resolve the PR number from a branch name using only the configured base
/// owner (compatibility wrapper for callers without repository remotes).
pub fn resolve_pr(branch: &str, info: &RemoteInfo) -> Result<Option<u32>, Error> {
    resolve_pr_with_owners(branch, info, &[])
}

/// Resolve the PR number from a branch name.
///
/// GitHub: probe candidate *head* owners (from the branch's tracking remote,
/// origin and other remotes) with `head={owner}:{branch}` first. Filtering by
/// the base owner misses fork PRs, and scanning an unfiltered page misses PRs
/// older than the newest 100 on busy repositories. If no probe matches, scan
/// a bounded number of recently-updated list pages and match `head.ref`.
/// An open PR is preferred over a closed one: a closed match is kept while
/// remaining probes/pages are checked, and an open match returns immediately.
/// GitCode keeps its single list request.
pub fn resolve_pr_with_owners(
    branch: &str,
    info: &RemoteInfo,
    head_owners: &[String],
) -> Result<Option<u32>, Error> {
    resolve_pr_inner(branch, info, head_owners, &mut || false)
}

/// Resolve with a cancellation check run before every HTTP request, so long
/// probe/fallback scans stop promptly when the host task is cancelled.
pub(crate) fn resolve_pr_with_owners_cancellable<F: FnMut() -> bool>(
    branch: &str,
    info: &RemoteInfo,
    head_owners: &[String],
    mut cancelled: F,
) -> Result<Option<u32>, Error> {
    resolve_pr_inner(branch, info, head_owners, &mut cancelled)
}

fn resolve_pr_inner(
    branch: &str,
    info: &RemoteInfo,
    head_owners: &[String],
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<u32>, Error> {
    if let Some(n) = pr_from_branch(branch) {
        return Ok(Some(n));
    }
    if branch.is_empty() {
        return Ok(None);
    }
    let mut best_closed: Option<u32> = None;
    let mut note = |pulls: &[serde_json::Value]| -> Option<u32> {
        match pick_pr_candidate(pulls, branch) {
            Some((true, n)) => Some(n),
            Some((false, n)) => {
                best_closed = Some(best_closed.map_or(n, |b| b.max(n)));
                None
            }
            None => None,
        }
    };
    if info.host == Host::GitHub {
        // A `head=` value without a non-empty `owner:` prefix is silently
        // ignored by GitHub and returns an unfiltered page; never send one.
        let mut owners: Vec<&str> = Vec::new();
        for owner in head_owners.iter().map(String::as_str).chain(std::iter::once(info.owner.as_str())) {
            let owner = owner.trim();
            if owner.is_empty()
                || owner.chars().any(|c| c.is_control() || c.is_whitespace() || c == ':')
                || owners.iter().any(|o| o.eq_ignore_ascii_case(owner))
            {
                continue;
            }
            owners.push(owner);
            if owners.len() >= MAX_HEAD_OWNER_PROBES {
                break;
            }
        }
        for owner in owners {
            if cancelled() {
                return Err(Error::Invalid("cancelled".into()));
            }
            let head = format!("{}%3A{}", encode_query_value(owner), encode_query_value(branch));
            let url = format!(
                "{}/repos/{}/{}/pulls?state=all&head={head}&per_page=100",
                info.host.api_base(),
                info.owner,
                info.repo
            );
            let body = api_get(&url, info.url_token.as_deref(), info)?;
            let pulls = parse_pulls_body(&body, info)?;
            if let Some(n) = note(&pulls) {
                return Ok(Some(n));
            }
        }
    }
    for page in 1..=MAX_PULL_LIST_PAGES {
        if cancelled() {
            return Err(Error::Invalid("cancelled".into()));
        }
        let url = match info.host {
            Host::GitHub => format!(
                "{}/repos/{}/{}/pulls?state=all&sort=updated&direction=desc&per_page=100&page={page}",
                info.host.api_base(),
                info.owner,
                info.repo
            ),
            Host::GitCode => {
                if page > 1 {
                    break;
                }
                format!(
                    "{}/repos/{}/{}/pulls?state=all&per_page=100",
                    info.host.api_base(),
                    info.owner,
                    info.repo
                )
            }
        };
        let body = api_get(&url, info.url_token.as_deref(), info)?;
        let pulls = parse_pulls_body(&body, info)?;
        if let Some(n) = note(&pulls) {
            return Ok(Some(n));
        }
        if pulls.len() < 100 {
            break;
        }
    }
    Ok(best_closed)
}

