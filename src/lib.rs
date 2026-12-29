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
//! - [`state`] — split persistence (`meta`/`comments`/`diff`), session store,
//!   Rust-owned view state, layout and settings helpers
//! - [`views`] — sandboxed HTML list/detail documents and the typed snapshot
//!   protocol (`ViewSnapshot` / `ViewMessage`)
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
    fetch_diff_cache, new_comment_payload, parse_head_sha, pick_pr_number, resolve_pr, resolve_pr_with_owners,
};
pub use diff::{ChangedFile, DiffCache, parse_gitcode_files, parse_unified_diff};
pub use model::{
    Comment, GcDiscussion, GcDiscussionsPage, GcNote, Host, RemoteInfo, Reply, decorations, head_owner_candidates, hover,
    owner_repo, parse_comments, parse_comments_for, parse_comments_pages, parse_general_comments,
    parse_gitcode_comments, parse_gitcode_discussions_page, parse_reviews, parse_source_url, pr_from_branch,
    remote_info, same_file,
};
pub use plugin::PrReviewLens;
pub use state::{
    CREDENTIAL_EPOCH, Meta, Mode, SOURCE_SECRET_GROUP, Scope, Store, UiState, bool_setting,
    branch_changed_since_cache, current_branch, current_root, load_layout, save_layout, source_secret_entry,
    source_secret_name, stable_hash, state_scope, usize_setting,
};
pub use views::detail as detail_html;
pub use views::list as list_html;
pub use views::{
    DetailSnapshot, ErrorSource, ListFilter, ListRow, ListSnapshot, ReplyView, SortKey, SortSpec, ViewMessage,
    ViewSnapshot, decode_view_message,
};

const SET: &str = "pr-review-lens";

openidea_plugin::register_plugin!(PrReviewLens, views, language_features);
