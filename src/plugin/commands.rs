use crate::*;
use openidea_plugin::{Error, Event, Invocation, Plugin, host};

impl Plugin for PrReviewLens {
    fn run_command(&mut self, id: &str, _ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        self.ensure_view_scope();
        match id {
            "reload" => {
                self.reset_view_context();
                let result = self.load();
                self.invalidate_gutter_cache();
                host::refresh_view("comments");
                result.map(Some)
            }
            "clear" => {
                self.reset_view_context();
                self.clear();
                host::refresh_view("comments");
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
                if source.host != Host::GitCode {
                    return Err(Error::Invalid("load-replies is only supported for GitCode".into()));
                }
                let pr = state.pr.ok_or_else(|| Error::Invalid("no PR".into()))?;
                let mut comments: Vec<Comment> =
                    state.comments.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
                let (replies, visited, error) = self.gitcode_replies(&source, pr, &comments, true);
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
                    if visited.contains(&c.comment_id) {
                        c.replies = replies.get(&c.comment_id).cloned().unwrap_or_default();
                        n += 1;
                    }
                }
                save_state(&SavedState {
                    comments: serde_json::to_string(&comments).ok(),
                    me: me.or_else(|| state.me.clone()),
                    ..state
                });
                self.invalidate_gutter_cache();
                // Patch any already-open frame in place: the list's reply
                // counts and the detail thread's reply cards. Without this the
                // command updated storage while the panel kept showing the old
                // reply-less thread.
                self.push_list_comments();
                if self.showing_comment.is_some() {
                    self.push_detail(None);
                }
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
                self.reset_view_context();
                // Load with the newly pinned source.
                let result = self.load()?;
                self.invalidate_gutter_cache();
                host::refresh_view("comments");
                Ok(Some(format!("Source set to {label}. {result}")))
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
                    let ln = _ctx.editor().and_then(|e| e.selections().ok())
                        .and_then(|s| s.first().map(|r| r.start.line + 1));
                    (if p.is_empty() { None } else { Some(p) }, ln)
                };
                // Leaving detail mode: a gutter click must always show the
                // comments for that line, not stay stuck on the old detail.
                self.select_comment(None);
                self.showing_path = path;
                self.showing_line = line;
                // A gutter click with exactly one comment on the line: go
                // straight into its detail view instead of a one-row list.
                if _arg.is_some() {
                    if let (Some(p), Some(l)) = (self.showing_path.clone(), self.showing_line) {
                        let state = load_state();
                        let all: Vec<Comment> = state.comments.as_deref()
                            .and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
                        let on_line: Vec<&Comment> = all.iter()
                            .filter(|c| same_file(&c.path, &p) && c.line == l)
                            .collect();
                        if on_line.len() == 1 {
                            self.select_comment(Some(on_line[0].comment_id));
                        }
                        let _ = host::open_location(&p, l.saturating_sub(1), 0);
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
        self.ensure_view_scope();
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
        if vcs_event && crate::state::auto_reload_needed() {
            match self.load() {
                Ok(_) => {}
                Err(e) => host::notify(
                    openidea_plugin::NotificationLevel::Error,
                    "PR Review Lens",
                    &format!("Could not reload comments for this branch: {e}"),
                ),
            }
            self.invalidate_gutter_cache();
            self.reset_view_context();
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

