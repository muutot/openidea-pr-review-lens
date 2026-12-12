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

/// Authors listed in the `ignoredAuthors` setting (comma-separated logins)
/// are hidden from the review list. Exact, case-insensitive match — no
/// guessing from a name: the host APIs give no reliable bot flag.
pub fn is_ignored_author(author: &str) -> bool {
    let Some(list) = host::setting_string("ignoredAuthors") else { return false };
    let a = author.trim().to_ascii_lowercase();
    list.split(',').any(|n| n.trim().to_ascii_lowercase() == a)
}

/// Comments whose body contains any configured phrase (comma-separated in
/// `ignoredPhrases`) are hidden — e.g. `/lgtm`, `/approve`, `compile`. No
/// phrases are built in; an empty setting hides nothing.
pub fn is_ignored_body(body: &str) -> bool {
    let Some(list) = host::setting_string("ignoredPhrases") else { return false };
    let b = body.trim().to_ascii_lowercase();
    list.split(',').any(|p| {
        let p = p.trim().to_ascii_lowercase();
        !p.is_empty() && b == p
    })
}

/// GET a host API endpoint. A URL-embedded token (GitCode) takes precedence;
/// otherwise the host's keychain secret is used when set.
pub fn api_get(url: &str, remote_token: Option<&str>, info: &RemoteInfo) -> Result<String, Error> {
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

