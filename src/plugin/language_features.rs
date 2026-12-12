use crate::*;
use openidea_plugin::language_features::{Document, GutterAction, LanguageFeatures};

impl LanguageFeatures for PrReviewLens {
    /// Gutter actions: existing comments, plus a "+" on PR-head changed lines.
    fn gutter_actions(&mut self, doc: &Document) -> Vec<GutterAction> {
        // Agent sessions re-ask gutter actions on nearly every document
        // version. Mutating commands invalidate this cache; for unchanged
        // documents we can return without touching storage at all.
        let root = current_root();
        if self.gutter_root.as_deref() == root.as_deref()
            && self.gutter_doc.as_deref() == Some(doc.path.as_str())
        {
            return self.gutter_actions.clone();
        }
        let state = load_state();
        let mut actions = Vec::new();
        let comments: Vec<Comment> = state
            .comments
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok())
            .unwrap_or_default();
        // Review comments use repo-relative paths; `doc.path` may be absolute.
        let mut lines: Vec<u32> =
            comments.into_iter().filter(|c| same_file(&c.path, &doc.path)).map(|c| c.line).collect();
        lines.sort_unstable();
        lines.dedup();
        actions.extend(lines.into_iter().map(|line| GutterAction {
            // Comment lines are 1-based; GutterAction.line is 0-based.
            line: line.saturating_sub(1),
            icon: Some("icons/comment.svg".into()),
            tooltip: "Review comments on this line".into(),
            command: "show-comments".into(),
            argument: Some(line.to_string()),
        }));
        if let Some(diff) = &state.diff {
            if let Some(file) = diff.files.iter().find(|f| same_file(&f.path, &doc.path)) {
                // Thousands of gutter actions are re-placed on every document
                // change and make the editor gutter visibly jitter. Keep the
                // affordance sparse and stable: at most one "+" per 25 lines
                // of the PR-head diff, preferring chunk starts. The command
                // still accepts any changed line (from the gutter argument).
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
                actions.extend(plus_lines.into_iter().map(|line| GutterAction {
                    line: line.saturating_sub(1),
                    icon: Some("icons/plus.svg".into()),
                    tooltip: "Add review comment on this PR line".into(),
                    command: "add-comment".into(),
                    argument: Some(line.to_string()),
                }));
            }
        }
        self.gutter_root = root;
        self.gutter_doc = Some(doc.path.clone());
        self.gutter_actions = actions.clone();
        actions
    }
}

