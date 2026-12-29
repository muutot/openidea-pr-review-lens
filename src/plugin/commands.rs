use crate::*;
use super::IDENTITY_TIMER;
use openidea_plugin::{Error, Event, Invocation, Plugin, host};

impl Plugin for PrReviewLens {
    fn run_command(&mut self, id: &str, _ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        self.ensure_view_scope();
        match id {
            "reload" => {
                self.reset_scope();
                let result = self.load();
                if result.is_ok() {
                    self.clear_error();
                }
                self.invalidate_gutter_cache();
                host::refresh_view("comments");
                result.map(Some)
            }
            "clear" => {
                let stored_entry = self.store.meta().source.as_ref().and_then(|s| s.token_secret.clone());
                self.reset_view_context();
                self.clear();
                host::refresh_view("comments");
                // The pin is gone, so its scoped token entry is unreachable
                // from this project: remove it instead of leaving a credential
                // behind in Secret Groups.
                if let Some(name) = stored_entry
                    && host::secret_is_set(&name)
                {
                    super::remove_scoped_secret(&name)?;
                }
                Ok(Some("Cleared PR review comments.".into()))
            }
            "set-token" => Ok(Some(
                "Set `gh` (GitHub) or `gitcode` (GitCode) in Settings › Plugins › PR Review Lens › Secrets as the fallback token. Tokens embedded in a git remote URL or a Set source URL are used automatically and kept per project and source."
                    .into(),
            )),
            "load-replies" => {
                // Explicit command only: v4 discussions pagination is slow and
                // must never run on the event/startup path (5s deadline).
                let (source, pr) = {
                    let meta = self.store.meta();
                    let source = meta.source.clone().ok_or_else(|| Error::Invalid("no source repository".into()))?;
                    let pr = meta.pr.ok_or_else(|| Error::Invalid("no PR".into()))?;
                    (source, pr)
                };
                if source.host != Host::GitCode {
                    return Err(Error::Invalid("load-replies is only supported for GitCode".into()));
                }
                self.ensure_credential_scope()?;
                // One task for the reply paging and the strict login re-check,
                // so both fit the 60 s budget instead of the 5 s one.
                let task = host::begin_task("Loading review replies", true);
                let comments = self.store.comments().to_vec();
                let (replies, visited, error) = self.gitcode_replies(&source, pr, &comments, Some(&task));
                // A cancelled load commits nothing and does not re-check the login.
                if task.is_cancelled() {
                    return Err(Error::Invalid("cancelled".into()));
                }
                // Re-derive the current user's login with the credential in
                // use, so locally-appended replies show the real GitCode name
                // instead of "you" and a replaced account invalidates the cache.
                self.refresh_me(&source);
                let mut n = 0;
                self.store.update_comments(|comments| {
                    for c in comments.iter_mut() {
                        if visited.contains(&c.comment_id) {
                            c.replies = replies.get(&c.comment_id).cloned().unwrap_or_default();
                            n += 1;
                        }
                    }
                });
                self.invalidate_gutter_cache();
                self.clear_error();
                // Patch any already-open frame in place: the list's reply
                // counts and the detail thread's reply cards.
                self.sync();
                match error {
                    Some(e) => Ok(Some(format!("Loaded replies for {n} comment(s); stopped early: {e}"))),
                    None => Ok(Some(format!("Loaded replies for {n} comment(s)."))),
                }
            }
            "set-source" => {
                let current =
                    self.store.meta().source.as_ref().map(|s| format!("{}/{}", s.owner, s.repo)).unwrap_or_default();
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
                // A token in the pasted URL is kept for this project + source
                // only (`source/<entry>` secret group): it never touches the
                // plugin-wide gh/gitcode Settings secrets or another project.
                let scope = self.store.scope().to_owned();
                let secret_name = crate::state::source_secret_name(&scope, &saved);
                // A different source replaces the previous pin's scoped entry:
                // delete that entry first, so a failure leaves the previous
                // pin untouched and stale credentials do not pile up.
                let previous_entry = self.store.meta().source.as_ref().and_then(|s| s.token_secret.clone());
                if let Some(old) = previous_entry
                    && old != secret_name
                    && host::secret_is_set(&old)
                {
                    super::remove_scoped_secret(&old)?;
                }
                let explicit_token = if let Some(tok) = saved.url_token.take() {
                    host::secret_set(&secret_name, &tok).map_err(|e| {
                        Error::Invalid(format!(
                            "could not store this source's token in the host secret store ({e}); paste the URL without the token and set it under Settings › Plugins › PR Review Lens › Secrets"
                        ))
                    })?;
                    saved.token_secret = Some(secret_name);
                    true
                } else {
                    // The pasted URL is the source of truth: a URL without a
                    // token drops this project's stored entry for the source,
                    // so the Settings secret (or the same-repo remote's URL
                    // token) applies.
                    if host::secret_is_set(&secret_name) {
                        super::remove_scoped_secret(&secret_name)?;
                    }
                    saved.token_secret = None;
                    false
                };
                // A pinned source survives checkouts and overrides the git
                // remote until the user clears or sets another one. Only a
                // token pasted here (`explicit_token`) wins over a same-repo
                // remote; a plain URL keeps following the remote's token.
                self.clear();
                self.store.set_meta(Meta {
                    source: Some(saved),
                    source_pinned: true,
                    source_token_explicit: explicit_token,
                    credential_epoch: CREDENTIAL_EPOCH,
                    forced_pr: pr,
                    branch: current_branch(),
                    ..Meta::default()
                });
                self.reset_view_context();
                self.clear_error();
                // Load with the newly pinned source. Even when the load fails,
                // rebuild the view so the old project's comments are gone.
                let result = self.load();
                self.invalidate_gutter_cache();
                host::refresh_view("comments");
                match result {
                    Ok(msg) => Ok(Some(format!("Source set to {label}. {msg}"))),
                    Err(e) => Err(e),
                }
            }
            "add-comment" => {
                // The gutter button passes its (stable) PR-head line as an
                // argument. With no argument (Find Action / context menu / a
                // stale button) use the current caret line instead.
                let arg = _arg.map(str::to_owned).or_else(|| {
                    _ctx.editor()
                        .and_then(|e| e.selections().ok())
                        .and_then(|s| s.first().map(|r| (r.start.line + 1).to_string()))
                });
                self.add_comment(arg.as_deref(), _ctx).map(Some)
            }
            "show-comments" => {
                let (path, line) = if let Some(arg) = _arg {
                    // Gutter click passes the line number as its argument.
                    let ln = arg.parse::<u32>().ok();
                    let p = _ctx.editor().map(|e| e.path()).unwrap_or_default();
                    (if p.is_empty() { None } else { Some(p) }, ln)
                } else {
                    let p = _ctx.editor().map(|e| e.path()).unwrap_or_default();
                    let ln = _ctx
                        .editor()
                        .and_then(|e| e.selections().ok())
                        .and_then(|s| s.first().map(|r| r.start.line + 1));
                    (if p.is_empty() { None } else { Some(p) }, ln)
                };
                // Leaving detail mode: a gutter click must always show the
                // comments for that line, not stay stuck on the old detail.
                self.select_comment(None);
                self.ui.scope = path.map(|path| Scope { path, line });
                // A gutter click with exactly one comment on the line: go
                // straight into its detail view instead of a one-row list.
                if _arg.is_some()
                    && let Some(scope) = self.ui.scope.clone()
                    && let Some(l) = scope.line
                {
                    let show_resolved = bool_setting("showResolved", true);
                    let single = {
                        let all = self.store.comments();
                        let on_line: Vec<&Comment> = all
                            .iter()
                            .filter(|c| same_file(&c.path, &scope.path) && c.line == l)
                            .filter(|c| show_resolved || !c.resolved)
                            .collect();
                        (on_line.len() == 1).then(|| on_line[0].comment_id)
                    };
                    if let Some(id) = single {
                        self.select_comment(Some(id));
                    }
                    let _ = host::open_location(&scope.path, l.saturating_sub(1), 0);
                }
                host::refresh_view("comments");
                host::reveal_view("comments")?;
                Ok(None)
            }
            _ => Err(Error::NotFound(format!("command {id}"))),
        }
    }

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        self.ensure_view_scope();
        // Every plugin entry point (events AND commands) shares the same 5s
        // wasm deadline — long loads use host::begin_task to extend it. Never
        // do network I/O here except through load() or the bounded login
        // re-check below, which both open/extend a budget explicitly.
        //
        // A thread frame rendered with the last confirmed login asked (via
        // host::schedule) for a bounded re-check so the Edit affordance
        // follows an account change without blocking render. When the login
        // changed, patch the open snapshot in place.
        if events.iter().any(|e| matches!(e, Event::Timer(id) if id == IDENTITY_TIMER))
            && let Mode::Detail(id) = self.ui.mode
        {
            let changed = self.refresh_identity_best_effort();
            if changed && self.frame == super::Frame::Detail(id) {
                self.sync();
            }
        }
        // IDE restores several editor tabs at once → many FileOpened events in
        // one batch; only the last path matters (each apply_cached writes
        // decorations over IPC). Caches are keyed per project scope, so
        // switching projects reads that project's own persisted cache.
        // A checkout (branch switch) must reload the PR's comments for the
        // new branch. `vcs-changed` covers commit/checkout/fetch; compare the
        // branch first so ordinary commits don't trigger a needless refetch.
        let vcs_event = events.iter().any(|e| match e {
            Event::VcsChanged(_) => true,
            Event::Other { kind, .. } => kind == "vcs-changed",
            _ => false,
        });
        if vcs_event {
            let mut meta = self.store.meta().clone();
            // Suppression only applies while the failed branch stays checked
            // out; leaving it (another branch or detached HEAD) clears the
            // record so returning to it later retries automatically.
            let current = current_branch().unwrap_or_default();
            if meta.failed_branch.as_deref().is_some_and(|b| b != current.as_str()) {
                self.store.update_meta(|m| m.failed_branch = None);
                meta.failed_branch = None;
            }
            if crate::state::auto_reload_needed(&meta) {
                let ok = match self.load() {
                    Ok(_) => true,
                    Err(e) => {
                        super::notify_error(&format!("Could not reload comments for this branch: {e}"));
                        false
                    }
                };
                if ok {
                    self.clear_error();
                }
                self.invalidate_gutter_cache();
                self.reset_scope();
                host::refresh_view("comments");
            } else if crate::state::branch_changed_since_cache() {
                // Detached HEAD (or any branch mismatch the auto loader skips):
                // drop the previous branch's cache, markers and view state
                // without touching the network, so stale comments and gutter
                // actions cannot linger on the new checkout.
                let branch = current_branch().unwrap_or_default();
                self.drop_stale_branch(&branch);
                self.reset_scope();
                host::refresh_view("comments");
            }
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
