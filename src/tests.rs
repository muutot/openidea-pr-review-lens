use crate::*;
use openidea_plugin::mock::MockHost;
use openidea_plugin::language_features::LanguageFeatures;
use openidea_plugin::providers::Document;
use openidea_plugin::views::{ViewEvent, Views};
use openidea_plugin::{Plugin, Position, Range};


#[test]
fn view_events_patch_frames_without_full_refresh() {
    let mock = MockHost::install();
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin
        .handle(
            "comments",
            ViewEvent::Other {
                kind: "sort".into(),
                data: r#"{"column":4,"descending":true}"#.into(),
            },
            &inv,
        )
        .unwrap();
    plugin
        .handle("comments", ViewEvent::Message(r#"{"type":"filter","text":"unresolved"}"#.into()), &inv)
        .unwrap();
    assert!(mock.refreshed_views().is_empty(), "view events must not rebuild the iframe");
    let msgs = mock.view_messages();
    assert!(msgs.iter().any(|(v, m)| v == "comments" && m.contains("list-sort")), "{msgs:?}");
}

#[test]
fn resolve_failure_does_not_flip_the_detail_frame_state() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "gitcode_pat");
    let comment = Comment {
        path: "src/a.rs".into(),
        line: 12,
        author: "alice".into(),
        body: "fix this".into(),
        comment_id: 42,
        discussion_id: "disc-1".into(),
        ..Comment::default()
    };
    let saved = SavedState {
        pr: Some(7),
        comments: serde_json::to_string(&[comment]).ok(),
        source: Some(RemoteInfo { host: Host::GitCode, owner: "o".into(), repo: "r".into(), url_token: None }),
        ..SavedState::default()
    };
    openidea_plugin::host::storage::set(&state_key(), &serde_json::to_string(&saved).unwrap()).unwrap();
    mock.on_fetch(|_| Ok(openidea_plugin::HttpResponse {
        status: 500, headers: Vec::new(), body: b"server error".to_vec(),
    }));

    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.handle("comments", ViewEvent::Message(r#"{"type":"open","text":"42"}"#.into()), &inv).unwrap();
    plugin.handle("comments", ViewEvent::Message(r#"{"type":"resolve","text":""}"#.into()), &inv).unwrap();

    let msgs = mock.view_messages();
    assert!(msgs.iter().any(|(_, m)| m.contains("detail-error") && m.contains("500")), "{msgs:?}");
    assert!(!msgs.iter().any(|(_, m)| m.contains("\"resolved\"")), "{msgs:?}");
    let after: SavedState =
        serde_json::from_str(&openidea_plugin::host::storage::get(&state_key()).unwrap().unwrap()).unwrap();
    let after: Vec<Comment> = serde_json::from_str(after.comments.as_deref().unwrap()).unwrap();
    assert!(!after[0].resolved);
}

#[test]
fn github_general_comment_endpoint_failure_is_reported() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), "https://github.com/o/r.git".into())],
        ..Default::default()
    }]);
    mock.on_fetch(|req| {
        let ok = req.url.contains("/pulls/7/comments") || req.url.contains("/repos/o/r/pulls/7");
        if ok {
            Ok(openidea_plugin::HttpResponse {
                status: 200, headers: Vec::new(),
                body: if req.url.contains("/pulls/7/comments") || req.url.contains("/reviews") { b"[]".to_vec() }
                      else { br#"{"head":{"sha":"abc"}}"#.to_vec() },
            })
        } else {
            Ok(openidea_plugin::HttpResponse { status: 403, headers: Vec::new(), body: b"forbidden".to_vec() })
        }
    });

    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("endpoint(s) failed") && result.contains("PR conversation comments"), "{result}");
    assert!(mock.notifications().iter().any(|n| n.body.contains("PR conversation comments")));
}

#[test]
fn detail_html_carries_patch_state() {
    let c = Comment {
        path: "src/a.rs".into(),
        line: 12,
        author: "alice".into(),
        body: "fix </script><img src=x onerror=alert(1)>".into(),
        html_url: "https://example.com".into(),
        replies: vec![Reply { author: "bob".into(), body: "done".into(), note_id: 7 }],
        ..Comment::default()
    };
    let html = detail_html::detail_html(&c, true, true, false, false, false, "", None);
    assert!(html.contains("window.__DETAIL__"), "detail frame must carry patch state");
    assert!(html.contains("thread-replies"), "replies must be a patchable container");
    assert!(html.contains("reply-appended"), "frame must accept appended replies");
    assert_eq!(html.matches("</script>").count(), 2, "comment body must not break out of script");
    assert!(html.contains("\\u003c/script\\u003e"), "body escaped in embedded JSON");
    let marker = "window.__DETAIL__ = ";
    let start = html.find(marker).unwrap() + marker.len();
    let end = html[start..].find(";</script>").unwrap() + start;
    let initial: serde_json::Value = serde_json::from_str(&html[start..end]).unwrap();
    assert!(
        initial["replies"].is_array(),
        "initial replies must be an array so renderReplies().join() works: {initial}"
    );
    assert_eq!(initial["replies"].as_array().unwrap().len(), 1);
    let patch = detail_html::detail_patch(&c, None);
    let value: serde_json::Value = serde_json::from_str(&patch).unwrap();
    assert_eq!(value["type"], "detail");
    assert_eq!(value["comment"]["replies"].as_array().unwrap().len(), 1);
}

#[test]
fn gutter_actions_cache_avoids_storage_on_same_document() {
    let mock = MockHost::install();
    let c = Comment {
        path: "src/a.rs".into(),
        line: 2,
        author: "alice".into(),
        body: "hi".into(),
        ..Comment::default()
    };
    let saved = SavedState {
        comments: serde_json::to_string(&[c]).ok(),
        ..SavedState::default()
    };
    openidea_plugin::host::storage::set(&state_key(), &serde_json::to_string(&saved).unwrap()).unwrap();
    let mut plugin = PrReviewLens::default();
    let doc = Document {
        path: "/project/src/a.rs".into(),
        language: "rust".into(),
        version: 1,
        text: String::new(),
    };
    let first = plugin.gutter_actions(&doc);
    assert!(!first.is_empty());
    openidea_plugin::host::storage::delete(&state_key()).unwrap();
    let second = plugin.gutter_actions(&doc);
    assert_eq!(first, second, "same document must reuse cached gutter actions without storage access");
    let _ = mock;
}

#[test]
fn parses_unified_diff_changed_lines() {
    let diff = concat!(
        "diff --git a/src/one.rs b/src/one.rs\n",
        "--- a/src/one.rs\n",
        "+++ b/src/one.rs\n",
        "@@ -1,4 +1,5 @@\n",
        " context\n",
        "-old\n",
        "+new\n",
        "+another\n",
        "@@ -20,2 +21,2 @@\n",
        "-removed\n",
        "+replacement\n",
    );
    let files = parse_unified_diff(diff);
    assert_eq!(files.get("src/one.rs"), Some(&vec![2, 3, 21]));
}

#[test]
fn parses_gitcode_files_patch_objects() {
    let json = serde_json::json!([{
      "filename":"a.rs",
      "patch":{
        "diff":concat!("@@ -1,1 +1,2 @@\n", " old\n", "+added\n"),
        "new_path":"a.rs","old_path":"a.rs"
      }
    }, {
      "filename":"gone.rs",
      "patch":{"diff":"@@ -1,1 +0,0 @@\n-old\n","new_path":"gone.rs","deleted_file":true}
    }, {"filename":"bin.rs","patch":null}]).to_string();
    let files = parse_gitcode_files(&json);
    assert_eq!(files.get("a.rs"), Some(&vec![2]));
    assert_eq!(files.get("gone.rs"), None);
}

#[test]
fn new_comment_payloads_match_each_host() {
    let gh: serde_json::Value =
        serde_json::from_str(&new_comment_payload(Host::GitHub, "abc123", "src/a.rs", 42, "  nit  ")).unwrap();
    assert_eq!(gh["body"], "  nit  ");
    assert_eq!(gh["commit_id"], "abc123");
    assert_eq!(gh["path"], "src/a.rs");
    assert_eq!(gh["line"], 42);
    assert_eq!(gh["side"], "RIGHT");
    assert!(gh.get("position").is_none());

    let gc: serde_json::Value =
        serde_json::from_str(&new_comment_payload(Host::GitCode, "ignored", "src/a.rs", 42, "nit")).unwrap();
    assert_eq!(gc["position"], 42);
    assert_eq!(gc["position_type"], "text");
    assert_eq!(gc["path"], "src/a.rs");
    assert!(gc.get("commit_id").is_none());
}

#[test]
fn parses_pr_head_sha() {
    assert_eq!(parse_head_sha(r#"{"head":{"sha":"abc123"}}"#).as_deref(), Some("abc123"));
    assert_eq!(parse_head_sha("{}"), None);
}

fn bearer_of(req: &openidea_plugin::HttpRequest) -> Option<&str> {
    req.headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .and_then(|(_, value)| value.strip_prefix("Bearer "))
}

#[test]
fn raw_keychain_tokens_are_sent_with_bearer_scheme() {
    // P2 regression: the host fills `{{secret:...}}` with the PAT verbatim;
    // without this prefix a raw PAT is rejected by both host APIs.
    let mock = MockHost::install().with_capabilities(&["secrets", "net:api.github.com", "net:api.gitcode.com"]);
    mock.set_secret(TOKEN_GH, "gh_pat");
    mock.set_secret(TOKEN_GITCODE, "gitcode_pat");
    mock.on_fetch(|_| {
        Ok(openidea_plugin::HttpResponse {
            status: 200,
            headers: Vec::new(),
            body: b"[]".to_vec(),
        })
    });
    let info = RemoteInfo {
        host: Host::GitHub,
        owner: "o".into(),
        repo: "r".into(),
        url_token: None,
    };
    api_get("https://api.github.com/repos/o/r/pulls/42/comments", None, &info).unwrap();
    assert_eq!(bearer_of(&mock.requests()[0]), Some("gh_pat"));

    let gc = RemoteInfo { host: Host::GitCode, ..info };
    api_get("https://api.gitcode.com/api/v5/repos/o/r/pulls/42/comments", None, &gc).unwrap();
    assert_eq!(bearer_of(&mock.requests()[1]), Some("gitcode_pat"));
}

#[test]
fn set_source_migrated_url_token_is_sent_with_bearer_scheme() {
    // P2 regression: set-source moves a URL token into the keychain and
    // clears url_token before reload; that reload must still authenticate.
    let mock = MockHost::install().with_capabilities(&[
        "storage",
        "secrets",
        "net:api.gitcode.com",
        "project.read",
        "vcs.read",
    ]);
    mock.declare_secret(TOKEN_GITCODE);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-42".into()),
        remotes: vec![("origin".into(), "https://gitcode.com/o/r.git".into())],
        ..Default::default()
    }]);
    mock.on_fetch(|req| {
        let auth = req
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.as_str())
            .unwrap_or("");
        if auth == "Bearer SYNTHETIC_TOKEN" {
            Ok(openidea_plugin::HttpResponse { status: 200, headers: Vec::new(), body: b"[]".to_vec() })
        } else {
            Ok(openidea_plugin::HttpResponse { status: 401, headers: Vec::new(), body: b"[]".to_vec() })
        }
    });
    mock.answer_next_prompt(Some(&["https://oauth2:SYNTHETIC_TOKEN@gitcode.com/o/r/pulls/42"]));

    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("set-source", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("Source set to"), "{result}");
    assert!(result.contains("Loaded 0 review comments"), "{result}");
    assert!(!result.contains("returned 401"), "{result}");
    let storage = mock.storage();
    let persisted = storage.get(&state_key()).unwrap();
    assert!(!persisted.contains("SYNTHETIC_TOKEN"), "token leaked into persisted state: {persisted}");
    assert!(mock.requests().iter().all(|req| bearer_of(req) == Some("SYNTHETIC_TOKEN")));
}

#[test]
fn non_json_comment_endpoint_is_reported() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), "https://github.com/o/r.git".into())],
        ..Default::default()
    }]);
    mock.on_fetch(|req| {
        if req.url.contains("/repos/o/r/pulls/7") && !req.url.contains("/comments") {
            return Ok(openidea_plugin::HttpResponse {
                status: 200, headers: Vec::new(), body: br#"{"head":{"sha":"abc"}}"#.to_vec(),
            });
        }
        if req.url.contains("/pulls/7/comments") {
            return Ok(openidea_plugin::HttpResponse {
                status: 200, headers: Vec::new(), body: b"<html>not json</html>".to_vec(),
            });
        }
        Ok(openidea_plugin::HttpResponse { status: 200, headers: Vec::new(), body: b"[]".to_vec() })
    });
    let mut plugin = PrReviewLens::default();
    let saved = SavedState {
        branch: Some("pr-7".into()),
        comments: Some(r#"[{"body":"SYNTHETIC_COMMENT"}]"#.into()),
        ..SavedState::default()
    };
    openidea_plugin::host::storage::set(&state_key(), &serde_json::to_string(&saved).unwrap()).unwrap();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("endpoint(s) failed") && result.contains("review comments"), "{result}");
    assert!(mock.notifications().iter().any(|n| n.body.contains("review comments")));

    // A failed authoritative fetch must not erase the previous cache.
    let storage = mock.storage();
    let persisted = storage.get(&state_key()).unwrap();
    assert!(persisted.contains("SYNTHETIC_COMMENT"), "cache was overwritten by failed fetch: {persisted}");
}

#[test]
fn detached_head_is_treated_as_branch_changed() {
    let mock = MockHost::install().with_capabilities(&["storage", "project.read", "vcs.read"]);
    let saved = SavedState {
        branch: Some("feature/x".into()),
        ..SavedState::default()
    };
    openidea_plugin::host::storage::set(&state_key(), &serde_json::to_string(&saved).unwrap()).unwrap();
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: None,
        ..Default::default()
    }]);
    assert!(branch_changed_since_cache());
    let _ = mock;
}

#[test]
fn list_layout_ignores_unknown_and_out_of_range_widths() {
    let mock = MockHost::install().with_capabilities(&["storage"]);
    save_layout(r#"{"order":["path","bogus","line"],"widths":{"path":5000,"line":80,"bogus":100}}"#);
    let storage = mock.storage();
    let stored = storage.get("columns.layout").unwrap();
    let value: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(value["order"], serde_json::json!(["path", "line"]));
    assert_eq!(value["widths"]["line"].as_f64(), Some(80.0));
    let loaded: serde_json::Value = serde_json::from_str(&load_layout()).unwrap();
    assert_eq!(loaded["order"], serde_json::json!(["path", "line"]));
    assert_eq!(loaded["widths"]["line"].as_f64(), Some(80.0));
}

#[test]
fn markdown_links_reject_attribute_breaking_urls() {
    let c = Comment {
        body: "[x](https://x/&quot; onmouseover=&quot;send(1))".into(),
        ..Comment::default()
    };
    let html = detail_html::detail_html(&c, false, false, false, false, false, "", None);
    let body_end = html.find("window.__DETAIL__").unwrap_or(html.len());
    let visible = &html[..body_end];
    let body_start = visible.find("<p>").unwrap_or(visible.len());
    let body_slice = &visible[body_start..];
    assert!(!body_slice.contains("<a "), "unsafe link must not render as a link: {body_slice}");
}

#[test]
fn markdown_links_keep_query_strings() {
    let c = Comment {
        body: "[docs](https://example.com/a?b=1&c=2)".into(),
        ..Comment::default()
    };
    let html = detail_html::detail_html(&c, false, false, false, false, false, "", None);
    assert!(html.contains("href=\"https://example.com/a?b=1&amp;amp;c=2\""), "query string lost: {html}");

    let bad = Comment {
        body: "[x](https://x/&quot; onmouseover=&quot;send(1))".into(),
        ..Comment::default()
    };
    let bad_html = detail_html::detail_html(&bad, false, false, false, false, false, "", None);
    let body_end = bad_html.find("window.__DETAIL__").unwrap_or(bad_html.len());
    let visible = &bad_html[..body_end];
    let body_start = visible.find("<p>").unwrap_or(visible.len());
    let body_slice = &visible[body_start..];
    assert!(!body_slice.contains("<a "), "unsafe link must not render as a link: {body_slice}");
}

#[test]
fn parses_branch_forms() {
    assert_eq!(pr_from_branch("pr-123"), Some(123));
    assert_eq!(pr_from_branch("pull/456"), Some(456));
    assert_eq!(pr_from_branch("refs/pull/789/head"), Some(789));
    assert_eq!(pr_from_branch("pr/12-fix-login"), Some(12));
    assert_eq!(pr_from_branch("main"), None);
}

#[test]
fn matches_relative_comment_paths_to_absolute_doc_paths() {
    assert!(same_file("pyproject.toml", "B:/Program/Project/Ascend/torchtitan-ascend/pyproject.toml"));
    assert!(same_file("docs/features/mxfp8.md", "B:\\repo\\docs\\features\\mxfp8.md"));
    assert!(!same_file("pyproject.toml", "B:/repo/other.toml"));
}

#[test]
fn parses_remotes() {
    let gh = remote_info("git@github.com:l0ng-ai/openidea.git").unwrap();
    assert_eq!(
        (gh.host, gh.owner.as_str(), gh.repo.as_str(), gh.url_token.is_none()),
        (Host::GitHub, "l0ng-ai", "openidea", true)
    );
    let gc = remote_info("https://oauth2:SECRET@gitcode.com/cann/cann-ops.git").unwrap();
    assert_eq!((gc.host, gc.owner.as_str(), gc.repo.as_str()), (Host::GitCode, "cann", "cann-ops"));
    assert_eq!(gc.url_token.as_deref(), Some("SECRET"));
    let gc2 = remote_info("git@gitcode.com:Muuyo/repo.git").unwrap();
    assert_eq!((gc2.host, gc2.owner.as_str(), gc2.repo.as_str()), (Host::GitCode, "Muuyo", "repo"));
    assert!(remote_info("https://gitlab.com/a/b.git").is_none());
}

#[test]
fn cached_decorations_match_absolute_event_paths() {
    // P2 regression: FileOpened/EditorFocused pass an absolute editor path,
    // cached comments carry a repo-relative path. `decorations` must use
    // `same_file` so the annotation set never silently drops to zero.
    let comments = vec![Comment {
        path: "src/a.rs".into(),
        line: 2,
        author: "alice".into(),
        body: "hi".into(),
        ..Comment::default()
    }];
    assert_eq!(decorations(&comments, "/project/src/a.rs", 200).len(), 1);
    assert_eq!(decorations(&comments, "src/a.rs", 200).len(), 1);
    assert_eq!(decorations(&comments, "/project/src/b.rs", 200).len(), 0);
}

#[test]
fn parses_source_urls() {
    let (gh, pr) = parse_source_url("https://github.com/l0ng-ai/openidea/pull/8153").unwrap();
    assert_eq!(
        (gh.host, gh.owner.as_str(), gh.repo.as_str(), pr),
        (Host::GitHub, "l0ng-ai", "openidea", Some(8153))
    );

    let (gc, pr) = parse_source_url("https://gitcode.com/cann/cann-ops/pulls/42").unwrap();
    assert_eq!((gc.host, gc.owner.as_str(), gc.repo.as_str(), pr), (Host::GitCode, "cann", "cann-ops", Some(42)));

    let (gc, pr) = parse_source_url("https://oauth2:SECRET@gitcode.com/cann/ops.git").unwrap();
    assert_eq!(
        (gc.host, gc.owner.as_str(), gc.repo.as_str(), gc.url_token.as_deref(), pr),
        (Host::GitCode, "cann", "ops", Some("SECRET"), None)
    );

    assert!(parse_source_url("not a url").is_none());
}

#[test]
fn gitcode_list_hint_avoids_detail_lookup() {
    // Some GitCode deployments include diff_file/diff_position directly in
    // the list. In that case path/line are resolved without an N+1 request.
    let json = r#"[
      {"id":1,"body":"fix","user":{"login":"alice"},"comment_type":"diff_comment",
       "diff_file":"src/a.rs","diff_position":{"start_new_line":12},
       "discussion_id":"d1"},
      {"id":2,"body":"other","user":{"login":"bob"},"comment_type":"diff_comment",
       "discussion_id":"d2"}
    ]"#;
    let cs = parse_gitcode_comments(json);
    assert_eq!(cs[0].path, "src/a.rs");
    assert_eq!(cs[0].line, 12);
    assert!(gitcode_comment_id(&cs[0]).is_none());
    assert!(cs[1].path.is_empty());
    assert_eq!(gitcode_comment_id(&cs[1]), Some(2));
}

#[test]
fn parses_gitcode_comments_and_detail() {
    // Real GitCode list: no diff_file, only id/body/user/position.
    let json = r#"[
      {"id":206066722,"body":"fix this","user":{"login":"alice"},"comment_type":"diff_comment",
       "diff_position":{"start_new_line":12,"end_new_line":12},"is_outdated":false},
      {"id":2,"body":"general note","user":{"login":"bob"},"comment_type":"pr_comment"},
      {"id":3,"body":"stale","user":{"login":"carol"},"comment_type":"diff_comment",
       "diff_position":{"start_new_line":7},"is_outdated":true}
    ]"#;
    let cs = parse_gitcode_comments(json);
    assert_eq!(cs.len(), 3, "both diff_comment and pr_comment are kept");
    assert_eq!(gitcode_comment_id(&cs[0]), Some(206066722));
    assert_eq!(cs[0].author, "alice");
    assert!(cs[0].path.is_empty(), "path comes from the detail endpoint");
    assert!(cs[1].is_general, "pr_comment becomes a general comment");
    assert_eq!(cs[1].body, "general note");

    // Real detail response: position.new_path / new_line / is_outdated.
    let detail = r#"{"id":206066722,"comment_type":"DiffNote","is_outdated":true,
      "position":{"new_path":"docs/features/mxfp8.md","old_path":"docs/features/mxfp8.md",
      "new_line":10,"position_type":"text"}}"#;
    let full = cs[0].clone().from_gitcode_detail(detail, "Ascend", "torchtitan-ascend", 345).unwrap();
    assert_eq!(full.path, "docs/features/mxfp8.md");
    assert_eq!(full.line, 10);
    assert!(full.outdated);
    assert!(full.html_url.starts_with("https://gitcode.com/Ascend/torchtitan-ascend/pull/345/diffs#discussion_"));
}

#[test]
fn parses_github_comments() {
    let json = r#"[
      {"path":"src/a.rs","line":12,"user":{"login":"alice"},"body":"  fix this  ","html_url":"https://github.com/o/r/pull/1#discussion_r1","outdated":false},
      {"path":"src/b.rs","original_line":7,"user":{"login":"bob"},"body":"old","html_url":"","outdated":true},
      {"path":"src/c.rs","line":null,"user":{},"body":"no line"}
    ]"#;
    let cs = parse_comments(json);
    assert_eq!(cs.len(), 2);
    assert_eq!((cs[0].path.as_str(), cs[0].line, cs[0].author.as_str()), ("src/a.rs", 12, "alice"));
    assert_eq!(cs[1].line, 7);
    assert!(cs[1].outdated);
}

#[test]
fn groups_github_replies_across_pages() {
    let page1 = r#"[{"id":1,"path":"src/a.rs","line":12,"user":{"login":"alice"},"body":"review"}]"#;
    let page2 = r#"[{"id":2,"in_reply_to_id":1,"path":null,"line":null,"user":{"login":"bob"},"body":"fixed later"}]"#;
    let cs = parse_comments_pages(&[page1.to_owned(), page2.to_owned()]);
    assert_eq!(cs.len(), 1, "reply must not become a standalone row");
    assert_eq!(cs[0].comment_id, 1);
    assert_eq!(cs[0].replies.len(), 1, "cross-page reply must be attached to its parent");
    assert_eq!(cs[0].replies[0].body, "fixed later");
}

#[test]
fn groups_github_replies_under_their_parent() {
    let json = r#"[
      {"id":1,"path":"src/a.rs","line":12,"user":{"login":"alice"},"body":"review","html_url":"u1"},
      {"id":2,"in_reply_to_id":1,"path":null,"line":null,"user":{"login":"bob"},"body":"fixed"}
    ]"#;
    let cs = parse_comments(json);
    assert_eq!(cs.len(), 1, "a reply is not a standalone row");
    assert_eq!(cs[0].comment_id, 1);
    assert_eq!(cs[0].replies.len(), 1);
    assert_eq!(cs[0].replies[0].author, "bob");
    assert_eq!(cs[0].replies[0].body, "fixed");
}

#[test]
fn renders_markdown_hover_and_line_end_label() {
    let c = Comment {
        path: "src/a.rs".into(),
        line: 12,
        author: "alice".into(),
        body: "fix this".into(),
        html_url: "https://github.com/o/r/pull/1#d".into(),
        outdated: false,
        resolved: false,
        ..Default::default()
    };
    let d = decorations(std::slice::from_ref(&c), "src/a.rs", 200);
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].range, Range::new(Position::new(11, 0), Position::new(11, 0)));
    assert!(d[0].after.as_deref().unwrap().contains("alice"));
    let h = d[0].markdown_hover.as_deref().unwrap();
    assert!(h.contains("**alice**"));
    assert!(h.contains("[View comment]"));
}

#[test]
fn groups_multiple_comments_on_one_line() {
    let cs = vec![
        Comment {
            path: "a.rs".into(),
            line: 3,
            author: "a".into(),
            body: "x".into(),
            html_url: "".into(),
            outdated: false,
            resolved: false,
            ..Default::default()
        },
        Comment {
            path: "a.rs".into(),
            line: 3,
            author: "b".into(),
            body: "y".into(),
            html_url: "".into(),
            outdated: false,
            resolved: false,
            ..Default::default()
        },
    ];
    let d = decorations(&cs, "a.rs", 200);
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].after.as_deref().unwrap(), "  💬 @a, @b · 2 comments");
}
