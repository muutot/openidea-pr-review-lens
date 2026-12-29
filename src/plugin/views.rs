use crate::*;
use super::{Frame, IDENTITY_REFRESH_DELAY_MS, IDENTITY_TIMER};
use openidea_plugin::views::{Body, View, ViewEvent, Views};
use openidea_plugin::{Error, Invocation, host};

impl PrReviewLens {
    fn render_list(&mut self) -> Result<View, Error> {
        self.frame = Frame::List;
        let snap = self.list_snapshot();
        let status = format!("{} comment(s) · {}", snap.rows.len(), snap.title);
        let html = list_html::list_html(&snap);
        self.ui.clear_draft = false;
        Ok(View::new(Body::Html(html)).status(status.as_str()))
    }

    /// Apply one typed action from the iframe to the Rust-owned state, then
    /// push the resulting snapshot back (or rebuild the frame on mode switch).
    fn dispatch(&mut self, msg: ViewMessage) {
        match msg {
            ViewMessage::Open { id } => {
                let exists = self.store.comments().iter().any(|c| c.comment_id == id);
                if exists {
                    self.select_comment(Some(id));
                    // Re-opening the thread that is already on screen rebuilds
                    // the snapshot in place: re-check the login first so its
                    // Edit affordance follows an account change.
                    if self.frame == Frame::Detail(id) {
                        self.refresh_identity_best_effort();
                    }
                    self.sync();
                }
            }
            ViewMessage::Back => match self.ui.mode {
                Mode::Detail(_) => {
                    self.select_comment(None);
                    self.sync();
                }
                Mode::List => {
                    self.ui.scope = None;
                    // The list document renders #back and the host status from
                    // its initial snapshot, so leaving a scoped list rebuilds
                    // the frame instead of patching it in place.
                    host::refresh_view("comments");
                }
            },
            ViewMessage::Reload => self.reload_from_view(),
            ViewMessage::SetFilter { filter } => {
                if let Some(f) = ListFilter::parse(&filter) {
                    self.ui.filter = f;
                    self.sync();
                }
            }
            ViewMessage::SetSort { key, descending } => {
                if let Some(k) = SortKey::parse(&key) {
                    self.ui.sort = Some(SortSpec { key: k, descending });
                    self.sync();
                }
            }
            ViewMessage::SaveLayout { layout } => save_layout(&layout),
            ViewMessage::Reply { comment_id, body } => {
                if self.ui.mode == Mode::Detail(comment_id) {
                    self.submit_reply(comment_id, &body);
                }
            }
            ViewMessage::Edit { comment_id, body } => {
                if self.ui.mode == Mode::Detail(comment_id) {
                    self.edit_comment(comment_id, &body);
                }
            }
            ViewMessage::SetResolved { comment_id, resolved } => {
                if self.ui.mode == Mode::Detail(comment_id) {
                    if self.resolve_available(comment_id) {
                        self.set_resolved(comment_id, resolved);
                    } else {
                        self.notify_unavailable(if resolved { "mark as resolved" } else { "mark as unresolved" });
                    }
                }
            }
            ViewMessage::GotoLine { comment_id } => {
                if self.ui.mode == Mode::Detail(comment_id) {
                    self.goto_line(comment_id);
                }
            }
            ViewMessage::OpenUrl { comment_id } => {
                if self.ui.mode == Mode::Detail(comment_id) {
                    self.open_comment_url(comment_id);
                }
            }
            ViewMessage::OpenExternal { url } => {
                if url.starts_with("http://") || url.starts_with("https://") {
                    let _ = host::open_url(&url);
                }
            }
        }
    }
}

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
        self.ensure_view_scope();
        // Detect a branch switch synchronously (no network): never show the
        // previous branch's comments as if they belonged to the current one.
        let branch = current_branch().unwrap_or_default();
        let branch_changed = self.store.meta().branch.as_deref().is_some_and(|b| b != branch.as_str());
        if branch_changed {
            self.frame = Frame::Notice;
            return Ok(
                View::new(Body::Html(views::notice_html(&branch))).status("branch changed · reload to refresh")
            );
        }
        match self.ui.mode.clone() {
            Mode::Detail(id) => {
                let found = self.store.comments().iter().find(|c| c.comment_id == id).cloned();
                let Some(c) = found else {
                    self.select_comment(None);
                    return self.render_list();
                };
                let Some(snap) = self.detail_snapshot(id) else {
                    self.select_comment(None);
                    return self.render_list();
                };
                self.frame = Frame::Detail(id);
                self.ui.clear_draft = false;
                // Rendering stays offline. A thread frame schedules one bounded
                // login re-check (see `handle_events`): the host replaces a
                // pending timer with the same id, so viewport resizes and
                // repeated renders collapse into a single lookup whose result
                // patches the open snapshot when the login changed.
                if self.should_refresh_identity() {
                    let _ = host::schedule(IDENTITY_TIMER, IDENTITY_REFRESH_DELAY_MS);
                }
                let status = if c.replies.is_empty() { String::new() } else { format!("{} reply", c.replies.len()) };
                Ok(View::new(Body::Html(detail_html::detail_html(&c, &snap))).status(status.as_str()))
            }
            Mode::List => self.render_list(),
        }
    }

    fn handle(&mut self, view: &str, event: ViewEvent, _ctx: &Invocation) -> Result<(), Error> {
        if view != "comments" {
            return Ok(());
        }
        self.ensure_view_scope();
        let ViewEvent::Message(text) = event else { return Ok(()) };
        let Some(msg) = decode_view_message(&text) else { return Ok(()) };
        self.dispatch(msg);
        Ok(())
    }
}
