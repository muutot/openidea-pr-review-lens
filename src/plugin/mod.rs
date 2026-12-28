use openidea_plugin::language_features::GutterAction;
use openidea_plugin::{Error, Invocation, RepositoryInfo, Task, host};
use std::collections::{BTreeMap, HashMap, HashSet};

pub mod commands;
pub mod language_features;
pub mod views;

use super::*;

/// Which document the comments frame currently shows. `sync()` posts a
/// snapshot only when the frame already shows the right document; switching
/// documents (list ↔ detail) or leaving the branch notice rebuilds the frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Frame {
    #[default]
    None,
    Notice,
    List,
    /// Detail document currently rendered for this comment id. Tracking the id
    /// (not just the kind) makes a switch to another thread rebuild the frame,
    /// since the detail document's static header belongs to one comment.
    Detail(u64),
}

#[derive(Default)]
pub struct PrReviewLens {
    /// Storage scope this view state belongs to.
    view_state_key: Option<String>,
    /// Session owner of persisted meta/comments/diff for that scope.
    store: Store,
    /// View state owned by Rust; the iframe only projects the latest snapshot.
    ui: UiState,
    /// Document currently rendered in the comments frame.
    frame: Frame,
    /// Gutter cache: one entry per document path for the current scope.
    gutter_docs: BTreeMap<String, Vec<GutterAction>>,
    /// Paths that currently carry our inline decoration set in the editor, so
    /// `apply_cached` can clear a file whose visible comments became empty
    /// without issuing an IPC call for every unrelated file focus.
    decorated_paths: HashSet<String>,
}

fn notify_warning(msg: &str) {
    host::notify(openidea_plugin::NotificationLevel::Warning, "PR Review Lens", msg);
}

fn notify_error(msg: &str) {
    host::notify(openidea_plugin::NotificationLevel::Error, "PR Review Lens", msg);
}

/// Counts endpoint failures during one load so the caller can keep the old
/// comment cache (and decorations) consistent on a partial failure.
#[derive(Default)]
struct LoadFailures {
    endpoint_failures: usize,
    first_failure: Option<String>,
    detail_failures: usize,
}

impl LoadFailures {
    fn note(&mut self, label: &str, e: &Error) {
        self.endpoint_failures += 1;
        let msg = format!("{label}: {e}");
        if self.first_failure.is_none() {
            self.first_failure = Some(msg.clone());
        }
        notify_warning(&msg);
    }
}

/// Number of items in a JSON array response body. Malformed JSON or a valid
/// non-array body is an error (surfaced to the user, not silently treated as
/// an empty last page).
fn json_array_len(body: &str) -> Result<usize, Error> {
    let preview: String = body.chars().take(120).collect();
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(v) => v.as_array().map(Vec::len).ok_or_else(|| Error::Invalid(format!("unexpected response: {preview}"))),
        Err(_) => Err(Error::Invalid(format!("unexpected response: {preview}"))),
    }
}

/// Reloading replaces comments with freshly parsed ones (empty replies), which
/// would wipe replies fetched earlier. Carry them over by comment id and
/// upgrade legacy locally-appended replies labelled "you" to the real login.
fn carry_over_replies(comments: &mut [Comment], old: &[Comment], me: Option<&str>) {
    let old_replies: HashMap<u64, &Vec<Reply>> =
        old.iter().filter(|c| !c.replies.is_empty()).map(|c| (c.comment_id, &c.replies)).collect();
    for c in comments {
        if !c.replies.is_empty() {
            continue;
        }
        let Some(rs) = old_replies.get(&c.comment_id) else { continue };
        c.replies = rs
            .iter()
            .map(|r| {
                let mut r = r.clone();
                if r.author == "you"
                    && let Some(me) = me
                {
                    r.author = me.to_owned();
                }
                r
            })
            .collect();
    }
}

/// Sort list rows. Path and Line share one location key: line stays ascending
/// within a file even when the path direction is reversed.
fn sort_comments(comments: &mut [&Comment], sort: Option<&SortSpec>) {
    let (key, descending) = match sort {
        Some(s) => (s.key, s.descending),
        None => (SortKey::Path, false),
    };
    comments.sort_by(|a, b| {
        let ord = match key {
            SortKey::Body => a.body.cmp(&b.body).then_with(|| a.path.cmp(&b.path)).then_with(|| a.line.cmp(&b.line)),
            SortKey::Author => {
                a.author.cmp(&b.author).then_with(|| a.path.cmp(&b.path)).then_with(|| a.line.cmp(&b.line))
            }
            SortKey::CreatedAt => a.created_at.cmp(&b.created_at).then_with(|| a.path.cmp(&b.path)),
            SortKey::Resolved => {
                a.resolved.cmp(&b.resolved).then_with(|| a.path.cmp(&b.path)).then_with(|| a.line.cmp(&b.line))
            }
            SortKey::Replies => a
                .replies
                .len()
                .cmp(&b.replies.len())
                .then_with(|| a.path.cmp(&b.path))
                .then_with(|| a.line.cmp(&b.line)),
            SortKey::Path | SortKey::Line => {
                let path_ord = a.path.cmp(&b.path);
                let path_ord = if descending { path_ord.reverse() } else { path_ord };
                return path_ord.then_with(|| a.line.cmp(&b.line));
            }
        };
        if descending { ord.reverse() } else { ord }
    });
}

fn list_row(c: &Comment) -> ListRow {
    ListRow {
        id: c.comment_id,
        path: c.path.clone(),
        line: c.line,
        author: c.author.clone(),
        body: c.body.split_whitespace().collect::<Vec<_>>().join(" "),
        created_at: c.created_at.clone(),
        resolved: c.resolved,
        outdated: c.outdated,
        is_general: c.is_general,
        reply_count: c.replies.len(),
    }
}

impl PrReviewLens {
    /// Agent sessions re-ask gutter actions on nearly every document version.
    /// The fast path avoids even reading storage for an unchanged document;
    /// mutating commands call `invalidate_gutter_cache()` explicitly.
    fn invalidate_gutter_cache(&mut self) {
        self.gutter_docs.clear();
    }

    /// Reset view-scoped context when the project/storage scope changed.
    fn ensure_view_scope(&mut self) {
        let scope = state_scope();
        if self.view_state_key.as_deref() != Some(scope.as_str()) {
            self.view_state_key = Some(scope.clone());
            self.store = Store::for_scope(&scope);
            self.ui = UiState::default();
            self.frame = Frame::None;
            self.invalidate_gutter_cache();
            self.decorated_paths.clear();
            // Editor markers belong to the previous scope's project.
            let _ = host::clear_decorations(SET);
        }
    }

    /// Change the selected comment atomically. Detail-scoped state must never
    /// leak from one thread to another.
    fn select_comment(&mut self, id: Option<u64>) {
        let mode = match id {
            Some(id) => Mode::Detail(id),
            None => Mode::List,
        };
        if self.ui.mode != mode {
            self.clear_error();
            self.ui.clear_draft = false;
        }
        self.ui.mode = mode;
    }

    fn set_error(&mut self, source: ErrorSource, msg: String) {
        self.ui.error = Some(msg);
        self.ui.error_source = Some(source);
    }

    fn clear_error(&mut self) {
        self.ui.error = None;
        self.ui.error_source = None;
    }

    /// Clear the list scope and detail selection, keeping the user's filter
    /// and sort preferences.
    fn reset_scope(&mut self) {
        self.select_comment(None);
        self.ui.scope = None;
    }

    /// Drop all view-scoped context (clear, source switch).
    fn reset_view_context(&mut self) {
        self.reset_scope();
        self.ui.filter = ListFilter::All;
        self.ui.sort = None;
    }

    fn set_status(&self, msg: &str) {
        host::set_status_item(
            "pr-review-lens",
            &openidea_plugin::StatusItem { text: msg.to_owned(), tooltip: Some(msg.to_owned()), command: None },
        );
    }

    /// Project the current store + ui into the snapshot for the active mode.
    fn snapshot(&mut self) -> Option<ViewSnapshot> {
        match self.ui.mode {
            Mode::Detail(id) => self.detail_snapshot(id).map(ViewSnapshot::Detail),
            Mode::List => Some(ViewSnapshot::List(self.list_snapshot())),
        }
    }

    /// Push the current state to the live frame. Stays in the same document
    /// when possible (posts a newer snapshot); switches documents, leaves the
    /// branch notice, or falls back to a full rebuild when posting fails.
    fn sync(&mut self) {
        let desired = match self.ui.mode {
            Mode::Detail(id) => Frame::Detail(id),
            Mode::List => Frame::List,
        };
        if self.frame != desired {
            host::refresh_view("comments");
            return;
        }
        self.ui.rev = self.ui.rev.wrapping_add(1);
        let Some(snap) = self.snapshot() else {
            // The selected comment vanished: fall back to the list.
            self.select_comment(None);
            host::refresh_view("comments");
            return;
        };
        self.ui.clear_draft = false;
        let json = serde_json::to_string(&snap).unwrap_or_default();
        if host::post_view_message("comments", &json).is_err() {
            host::refresh_view("comments");
        }
    }

    fn list_snapshot(&mut self) -> ListSnapshot {
        let rows = self.list_rows();
        let title = match &self.ui.scope {
            None => "All review comments".to_owned(),
            Some(s) => match s.line {
                Some(l) => format!("{}:{}", s.path, l),
                None => s.path.clone(),
            },
        };
        ListSnapshot {
            rev: self.ui.rev,
            title,
            has_back: self.ui.scope.is_some(),
            filter: self.ui.filter,
            sort: self.ui.sort.clone(),
            layout: load_layout(),
            rows,
            show_version: bool_setting("showVersion", false),
        }
    }

    /// Filter and sort the cached comments for the list view. This is the only
    /// filter/sort implementation: the iframe renders rows in the given order.
    fn list_rows(&mut self) -> Vec<ListRow> {
        let scope = self.ui.scope.clone();
        let filter = self.ui.filter;
        let sort = self.ui.sort.clone();
        let ignore = IgnoreFilters::load();
        let comments = self.store.comments();
        let mut rows: Vec<&Comment> = comments
            .iter()
            .filter(|c| match &scope {
                Some(s) => same_file(&c.path, &s.path) && s.line.is_none_or(|l| c.line == l),
                None => true,
            })
            .filter(|c| filter.matches(c))
            .filter(|c| !ignore.ignores_author(&c.author) && !ignore.ignores_body(&c.body))
            .collect();
        sort_comments(&mut rows, sort.as_ref());
        rows.into_iter().map(list_row).collect()
    }

    fn detail_snapshot(&mut self, id: u64) -> Option<DetailSnapshot> {
        let gitcode = self.store.meta().source.as_ref().is_some_and(|s| s.host == Host::GitCode);
        let me = self.store.meta().me.clone();
        let c = self.store.comments().iter().find(|c| c.comment_id == id)?.clone();
        Some(DetailSnapshot {
            rev: self.ui.rev,
            comment_id: id,
            body_html: detail_html::md_body(&c.body),
            raw_body: c.body.trim().to_owned(),
            replies: c
                .replies
                .iter()
                .enumerate()
                .map(|(i, r)| ReplyView {
                    key: if r.note_id != 0 { format!("n{}", r.note_id) } else { format!("i{i}") },
                    author: r.author.clone(),
                    html: detail_html::md_body(&r.body),
                })
                .collect(),
            resolved: c.resolved,
            // Posting replies is only wired for GitCode. GitHub users get no
            // reply box — the browser link in the panel is the way.
            can_reply: gitcode,
            // Only GitCode line-level comments can be resolved through the
            // public v5 API (general PR comments are rejected by the host).
            can_resolve: gitcode && !c.is_general && !c.discussion_id.is_empty(),
            is_mine: me.as_ref().is_some_and(|me| me.eq_ignore_ascii_case(&c.author)),
            has_url: !c.html_url.is_empty(),
            is_general: c.is_general,
            error: self.ui.error.clone(),
            error_source: if self.ui.error.is_some() { self.ui.error_source } else { None },
            clear_draft: self.ui.clear_draft,
            show_ruler: bool_setting("showRuler", false),
            show_version: bool_setting("showVersion", false),
        })
    }

    /// Pick the repository to query. A source pinned by `set-source` wins,
    /// except when it names the same repository as the current git remote:
    /// re-deriving then picks up a rotated URL token or updated URL. An
    /// inferred source (never pinned) is always re-derived from the remote,
    /// falling back to the saved source only when the remote is unparseable.
    fn resolve_source(&mut self, repo: &RepositoryInfo, pinned: bool) -> Result<RemoteInfo, Error> {
        let saved = self.store.meta().source.clone();
        let origin = repo
            .remotes
            .iter()
            .find(|(name, _)| name == "origin")
            .or_else(|| repo.remotes.first())
            .map(|(_, url)| url.clone());
        let remote = origin.as_deref().and_then(remote_info);
        match saved {
            Some(src) if pinned => match &remote {
                Some(r) if r.host == src.host && r.owner == src.owner && r.repo == src.repo => Ok(r.clone()),
                _ => Ok(src),
            },
            Some(src) => Ok(remote.unwrap_or(src)),
            None => remote.ok_or_else(|| {
                if origin.is_some() {
                    Error::Invalid("remote is not GitHub or GitCode".into())
                } else {
                    Error::Invalid("no git remote".into())
                }
            }),
        }
    }

    /// Branch switch: drop the previous branch's cached PR/comments/diff and
    /// clear its editor markers immediately, so a failed load (no PR, network
    /// error) cannot leave stale comments in storage, the gutter or the editor.
    /// Explicit pins (`forced_pr`, `source_pinned`) survive a checkout.
    fn drop_stale_branch(&mut self, branch: &str) {
        let stale = self.store.meta().branch.as_deref().is_some_and(|cached| cached != branch);
        if !stale {
            return;
        }
        self.store.clear_branch_cache();
        let _ = host::clear_decorations(SET);
        self.decorated_paths.clear();
        self.invalidate_gutter_cache();
    }

    fn resolve_pr_number(
        &mut self,
        branch: &str,
        repo: &RepositoryInfo,
        info: &RemoteInfo,
        task: &Task,
    ) -> Result<u32, Error> {
        if let Some(n) = self.store.meta().forced_pr {
            return Ok(n);
        }
        if branch.is_empty() {
            return Err(Error::Invalid(
                "no branch checked out; check out the PR branch or run \"PR Review Lens: Set source repo / PR URL…\""
                    .into(),
            ));
        }
        let head_owners = head_owner_candidates(info, repo.upstream.as_deref(), &repo.remotes);
        let resolved =
            crate::api::resolve_pr_with_owners_cancellable(branch, info, &head_owners, || task.is_cancelled());
        match resolved {
            Ok(Some(n)) => Ok(n),
            Ok(None) => {
                self.store.remember_failed_branch(branch);
                Err(Error::Invalid(format!(
                    "no PR found for branch {branch:?} in {}/{} on {}. If the PR is in another repo or the branch name differs, run \"PR Review Lens: Set source repo / PR URL…\" with the PR URL (or check out a branch named pr-<number>).",
                    info.owner,
                    info.repo,
                    info.host.label()
                )))
            }
            Err(e) => {
                if !e.to_string().contains("cancelled") {
                    self.store.remember_failed_branch(branch);
                }
                Err(e)
            }
        }
    }

    /// Fetch every page of inline review comments plus (on GitHub) PR
    /// conversation comments and review verdicts. Endpoint failures are
    /// reported through `failures`; the returned list holds what was fetched.
    fn fetch_comments(
        &self,
        info: &RemoteInfo,
        pr: u32,
        task: &Task,
        failures: &mut LoadFailures,
    ) -> Result<Vec<Comment>, Error> {
        let mut comments = match info.host {
            Host::GitHub => self.fetch_github_review_comments(info, pr, task, failures),
            Host::GitCode => self.fetch_gitcode_review_comments(info, pr, task, failures)?,
        };
        if info.host == Host::GitHub {
            self.fetch_github_conversation(info, pr, task, failures, &mut comments);
        }
        Ok(comments)
    }

    fn fetch_github_review_comments(
        &self,
        info: &RemoteInfo,
        pr: u32,
        task: &Task,
        failures: &mut LoadFailures,
    ) -> Vec<Comment> {
        // Collect every page and parse once at the end: replies are grouped by
        // parent id and a reply can land on a later page than its parent.
        let mut pages: Vec<String> = Vec::new();
        for page in 1..=20 {
            let url = format!("{}/pulls/{pr}/comments?per_page=100&page={page}", info.api_repo());
            let body = match api_get(&url, info.url_token.as_deref(), info) {
                Ok(b) => b,
                Err(e) => {
                    failures.note("review comments", &e);
                    break;
                }
            };
            let page_count = match json_array_len(&body) {
                Ok(n) => n,
                Err(e) => {
                    failures.note("review comments", &e);
                    break;
                }
            };
            task.report(page, None, None);
            if page_count == 0 {
                break;
            }
            pages.push(body);
            if page_count < 100 {
                break;
            }
        }
        parse_comments_pages(&pages)
    }

    fn fetch_gitcode_review_comments(
        &self,
        info: &RemoteInfo,
        pr: u32,
        task: &Task,
        failures: &mut LoadFailures,
    ) -> Result<Vec<Comment>, Error> {
        let mut comments: Vec<Comment> = Vec::new();
        for page in 1..=20 {
            let url = format!("{}/pulls/{pr}/comments?per_page=100&page={page}", info.api_repo());
            let body = match api_get(&url, info.url_token.as_deref(), info) {
                Ok(b) => b,
                Err(e) => {
                    failures.note("review comments", &e);
                    break;
                }
            };
            let page_count = match json_array_len(&body) {
                Ok(n) => n,
                Err(e) => {
                    failures.note("review comments", &e);
                    break;
                }
            };
            comments.extend(parse_gitcode_comments(&body));
            task.report(page, None, None);
            if page_count < 100 {
                break;
            }
        }
        let mut detail_failures = 0usize;
        let enriched = crate::api::enrich_gitcode_comments(info, pr, comments, task, &mut detail_failures)?;
        failures.detail_failures += detail_failures;
        Ok(enriched)
    }

    fn fetch_github_conversation(
        &self,
        info: &RemoteInfo,
        pr: u32,
        task: &Task,
        failures: &mut LoadFailures,
        comments: &mut Vec<Comment>,
    ) {
        for page in 1..=20 {
            let url = format!("{}/issues/{pr}/comments?per_page=100&page={page}", info.api_repo());
            let body = match api_get(&url, info.url_token.as_deref(), info) {
                Ok(b) => b,
                Err(e) => {
                    failures.note("PR conversation comments", &e);
                    break;
                }
            };
            let page_count = match json_array_len(&body) {
                Ok(n) => n,
                Err(e) => {
                    failures.note("PR conversation comments", &e);
                    break;
                }
            };
            comments.extend(parse_general_comments(&body));
            task.report(page, None, None);
            if page_count < 100 {
                break;
            }
        }
        // PR-level review verdicts (e.g. "Changes requested: ...") are neither
        // issue comments nor inline comments — separate endpoint.
        let url = format!("{}/pulls/{pr}/reviews?per_page=100", info.api_repo());
        match api_get(&url, info.url_token.as_deref(), info) {
            Ok(body) => comments.extend(parse_reviews(&body)),
            Err(e) => failures.note("PR reviews", &e),
        }
    }

    /// Load comments for the current branch/repo and draw them on all open editors.
    fn load(&mut self) -> Result<String, Error> {
        // All plugin entry points share a 5s wasm deadline; only an open task
        // extends it to 60s. Loading does 1+N serial HTTP requests, so renew
        // the budget before the first one.
        let task = host::begin_task("Loading review comments", true);
        let project = host::invoking_project().ok_or_else(|| Error::Invalid("no invoking project".into()))?;
        // vcs_status() walks the whole worktree just for `changed_files`, which
        // we never read. vcs_repository_at gives branch + remotes in one call.
        let repo = project.vcs_repository_at(".")?.ok_or_else(|| Error::Invalid("no git repository".into()))?;
        let branch = repo.branch.clone().unwrap_or_default();
        self.drop_stale_branch(&branch);
        let pinned = {
            let meta = self.store.meta();
            meta.source.is_some() && meta.source_pinned
        };
        let info = match self.resolve_source(&repo, pinned) {
            Ok(info) => info,
            Err(e) => {
                // Remember the failure so the automatic VCS reload does not
                // retry (and notify) on every commit/fetch for this branch.
                self.store.remember_failed_branch(&branch);
                return Err(e);
            }
        };
        if task.is_cancelled() {
            return Err(Error::Invalid("cancelled".into()));
        }
        let pr = self.resolve_pr_number(&branch, &repo, &info, &task)?;
        // Changed lines power the "+" gutter action. A diff failure is
        // non-fatal: comments still load, just without new-comment buttons.
        let diff = match fetch_diff_cache(&info, pr) {
            Ok(d) => Some(d),
            Err(e) => {
                notify_warning(&format!("Could not load PR diff: {e}"));
                None
            }
        };
        let mut failures = LoadFailures::default();
        let mut comments = match self.fetch_comments(&info, pr, &task, &mut failures) {
            Ok(c) => c,
            Err(e) => {
                if !e.to_string().contains("cancelled") {
                    self.store.remember_failed_branch(&branch);
                }
                return Err(e);
            }
        };
        // Reloading replaces comments with freshly parsed ones (empty replies),
        // which would wipe replies fetched earlier by load-replies. Carry them
        // over by comment id so the detail view keeps the full thread — only
        // when the cache belongs to the same target, so a re-derived remote
        // change never leaks the old repository's replies onto matching ids.
        let old_comments = self.store.comments().to_vec();
        let old_meta = self.store.meta().clone();
        let same_target = old_meta.pr == Some(pr)
            && old_meta
                .source
                .as_ref()
                .is_some_and(|s| s.host == info.host && s.owner == info.owner && s.repo == info.repo);
        let real_me = old_meta
            .me
            .clone()
            .filter(|_| same_target)
            .or_else(|| if info.host == Host::GitCode { crate::api::gitcode_login(&info) } else { None });
        if same_target {
            carry_over_replies(&mut comments, &old_comments, real_me.as_deref());
        }
        // Refresh GitCode thread replies from the v4 discussions endpoint on
        // every Reload so the detail view shows the full thread like GitHub
        // does. On by default; `refreshRepliesOnReload=false` opts out (the
        // `load-replies` command still refreshes on demand). A failed refresh
        // keeps the replies carried over from the previous state.
        let mut reloaded_replies = 0usize;
        let mut reply_error: Option<String> = None;
        if info.host == Host::GitCode && bool_setting("refreshRepliesOnReload", true) {
            let (fresh, visited, rerr) = self.gitcode_replies(&info, pr, &comments, Some(&task));
            for c in &mut comments {
                if visited.contains(&c.comment_id) {
                    c.replies = fresh.get(&c.comment_id).cloned().unwrap_or_default();
                    if !c.replies.is_empty() {
                        reloaded_replies += 1;
                    }
                }
            }
            if let Some(e) = rerr {
                notify_warning(&format!("Reply refresh: {e}"));
                reply_error = Some(e);
            }
        }
        // General comments need a web link too (the detail view's "open in
        // browser" button). GitHub/GitCode review comments already carry one;
        // GitCode pr_comment items from v5 don't, so point them at the PR's
        // discussion page.
        for c in &mut comments {
            if c.is_general && c.html_url.is_empty() {
                c.html_url = info.web_pr_discuss_url(pr);
            }
        }
        // Never persist a URL-embedded PAT to the unencrypted storage file.
        // Migrate it into the plugin's secret store, then strip it from the
        // source we save (the in-memory `info` still uses it this session).
        let mut saved_info = info.clone();
        if let Some(tok) = saved_info.url_token.take() {
            let _ = host::secret_set(info.host.secret(), &tok);
        }
        let partial = failures.endpoint_failures > 0;
        // On a partial failure keep the previous comment cache so the list,
        // decorations and count all agree on what is actually shown — but only
        // when the cached comments belong to the same repository/PR that was
        // just resolved. After a re-derived remote change, reusing the old
        // repository's comments with the new meta/diff would point writes at
        // the wrong repository.
        let keep_old = partial && same_target;
        let shown: Vec<Comment> = if keep_old { old_comments } else { comments };
        self.store.update_meta(|m| {
            m.pr = Some(pr);
            m.source = Some(saved_info.clone());
            m.source_pinned = pinned;
            m.me = real_me;
            m.branch = Some(branch.clone());
            m.failed_branch = None;
        });
        self.store.set_diff(diff);
        if !keep_old {
            self.store.set_comments(shown.clone());
        }
        self.draw_decorations(&shown);
        self.invalidate_gutter_cache();

        let show_resolved = bool_setting("showResolved", true);
        let count = shown.iter().filter(|c| show_resolved || !c.resolved).count();
        let reply_note =
            if reloaded_replies > 0 { format!(" + {reloaded_replies} reply threads") } else { String::new() };
        let mut warnings = Vec::new();
        if failures.detail_failures > 0 {
            warnings.push(format!("{} detail lookups failed; paths may be missing", failures.detail_failures));
        }
        if failures.endpoint_failures > 0 {
            warnings.push(format!(
                "{} endpoint(s) failed; some comments may be missing{}",
                failures.endpoint_failures,
                failures.first_failure.as_ref().map(|e| format!(" ({e})")).unwrap_or_default()
            ));
        }
        if let Some(e) = reply_error {
            warnings.push(format!("replies not refreshed: {e}"));
        }
        if info.host == Host::GitCode && !bool_setting("refreshRepliesOnReload", true) {
            warnings.push("replies cached — run Load review replies to refresh".into());
        }
        if warnings.is_empty() {
            Ok(format!("Loaded {count} review comments{reply_note} from PR #{pr}"))
        } else {
            Ok(format!("Loaded {count} review comments{reply_note} from PR #{pr} ({})", warnings.join("; ")))
        }
    }

    /// Clear the decoration set and redraw it from `comments` when inline
    /// markers are enabled. Clearing first drops markers for files that no
    /// longer have comments (e.g. after a branch switch).
    fn draw_decorations(&mut self, comments: &[Comment]) {
        let _ = host::clear_decorations(SET);
        self.decorated_paths.clear();
        if !bool_setting("showInline", false) {
            return;
        }
        // Never repaint the previous branch's markers on a new checkout.
        let branch = current_branch().unwrap_or_default();
        if self.store.meta().branch.as_deref().is_some_and(|b| b != branch.as_str()) {
            return;
        }
        let max = usize_setting("maxComments", 200);
        let show_resolved = bool_setting("showResolved", true);
        let mut per_file: BTreeMap<&str, Vec<&Comment>> = BTreeMap::new();
        for c in comments {
            if !show_resolved && c.resolved {
                continue;
            }
            per_file.entry(c.path.as_str()).or_default().push(c);
        }
        for (path, list) in per_file {
            let items = decorations(list, path, max);
            if !items.is_empty() {
                let _ = host::set_markdown_decorations(path, SET, &items);
                self.decorated_paths.insert(path.to_owned());
            }
        }
    }

    /// Clear the tracked inline markers for one document path. A no-op when
    /// the file was never decorated, so hot paths avoid the IPC round-trip.
    fn clear_decorations_for(&mut self, path: &str) {
        let stale: Vec<String> =
            self.decorated_paths.iter().filter(|p| same_file(p, path)).cloned().collect();
        for p in stale {
            let _ = host::set_markdown_decorations(&p, SET, &[]);
            self.decorated_paths.remove(&p);
        }
    }

    /// Re-apply cached comments to one file without touching the network.
    fn apply_cached(&mut self, path: &str) {
        // Inline markers are off by default. Check before touching storage:
        // file-opened/editor-focused are hot paths in agent sessions, and a
        // storage read + full JSON parse here can stall the IDE.
        if !bool_setting("showInline", false) {
            self.clear_decorations_for(path);
            return;
        }
        // Never draw the previous branch's comments on the new branch's file.
        let branch = current_branch().unwrap_or_default();
        if self.store.meta().branch.as_deref().is_some_and(|b| b != branch.as_str()) {
            self.clear_decorations_for(path);
            return;
        }
        let max = usize_setting("maxComments", 200);
        let show_resolved = bool_setting("showResolved", true);
        let items = {
            let comments = self.store.comments();
            let visible: Vec<&Comment> = comments.iter().filter(|c| show_resolved || !c.resolved).collect();
            decorations(visible, path, max)
        };
        // `set_markdown_decorations` replaces the file's set, so an empty list
        // clears it. If a marker was drawn before (e.g. the only comment got
        // resolved and is hidden by showResolved), clear the path that was
        // actually decorated.
        if !items.is_empty() {
            let _ = host::set_markdown_decorations(path, SET, &items);
            let previously_decorated: Vec<String> =
                self.decorated_paths.iter().filter(|p| same_file(p, path)).cloned().collect();
            for p in previously_decorated {
                self.decorated_paths.remove(&p);
            }
            self.decorated_paths.insert(path.to_owned());
        } else {
            self.clear_decorations_for(path);
        }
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
        task: Option<&Task>,
    ) -> (HashMap<u64, Vec<Reply>>, HashSet<u64>, Option<String>) {
        // Paging serially over v4 discussions also shares the 5s call budget.
        // Callers inside load() already hold a task — don't nest a second one.
        let owned = if task.is_none() { Some(host::begin_task("Loading review replies", true)) } else { None };
        let task = task.or(owned.as_ref());
        // v4 discussion.id == v5 comment.discussion_id (40-char string). Match by
        // that, NOT by notes[0].id — the latter only hits some comments and
        // silently drops replies on the rest.
        let did_to_id: HashMap<&str, u64> = comments
            .iter()
            .filter(|c| !c.discussion_id.is_empty())
            .map(|c| (c.discussion_id.as_str(), c.comment_id))
            .collect();
        let mut out = HashMap::new();
        let mut visited = HashSet::new();
        let mut last_error = None;
        if did_to_id.is_empty() {
            return (out, visited, None);
        }
        let mut seen_discussions: HashSet<String> = HashSet::new();
        let mut cursor: Option<(u64, u64)> = None;
        for page in 1..=10 {
            if task.is_some_and(|t| t.is_cancelled()) {
                last_error = Some("cancelled".into());
                break;
            }
            if let Some(t) = task {
                t.report(page, None, None);
            }
            let mut url = format!(
                "{}/projects/{}%2F{}/merge_requests/{}/discussions?per_page=100",
                info.host.gitcode_v4_base(),
                info.owner,
                info.repo,
                pr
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
            let Some(parsed) = parse_gitcode_discussions_page(&raw) else {
                last_error =
                    Some(format!("page {page}: unexpected response: {}", raw.chars().take(120).collect::<String>()));
                break;
            };
            // Pagination uses the raw entry count: malformed entries are
            // dropped individually and must not make a full page look short.
            let count = parsed.raw_count;
            let next = parsed.cursor;
            if count == 0 {
                break;
            }
            let mut fresh = 0usize;
            for disc in parsed.discussions {
                if !disc.id.is_empty() && seen_discussions.insert(disc.id.clone()) {
                    fresh += 1;
                }
                // Each v4 discussion has `notes`: [main comment, replies...].
                // The first note whose id matches a main comment is the parent;
                // the rest are replies to that thread.
                if let Some(parent) = did_to_id.get(disc.id.as_str()).copied() {
                    visited.insert(parent);
                    // Exclude the main note by id; system notes were already
                    // filtered and the parent need not be the first entry.
                    let replies: Vec<Reply> = disc
                        .notes
                        .into_iter()
                        .filter(|n| n.id != parent)
                        .map(|n| Reply { author: n.author, body: n.body, note_id: n.id })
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

    /// Reply to one comment. GitCode only: GitHub review replies need a
    /// different endpoint and are not wired here.
    fn post_reply(&mut self, id: u64, body: &str) -> Result<(), Error> {
        let (source, pr) = {
            let meta = self.store.meta();
            let source = meta.source.clone().ok_or_else(|| Error::Invalid("no source repository".into()))?;
            let pr = meta.pr.ok_or_else(|| Error::Invalid("no PR".into()))?;
            (source, pr)
        };
        if source.host != Host::GitCode {
            return Err(Error::Invalid("reply is only supported for GitCode".into()));
        }
        let c = self
            .store
            .comments()
            .iter()
            .find(|c| c.comment_id == id)
            .cloned()
            .ok_or_else(|| Error::Invalid("comment not found".into()))?;
        if c.discussion_id.is_empty() {
            return Err(Error::Invalid("comment has no discussion id".into()));
        }
        if body.trim().is_empty() {
            return Err(Error::Invalid("write a reply first".into()));
        }
        let url = format!("{}/pulls/{pr}/discussions/{}/comments", source.api_repo(), c.discussion_id);
        let payload = serde_json::json!({ "body": body.trim() }).to_string();
        crate::api::send_json("POST", &url, &source, &payload)?;
        Ok(())
    }

    /// Post the reply, append it to the cached thread, and push a fresh detail
    /// snapshot. No reload (which would fire 1+N HTTP requests inside the 5s
    /// view-event deadline).
    fn submit_reply(&mut self, id: u64, body: &str) {
        if let Err(e) = self.post_reply(id, body) {
            self.set_error(ErrorSource::Reply, e.to_string());
            self.sync();
            return;
        }
        let posted = body.trim().to_owned();
        let me = self.store.meta().me.clone().unwrap_or_else(|| "you".into());
        self.store.update_comments(|comments| {
            if let Some(c) = comments.iter_mut().find(|c| c.comment_id == id) {
                c.replies.push(Reply { author: me, body: posted, note_id: 0 });
            }
        });
        self.invalidate_gutter_cache();
        self.clear_error();
        self.ui.clear_draft = true;
        self.sync();
    }

    /// Edit the open comment when the local user is its author.
    /// GitCode v5: PATCH /repos/{o}/{r}/pulls/comments/{id} {"body": "..."}.
    fn edit_comment(&mut self, id: u64, body: &str) {
        match self.edit_comment_inner(id, body) {
            Ok(()) => {
                self.clear_error();
                self.invalidate_gutter_cache();
            }
            Err(e) => self.set_error(ErrorSource::Edit, e.to_string()),
        }
        self.sync();
    }

    fn edit_comment_inner(&mut self, id: u64, body: &str) -> Result<(), Error> {
        let (source, me) = {
            let meta = self.store.meta();
            let source = meta.source.clone().ok_or_else(|| Error::Invalid("no source repository".into()))?;
            (source, meta.me.clone())
        };
        if source.host != Host::GitCode {
            return Err(Error::Invalid("editing is only supported for GitCode".into()));
        }
        let c = self
            .store
            .comments()
            .iter()
            .find(|c| c.comment_id == id)
            .cloned()
            .ok_or_else(|| Error::Invalid("comment not found".into()))?;
        match me.as_deref() {
            Some(me) if me.eq_ignore_ascii_case(&c.author) => {}
            Some(_) => return Err(Error::Invalid("you can only edit your own comments".into())),
            None => return Err(Error::Invalid("could not determine your login, so editing is disabled".into())),
        }
        if body.trim().is_empty() {
            return Err(Error::Invalid("comment body cannot be empty".into()));
        }
        let url = format!("{}/pulls/comments/{}", source.api_repo(), c.comment_id);
        let payload = serde_json::json!({ "body": body.trim() }).to_string();
        crate::api::send_json("PATCH", &url, &source, &payload)?;
        let text = body.trim().to_owned();
        self.store.update_comments(|comments| {
            if let Some(cc) = comments.iter_mut().find(|x| x.comment_id == id) {
                cc.body = text;
            }
        });
        Ok(())
    }

    /// Whether the open comment can be resolved through GitCode's v5 API.
    fn resolve_available(&mut self, id: u64) -> bool {
        let gitcode = self.store.meta().source.as_ref().is_some_and(|s| s.host == Host::GitCode);
        gitcode
            && self
                .store
                .comments()
                .iter()
                .any(|c| c.comment_id == id && !c.is_general && !c.discussion_id.is_empty())
    }

    /// Mark a comment's discussion resolved/unresolved via GitCode's public v5
    /// endpoint: PUT /pulls/{n}/comments/{discussion_id} {"resolved":true}.
    /// On success the cached thread is updated and a fresh detail snapshot is
    /// posted; on failure only the error is shown (the UI never flips to a
    /// state the host rejected).
    fn set_resolved(&mut self, id: u64, resolved: bool) {
        match self.set_resolved_inner(id, resolved) {
            Ok(()) => {
                self.clear_error();
                self.invalidate_gutter_cache();
                // Resolving changes whether the comment is visible when
                // showResolved is off; redraw the markers now instead of
                // leaving them until the next reload. draw_decorations clears
                // without redrawing when the checkout no longer matches the
                // cached branch.
                let comments = self.store.comments().to_vec();
                self.draw_decorations(&comments);
            }
            Err(e) => self.set_error(ErrorSource::Resolve, e.to_string()),
        }
        self.sync();
    }

    fn set_resolved_inner(&mut self, id: u64, resolved: bool) -> Result<(), Error> {
        let (source, pr) = {
            let meta = self.store.meta();
            let source = meta.source.clone().ok_or_else(|| Error::Invalid("no source repository".into()))?;
            let pr = meta.pr.ok_or_else(|| Error::Invalid("no PR".into()))?;
            (source, pr)
        };
        if source.host != Host::GitCode {
            return Err(Error::Invalid("resolving is only supported for GitCode".into()));
        }
        let c = self
            .store
            .comments()
            .iter()
            .find(|c| c.comment_id == id)
            .cloned()
            .ok_or_else(|| Error::Invalid("comment not found".into()))?;
        if c.discussion_id.is_empty() {
            return Err(Error::Invalid("comment has no discussion id".into()));
        }
        let url = format!("{}/pulls/{pr}/comments/{}", source.api_repo(), c.discussion_id);
        let payload = serde_json::json!({ "resolved": resolved }).to_string();
        crate::api::send_json("PUT", &url, &source, &payload)?;
        self.store.update_comments(|comments| {
            if let Some(cc) = comments.iter_mut().find(|x| x.comment_id == id) {
                cc.resolved = resolved;
            }
        });
        Ok(())
    }

    fn notify_unavailable(&mut self, action: &str) {
        self.set_error(ErrorSource::Other, format!("Cannot {action}: no selected GitCode discussion"));
        self.sync();
    }

    fn goto_line(&mut self, id: u64) {
        let c = self.store.comments().iter().find(|c| c.comment_id == id).cloned();
        if let Some(c) = c {
            // Comment lines are 1-based; open_location takes 0-based.
            if let Err(e) = host::open_location(&c.path, c.line.saturating_sub(1), 0) {
                notify_error(&format!("Could not open {}:{}: {e}", c.path, c.line));
            }
        }
    }

    fn open_comment_url(&mut self, id: u64) {
        let url = self.store.comments().iter().find(|c| c.comment_id == id).map(|c| c.html_url.clone());
        if let Some(url) = url.filter(|u| !u.is_empty())
            && let Err(e) = host::open_url(&url)
        {
            notify_error(&format!("Could not open browser: {e}"));
        }
    }

    /// Run Reload from the view and update the open frame in place. Falls back
    /// to a full rebuild only when the selected detail comment disappeared.
    fn reload_from_view(&mut self) {
        match self.load() {
            Ok(msg) => {
                self.invalidate_gutter_cache();
                self.clear_error();
                self.set_status(&msg);
                self.sync();
            }
            Err(e) => {
                notify_error(&format!("Reload failed: {e}"));
                // Leave the branch-changed notice so the list (with its own
                // Reload button) is shown instead of a stale notice, and
                // rebuild when the failed load already dropped the cached
                // comments (drop_stale_branch) so stale rows do not linger.
                if self.frame == Frame::Notice || self.store.comments().is_empty() {
                    host::refresh_view("comments");
                }
            }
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
        let (source, pr) = {
            let meta = self.store.meta();
            let source = meta.source.clone().ok_or_else(|| Error::Invalid("no source repository".into()))?;
            let pr = meta.pr.ok_or_else(|| Error::Invalid("no PR loaded (run Reload first)".into()))?;
            (source, pr)
        };
        let (file_path, head_sha) = {
            let diff = self
                .store
                .diff()
                .ok_or_else(|| Error::Invalid("no PR diff cached (run Reload first)".into()))?;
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
            (file.path.clone(), diff.head_sha.clone())
        };
        let Some(text) = host::input_multiline(&format!("Review comment on line {line}"), None)? else {
            return Ok("Cancelled.".into());
        };
        let body = text.trim();
        if body.is_empty() {
            return Err(Error::Invalid("comment body cannot be empty".into()));
        }
        let url = format!("{}/pulls/{pr}/comments", source.api_repo());
        let payload = new_comment_payload(source.host, &head_sha, &file_path, line, body);
        let response = api_post_json(&url, &source, &payload)?;
        let posted: serde_json::Value = serde_json::from_str(&response).unwrap_or_default();
        let mut comment_id = posted
            .get("id")
            .and_then(|n| n.as_u64().or_else(|| n.as_str().and_then(|s| s.parse().ok())))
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
        let detail_url = format!("{}/pulls/comments/{comment_id}", source.api_repo());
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
            .or_else(|| self.store.meta().me.clone());
        if let Some(n) = detail_json
            .as_ref()
            .and_then(|v| v.get("id"))
            .and_then(|n| n.as_u64().or_else(|| n.as_str().and_then(|s| s.parse().ok())))
        {
            comment_id = n;
        }
        let created_at = detail_json
            .as_ref()
            .and_then(|v| v.get("created_at").and_then(|s| s.as_str()).map(str::to_owned))
            .or_else(|| posted.get("created_at").and_then(|s| s.as_str()).map(str::to_owned))
            .unwrap_or_default();
        // Append a local copy so the comment is visible without another reload.
        let mut comment = Comment {
            path: file_path,
            line,
            author: author.unwrap_or_else(|| "unknown".into()),
            body: body.to_owned(),
            html_url: detail_json
                .as_ref()
                .and_then(|v| v.get("html_url").and_then(|s| s.as_str()).map(str::to_owned))
                .or_else(|| posted.get("html_url").and_then(|s| s.as_str()).map(str::to_owned))
                .unwrap_or_default(),
            created_at,
            ..Comment::default()
        };
        comment.comment_id = comment_id;
        comment.discussion_id = discussion_id;
        self.store.update_comments(|comments| comments.push(comment));
        self.invalidate_gutter_cache();
        // The list frame (if open) updates in place; no full HTML rebuild.
        if self.frame == Frame::List {
            self.sync();
        }
        let msg = format!("Comment posted on line {line}.");
        self.set_status(&msg);
        host::notify(openidea_plugin::NotificationLevel::Info, "PR Review Lens", &msg);
        Ok(msg)
    }

    fn clear(&mut self) {
        let _ = host::clear_decorations(SET);
        self.decorated_paths.clear();
        self.store.clear();
        self.invalidate_gutter_cache();
    }
}
