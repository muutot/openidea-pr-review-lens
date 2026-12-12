use crate::*;
use openidea_plugin::views::{Body, View, ViewEvent, Views};
use openidea_plugin::{Error, Invocation, host};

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
                // The HTML list already reorders its own rows; just keep the
                // native model in sync for future renders / detail row indices.
                if let Some(s) = self.sort {
                    self.post_view_json(serde_json::json!({
                        "type": "list-sort",
                        "sort": { "column": s.column, "descending": s.descending },
                    }));
                }
            }
            ViewEvent::Button(id) if id == "reload" => self.reload_from_view(),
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
                self.post_view_json(serde_json::json!({
                    "type": "list-filter",
                    "filter": if self.open_only { "unresolved" } else { "all" },
                }));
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
                // Native fields commit on blur; the HTML composer handles its
                // own button state and posts drafts via messages, so no rebuild.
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
                    "reload" => self.reload_from_view(),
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

