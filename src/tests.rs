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

/// Shared GitCode reload fixture: branch `pr-7` on gitcode.com/o/r, a stub
/// PR head, the v5 comment list `comments_json`, and v4 discussions served
/// by `discussions(url)`.
fn gitcode_reload_mock(
    comments_json: &'static str,
    discussions: impl Fn(&str) -> String + 'static,
) -> MockHost {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), "https://gitcode.com/o/r.git".into())],
        ..Default::default()
    }]);
    mock.on_fetch(move |req| {
        if req.url.ends_with("/pulls/7") {
            json_ok(r#"{"head":{"sha":"abc"}}"#)
        } else if req.url.ends_with("/pulls/7/files") {
            json_ok("[]")
        } else if req.url.contains("/pulls/7/comments") {
            json_ok(comments_json)
        } else if req.url.ends_with("/user") {
            json_ok(r#"{"login":"me"}"#)
        } else if req.url.contains("/merge_requests/7/discussions") {
            json_ok(&discussions(&req.url))
        } else {
            json_ok("[]")
        }
    });
    mock
}

/// One GitCode v4 discussions page: `fillers` synthetic system discussions
/// plus the real comment discussions; GitCode pages at 100 items.
fn discussions_page(
    fillers: usize,
    real: Vec<serde_json::Value>,
    cursor: Option<(u64, u64)>,
) -> String {
    let mut data: Vec<serde_json::Value> = (0..fillers)
        .map(|i| serde_json::json!({"id": 1000 + i, "notes": []}))
        .collect();
    data.extend(real);
    let mut root = serde_json::json!({"data": data});
    if let Some((end_id, end_system_id)) = cursor {
        root["end_id"] = serde_json::json!(end_id);
        root["end_system_id"] = serde_json::json!(end_system_id);
    }
    root.to_string()
}

/// A GitCode v4 discussion with human notes (parent + replies).
fn discussion(disc_id: &str, notes: &[(u64, &str, &str)]) -> serde_json::Value {
    serde_json::json!({
        "id": disc_id,
        "notes": notes.iter().map(|(id, author, body)| serde_json::json!({
            "id": id, "system": false, "author": {"username": author}, "body": body
        })).collect::<Vec<_>>()
    })
}

const GITCODE_TWO_COMMENTS: &str = concat!(
    r#"[{"id":11,"body":"parent a","comment_type":"diff_comment","discussion_id":"disc-a","#,
    r#""diff_file":"src/a.rs","diff_position":{"start_new_line":3},"user":{"login":"alice"}},"#,
    r#"{"id":21,"body":"parent b","comment_type":"diff_comment","discussion_id":"disc-b","#,
    r#""diff_file":"src/b.rs","diff_position":{"start_new_line":5},"user":{"login":"carol"}}]"#
);

const GITCODE_THREE_COMMENTS: &str = concat!(
    r#"[{"id":11,"body":"parent a","comment_type":"diff_comment","discussion_id":"disc-a","#,
    r#""diff_file":"src/a.rs","diff_position":{"start_new_line":3},"user":{"login":"alice"}},"#,
    r#"{"id":21,"body":"parent b","comment_type":"diff_comment","discussion_id":"disc-b","#,
    r#""diff_file":"src/b.rs","diff_position":{"start_new_line":5},"user":{"login":"carol"}},"#,
    r#"{"id":31,"body":"parent c","comment_type":"diff_comment","discussion_id":"disc-c","#,
    r#""diff_file":"src/c.rs","diff_position":{"start_new_line":7},"user":{"login":"erin"}}]"#
);

#[test]
fn gitcode_reload_fetches_replies_by_default_with_cursor_paging() {
    // Page 1 holds 100 discussions; the second thread is only reachable via
    // the end_id/end_system_id cursor (GitCode ignores `page`). The short
    // second page ends paging even though comment 31's thread is absent.
    let page1 = discussions_page(
        99,
        vec![serde_json::json!({
            "id": "disc-a",
            "notes": [
                {"id": 11, "system": false, "author": {"username": "alice"}, "body": "parent a"},
                {"id": 12, "system": true, "author": {"username": "bot"}, "body": "changed this line"},
                {"id": 13, "system": false, "author": {"username": "bob"}, "body": "reply a"}
            ]
        })],
        Some((1099, 1098)),
    );
    let page2 = discussions_page(
        0,
        vec![discussion("disc-b", &[(21, "carol", "parent b"), (22, "dave", "reply b")])],
        Some((2000, 1999)),
    );
    let mock = gitcode_reload_mock(GITCODE_THREE_COMMENTS, move |url| {
        if url.contains("end_id=1099&end_system_id=1098") {
            page2.clone()
        } else {
            page1.clone()
        }
    });

    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("Loaded 3 review comments"), "{result}");
    assert!(result.contains("+ 2 reply threads"), "{result}");

    let saved: SavedState =
        serde_json::from_str(&openidea_plugin::host::storage::get(&state_key()).unwrap().unwrap()).unwrap();
    let comments: Vec<Comment> = serde_json::from_str(saved.comments.as_deref().unwrap()).unwrap();
    let a = comments.iter().find(|c| c.comment_id == 11).unwrap();
    assert_eq!(a.replies.len(), 1, "system notes are skipped, human replies kept: {:?}", a.replies);
    assert_eq!((a.replies[0].author.as_str(), a.replies[0].body.as_str()), ("bob", "reply a"));
    let b = comments.iter().find(|c| c.comment_id == 21).unwrap();
    assert_eq!(b.replies.len(), 1, "the second page's thread must be found through the cursor");
    assert_eq!(b.replies[0].body, "reply b");
    let c = comments.iter().find(|c| c.comment_id == 31).unwrap();
    assert!(c.replies.is_empty(), "a thread beyond the short page must not be fabricated");

    let disc_urls: Vec<String> = mock
        .requests()
        .into_iter()
        .map(|r| r.url)
        .filter(|u| u.contains("/merge_requests/7/discussions"))
        .collect();
    assert_eq!(
        disc_urls,
        vec![
            "https://api.gitcode.com/api/v4/projects/o%2Fr/merge_requests/7/discussions?per_page=100",
            "https://api.gitcode.com/api/v4/projects/o%2Fr/merge_requests/7/discussions?per_page=100&end_id=1099&end_system_id=1098",
        ],
        "cursor paging must use the v4 encoded-project route and stop after the short page"
    );
}

#[test]
fn gitcode_replies_stops_when_all_parents_are_found() {
    let page1 = discussions_page(
        98,
        vec![
            discussion("disc-a", &[(11, "alice", "parent a"), (13, "bob", "reply a")]),
            discussion("disc-b", &[(21, "carol", "parent b"), (22, "dave", "reply b")]),
        ],
        Some((1099, 1098)),
    );
    let mock = gitcode_reload_mock(GITCODE_TWO_COMMENTS, move |_| page1.clone());
    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("+ 2 reply threads"), "{result}");
    let disc_urls: Vec<String> = mock
        .requests()
        .into_iter()
        .map(|r| r.url)
        .filter(|u| u.contains("/merge_requests/7/discussions"))
        .collect();
    assert_eq!(disc_urls.len(), 1, "once every parent is visited the cursor must not be followed: {disc_urls:?}");
}

#[test]
fn gitcode_replies_stops_on_a_repeated_page() {
    // A server that ignores the cursor returns the same 100-discussion page
    // again. The repeated ids must stop paging instead of burning 10 requests.
    let page1 = discussions_page(
        99,
        vec![discussion("disc-a", &[(11, "alice", "parent a"), (13, "bob", "reply a")])],
        Some((1099, 1098)),
    );
    let page2 = discussions_page(
        99,
        vec![discussion("disc-a", &[(11, "alice", "parent a"), (13, "bob", "reply a")])],
        Some((2000, 1999)),
    );
    let mock = gitcode_reload_mock(GITCODE_TWO_COMMENTS, move |url| {
        if url.contains("end_id=1099&end_system_id=1098") {
            page2.clone()
        } else {
            page1.clone()
        }
    });
    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("+ 1 reply threads"), "{result}");
    let disc_urls: Vec<String> = mock
        .requests()
        .into_iter()
        .map(|r| r.url)
        .filter(|u| u.contains("/merge_requests/7/discussions"))
        .collect();
    assert_eq!(disc_urls.len(), 2, "the repeated page must stop paging: {disc_urls:?}");
    let saved: SavedState =
        serde_json::from_str(&openidea_plugin::host::storage::get(&state_key()).unwrap().unwrap()).unwrap();
    let comments: Vec<Comment> = serde_json::from_str(saved.comments.as_deref().unwrap()).unwrap();
    let b = comments.iter().find(|c| c.comment_id == 21).unwrap();
    assert!(b.replies.is_empty(), "an unvisited thread must not be invented from a repeated page");
}

#[test]
fn gitcode_replies_stops_when_a_full_page_has_no_cursor() {
    // Bare-array responses carry no cursor; after a full page there is no way
    // to request page 2, so the loop must stop instead of re-fetching page 1.
    let mut items: Vec<serde_json::Value> = (0..99)
        .map(|i| serde_json::json!({"id": 1000 + i, "notes": []}))
        .collect();
    items.push(discussion("disc-a", &[(11, "alice", "parent a"), (13, "bob", "reply a")]));
    let bare = serde_json::Value::Array(items).to_string();
    let mock = gitcode_reload_mock(GITCODE_TWO_COMMENTS, move |_| bare.clone());
    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("+ 1 reply threads"), "{result}");
    let disc_urls: Vec<String> = mock
        .requests()
        .into_iter()
        .map(|r| r.url)
        .filter(|u| u.contains("/merge_requests/7/discussions"))
        .collect();
    assert_eq!(disc_urls.len(), 1, "a cursor-less page cannot be followed: {disc_urls:?}");
}

/// Saved GitCode state with one cached reply on comment 11, so reload tests
/// can prove the cached thread is carried over or replaced correctly.
fn seed_cached_reply_state() {
    let cached = Comment {
        path: "src/a.rs".into(),
        line: 3,
        author: "alice".into(),
        body: "parent a".into(),
        comment_id: 11,
        discussion_id: "disc-a".into(),
        replies: vec![Reply { author: "bob".into(), body: "cached reply".into(), note_id: 13 }],
        ..Comment::default()
    };
    let saved = SavedState {
        pr: Some(7),
        branch: Some("pr-7".into()),
        comments: serde_json::to_string(&[cached]).ok(),
        source: Some(RemoteInfo { host: Host::GitCode, owner: "o".into(), repo: "r".into(), url_token: None }),
        ..SavedState::default()
    };
    openidea_plugin::host::storage::set(&state_key(), &serde_json::to_string(&saved).unwrap()).unwrap();
}

#[test]
fn gitcode_reload_respects_disabled_reply_refresh() {
    let fresh = discussions_page(
        0,
        vec![discussion("disc-a", &[(11, "alice", "parent a"), (13, "bob", "fresh reply")])],
        Some((1, 1)),
    );
    let mock = gitcode_reload_mock(GITCODE_TWO_COMMENTS, move |_| fresh.clone());
    mock.set_setting("refreshRepliesOnReload", "false");
    seed_cached_reply_state();

    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("replies cached"), "{result}");
    assert!(
        mock.requests().iter().all(|r| !r.url.contains("/discussions")),
        "refreshRepliesOnReload=false must skip the v4 discussions fetch"
    );
    let saved: SavedState =
        serde_json::from_str(&openidea_plugin::host::storage::get(&state_key()).unwrap().unwrap()).unwrap();
    let cs: Vec<Comment> = serde_json::from_str(saved.comments.as_deref().unwrap()).unwrap();
    let c = cs.iter().find(|c| c.comment_id == 11).unwrap();
    assert_eq!(c.replies.len(), 1, "cached replies must survive a disabled-refresh reload");
    assert_eq!(c.replies[0].body, "cached reply", "the skipped refresh must not fetch fresh replies");
}

#[test]
fn gitcode_reload_keeps_cached_replies_when_reply_page_is_malformed() {
    let mock = gitcode_reload_mock(GITCODE_TWO_COMMENTS, |_| r#"{"error_msg":"nope"}"#.to_owned());
    seed_cached_reply_state();

    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("replies not refreshed"), "{result}");
    assert!(
        mock.notifications().iter().any(|n| n.body.contains("Reply refresh")),
        "a malformed reply page must be reported: {:?}",
        mock.notifications()
    );
    let saved: SavedState =
        serde_json::from_str(&openidea_plugin::host::storage::get(&state_key()).unwrap().unwrap()).unwrap();
    let cs: Vec<Comment> = serde_json::from_str(saved.comments.as_deref().unwrap()).unwrap();
    let c = cs.iter().find(|c| c.comment_id == 11).unwrap();
    assert_eq!(c.replies.len(), 1, "a failed reply refresh must keep the cached thread");
    assert_eq!(c.replies[0].body, "cached reply");
}

/// Saved GitCode state with one reply-less comment plus a v4 discussions mock
/// that answers with one human reply. Shared by the load-replies tests.
fn load_replies_mock() -> MockHost {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    let comment = Comment {
        path: "src/a.rs".into(),
        line: 3,
        author: "alice".into(),
        body: "parent".into(),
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
    mock.on_fetch(|req| {
        if req.url.contains("/merge_requests/7/discussions") {
            json_ok(concat!(
                r#"{"end_id":43,"end_system_id":42,"data":[{"id":"disc-1","notes":["#,
                r#"{"id":42,"system":false,"author":{"username":"alice"},"body":"parent"},"#,
                r#"{"id":43,"system":false,"author":{"username":"bob"},"body":"the reply"}"#,
                r#"]}]}"#
            ))
        } else if req.url.ends_with("/user") {
            json_ok(r#"{"login":"alice"}"#)
        } else {
            json_ok("[]")
        }
    });
    mock
}

#[test]
fn load_replies_command_patches_open_detail_view() {
    let mock = load_replies_mock();
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    // Open the detail frame first; the command must patch it in place.
    plugin.handle("comments", ViewEvent::Message(r#"{"type":"open","text":"42"}"#.into()), &inv).unwrap();
    let before = mock.view_messages().len();
    let result = plugin.run_command("load-replies", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded replies for 1 comment(s)"), "{result}");

    let disc_urls: Vec<String> = mock
        .requests()
        .iter()
        .map(|r| r.url.clone())
        .filter(|u| u.contains("/discussions"))
        .collect();
    assert_eq!(
        disc_urls,
        vec!["https://api.gitcode.com/api/v4/projects/o%2Fr/merge_requests/7/discussions?per_page=100"],
        "load-replies must call the v4 encoded-project discussions route"
    );

    let msgs = mock.view_messages();
    let patches: Vec<(&str, &str)> = msgs[before..].iter().map(|(v, m)| (v.as_str(), m.as_str())).collect();
    assert!(patches.iter().all(|(v, _)| *v == "comments"), "{patches:?}");
    assert!(
        patches.iter().any(|(_, m)| m.contains("\"type\":\"detail\"") && m.contains("the reply")),
        "the open detail frame must receive the loaded reply cards: {patches:?}"
    );
    assert!(
        patches.iter().any(|(_, m)| m.contains("\"type\":\"list-comments\"") && m.contains("the reply")),
        "the list patch must carry the updated reply payload: {patches:?}"
    );
    let saved: SavedState =
        serde_json::from_str(&openidea_plugin::host::storage::get(&state_key()).unwrap().unwrap()).unwrap();
    let cs: Vec<Comment> = serde_json::from_str(saved.comments.as_deref().unwrap()).unwrap();
    assert_eq!(cs[0].replies.len(), 1);
    assert_eq!((cs[0].replies[0].author.as_str(), cs[0].replies[0].body.as_str()), ("bob", "the reply"));
}

#[test]
fn load_replies_command_patches_list_without_open_detail() {
    let mock = load_replies_mock();
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    let result = plugin.run_command("load-replies", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded replies for 1 comment(s)"), "{result}");

    let msgs = mock.view_messages();
    assert!(
        msgs.iter().any(|(v, m)| v == "comments"
            && m.contains("\"type\":\"list-comments\"")
            && m.contains("the reply")),
        "a list-only invocation must still patch the list: {msgs:?}"
    );
    assert!(
        !msgs.iter().any(|(_, m)| m.contains("\"type\":\"detail\"")),
        "no detail patch when no detail is open: {msgs:?}"
    );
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
fn github_pages_with_trailing_empty_page_keep_all_comments() {
    // A PR with exactly 100 inline comments fetches a trailing empty page.
    // Splicing raw page text produced `[{...},]`, an invalid document that
    // silently dropped every inline comment.
    let page1 = r#"[{"id":1,"path":"src/a.rs","line":12,"user":{"login":"alice"},"body":"review"}]"#;
    let cs = parse_comments_pages(&[page1.to_owned(), "[]".to_owned()]);
    assert_eq!(cs.len(), 1, "trailing empty page must not drop the comments");
    assert_eq!(cs[0].comment_id, 1);
    // A malformed page contributes nothing instead of corrupting the merge.
    let cs = parse_comments_pages(&[page1.to_owned(), "not json".to_owned()]);
    assert_eq!(cs.len(), 1, "malformed page must not drop the valid pages");
}

#[test]
fn parses_unified_diff_content_lines_that_look_like_headers() {
    // Inside a hunk `+++ ...` is an added line whose content starts with
    // "++ ", not a file header. Only the hunk line counts end the hunk.
    let diff = concat!(
        "diff --git a/src/a.rs b/src/a.rs\n",
        "--- a/src/a.rs\n",
        "+++ b/src/a.rs\n",
        "@@ -1,2 +1,3 @@\n",
        " keep\n",
        "+++ not a header\n",
        "+after\n",
    );
    let files = parse_unified_diff(diff);
    assert_eq!(files.get("src/a.rs"), Some(&vec![2, 3]));
}

#[test]
fn parses_unified_diff_quoted_paths() {
    let diff = concat!(
        "diff --git \"a/dir/my file.txt\" \"b/dir/my file.txt\"\n",
        "--- \"a/dir/my file.txt\"\n",
        "+++ \"b/dir/my file.txt\"\n",
        "@@ -1 +1 @@\n",
        "-old\n",
        "+new\n",
    );
    let files = parse_unified_diff(diff);
    assert_eq!(files.get("dir/my file.txt"), Some(&vec![1]));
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
fn parses_gitcode_discussions_page_cursor() {
    // Real GitCode v4 shape: `data` plus the end_id/end_system_id cursor used
    // to request the next page (the `page` query parameter is ignored).
    let page = r#"{"end_id":120,"end_system_id":119,"data":[{"id":"disc-a","notes":[]}]}"#;
    let (discussions, cursor) = parse_gitcode_discussions_page(page).unwrap();
    assert_eq!(discussions.len(), 1);
    assert_eq!(cursor, Some((120, 119)));
    // Some deployments return a bare array; no cursor means a single page.
    let bare = r#"[{"id":"disc-a","notes":[]}]"#;
    let (discussions, cursor) = parse_gitcode_discussions_page(bare).unwrap();
    assert_eq!(discussions.len(), 1);
    assert_eq!(cursor, None);
    // An error payload is not a discussions page.
    assert!(parse_gitcode_discussions_page(r#"{"error_msg":"nope"}"#).is_none());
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

#[test]
fn parses_ssh_and_scheme_remotes() {
    // The host strips credentials from remotes, so ssh:// URLs arrive without
    // the `git@` userinfo; both forms must parse, and SSH user names must
    // never become API tokens.
    for url in [
        "ssh://git@ssh.github.com:443/muutot/openidea.git",
        "ssh://ssh.github.com:443/muutot/openidea.git",
        "git+ssh://git@github.com/muutot/openidea.git",
        "ssh://git@github.com:22/muutot/openidea.git",
        "git@ssh.github.com:muutot/openidea.git",
    ] {
        let info = remote_info(url).unwrap_or_else(|| panic!("remote not parsed: {url}"));
        assert_eq!(
            (info.host, info.owner.as_str(), info.repo.as_str()),
            (Host::GitHub, "muutot", "openidea"),
            "{url}"
        );
        assert!(info.url_token.is_none(), "SSH userinfo must not become a token: {url}");
    }
    let gc = remote_info("ssh://git@gitcode.com/cann/ops.git").unwrap();
    assert_eq!(
        (gc.host, gc.owner.as_str(), gc.repo.as_str(), gc.url_token.is_none()),
        (Host::GitCode, "cann", "ops", true)
    );
    let gh = remote_info("https://github.com/l0ng-ai/openidea.git/").unwrap();
    assert_eq!((gh.host, gh.owner.as_str(), gh.repo.as_str()), (Host::GitHub, "l0ng-ai", "openidea"));
    let gh_query = remote_info("https://github.com/l0ng-ai/openidea?tab=readme").unwrap();
    assert_eq!((gh_query.owner.as_str(), gh_query.repo.as_str()), ("l0ng-ai", "openidea"));
    // Host and credential come from the same last-`@` boundary.
    let multi_at = remote_info("https://oauth2:ab@cd@github.com/l0ng-ai/openidea.git").unwrap();
    assert_eq!(
        (multi_at.host, multi_at.owner.as_str(), multi_at.url_token.as_deref()),
        (Host::GitHub, "l0ng-ai", Some("ab@cd"))
    );
    assert_eq!(owner_repo("https://github.com/o/r.git/"), Some(("o".into(), "r".into())));
    assert_eq!(owner_repo("ssh://git@github.com/o/r.git"), Some(("o".into(), "r".into())));
    assert!(remote_info("ssh://git@gitlab.com/a/b.git").is_none());
    assert!(remote_info("https://github.com/only-owner").is_none());

    let (gh, pr) = parse_source_url("ssh://git@github.com/l0ng-ai/openidea/pull/8153?w=1").unwrap();
    assert_eq!(
        (gh.host, gh.owner.as_str(), gh.repo.as_str(), gh.url_token.is_none(), pr),
        (Host::GitHub, "l0ng-ai", "openidea", true, Some(8153))
    );
}

#[test]
fn head_owner_candidates_prioritizes_tracking_and_fork_remotes() {
    let info = RemoteInfo {
        host: Host::GitHub,
        owner: "l0ng-ai".into(),
        repo: "openidea".into(),
        url_token: None,
    };
    let remotes = vec![
        ("muutot".to_string(), "ssh://ssh.github.com:443/muutot/openidea.git".to_string()),
        ("muutot-https".to_string(), "https://github.com/muutot/openidea.git".to_string()),
        ("origin".to_string(), "https://github.com/l0ng-ai/openidea".to_string()),
        ("upstream-ssh".to_string(), "ssh://ssh.github.com:443/l0ng-ai/openidea.git".to_string()),
    ];
    assert_eq!(
        head_owner_candidates(&info, Some("muutot/feat/native-input-method-switching"), &remotes),
        vec!["muutot", "l0ng-ai"]
    );
    // Without a tracking upstream: origin/base owner first, then fork remotes.
    assert_eq!(head_owner_candidates(&info, None, &remotes), vec!["l0ng-ai", "muutot"]);
    // A pinned base source on a fork checkout still tries origin's fork owner first.
    let fork_origin = vec![("origin".to_string(), "https://github.com/muutot/openidea.git".to_string())];
    assert_eq!(head_owner_candidates(&info, None, &fork_origin), vec!["muutot", "l0ng-ai"]);
    // Remote names can contain '/': match the longest prefix; other hosts are skipped.
    let slashed = vec![
        ("my".to_string(), "https://github.com/wrong/openidea.git".to_string()),
        ("my/fork".to_string(), "https://github.com/me/openidea.git".to_string()),
        ("gc".to_string(), "https://gitcode.com/other/openidea.git".to_string()),
    ];
    assert_eq!(
        head_owner_candidates(&info, Some("my/fork/feat/x"), &slashed),
        vec!["me", "l0ng-ai", "wrong"]
    );
    // A longer wrong-host remote name must not mask the same-host tracking remote.
    let mixed_host = vec![
        ("my".to_string(), "https://github.com/me/openidea.git".to_string()),
        ("my/fork".to_string(), "https://gitcode.com/other/openidea.git".to_string()),
    ];
    assert_eq!(
        head_owner_candidates(&info, Some("my/fork/feat/x"), &mixed_host),
        vec!["me", "l0ng-ai"]
    );
}

#[test]
fn encode_query_value_escapes_branch_and_owner_values() {
    assert_eq!(
        encode_query_value("muutot:feat/native-input-method-switching"),
        "muutot%3Afeat%2Fnative-input-method-switching"
    );
    assert_eq!(encode_query_value("fix/#42 & 100%"), "fix%2F%2342%20%26%20100%25");
    assert_eq!(encode_query_value("AZaz09-._~"), "AZaz09-._~");
    assert_eq!(encode_query_value("feat/中文"), "feat%2F%E4%B8%AD%E6%96%87");
}

#[test]
fn pick_pr_number_matches_branch_and_prefers_open() {
    let pulls = vec![
        serde_json::json!({"number": 30, "state": "closed", "head": {"ref": "feat/x", "repo": null}}),
        serde_json::json!({"number": 20, "state": "open", "head": {"ref": "feat/x"}}),
        serde_json::json!({"number": 25, "state": "open", "head": {"ref": "feat/x"}}),
        serde_json::json!({"number": 99, "state": "open", "head": {"ref": "FEAT/X"}}),
        serde_json::json!({"number": 98, "state": "open", "head": {"ref": "other"}}),
        serde_json::json!({"state": "open", "head": {"ref": "feat/x"}}),
        serde_json::json!({"number": 97, "state": "open"}),
    ];
    assert_eq!(pick_pr_number(&pulls, "feat/x"), Some(25));
    // A closed PR whose fork was deleted (head.repo == null) still resolves
    // when there is no open PR for the branch.
    let closed_only = vec![
        serde_json::json!({"number": 30, "state": "closed", "head": {"ref": "feat/x", "repo": null}}),
        serde_json::json!({"number": 31, "state": "closed", "head": {"ref": "other"}}),
    ];
    assert_eq!(pick_pr_number(&closed_only, "feat/x"), Some(30));
    assert_eq!(pick_pr_number(&pulls, ""), None);
    assert_eq!(pick_pr_number(&pulls, "missing"), None);
}

fn fork_workspace_repo() -> openidea_plugin::RepositoryInfo {
    openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("feat/native-input-method-switching".into()),
        upstream: Some("muutot/feat/native-input-method-switching".into()),
        remotes: vec![
            ("muutot".into(), "ssh://ssh.github.com:443/muutot/openidea.git".into()),
            ("muutot-https".into(), "https://github.com/muutot/openidea.git".into()),
            ("origin".into(), "https://github.com/l0ng-ai/openidea.git".into()),
            ("upstream-ssh".into(), "ssh://ssh.github.com:443/l0ng-ai/openidea.git".into()),
        ],
        ..Default::default()
    }
}

/// Emulates the real GitHub API for PR #10442: the first unfiltered page has
/// 100 newer PRs, but the fork-owner `head=` query returns #10442.
fn fork_pr_fetch(
    req: &openidea_plugin::HttpRequest,
) -> Result<openidea_plugin::HttpResponse, openidea_plugin::Error> {
    fn json(body: &str) -> Result<openidea_plugin::HttpResponse, openidea_plugin::Error> {
        Ok(openidea_plugin::HttpResponse {
            status: 200,
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
        })
    }
    if req.url.contains("/pulls?") {
        if req.url.contains("head=muutot%3Afeat%2Fnative-input-method-switching") {
            return json(concat!(
                r#"[{"number":10442,"state":"open","head":{"ref":"feat/native-input-method-switching","#,
                r#""label":"muutot:feat/native-input-method-switching"}}]"#
            ));
        }
        if req.url.contains("head=") {
            return json("[]");
        }
        let newer: Vec<serde_json::Value> = (0..100)
            .map(|i| {
                serde_json::json!({
                    "number": 10643 - i,
                    "state": "open",
                    "head": {"ref": format!("feat/other-{i}")},
                })
            })
            .collect();
        return json(&serde_json::Value::Array(newer).to_string());
    }
    let accept = req
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("accept"))
        .map(|(_, value)| value.as_str())
        .unwrap_or("");
    if req.url.ends_with("/pulls/10442") && accept.contains("diff") {
        return json("");
    }
    if req.url.ends_with("/pulls/10442") {
        return json(r#"{"head":{"sha":"abc123"}}"#);
    }
    if req.url.contains("/pulls/10442/comments")
        || req.url.contains("/issues/10442/comments")
        || req.url.contains("/pulls/10442/reviews")
    {
        return json("[]");
    }
    Ok(openidea_plugin::HttpResponse {
        status: 404,
        headers: Vec::new(),
        body: b"not found".to_vec(),
    })
}

#[test]
fn reload_resolves_fork_pr_with_head_filter() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GH, "gh_pat");
    mock.set_vcs_repositories(vec![fork_workspace_repo()]);
    mock.on_fetch(fork_pr_fetch);

    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("PR #10442"), "{result}");
    assert!(result.contains("Loaded 0 review comments"), "{result}");

    let requests = mock.requests();
    let urls: Vec<&str> = requests.iter().map(|r| r.url.as_str()).collect();
    assert!(
        urls.iter().any(|u| u.contains("head=muutot%3Afeat%2Fnative-input-method-switching")),
        "{urls:?}"
    );
    assert!(
        urls.iter().all(|u| !(u.contains("/pulls?") && !u.contains("head="))),
        "the head-filtered probe must resolve the PR without an unfiltered scan: {urls:?}"
    );
    assert!(requests.iter().all(|r| bearer_of(r) == Some("gh_pat")));

    let saved: SavedState =
        serde_json::from_str(&openidea_plugin::host::storage::get(&state_key()).unwrap().unwrap()).unwrap();
    assert_eq!(saved.pr, Some(10442));
    assert_eq!(saved.branch.as_deref(), Some("feat/native-input-method-switching"));
    assert_eq!(saved.source.as_ref().map(|s| s.owner.as_str()), Some("l0ng-ai"));
}

#[test]
fn reload_falls_back_to_paged_list_when_head_owner_unknown() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("feat/orphan-pr".into()),
        remotes: vec![("origin".into(), "https://github.com/l0ng-ai/openidea.git".into())],
        ..Default::default()
    }]);
    let page1: Vec<serde_json::Value> = (0..100)
        .map(|i| {
            serde_json::json!({
                "number": 2000 - i,
                "state": "open",
                "head": {"ref": format!("feat/other-{i}")},
            })
        })
        .collect();
    let page1_json = serde_json::Value::Array(page1).to_string();
    mock.on_fetch(move |req| {
        fn json(body: &str) -> Result<openidea_plugin::HttpResponse, openidea_plugin::Error> {
            Ok(openidea_plugin::HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: body.as_bytes().to_vec(),
            })
        }
        if req.url.contains("/pulls?") {
            if req.url.contains("head=") {
                return json("[]");
            }
            if req.url.contains("page=2") {
                return json(r#"[{"number":9001,"state":"open","head":{"ref":"feat/orphan-pr"}}]"#);
            }
            return json(&page1_json);
        }
        let accept = req
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("accept"))
            .map(|(_, value)| value.as_str())
            .unwrap_or("");
        if req.url.ends_with("/pulls/9001") && accept.contains("diff") {
            return json("");
        }
        if req.url.ends_with("/pulls/9001") {
            return json(r#"{"head":{"sha":"def456"}}"#);
        }
        json("[]")
    });

    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("PR #9001"), "{result}");
    let urls: Vec<String> = mock.requests().iter().map(|r| r.url.clone()).collect();
    assert!(urls.iter().any(|u| u.contains("head=l0ng-ai%3Afeat%2Forphan-pr")), "{urls:?}");
    assert!(
        urls.iter().any(|u| u.contains("sort=updated") && u.contains("page=1")),
        "{urls:?}"
    );
    assert!(urls.iter().any(|u| u.contains("page=2")), "{urls:?}");
    assert!(urls.iter().all(|u| !u.contains("page=3")), "must stop after a match: {urls:?}");
}

#[test]
fn no_pr_error_reports_repo_and_bounds_requests() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    let mut remotes: Vec<(String, String)> =
        (0..6).map(|i| (format!("fork{i}"), format!("https://github.com/fork{i}/openidea.git"))).collect();
    remotes.insert(0, ("origin".into(), "https://github.com/l0ng-ai/openidea.git".into()));
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("feat/no-pr".into()),
        remotes,
        ..Default::default()
    }]);
    let page = serde_json::Value::Array(
        (0..100)
            .map(|i| serde_json::json!({"number": 5000 - i, "state": "open", "head": {"ref": format!("feat/other-{i}")}}))
            .collect(),
    )
    .to_string();
    mock.on_fetch(move |req| {
        if req.url.contains("/pulls?") {
            let body = if req.url.contains("head=") { "[]" } else { page.as_str() };
            return Ok(openidea_plugin::HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: body.as_bytes().to_vec(),
            });
        }
        Ok(openidea_plugin::HttpResponse { status: 200, headers: Vec::new(), body: b"[]".to_vec() })
    });

    let mut plugin = PrReviewLens::default();
    let err = plugin.run_command("reload", &mock.invocation(), None).unwrap_err().to_string();
    assert!(err.contains("no PR found for branch \"feat/no-pr\""), "{err}");
    assert!(err.contains("l0ng-ai/openidea"), "{err}");
    assert!(err.contains("Set source repo / PR URL"), "{err}");
    let urls: Vec<String> = mock.requests().iter().map(|r| r.url.clone()).collect();
    let head_probes = urls.iter().filter(|u| u.contains("head=")).count();
    let list_pages = urls.iter().filter(|u| u.contains("/pulls?") && !u.contains("head=")).count();
    assert_eq!(head_probes, crate::api::MAX_HEAD_OWNER_PROBES, "{urls:?}");
    assert_eq!(list_pages, crate::api::MAX_PULL_LIST_PAGES as usize, "{urls:?}");
}

#[test]
fn set_source_repo_url_still_resolves_fork_pr() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    mock.set_vcs_repositories(vec![fork_workspace_repo()]);
    mock.on_fetch(fork_pr_fetch);
    mock.answer_next_prompt(Some(&["https://github.com/l0ng-ai/openidea"]));

    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("set-source", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("Source set to GitHub l0ng-ai/openidea PR (from branch)"), "{result}");
    assert!(result.contains("PR #10442"), "{result}");
    let saved: SavedState =
        serde_json::from_str(&openidea_plugin::host::storage::get(&state_key()).unwrap().unwrap()).unwrap();
    assert_eq!(saved.forced_pr, None);
    assert_eq!(saved.source.as_ref().map(|s| s.owner.as_str()), Some("l0ng-ai"));
}

fn json_ok(body: &str) -> Result<openidea_plugin::HttpResponse, openidea_plugin::Error> {
    Ok(openidea_plugin::HttpResponse {
        status: 200,
        headers: Vec::new(),
        body: body.as_bytes().to_vec(),
    })
}

fn github_info() -> RemoteInfo {
    RemoteInfo {
        host: Host::GitHub,
        owner: "l0ng-ai".into(),
        repo: "openidea".into(),
        url_token: None,
    }
}

#[test]
fn resolve_prefers_open_pr_over_earlier_closed_owner_match() {
    let mock = MockHost::install().with_capabilities(&["secrets", "net:api.github.com"]);
    mock.on_fetch(|req| {
        if req.url.contains("head=muutot%3Afeat%2Fx") {
            json_ok(r#"[{"number":10,"state":"closed","head":{"ref":"feat/x"}}]"#)
        } else if req.url.contains("head=l0ng-ai%3Afeat%2Fx") {
            json_ok(r#"[{"number":20,"state":"open","head":{"ref":"feat/x"}}]"#)
        } else {
            json_ok("[]")
        }
    });
    let owners = vec!["muutot".to_string()];
    let got = resolve_pr_with_owners("feat/x", &github_info(), &owners).unwrap();
    assert_eq!(got, Some(20));
    let urls: Vec<String> = mock.requests().iter().map(|r| r.url.clone()).collect();
    assert_eq!(urls.len(), 2, "{urls:?}");
    assert!(urls[0].contains("head=muutot%3Afeat%2Fx"), "{urls:?}");
    assert!(urls[1].contains("head=l0ng-ai%3Afeat%2Fx"), "{urls:?}");
}

#[test]
fn resolve_prefers_open_pr_on_later_fallback_page() {
    let mock = MockHost::install().with_capabilities(&["secrets", "net:api.github.com"]);
    let page1 = serde_json::Value::Array(
        (0..100)
            .map(|i| {
                if i == 0 {
                    serde_json::json!({"number": 30, "state": "closed", "head": {"ref": "feat/y"}})
                } else {
                    serde_json::json!({
                        "number": 300 - i,
                        "state": "open",
                        "head": {"ref": format!("feat/other-{i}")},
                    })
                }
            })
            .collect(),
    )
    .to_string();
    mock.on_fetch(move |req| {
        if req.url.contains("head=") {
            json_ok("[]")
        } else if req.url.contains("page=2") {
            json_ok(r#"[{"number":40,"state":"open","head":{"ref":"feat/y"}}]"#)
        } else {
            json_ok(&page1)
        }
    });
    let got = resolve_pr_with_owners("feat/y", &github_info(), &[]).unwrap();
    assert_eq!(got, Some(40));
    let urls: Vec<String> = mock.requests().iter().map(|r| r.url.clone()).collect();
    assert!(urls.iter().any(|u| u.contains("sort=updated") && u.contains("page=1")), "{urls:?}");
    assert!(urls.iter().any(|u| u.contains("page=2")), "{urls:?}");
    assert!(urls.iter().all(|u| !u.contains("page=3")), "{urls:?}");
}

#[test]
fn short_fallback_page_stops_pagination() {
    let mock = MockHost::install().with_capabilities(&["secrets", "net:api.github.com"]);
    mock.on_fetch(|req| {
        if req.url.contains("head=") {
            json_ok("[]")
        } else if req.url.contains("page=1") {
            json_ok(r#"[{"number":1,"state":"open","head":{"ref":"other"}}]"#)
        } else {
            json_ok("[]")
        }
    });
    assert_eq!(resolve_pr_with_owners("feat/none", &github_info(), &[]).unwrap(), None);
    let urls: Vec<String> = mock.requests().iter().map(|r| r.url.clone()).collect();
    let list_urls: Vec<&String> = urls.iter().filter(|u| !u.contains("head=")).collect();
    assert_eq!(list_urls.len(), 1, "{urls:?}");
    assert!(list_urls[0].contains("page=1"), "{urls:?}");
}

#[test]
fn resolve_reports_unexpected_pr_list_body() {
    let mock = MockHost::install().with_capabilities(&["secrets", "net:api.github.com"]);
    mock.on_fetch(|_| json_ok("not json"));
    let err = resolve_pr_with_owners("feat/x", &github_info(), &[]).unwrap_err().to_string();
    assert!(err.contains("GitHub returned an unexpected PR list"), "{err}");
    assert!(err.contains("not json"), "{err}");
    assert_eq!(mock.requests().len(), 1);
}

#[test]
fn resolve_stops_between_requests_when_cancelled() {
    let mock = MockHost::install().with_capabilities(&["secrets", "net:api.github.com"]);
    mock.on_fetch(|_| json_ok("[]"));
    let mut checks = 0;
    let owners = vec!["muutot".to_string()];
    let err = crate::api::resolve_pr_with_owners_cancellable("feat/x", &github_info(), &owners, || {
        checks += 1;
        checks > 1
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains("cancelled"), "{err}");
    assert_eq!(checks, 2);
    assert_eq!(mock.requests().len(), 1);
}

#[test]
fn gitcode_branch_resolution_keeps_single_legacy_list_request() {
    let mock = MockHost::install().with_capabilities(&["secrets", "net:api.gitcode.com"]);
    mock.on_fetch(|req| {
        if req.url.ends_with("/pulls?state=all&per_page=100") {
            json_ok(r#"[{"number":7,"state":"open","head":{"ref":"feat/gc"}}]"#)
        } else {
            json_ok("[]")
        }
    });
    let gc = RemoteInfo {
        host: Host::GitCode,
        owner: "o".into(),
        repo: "r".into(),
        url_token: None,
    };
    let owners = vec!["fork".to_string()];
    let got = resolve_pr_with_owners("feat/gc", &gc, &owners).unwrap();
    assert_eq!(got, Some(7));
    let urls: Vec<String> = mock.requests().iter().map(|r| r.url.clone()).collect();
    assert_eq!(
        urls,
        vec!["https://api.gitcode.com/api/v5/repos/o/r/pulls?state=all&per_page=100"]
    );
}

#[test]
fn detached_head_reports_actionable_branch_error() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: None,
        remotes: vec![("origin".into(), "https://github.com/l0ng-ai/openidea.git".into())],
        ..Default::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let err = plugin.run_command("reload", &mock.invocation(), None).unwrap_err().to_string();
    assert!(err.contains("no branch checked out"), "{err}");
    assert!(err.contains("Set source repo / PR URL"), "{err}");
    assert!(mock.requests().is_empty());
}

#[test]
fn pr_less_branch_auto_reload_is_not_replayed_on_every_vcs_event() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    fn repo(branch: &str) -> openidea_plugin::RepositoryInfo {
        openidea_plugin::RepositoryInfo {
            root: "/project".into(),
            branch: Some(branch.into()),
            remotes: vec![("origin".into(), "https://github.com/l0ng-ai/openidea.git".into())],
            ..Default::default()
        }
    }
    mock.set_vcs_repositories(vec![repo("feat/no-pr")]);
    mock.on_fetch(|_| json_ok("[]"));
    let saved = SavedState {
        branch: Some("old-branch".into()),
        ..SavedState::default()
    };
    openidea_plugin::host::storage::set(&state_key(), &serde_json::to_string(&saved).unwrap()).unwrap();

    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.handle_events(&[openidea_plugin::Event::VcsChanged("commit".into())], &inv);
    let first_requests = mock.requests().len();
    assert_eq!(first_requests, 2, "base head probe + short fallback page");
    let stored: SavedState =
        serde_json::from_str(&openidea_plugin::host::storage::get(&state_key()).unwrap().unwrap()).unwrap();
    assert_eq!(stored.branch.as_deref(), Some("old-branch"));
    assert_eq!(stored.failed_branch.as_deref(), Some("feat/no-pr"));
    assert_eq!(mock.notifications().len(), 1, "one error notification");

    // Another VCS event on the same PR-less branch must not replay the scan.
    plugin.handle_events(&[openidea_plugin::Event::VcsChanged("commit".into())], &inv);
    assert_eq!(mock.requests().len(), first_requests);
    assert_eq!(mock.notifications().len(), 1);

    // Manual Reload still retries and still reports the actionable error.
    let err = plugin.run_command("reload", &mock.invocation(), None).unwrap_err().to_string();
    assert!(err.contains("no PR found for branch \"feat/no-pr\""), "{err}");
    assert_eq!(mock.requests().len(), first_requests + 2);

    // A different branch gets its own automatic attempt.
    mock.set_vcs_repositories(vec![repo("feat/other")]);
    plugin.handle_events(&[openidea_plugin::Event::VcsChanged("checkout".into())], &inv);
    assert_eq!(mock.requests().len(), first_requests + 4);
    let stored: SavedState =
        serde_json::from_str(&openidea_plugin::host::storage::get(&state_key()).unwrap().unwrap()).unwrap();
    assert_eq!(stored.failed_branch.as_deref(), Some("feat/other"));
}
