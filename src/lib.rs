//! PR Review Lens for OpenIDEA.
//!
//! Resolves a PR from the checked-out branch name, pulls its review comments,
//! and draws each one as a line-end annotation with a Markdown hover. Both
//! GitHub and GitCode are supported; the backend is chosen from the git remote.
//!
//! The crate is assembled from focused modules:
//! - [`model`] — shared data types, remote/branch parsing, host payload parsers
//! - [`api`] — HTTP access and PR resolution
//! - [`diff`] — PR-head diff parsing and cached line sets
//! - [`state`] — storage keys, cached state, settings helpers
//! - [`views`] — sandboxed HTML list/detail documents and patch messages
//! - [`plugin`] — host entry points (commands, events, gutter, views)

mod api;
mod diff;
mod model;
mod plugin;
mod state;
mod views;

#[cfg(test)]
mod tests;

pub use api::{
    TOKEN_GH, TOKEN_GITCODE, IgnoreFilters, api_get, api_post_json, authorized, encode_query_value,
    fetch_diff_cache, is_ignored_author, is_ignored_body, new_comment_payload, parse_head_sha,
    pick_pr_number, resolve_pr, resolve_pr_with_owners,
};
pub use diff::{ChangedFile, DiffCache, parse_gitcode_files, parse_unified_diff};
pub use model::{
    Comment, Host, RemoteInfo, Reply, decorations, gitcode_comment_id, head_owner_candidates, hover,
    owner_repo, parse_comments, parse_comments_for, parse_comments_pages, parse_general_comments,
    parse_general_comments_gitcode, parse_gitcode_comments, parse_gitcode_discussions_page,
    parse_reviews, parse_source_url, pr_from_branch, remote_info, same_file,
};
pub use plugin::PrReviewLens;
pub use views::detail as detail_html;
pub use views::list as list_html;
pub use state::{
    SavedState, bool_setting, branch_changed_since_cache, current_root, load_layout, load_state, save_layout,
    save_state, stable_hash, state_key, usize_setting,
};

const SET: &str = "pr-review-lens";

openidea_plugin::register_plugin!(PrReviewLens, views, language_features);
