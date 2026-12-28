use crate::*;
use openidea_plugin::language_features::{Document, GutterAction, LanguageFeatures};

impl LanguageFeatures for PrReviewLens {
    /// Gutter actions: existing comments, plus a "+" on PR-head changed lines.
    fn gutter_actions(&mut self, doc: &Document) -> Vec<GutterAction> {
        // Agent sessions re-ask gutter actions on nearly every document
        // version. Mutating commands invalidate this cache; for unchanged
        // documents we can return without touching storage at all.
        self.ensure_view_scope();
        // Never offer actions for the previous branch's cached comments/diff
        // while the checkout differs (detached HEAD or a skipped reload).
        let branch = current_branch().unwrap_or_default();
        if self.store.meta().branch.as_deref().is_some_and(|b| b != branch.as_str()) {
            return Vec::new();
        }
        let show_resolved = bool_setting("showResolved", true);
        // The setting is live (no view re-render on change), so include it in
        // the cache key.
        let cache_key = format!("{show_resolved}:{}", doc.path);
        if let Some(actions) = self.gutter_docs.get(&cache_key) {
            return actions.clone();
        }
        let mut actions = Vec::new();
        // Review comments use repo-relative paths; `doc.path` may be absolute.
        let lines: Vec<u32> = {
            let comments = self.store.comments();
            let mut lines: Vec<u32> = comments
                .iter()
                .filter(|c| same_file(&c.path, &doc.path) && (show_resolved || !c.resolved))
                .map(|c| c.line)
                .collect();
            lines.sort_unstable();
            lines.dedup();
            lines
        };
        actions.extend(lines.into_iter().map(|line| GutterAction {
            // Comment lines are 1-based; GutterAction.line is 0-based.
            line: line.saturating_sub(1),
            icon: Some("icons/comment.svg".into()),
            tooltip: "Review comments on this line".into(),
            command: "show-comments".into(),
            argument: Some(line.to_string()),
        }));
        // Thousands of gutter actions are re-placed on every document change
        // and make the editor gutter visibly jitter. Keep the affordance
        // sparse and stable: at most one "+" per 25 lines of the PR-head diff,
        // preferring chunk starts. The command still accepts any changed line
        // (from the gutter argument).
        let plus_lines: Vec<u32> = match self.store.diff() {
            Some(diff) => diff
                .files
                .iter()
                .find(|f| same_file(&f.path, &doc.path))
                .map(|file| {
                    let mut changed = file.lines.clone();
                    changed.sort_unstable();
                    changed.dedup();
                    const PLUS_STRIDE: u32 = 25;
                    let mut next = 0u32;
                    let mut plus_lines = Vec::new();
                    for line in changed {
                        if line >= next {
                            plus_lines.push(line);
                            next = line.saturating_add(PLUS_STRIDE);
                        }
                    }
                    plus_lines
                })
                .unwrap_or_default(),
            None => Vec::new(),
        };
        actions.extend(plus_lines.into_iter().map(|line| GutterAction {
            line: line.saturating_sub(1),
            icon: Some("icons/plus.svg".into()),
            tooltip: "Add review comment on this PR line".into(),
            command: "add-comment".into(),
            argument: Some(line.to_string()),
        }));
        self.gutter_docs.insert(cache_key, actions.clone());
        actions
    }
}
