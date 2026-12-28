use openidea_plugin::language_features::GutterAction;
use openidea_plugin::{Error, Invocation, host};
use std::collections::BTreeMap;

pub mod commands;
pub mod language_features;
pub mod views;

use super::*;

#[derive(Default)]
pub struct PrReviewLens {
    /// Storage key this view state belongs to. Prevents comment-id collisions
    /// across projects from opening another project's thread.
    view_state_key: Option<String>,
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
    /// Gutter provider is called on every document change in agent sessions.
    /// Cache by document path plus the raw cached comment/diff state.
    gutter_root: Option<String>,
    gutter_doc: Option<String>,
    gutter_actions: Vec<GutterAction>,
}

impl PrReviewLens {
    /// Agent sessions re-ask gutter actions on nearly every document version.
    /// The fast path avoids even reading storage for an unchanged document;
    /// mutating commands call `invalidate_gutter_cache()` explicitly.
    fn invalidate_gutter_cache(&mut self) {
        self.gutter_root = None;
        self.gutter_doc = None;
        self.gutter_actions.clear();
    }

    /// Change the selected comment atomically. Detail-scoped state must never
    /// leak from one thread to another.
    fn select_comment(&mut self, id: Option<u64>) {
        if self.showing_comment != id {
            self.reply_draft.clear();
            self.reply_error = None;
        }
        self.showing_comment = id;
    }

    /// Drop all view-scoped context. Structural data changes (clear, source
    /// switch, project switch) must not leave a stale thread/list on screen.
    fn reset_view_context(&mut self) {
        self.view_state_key = Some(state_key());
        self.select_comment(None);
        self.showing_path = None;
        self.showing_line = None;
        self.open_only = false;
        self.sort = None;
    }

    /// Reset view-scoped context when the project/storage scope changed.
    fn ensure_view_scope(&mut self) {
        let key = state_key();
        if self.view_state_key.as_deref() != Some(key.as_str()) {
            self.view_state_key = Some(key);
            self.select_comment(None);
            self.showing_path = None;
            self.showing_line = None;
            self.open_only = false;
            self.sort = None;
            self.invalidate_gutter_cache();
        }
    }

    /// All comments for the HTML list (path/line context + ignored filters),
    /// without the open_only filter — the HTML panel applies its own dropdown.
    fn listed_comments_for_html(&self) -> Vec<Comment> {
        let state = load_state();
        let ignore = IgnoreFilters::load();
        let comments: Vec<Comment> =
            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        comments
            .into_iter()
            .filter(|c| match self.showing_path.as_deref() {
                Some(path) => same_file(&c.path, path) && self.showing_line.is_none_or(|l| c.line == l),
                None => true,
            })
            .filter(|c| !ignore.ignores_author(&c.author))
            .filter(|c| !ignore.ignores_body(&c.body))
            .collect()
    }

    /// Post a JSON message to the active comments frame. Unlike refresh_view,
    /// this leaves the iframe document (and its focus/scroll state) intact.
    fn post_view_json(&self, value: serde_json::Value) {
        let _ = host::post_view_message("comments", &value.to_string());
    }

    /// Push the current list snapshot into an already-rendered HTML list.
    fn push_list_comments(&self) {
        let shown = self.listed_comments_for_html();
        let json = serde_json::to_value(&shown).unwrap_or(serde_json::json!([]));
        self.post_view_json(serde_json::json!({ "type": "list-comments", "comments": json }));
    }

    /// Push the current detail thread into an already-rendered detail frame.
    /// Returns false when no detail is currently selected or the comment is gone.
    fn push_detail(&self, error: Option<&str>) -> bool {
        let Some(id) = self.showing_comment else { return false };
        let state = load_state();
        let comments: Vec<Comment> =
            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        let Some(c) = comments.iter().find(|c| c.comment_id == id) else { return false };
        let _ = host::post_view_message("comments", &detail_html::detail_patch(c, error));
        true
    }

    /// Run Reload and update an open frame in place. Falls back to a full
    /// rebuild only when the selected detail comment disappeared.
    fn reload_from_view(&mut self) {
        match self.load() {
            Ok(msg) => {
                self.invalidate_gutter_cache();
                self.reply_error = None;
                host::set_status_item(
                    "pr-review-lens",
                    &openidea_plugin::StatusItem { text: msg.clone(), tooltip: Some(msg), command: None },
                );
                self.push_list_comments();
                if self.showing_comment.is_some() && !self.push_detail(None) {
                    self.select_comment(None);
                    host::refresh_view("comments");
                }
            }
            Err(e) => host::notify(
                openidea_plugin::NotificationLevel::Error,
                "PR Review Lens",
                &format!("Reload failed: {e}"),
            ),
        }
    }

    /// The comments currently listed, using the exact same filter as render().
    /// Both the table and the double-click handler go through this so the row
    /// index always maps to the comment the user sees.
    fn listed_comments(&self) -> Vec<Comment> {
        let state = load_state();
        let ignore = IgnoreFilters::load();
        let comments: Vec<Comment> =
            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        let mut listed: Vec<Comment> = comments
            .into_iter()
            .filter(|c| match self.showing_path.as_deref() {
                Some(path) => same_file(&c.path, path) && self.showing_line.is_none_or(|l| c.line == l),
                None => true,
            })
            .filter(|c| !self.open_only || (!c.is_general && !c.resolved))
            .filter(|c| !ignore.ignores_author(&c.author))
            .filter(|c| !ignore.ignores_body(&c.body))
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
    /// GitCode ignores `page` on this endpoint — pages are walked with the
    /// `(end_id, end_system_id)` cursor returned in the response body.
    fn gitcode_replies(
        &self,
        info: &RemoteInfo,
        pr: u32,
        comments: &[Comment],
        own_task: bool,
    ) -> (std::collections::HashMap<u64, Vec<Reply>>, std::collections::HashSet<u64>, Option<String>) {
        // Paging serially over v4 discussions also shares the 5s call budget.
        // Callers inside load() already hold a task — don't nest a second one.
        let task = if own_task { Some(host::begin_task("Loading review replies", true)) } else { None };
        // v4 discussion.id == v5 comment.discussion_id (40-char string). Match by
        // that, NOT by notes[0].id — the latter only hits some comments and
        // silently drops replies on the rest.
        let did_to_id: std::collections::HashMap<&str, u64> = comments
            .iter()
            .filter(|c| !c.discussion_id.is_empty())
            .map(|c| (c.discussion_id.as_str(), c.comment_id))
            .collect();
        let mut out = std::collections::HashMap::new();
        let mut visited = std::collections::HashSet::new();
        let mut last_error = None;
        if did_to_id.is_empty() {
            return (out, visited, None);
        }
        let mut seen_discussions: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut cursor: Option<(u64, u64)> = None;
        for page in 1..=10 {
            if task.as_ref().is_some_and(|t| t.is_cancelled()) {
                last_error = Some("cancelled".into());
                break;
            }
            if let Some(t) = &task {
                t.report(page, None, None);
            }
            let mut url = format!(
                "https://api.gitcode.com/api/v4/projects/{}%2F{}/merge_requests/{}/discussions?per_page=100",
                info.owner, info.repo, pr
            );
            if let Some((end_id, end_system_id)) = cursor {
                url.push_str(&format!("&end_id={end_id}&end_system_id={end_system_id}"));
            }
            let raw = match api_get(&url, info.url_token.as_deref(), info) {
                Ok(r) => r,
                Err(e) => {
                    last_error = Some(format!("page {page}: {e}"));
                    break;
                }
            };
            // v4 wraps the list in {"data": [...], "end_id": ..., "end_system_id": ...};
            // accept a bare array too.
            let Some((discussions, next)) = parse_gitcode_discussions_page(&raw) else {
                last_error = Some(format!(
                    "page {page}: unexpected response: {}",
                    raw.chars().take(120).collect::<String>()
                ));
                break;
            };
            let count = discussions.len();
            if count == 0 {
                break;
            }
            let mut fresh = 0usize;
            for disc in discussions {
                let did = disc.get("id").map(serde_json::Value::to_string).unwrap_or_default();
                if !did.is_empty() && seen_discussions.insert(did) {
                    fresh += 1;
                }
                // Each v4 discussion has `notes`: [main comment, replies...].
                // The first note whose id matches a main comment is the parent;
                // the rest are replies to that thread.
                let notes = match disc.get("notes").and_then(|n| n.as_array()) {
                    Some(n) => n,
                    None => continue,
                };
                let entries: Vec<(u64, Reply)> = notes
                    .iter()
                    .filter_map(|n| {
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
                    visited.insert(parent);
                    // Exclude the main note by id; system notes were already
                    // filtered and the parent need not be the first entry.
                    let replies: Vec<Reply> = entries
                        .into_iter()
                        .filter(|(id, _)| *id != parent)
                        .map(|(_, r)| r)
                        .collect();
                    out.insert(parent, replies);
                }
            }
            // A repeated page (an ignored cursor) must not burn the remaining
            // requests. A short page is the last one.
            if fresh == 0 || visited.len() == did_to_id.len() || count < 100 {
                break;
            }
            match next {
                Some(c) if Some(c) != cursor => cursor = Some(c),
                _ => break,
            }
        }
        (out, visited, last_error)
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
        // Branch switch: drop stale PR/comments and re-resolve from the current branch.
        let mut state = state;
        if let Some(cached) = state.branch.as_ref() {
            if cached != &branch {
                state.comments = None;
                state.pr = None;
                state.forced_pr = None;
                state.branch = None;
                state.failed_branch = None;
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
            None => {
                if branch.is_empty() {
                    return Err(Error::Invalid(
                        "no branch checked out; check out the PR branch or run \"PR Review Lens: Set source repo / PR URL…\""
                            .into(),
                    ));
                }
                let head_owners = head_owner_candidates(&info, repo.upstream.as_deref(), &repo.remotes);
                let resolved = crate::api::resolve_pr_with_owners_cancellable(&branch, &info, &head_owners, || {
                    task.is_cancelled()
                });
                match resolved {
                    Ok(Some(n)) => n,
                    Ok(None) => {
                        crate::state::remember_failed_branch(&branch);
                        return Err(Error::Invalid(format!(
                            "no PR found for branch {branch:?} in {}/{} on {}. If the PR is in another repo or the branch name differs, run \"PR Review Lens: Set source repo / PR URL…\" with the PR URL (or check out a branch named pr-<number>).",
                            info.owner,
                            info.repo,
                            info.host.label()
                        )));
                    }
                    Err(e) => {
                        if !e.to_string().contains("cancelled") {
                            crate::state::remember_failed_branch(&branch);
                        }
                        return Err(e);
                    }
                }
            }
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
        // Fetch every page of review comments (not just the first 100). For
        // GitHub, collect the raw JSON and parse once at the end: replies are
        // grouped by their parent id, and a reply can land on a later page than
        // the parent (e.g. after 100 earlier comments). Parsing page-by-page
        // would silently drop those cross-page replies.
        let mut comments: Vec<Comment> = Vec::new();
        let mut raw_pages: Vec<String> = Vec::new();
        let mut endpoint_failures = 0usize;
        let mut first_failure: Option<String> = None;
        let mut note_failure = |label: &str, e: &Error| {
            endpoint_failures += 1;
            let msg = format!("{label}: {e}");
            if first_failure.is_none() {
                first_failure = Some(msg.clone());
            }
            host::notify(openidea_plugin::NotificationLevel::Warning, "PR Review Lens", &msg);
        };
        for page in 1..=20 {
            let url = format!(
                "{}/repos/{}/{}/pulls/{}/comments?per_page=100&page={page}",
                info.host.api_base(),
                info.owner,
                info.repo,
                pr
            );
            let body = match api_get(&url, info.url_token.as_deref(), &info) {
                Ok(b) => b,
                Err(e) => {
                    note_failure("review comments", &e);
                    break;
                }
            };
            let Some(items) = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.as_array().cloned())
            else {
                note_failure(
                    "review comments",
                    &Error::Invalid(format!("unexpected response: {}", body.chars().take(120).collect::<String>())),
                );
                break;
            };
            let page_count = items.len();
            if info.host == Host::GitHub {
                raw_pages.push(body);
            } else {
                comments.extend(parse_comments_for(info.host, &body));
            }
            task.report(page, None, None);
            if page_count < 100 {
                break;
            }
        }
        if info.host == Host::GitHub {
            comments.extend(parse_comments_pages(&raw_pages));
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
                    // Path/line came from the list hint; no detail request was
                    // needed. Still give the user a discussion permalink.
                    let mut c = c;
                    if !c.is_general && c.html_url.is_empty() {
                        c.html_url = format!(
                            "https://gitcode.com/{}/{}/pull/{}/diffs#discussion_{}",
                            info.owner, info.repo, pr, c.discussion_id
                        );
                    }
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
                        Err(e) => {
                            note_failure("PR conversation comments", &e);
                            break;
                        }
                    };
                    let page_count = match serde_json::from_str::<serde_json::Value>(&body) {
                        Ok(value) => value.as_array().map(|a| a.len()).unwrap_or(0),
                        Err(_) => {
                            note_failure(
                                "PR conversation comments",
                                &Error::Invalid(format!("unexpected response: {}", body.chars().take(120).collect::<String>())),
                            );
                            break;
                        }
                    };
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
                match api_get(&url, info.url_token.as_deref(), &info) {
                    Ok(body) => comments.extend(parse_reviews(&body)),
                    Err(e) => note_failure("PR reviews", &e),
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
        // Refresh GitCode thread replies from the v4 discussions endpoint on
        // every Reload so the detail view shows the full thread like GitHub
        // does. On by default; `refreshRepliesOnReload=false` opts out (the
        // `load-replies` command still refreshes on demand). A failed refresh
        // keeps the replies carried over from the previous state.
        let mut reloaded_replies = 0usize;
        let mut stale_reply_notice = false;
        let mut reply_error: Option<String> = None;
        if info.host == Host::GitCode && bool_setting("refreshRepliesOnReload", true) {
            let (fresh, visited, rerr) = self.gitcode_replies(&info, pr, &comments, false);
            for c in &mut comments {
                if visited.contains(&c.comment_id) {
                    c.replies = fresh.get(&c.comment_id).cloned().unwrap_or_default();
                    if !c.replies.is_empty() {
                        reloaded_replies += 1;
                    }
                }
            }
            if let Some(e) = rerr {
                host::notify(
                    openidea_plugin::NotificationLevel::Warning,
                    "PR Review Lens",
                    &format!("Reply refresh: {e}"),
                );
                reply_error = Some(e);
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
            comments: if endpoint_failures == 0 {
                serde_json::to_string(&comments).ok()
            } else {
                state.comments.clone()
            },
            // Persist the resolved source even when it was inferred from the
            // git remote (not pinned by set-source) — post_reply needs it.
            source: Some(saved_info),
            forced_pr: state.forced_pr,
            me,
            repo_root: state.repo_root.clone(),
            branch: Some(branch),
            failed_branch: None,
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
        if info.host == Host::GitCode && !bool_setting("refreshRepliesOnReload", true) {
            stale_reply_notice = true;
        }
        let mut warnings = Vec::new();
        if detail_failures > 0 {
            warnings.push(format!("{detail_failures} detail lookups failed; paths may be missing"));
        }
        if endpoint_failures > 0 {
            warnings.push(format!(
                "{endpoint_failures} endpoint(s) failed; some comments may be missing{}",
                first_failure.as_ref().map(|e| format!(" ({e})")).unwrap_or_default()
            ));
        }
        if let Some(e) = reply_error {
            warnings.push(format!("replies not refreshed: {e}"));
        }
        if stale_reply_notice {
            warnings.push("replies cached — run Load review replies to refresh".into());
        }
        if warnings.is_empty() {
            Ok(format!("Loaded {count} review comments{reply_note} from PR #{pr}"))
        } else {
            Ok(format!(
                "Loaded {count} review comments{reply_note} from PR #{pr} ({})",
                warnings.join("; ")
            ))
        }
    }

    /// Re-apply cached comments to one file without touching the network.
    fn apply_cached(&self, path: &str) {
        // Inline markers are off by default. Check before touching storage:
        // file-opened/editor-focused are hot paths in agent sessions, and a
        // storage read + full JSON parse here can stall the IDE.
        if !bool_setting("showInline", false) {
            return;
        }
        let state = load_state();
        let Some(json) = state.comments.as_deref() else { return };
        let Ok(comments) = serde_json::from_str::<Vec<Comment>>(json) else { return };
        // Line-end markers are off by default. Calling set_markdown_decorations
        // on the event path with an empty list is an IPC round-trip; skip it.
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
        let (owner, repo) = (source.owner.clone(), source.repo.clone());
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
        let req = authorized(openidea_plugin::HttpRequest::post(&url, body), &source, None)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json");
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
        let fail = |this: &mut Self, msg: String| {
            this.reply_error = Some(msg.clone());
            this.post_view_json(serde_json::json!({ "type": "detail-error", "error": msg }));
        };
        let state = load_state();
        let source = match state.source.clone() {
            Some(s) => s,
            None => {
                fail(self, "no source repository".into());
                return;
            }
        };
        if source.host != Host::GitCode {
            fail(self, "editing is only supported for GitCode".into());
            return;
        }
        let id = match self.showing_comment {
            Some(id) => id,
            None => return,
        };
        let comments: Vec<Comment> =
            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        let Some(c) = comments.iter().find(|c| c.comment_id == id) else { return };
        let is_mine = state.me.as_ref().is_some_and(|me| me.eq_ignore_ascii_case(&c.author));
        if !is_mine {
            fail(self, "you can only edit your own comments".into());
            return;
        }
        if body.trim().is_empty() {
            fail(self, "comment body cannot be empty".into());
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
        let req = authorized(
            openidea_plugin::HttpRequest {
                method: "PATCH".into(),
                url,
                body: Some(payload.into_bytes()),
                ..Default::default()
            },
            &source,
            None,
        )
        .header("Accept", "application/json")
        .header("Content-Type", "application/json");
        let body_text = body.trim().to_owned();
        match host::fetch(&req) {
            Ok(resp) if (200..300).contains(&resp.status) => {
                let mut new_comments = serde_json::from_str::<Vec<Comment>>(state.comments.as_deref().unwrap_or("[]"))
                    .unwrap_or_default();
                if let Some(cc) = new_comments.iter_mut().find(|x| x.comment_id == id) {
                    cc.body = body_text.clone();
                }
                let mut saved = state.clone();
                saved.comments = serde_json::to_string(&new_comments).ok();
                save_state(&saved);
                self.invalidate_gutter_cache();
                self.reply_error = None;
                let _ = host::post_view_message(
                    "comments",
                    &detail_html::body_updated_patch(&body_text, None),
                );
                self.push_list_comments();
            }
            Ok(resp) => {
                let error = format!(
                    "GitCode returned {}: {}",
                    resp.status,
                    resp.text().chars().take(200).collect::<String>()
                );
                fail(self, error);
            }
            Err(e) => fail(self, format!("edit failed: {e}")),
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
        let req = authorized(
            openidea_plugin::HttpRequest {
                method: "PUT".into(),
                url: url.clone(),
                body: Some(body.into_bytes()),
                ..Default::default()
            },
            &source,
            None,
        )
        .header("Accept", "application/json")
        .header("Content-Type", "application/json");
        match host::fetch(&req) {
            Ok(resp) if (200..300).contains(&resp.status) => {
                self.finish_resolved(id, resolved);
                self.reply_error = None;
                true
            }
            Ok(resp) => {
                let error =
                    format!("GitCode returned {}: {}", resp.status, resp.text().chars().take(200).collect::<String>());
                // Failure: only surface the error. Never send a "resolved" patch
                // that would flip the frame's badge/button to a state the host
                // did not accept.
                self.reply_error = Some(error.clone());
                self.post_view_json(serde_json::json!({
                    "type": "detail-error", "error": error,
                }));
                true
            }
            Err(e) => {
                let error = e.to_string();
                self.reply_error = Some(error.clone());
                self.post_view_json(serde_json::json!({
                    "type": "detail-error", "error": error,
                }));
                true
            }
        }
    }

    fn notify_unavailable(&self, action: &str) {
        self.post_view_json(serde_json::json!({
            "type": "detail-error",
            "error": format!("Cannot {action}: no selected GitCode discussion"),
        }));
    }

    /// Apply a successful resolve result to the cached thread and tell the
    /// detail frame what to change. A view refresh would reload the sandboxed
    /// iframe and flash the whole panel; the frame patches its own DOM instead.
    /// Failures are reported through detail-error only — never through this
    /// function, which would flip the UI into a state the host rejected.
    fn finish_resolved(&mut self, id: u64, resolved: bool) {
        let state = load_state();
        if let Some(json) = state.comments.as_deref() {
            if let Ok(mut cs) = serde_json::from_str::<Vec<Comment>>(json) {
                if let Some(cc) = cs.iter_mut().find(|x| x.comment_id == id) {
                    cc.resolved = resolved;
                }
                let mut s = state.clone();
                s.comments = serde_json::to_string(&cs).ok();
                save_state(&s);
                self.invalidate_gutter_cache();
                self.push_list_comments();
            }
        }
        let message = serde_json::json!({
            "type": "resolved",
            "resolved": resolved,
        });
        let _ = host::post_view_message("comments", &message.to_string());
    }

    /// Post the current draft, append it to the cached thread, and patch the
    /// detail frame in place. Shared by the native Reply button and HTML panel.
    fn submit_reply(&mut self) {
        if let Err(e) = self.post_reply() {
            self.reply_error = Some(e.to_string());
            self.post_view_json(serde_json::json!({
                "type": "detail-error",
                "error": self.reply_error.as_deref().unwrap_or_default(),
            }));
            return;
        }
        // Append to the cached thread directly — no reload (which would fire
        // 1+N HTTP requests inside the 5s view-event deadline and crash).
        let posted = self.reply_draft.clone();
        let mut state = load_state();
        let mut appended: Option<(usize, Reply)> = None;
        if let (Some(id), Some(json)) = (self.showing_comment, state.comments.as_deref()) {
            if let Ok(mut comments) = serde_json::from_str::<Vec<Comment>>(json) {
                if let Some(c) = comments.iter_mut().find(|c| c.comment_id == id) {
                    let reply = Reply {
                        author: state.me.clone().unwrap_or_else(|| "you".into()),
                        body: posted,
                        note_id: 0,
                    };
                    c.replies.push(reply.clone());
                    appended = Some((c.replies.len(), reply));
                }
                state.comments = serde_json::to_string(&comments).ok();
                save_state(&state);
                self.invalidate_gutter_cache();
            }
        }
        self.reply_error = None;
        self.reply_draft.clear();
        if let Some((index, reply)) = appended {
            let _ = host::post_view_message(
                "comments",
                &detail_html::reply_appended_patch(index, &reply, true),
            );
            self.push_list_comments();
        } else {
            // The native form has no reply cards; clear its draft at least.
            self.post_view_json(serde_json::json!({ "type": "cleared" }));
        }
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
        let posted: serde_json::Value = serde_json::from_str(&response).unwrap_or_default();
        let mut comment_id = posted
            .get("id")
            .and_then(|n| n.as_u64().or_else(|| n.as_str().and_then(|s| s.parse().ok())))
            .and_then(|n| u64::try_from(n).ok())
            .unwrap_or(0);
        if comment_id == 0 {
            return Err(Error::Invalid(format!(
                "{} accepted the request but returned no comment id: {}",
                source.host.label(),
                response.chars().take(200).collect::<String>()
            )));
        }
        // The create response does not carry the author on either host. Fetch
        // the comment detail so the local copy shows the real login instead of
        // a placeholder, and GitCode's string id becomes the numeric id used by
        // the rest of the plugin.
        let detail_url = format!("{}/repos/{}/{}/pulls/comments/{comment_id}", source.host.api_base(), source.owner, source.repo);
        let detail = api_get(&detail_url, source.url_token.as_deref(), &source).ok();
        let detail_json = detail.as_deref().and_then(|d| serde_json::from_str::<serde_json::Value>(d).ok());
        let discussion_id = detail_json
            .as_ref()
            .or(Some(&posted))
            .and_then(|v| v.get("discussion_id").or_else(|| v.get("discussionId")))
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_owned();
        let author = detail_json
            .as_ref()
            .and_then(|v| v.get("user"))
            .and_then(|u| u.get("login").or_else(|| u.get("name")))
            .and_then(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| state.me.clone());
        if let Some(n) = detail_json
            .as_ref()
            .and_then(|v| v.get("id"))
            .and_then(|n| n.as_u64().or_else(|| n.as_str().and_then(|s| s.parse().ok())))
            .and_then(|n| u64::try_from(n).ok())
        {
            comment_id = n;
        }
        // Append a local copy so the comment is visible without another reload.
        let mut comment = Comment {
            path: file.path.clone(),
            line,
            author: author.unwrap_or_else(|| "unknown".into()),
            body: body.to_owned(),
            html_url: detail_json
                .as_ref()
                .and_then(|v| v.get("html_url").and_then(|s| s.as_str()).map(str::to_owned))
                .or_else(|| posted.get("html_url").and_then(|s| s.as_str()).map(str::to_owned))
                .unwrap_or_default(),
            ..Comment::default()
        };
        comment.comment_id = comment_id;
        comment.discussion_id = discussion_id;
        let mut comments: Vec<Comment> =
            state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        comments.push(comment);
        save_state(&SavedState { comments: serde_json::to_string(&comments).ok(), ..state });
        self.invalidate_gutter_cache();
        // The list frame (if open) updates in place; no full HTML rebuild.
        self.push_list_comments();
        let msg = format!("Comment posted on line {line}.");
        host::set_status_item(
            "pr-review-lens",
            &openidea_plugin::StatusItem { text: msg.clone(), tooltip: Some(msg.clone()), command: None },
        );
        host::notify(openidea_plugin::NotificationLevel::Info, "PR Review Lens", &msg);
        Ok(msg)
    }

    fn clear(&mut self) {
        let _ = host::clear_decorations(SET);
        save_state(&SavedState::default());
        self.invalidate_gutter_cache();
    }
}

