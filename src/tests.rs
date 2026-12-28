use crate::*;
use openidea_plugin::mock::MockHost;
use openidea_plugin::language_features::LanguageFeatures;
use openidea_plugin::providers::Document;
use openidea_plugin::views::{Body, ViewEvent, Views};
use openidea_plugin::{Plugin, Position, Range};

/// Typed frame message as a view event.
fn msg(m: ViewMessage) -> ViewEvent {
    ViewEvent::Message(serde_json::to_string(&m).unwrap())
}

/// Persisted state helpers: each `Store::open()` reads the current storage.
fn seed_meta(meta: Meta) {
    Store::open().set_meta(meta);
}
fn seed_comments(comments: Vec<Comment>) {
    Store::open().set_comments(comments);
}
fn stored_meta() -> Meta {
    Store::open().meta().clone()
}
fn stored_comments() -> Vec<Comment> {
    Store::open().comments().to_vec()
}
fn gitcode_source() -> RemoteInfo {
    RemoteInfo { host: Host::GitCode, owner: "o".into(), repo: "r".into(), url_token: None }
}
fn github_source() -> RemoteInfo {
    RemoteInfo { host: Host::GitHub, owner: "o".into(), repo: "r".into(), url_token: None }
}
/// Parse the `window.__VIEW__` snapshot embedded in a rendered view.
fn snapshot_of(view: &openidea_plugin::views::View) -> ViewSnapshot {
    let Body::Html(html) = &view.body else { panic!("expected HTML view") };
    let marker = "window.__VIEW__ = ";
    let start = html.find(marker).expect("view must embed a snapshot") + marker.len();
    let end = html[start..].find(";</script>").expect("snapshot must end with a script tag") + start;
    serde_json::from_str(&html[start..end]).expect("embedded snapshot must be valid JSON")
}
#[test]
fn view_events_patch_frames_without_full_refresh() {
    let mock = MockHost::install();
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    seed_meta(Meta::default());
    seed_comments(vec![
        Comment {
            comment_id: 1,
            path: "src/b.rs".into(),
            line: 2,
            author: "bob".into(),
            body: "second".into(),
            created_at: "2024-01-02T00:00:00Z".into(),
            ..Comment::default()
        },
        Comment {
            comment_id: 2,
            path: "src/a.rs".into(),
            line: 5,
            author: "alice".into(),
            body: "first".into(),
            created_at: "2024-01-01T00:00:00Z".into(),
            ..Comment::default()
        },
    ]);
    // Boot the list frame so updates go through post_view_message.
    let boot = snapshot_of(&plugin.render("comments", None, &inv).unwrap());
    match boot {
        ViewSnapshot::List(l) => {
            assert_eq!(l.rev, 0);
            assert_eq!(l.rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![2, 1], "default order is path asc");
        }
        other => panic!("expected list snapshot, got {other:?}"),
    }
    let before = mock.view_messages().len();
    plugin
        .handle("comments", msg(ViewMessage::SetSort { key: "created_at".into(), descending: true }), &inv)
        .unwrap();
    plugin.handle("comments", msg(ViewMessage::SetFilter { filter: "unresolved".into() }), &inv).unwrap();
    assert!(mock.refreshed_views().is_empty(), "view events must not rebuild the iframe");
    let msgs = mock.view_messages();
    let patches: Vec<&str> = msgs[before..].iter().map(|(_, m)| m.as_str()).collect();
    assert_eq!(patches.len(), 2, "{patches:?}");
    match serde_json::from_str::<ViewSnapshot>(patches[0]).unwrap() {
        ViewSnapshot::List(l) => {
            assert_eq!(l.rev, 1);
            assert_eq!(l.rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![1, 2], "newest first");
            assert_eq!(l.sort, Some(SortSpec { key: SortKey::CreatedAt, descending: true }));
        }
        other => panic!("expected list snapshot, got {other:?}"),
    }
    match serde_json::from_str::<ViewSnapshot>(patches[1]).unwrap() {
        ViewSnapshot::List(l) => {
            assert_eq!(l.rev, 2);
            assert_eq!(l.filter, ListFilter::Unresolved);
            assert_eq!(l.rows.len(), 2);
        }
        other => panic!("expected list snapshot, got {other:?}"),
    }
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
    seed_meta(Meta { pr: Some(7), source: Some(gitcode_source()), ..Meta::default() });
    seed_comments(vec![comment]);
    mock.on_fetch(|_| Ok(openidea_plugin::HttpResponse {
        status: 500, headers: Vec::new(), body: b"server error".to_vec(),
    }));

    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    let detail = plugin.render("comments", None, &inv).unwrap();
    let Body::Html(html) = &detail.body else { panic!("expected HTML") };
    assert!(html.contains("toggle-resolve"), "detail frame renders the resolve control");
    let before = mock.view_messages().len();
    plugin
        .handle("comments", msg(ViewMessage::SetResolved { comment_id: 42, resolved: true }), &inv)
        .unwrap();

    let msgs = mock.view_messages();
    let patches: Vec<&str> = msgs[before..].iter().map(|(_, m)| m.as_str()).collect();
    assert_eq!(patches.len(), 1, "one fresh detail snapshot: {patches:?}");
    match serde_json::from_str::<ViewSnapshot>(patches[0]).unwrap() {
        ViewSnapshot::Detail(d) => {
            assert_eq!(d.comment_id, 42);
            assert!(!d.resolved, "a failed resolve must not flip the badge");
            assert!(d.error.as_deref().is_some_and(|e| e.contains("500")), "{:?}", d.error);
        }
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    assert!(!stored_comments()[0].resolved);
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

    let comments = stored_comments();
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
    let comments = stored_comments();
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
    seed_meta(Meta {
        pr: Some(7),
        branch: Some("pr-7".into()),
        source: Some(gitcode_source()),
        ..Meta::default()
    });
    seed_comments(vec![cached]);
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
    let cs = stored_comments();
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
    let cs = stored_comments();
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
    seed_meta(Meta { pr: Some(7), source: Some(gitcode_source()), ..Meta::default() });
    seed_comments(vec![comment]);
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
    // Boot the list, open the detail frame; the command must patch the open detail.
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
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
    let patches: Vec<&str> = msgs[before..].iter().map(|(_, m)| m.as_str()).collect();
    assert_eq!(patches.len(), 1, "only the open detail frame is patched: {patches:?}");
    match serde_json::from_str::<ViewSnapshot>(patches[0]).unwrap() {
        ViewSnapshot::Detail(d) => {
            assert_eq!(d.comment_id, 42);
            assert_eq!(d.replies.len(), 1);
            assert!(d.replies[0].html.contains("the reply"), "{:?}", d.replies[0].html);
            assert_eq!(d.replies[0].author, "bob");
        }
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    let cs = stored_comments();
    assert_eq!(cs[0].replies.len(), 1);
    assert_eq!((cs[0].replies[0].author.as_str(), cs[0].replies[0].body.as_str()), ("bob", "the reply"));
}

#[test]
fn load_replies_command_patches_list_without_open_detail() {
    let mock = load_replies_mock();
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.render("comments", None, &inv).unwrap();
    let before = mock.view_messages().len();
    let result = plugin.run_command("load-replies", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded replies for 1 comment(s)"), "{result}");

    let msgs = mock.view_messages();
    let patches: Vec<&str> = msgs[before..].iter().map(|(_, m)| m.as_str()).collect();
    assert_eq!(patches.len(), 1, "one list snapshot: {patches:?}");
    match serde_json::from_str::<ViewSnapshot>(patches[0]).unwrap() {
        ViewSnapshot::List(l) => {
            assert_eq!(l.rows.len(), 1);
            assert_eq!(l.rows[0].reply_count, 1);
        }
        other => panic!("expected list snapshot, got {other:?}"),
    }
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
    let snap = DetailSnapshot {
        rev: 3,
        comment_id: 42,
        body_html: detail_html::md_body(&c.body),
        raw_body: c.body.clone(),
        replies: vec![ReplyView { key: "n7".into(), author: "bob".into(), html: detail_html::md_body("done") }],
        resolved: true,
        can_reply: true,
        can_resolve: true,
        is_mine: false,
        has_url: true,
        is_general: false,
        error: None,
        error_source: None,
        clear_draft: false,
        show_ruler: false,
        show_version: false,
    };
    let html = detail_html::detail_html(&c, &snap);
    assert!(html.contains("window.__VIEW__"), "detail frame must carry the snapshot");
    assert!(html.contains("thread-replies"), "replies must be a patchable container");
    assert!(html.contains("data-reply-key"), "frame must render keyed reply cards");
    assert_eq!(html.matches("</script>").count(), 2, "comment body must not break out of script");
    assert!(html.contains("\\u003c/script\\u003e"), "body escaped in embedded JSON");
    let marker = "window.__VIEW__ = ";
    let start = html.find(marker).unwrap() + marker.len();
    let end = html[start..].find(";</script>").unwrap() + start;
    let initial: ViewSnapshot = serde_json::from_str(&html[start..end]).unwrap();
    match initial {
        ViewSnapshot::Detail(d) => {
            assert_eq!(d.rev, 3);
            assert_eq!(d.comment_id, 42);
            assert_eq!(d.replies.len(), 1);
            assert_eq!(d.replies[0].key, "n7");
            assert!(d.resolved);
        }
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    assert_eq!(html.matches("data-reply-key").count(), 1, "replies are rendered once by JS");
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
    seed_meta(Meta::default());
    seed_comments(vec![c]);
    let mut plugin = PrReviewLens::default();
    let doc = Document {
        path: "/project/src/a.rs".into(),
        language: "rust".into(),
        version: 1,
        text: String::new(),
    };
    let first = plugin.gutter_actions(&doc);
    assert!(!first.is_empty());
    openidea_plugin::host::storage::delete(&crate::state::comments_key(&state_scope())).unwrap();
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
    assert!(
        storage.values().all(|v| !v.contains("SYNTHETIC_TOKEN")),
        "token leaked into persisted state: {storage:?}"
    );
    assert!(stored_meta().source_pinned, "set-source must persist an explicit pin");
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
    seed_meta(Meta { pr: Some(7), source: Some(github_source()), branch: Some("pr-7".into()), ..Meta::default() });
    seed_comments(vec![Comment { body: "SYNTHETIC_COMMENT".into(), ..Comment::default() }]);
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("endpoint(s) failed") && result.contains("review comments"), "{result}");
    assert!(mock.notifications().iter().any(|n| n.body.contains("review comments")));

    // A failed authoritative fetch must not erase the previous cache.
    assert_eq!(stored_comments()[0].body, "SYNTHETIC_COMMENT", "cache was overwritten by failed fetch");
}

#[test]
fn detached_head_is_treated_as_branch_changed() {
    let mock = MockHost::install().with_capabilities(&["storage", "project.read", "vcs.read"]);
    seed_meta(Meta { branch: Some("feature/x".into()), ..Meta::default() });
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
    save_layout(&serde_json::json!({
        "order": ["path", "bogus", "line"],
        "widths": {"path": 5000, "line": 80, "bogus": 100}
    }));
    let storage = mock.storage();
    let stored = storage.get("columns.layout").unwrap();
    let value: serde_json::Value = serde_json::from_str(stored).unwrap();
    assert_eq!(value["order"], serde_json::json!(["path", "line"]));
    assert_eq!(value["widths"]["line"].as_f64(), Some(80.0));
    let loaded = load_layout();
    assert_eq!(loaded["order"], serde_json::json!(["path", "line"]));
    assert_eq!(loaded["widths"]["line"].as_f64(), Some(80.0));
}

#[test]
fn markdown_links_reject_attribute_breaking_urls() {
    let html = detail_html::md_body("[x](https://x/&quot; onmouseover=&quot;send(1))");
    assert!(!html.contains("<a "), "unsafe link must not render as a link: {html}");
}

#[test]
fn markdown_links_keep_query_strings() {
    let html = detail_html::md_body("[docs](https://example.com/a?b=1&c=2)");
    assert!(html.contains("href=\"https://example.com/a?b=1&amp;c=2\""), "query string lost or double-escaped: {html}");

    let bad_html = detail_html::md_body("[x](https://x/&quot; onmouseover=&quot;send(1))");
    assert!(!bad_html.contains("<a "), "unsafe link must not render as a link: {bad_html}");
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
    assert_eq!(cs[0].html_url, "", "list parsing must not fabricate a permalink");
    assert!(cs[1].path.is_empty());
    assert_eq!(cs[1].comment_id, 2);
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
    assert_eq!(cs[0].comment_id, 206066722);
    assert_eq!(cs[0].author, "alice");
    assert!(cs[0].path.is_empty(), "path comes from the detail endpoint");
    assert!(cs[1].is_general, "pr_comment becomes a general comment");
    assert_eq!(cs[1].body, "general note");

    // Real detail response: position.new_path / new_line / is_outdated.
    let detail = r#"{"id":206066722,"comment_type":"DiffNote","is_outdated":true,
      "position":{"new_path":"docs/features/mxfp8.md","old_path":"docs/features/mxfp8.md",
      "new_line":10,"position_type":"text"}}"#;
    let mut full = cs[0].clone();
    assert!(full.apply_gitcode_detail(detail), "a detail with a diff position must apply");
    assert_eq!(full.path, "docs/features/mxfp8.md");
    assert_eq!(full.line, 10);
    assert!(full.outdated);
    assert!(!cs[1].clone().apply_gitcode_detail(r#"{"id":2,"comment_type":"pr_comment"}"#));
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
    let page = r#"{"end_id":120,"end_system_id":119,"data":[{"id":"disc-a","notes":[
        {"id":1,"system":false,"author":{"username":"alice"},"body":"hi"},
        {"id":2,"system":true,"author":{"username":"bot"},"body":"changed this line"},
        {"id":3,"system":false,"author":{"name":"Bob"},"body":"reply"}
    ]}]}"#;
    let page = parse_gitcode_discussions_page(page).unwrap();
    assert_eq!(page.cursor, Some((120, 119)));
    assert_eq!(page.raw_count, 1, "one raw entry on the page");
    let discussions = page.discussions;
    assert_eq!(discussions.len(), 1);
    assert_eq!(discussions[0].id, "disc-a");
    assert_eq!(
        discussions[0].notes,
        vec![
            GcNote { id: 1, author: "alice".into(), body: "hi".into() },
            GcNote { id: 3, author: "Bob".into(), body: "reply".into() },
        ],
        "system notes are dropped and the display name is the author fallback"
    );
    // Some deployments return a bare array; no cursor means a single page.
    // Numeric discussion ids are accepted too.
    let bare = parse_gitcode_discussions_page(r#"[{"id":7,"notes":[]}]"#).unwrap();
    let discussions = bare.discussions;
    assert_eq!((discussions.len(), discussions[0].id.as_str(), bare.cursor), (1, "7", None));
    assert_eq!(bare.raw_count, 1);
    // An error payload is not a discussions page, even with a `data` field.
    assert!(parse_gitcode_discussions_page(r#"{"error_msg":"nope"}"#).is_none());
    assert!(parse_gitcode_discussions_page(r#"{"error_msg":"rate limit","data":null}"#).is_none());
    assert!(parse_gitcode_discussions_page(r#"{"data":{"message":"401 Unauthorized"}}"#).is_none());
    assert!(parse_gitcode_discussions_page(r#"{"data":"oops"}"#).is_none());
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

    let saved = stored_meta();
    assert_eq!(saved.pr, Some(10442));
    assert_eq!(saved.branch.as_deref(), Some("feat/native-input-method-switching"));
    assert_eq!(saved.source.as_ref().map(|s| s.owner.as_str()), Some("l0ng-ai"));
    assert!(!saved.source_pinned, "an inferred source must stay unpinned");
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
    let saved = stored_meta();
    assert_eq!(saved.forced_pr, None);
    assert_eq!(saved.source.as_ref().map(|s| s.owner.as_str()), Some("l0ng-ai"));
    assert!(saved.source_pinned, "set-source pins the explicit source");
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
    seed_meta(Meta { branch: Some("old-branch".into()), ..Meta::default() });

    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.handle_events(&[openidea_plugin::Event::VcsChanged("commit".into())], &inv);
    let first_requests = mock.requests().len();
    assert_eq!(first_requests, 2, "base head probe + short fallback page");
    let stored = stored_meta();
    assert_eq!(stored.branch, None, "a branch switch drops the old branch's cache");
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
    let stored = stored_meta();
    assert_eq!(stored.failed_branch.as_deref(), Some("feat/other"));
}

#[test]
fn legacy_state_blob_is_migrated_once_and_deleted() {
    let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
    let scope = state_scope();
    let legacy = crate::state::legacy_key(&scope);
    let blob = serde_json::json!({
        "pr": 7,
        "comments": serde_json::to_string(&[Comment { comment_id: 5, body: "old".into(), ..Comment::default() }]).unwrap(),
        "source": {"host": "GitCode", "owner": "o", "repo": "r", "url_token": null},
        "forced_pr": null,
        "me": "alice",
        "branch": "pr-7",
        "failed_branch": null,
        "diff": null
    });
    openidea_plugin::host::storage::set(&legacy, &blob.to_string()).unwrap();

    let mut store = Store::open();
    let meta = store.meta().clone();
    assert_eq!((meta.pr, meta.branch.as_deref(), meta.me.as_deref()), (Some(7), Some("pr-7"), Some("alice")));
    assert_eq!(meta.source.as_ref().map(|s| s.host), Some(Host::GitCode));
    assert!(meta.source_pinned, "a migrated legacy source stays pinned");
    assert_eq!(store.comments().len(), 1);
    assert_eq!(store.comments()[0].body, "old");

    let storage = mock.storage();
    assert!(!storage.contains_key(&legacy), "legacy blob must be deleted after migration");
    assert!(storage.contains_key(&crate::state::meta_key(&scope)));
    assert!(storage.contains_key(&crate::state::comments_key(&scope)));

    // The split keys now exist, so a later write wins and is never re-migrated.
    store.set_meta(Meta { pr: Some(9), ..Meta::default() });
    assert_eq!(Store::open().meta().pr, Some(9));
}

#[test]
fn store_split_keys_roundtrip_and_clear() {
    let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
    let mut store = Store::open();
    store.set_meta(Meta { pr: Some(3), branch: Some("pr-3".into()), ..Meta::default() });
    store.set_comments(vec![Comment { comment_id: 1, body: "keep".into(), ..Comment::default() }]);
    let scope = state_scope();
    let storage = mock.storage();
    assert!(storage.contains_key(&crate::state::meta_key(&scope)));
    assert!(storage.contains_key(&crate::state::comments_key(&scope)));
    assert!(!storage.contains_key(&crate::state::legacy_key(&scope)), "no combined blob is written any more");
    let meta: Meta = serde_json::from_str(storage.get(&crate::state::meta_key(&scope)).unwrap()).unwrap();
    assert_eq!(meta.pr, Some(3));
    let comments: Vec<Comment> =
        serde_json::from_str(storage.get(&crate::state::comments_key(&scope)).unwrap()).unwrap();
    assert_eq!(comments[0].body, "keep");

    store.clear();
    let storage = mock.storage();
    assert!(storage.is_empty(), "clear removes every split key: {storage:?}");
    let mut reopened = Store::open();
    assert_eq!(reopened.meta().pr, None);
    assert!(reopened.comments().is_empty());
    assert!(reopened.diff().is_none());
}

fn github_pr7_mock(remote: &str) -> MockHost {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), remote.into())],
        ..Default::default()
    }]);
    mock.on_fetch(|_| json_ok("[]"));
    mock
}

#[test]
fn inferred_source_is_rederived_when_remote_changes() {
    let mock = github_pr7_mock("https://github.com/new/repo.git");
    seed_meta(Meta {
        source: Some(RemoteInfo { owner: "old".into(), repo: "repo".into(), ..github_source() }),
        source_pinned: false,
        branch: Some("pr-7".into()),
        ..Meta::default()
    });
    let mut plugin = PrReviewLens::default();
    plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    let urls: Vec<String> = mock.requests().iter().map(|r| r.url.clone()).collect();
    assert!(urls.iter().all(|u| !u.contains("/repos/old/")), "a stale inferred source must not be queried: {urls:?}");
    assert!(urls.iter().any(|u| u.contains("/repos/new/repo/pulls/7/comments")), "{urls:?}");
    let saved = stored_meta();
    assert_eq!(saved.source.as_ref().map(|s| s.owner.as_str()), Some("new"));
    assert!(!saved.source_pinned);
}

#[test]
fn pinned_source_survives_remote_change() {
    let mock = github_pr7_mock("https://github.com/new/repo.git");
    seed_meta(Meta {
        source: Some(RemoteInfo { owner: "old".into(), repo: "repo".into(), ..github_source() }),
        source_pinned: true,
        branch: Some("pr-7".into()),
        ..Meta::default()
    });
    let mut plugin = PrReviewLens::default();
    plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    let urls: Vec<String> = mock.requests().iter().map(|r| r.url.clone()).collect();
    assert!(urls.iter().any(|u| u.contains("/repos/old/repo/pulls/7/comments")), "{urls:?}");
    assert!(urls.iter().all(|u| !u.contains("/repos/new/")), "a pinned source overrides the remote: {urls:?}");
    let saved = stored_meta();
    assert_eq!(saved.source.as_ref().map(|s| s.owner.as_str()), Some("old"));
    assert!(saved.source_pinned);
}

#[test]
fn partial_failure_keeps_cache_decorations_and_count_consistent() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    mock.set_setting("showInline", "true");
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), "https://github.com/o/r.git".into())],
        ..Default::default()
    }]);
    mock.on_fetch(|req| {
        if req.url.contains("/issues/7/comments") {
            return Ok(openidea_plugin::HttpResponse { status: 403, headers: Vec::new(), body: b"forbidden".to_vec() });
        }
        if req.url.contains("/pulls/7/comments") {
            return json_ok(r#"[{"id":1,"path":"src/new.rs","line":9,"user":{"login":"bob"},"body":"fresh"}]"#);
        }
        json_ok("[]")
    });
    seed_meta(Meta {
        pr: Some(7),
        source: Some(github_source()),
        branch: Some("pr-7".into()),
        ..Meta::default()
    });
    seed_comments(vec![Comment {
        comment_id: 2,
        path: "src/old.rs".into(),
        line: 4,
        author: "alice".into(),
        body: "cached".into(),
        ..Comment::default()
    }]);

    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("Loaded 1 review comments") && result.contains("endpoint(s) failed"), "{result}");
    let stored = stored_comments();
    assert_eq!(stored.len(), 1, "the failed fetch must not replace the cache with a partial list");
    assert_eq!((stored[0].comment_id, stored[0].body.as_str()), (2, "cached"));
    let decos = mock.markdown_decorations();
    assert!(
        decos.keys().any(|(set, path)| set == SET && path.ends_with("src/old.rs")),
        "decorations must match the cached comments: {decos:?}"
    );
    assert!(
        !decos.keys().any(|(_, path)| path.ends_with("src/new.rs")),
        "the failed fetch's partial comments must not be drawn: {decos:?}"
    );
}

#[test]
fn branch_switch_clears_cache_before_failed_load() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    mock.set_setting("showInline", "true");
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("feat/no-pr".into()),
        remotes: vec![("origin".into(), "https://github.com/l0ng-ai/openidea.git".into())],
        ..Default::default()
    }]);
    mock.on_fetch(|_| json_ok("[]"));
    seed_meta(Meta { pr: Some(7), branch: Some("old-branch".into()), ..Meta::default() });
    seed_comments(vec![Comment {
        comment_id: 1,
        path: "src/old.rs".into(),
        line: 3,
        author: "alice".into(),
        body: "stale".into(),
        ..Comment::default()
    }]);

    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.handle_events(
        &[
            openidea_plugin::Event::VcsChanged("checkout".into()),
            openidea_plugin::Event::FileOpened("/project/src/old.rs".into()),
        ],
        &inv,
    );
    assert_eq!(mock.notifications().len(), 1, "the failed load is reported once");
    let stored = stored_meta();
    assert_eq!(stored.pr, None, "the old branch's PR must not survive the switch");
    assert_eq!(stored.branch, None);
    assert_eq!(stored.failed_branch.as_deref(), Some("feat/no-pr"));
    assert!(stored_comments().is_empty(), "stale comments must be dropped even when the load fails");
    assert!(mock.markdown_decorations().is_empty(), "old markers must be cleared: {:?}", mock.markdown_decorations());
}

#[test]
fn list_rows_filter_and_sort_in_rust() {
    let mock = MockHost::install();
    let inv = mock.invocation();
    seed_meta(Meta::default());
    seed_comments(vec![
        Comment { comment_id: 1, path: "src/a.rs".into(), line: 20, author: "b".into(), body: "x".into(), ..Comment::default() },
        Comment { comment_id: 2, path: "src/a.rs".into(), line: 5, author: "a".into(), body: "y".into(), ..Comment::default() },
        Comment {
            comment_id: 3,
            path: "src/b.rs".into(),
            line: 1,
            author: "c".into(),
            body: "z".into(),
            resolved: true,
            ..Comment::default()
        },
        Comment {
            comment_id: 4,
            path: String::new(),
            author: "d".into(),
            body: "general".into(),
            is_general: true,
            ..Comment::default()
        },
    ]);
    let mut plugin = PrReviewLens::default();
    let list = |p: &mut PrReviewLens| match snapshot_of(&p.render("comments", None, &inv).unwrap()) {
        ViewSnapshot::List(l) => l,
        other => panic!("expected list snapshot, got {other:?}"),
    };
    // Default order: path ascending; an empty path (general comment) sorts first.
    assert_eq!(list(&mut plugin).rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![4, 2, 1, 3]);
    // Path descending keeps lines ascending inside a file.
    plugin.handle("comments", msg(ViewMessage::SetSort { key: "path".into(), descending: true }), &inv).unwrap();
    assert_eq!(list(&mut plugin).rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![3, 2, 1, 4]);
    // Resolved/unresolved filters exclude general comments.
    plugin.handle("comments", msg(ViewMessage::SetFilter { filter: "resolved".into() }), &inv).unwrap();
    assert_eq!(list(&mut plugin).rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![3]);
    plugin.handle("comments", msg(ViewMessage::SetFilter { filter: "unresolved".into() }), &inv).unwrap();
    assert_eq!(list(&mut plugin).rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![2, 1]);
    assert!(mock.refreshed_views().is_empty(), "list updates stay inside the list document");
}

#[test]
fn open_and_back_switch_documents_with_refresh() {
    let mock = MockHost::install();
    let inv = mock.invocation();
    seed_meta(Meta::default());
    seed_comments(vec![
        Comment {
            comment_id: 42,
            path: "src/a.rs".into(),
            line: 5,
            author: "alice".into(),
            body: "hi".into(),
            ..Comment::default()
        },
        Comment {
            comment_id: 43,
            path: "src/b.rs".into(),
            line: 7,
            author: "bob".into(),
            body: "yo".into(),
            ..Comment::default()
        },
    ]);
    let mut plugin = PrReviewLens::default();
    assert!(matches!(snapshot_of(&plugin.render("comments", None, &inv).unwrap()), ViewSnapshot::List(_)));
    // Open switches to a separate detail document: full refresh, no snapshot post.
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    assert_eq!(mock.refreshed_views(), vec!["comments".to_owned()]);
    assert!(mock.view_messages().is_empty());
    match snapshot_of(&plugin.render("comments", None, &inv).unwrap()) {
        ViewSnapshot::Detail(d) => assert_eq!((d.comment_id, d.can_reply, d.can_resolve), (42, false, false)),
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    // Switching to another thread while the detail document is open rebuilds it
    // (the document's static header belongs to one comment).
    plugin.handle("comments", msg(ViewMessage::Open { id: 43 }), &inv).unwrap();
    assert_eq!(mock.refreshed_views().len(), 2);
    match snapshot_of(&plugin.render("comments", None, &inv).unwrap()) {
        ViewSnapshot::Detail(d) => assert_eq!(d.comment_id, 43),
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    // Messages targeting a different comment than the open thread are ignored.
    let before = mock.view_messages().len();
    plugin.handle("comments", msg(ViewMessage::SetResolved { comment_id: 42, resolved: true }), &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Edit { comment_id: 42, body: "x".into() }), &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Reply { comment_id: 42, body: "stale".into() }), &inv).unwrap();
    assert_eq!(mock.view_messages().len(), before, "stale target ids must be ignored");
    assert!(stored_comments().iter().all(|c| !c.resolved && c.body != "x"));
    // Back returns to the list document.
    plugin.handle("comments", msg(ViewMessage::Back), &inv).unwrap();
    assert_eq!(mock.refreshed_views().len(), 3);
    assert!(matches!(snapshot_of(&plugin.render("comments", None, &inv).unwrap()), ViewSnapshot::List(_)));
}

#[test]
fn reply_success_appends_reply_and_clears_draft() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "gitcode_pat");
    mock.on_fetch(|req| {
        if req.method.eq_ignore_ascii_case("POST") && req.url.ends_with("/discussions/disc-1/comments") {
            return json_ok(r#"{"id":99}"#);
        }
        json_ok("[]")
    });
    seed_meta(Meta { pr: Some(7), source: Some(gitcode_source()), me: Some("alice".into()), ..Meta::default() });
    seed_comments(vec![Comment {
        comment_id: 42,
        path: "src/a.rs".into(),
        line: 5,
        author: "alice".into(),
        body: "question".into(),
        discussion_id: "disc-1".into(),
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    let before = mock.view_messages().len();
    plugin.handle("comments", msg(ViewMessage::Reply { comment_id: 42, body: "  thanks  ".into() }), &inv).unwrap();
    let msgs = mock.view_messages();
    let patches: Vec<&str> = msgs[before..].iter().map(|(_, m)| m.as_str()).collect();
    assert_eq!(patches.len(), 1, "{patches:?}");
    match serde_json::from_str::<ViewSnapshot>(patches[0]).unwrap() {
        ViewSnapshot::Detail(d) => {
            assert_eq!(d.replies.len(), 1);
            assert_eq!((d.replies[0].author.as_str(), d.replies[0].key.as_str()), ("alice", "i0"));
            assert!(d.replies[0].html.contains("thanks"));
            assert!(d.clear_draft, "a successful reply clears the composer draft");
            assert!(d.error.is_none());
        }
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    let posted = mock.requests().into_iter().find(|r| r.method.eq_ignore_ascii_case("POST")).unwrap();
    assert!(
        posted.url.ends_with("https://api.gitcode.com/api/v5/repos/o/r/pulls/7/discussions/disc-1/comments"),
        "{}",
        posted.url
    );
    let payload = String::from_utf8_lossy(posted.body.as_deref().unwrap_or(&[]));
    assert!(payload.contains("thanks") && !payload.contains("  thanks  "), "reply body must be trimmed: {payload}");
    assert_eq!(stored_comments()[0].replies.len(), 1);
}

#[test]
fn reply_failure_reports_error_and_keeps_draft() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "gitcode_pat");
    mock.on_fetch(|req| {
        if req.method.eq_ignore_ascii_case("POST") {
            return Ok(openidea_plugin::HttpResponse { status: 500, headers: Vec::new(), body: b"boom".to_vec() });
        }
        json_ok("[]")
    });
    seed_meta(Meta { pr: Some(7), source: Some(gitcode_source()), me: Some("alice".into()), ..Meta::default() });
    seed_comments(vec![Comment {
        comment_id: 42,
        path: "src/a.rs".into(),
        line: 5,
        author: "alice".into(),
        body: "question".into(),
        discussion_id: "disc-1".into(),
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    let before = mock.view_messages().len();
    plugin.handle("comments", msg(ViewMessage::Reply { comment_id: 42, body: "thanks".into() }), &inv).unwrap();
    let msgs = mock.view_messages();
    let patches: Vec<&str> = msgs[before..].iter().map(|(_, m)| m.as_str()).collect();
    assert_eq!(patches.len(), 1, "{patches:?}");
    match serde_json::from_str::<ViewSnapshot>(patches[0]).unwrap() {
        ViewSnapshot::Detail(d) => {
            assert!(d.replies.is_empty(), "a failed reply must not be appended");
            assert!(!d.clear_draft, "a failed reply keeps the draft for retry");
            assert!(d.error.as_deref().is_some_and(|e| e.contains("500")), "{:?}", d.error);
        }
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    assert!(stored_comments()[0].replies.is_empty());
}

#[test]
fn edit_requires_matching_author_and_patches_store() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "gitcode_pat");
    mock.on_fetch(|req| {
        if req.method.eq_ignore_ascii_case("PATCH") && req.url.ends_with("/pulls/comments/42") {
            return json_ok(r#"{"id":42}"#);
        }
        json_ok("[]")
    });
    seed_meta(Meta { pr: Some(7), source: Some(gitcode_source()), me: Some("alice".into()), ..Meta::default() });
    seed_comments(vec![
        Comment {
            comment_id: 42,
            path: "src/a.rs".into(),
            line: 5,
            author: "alice".into(),
            body: "old".into(),
            discussion_id: "disc-1".into(),
            ..Comment::default()
        },
        Comment {
            comment_id: 43,
            path: "src/b.rs".into(),
            line: 6,
            author: "bob".into(),
            body: "bob's".into(),
            discussion_id: "disc-2".into(),
            ..Comment::default()
        },
    ]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Edit { comment_id: 42, body: "  new body  ".into() }), &inv).unwrap();
    let patches: Vec<String> = mock.view_messages().into_iter().map(|(_, m)| m).collect();
    match serde_json::from_str::<ViewSnapshot>(patches.last().unwrap()).unwrap() {
        ViewSnapshot::Detail(d) => {
            assert_eq!(d.raw_body, "new body");
            assert!(d.body_html.contains("new body"));
            assert!(d.error.is_none());
        }
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    let patch_reqs: Vec<_> = mock.requests().into_iter().filter(|r| r.method.eq_ignore_ascii_case("PATCH")).collect();
    assert_eq!(patch_reqs.len(), 1);
    assert!(patch_reqs[0].url.ends_with("https://api.gitcode.com/api/v5/repos/o/r/pulls/comments/42"), "{}", patch_reqs[0].url);
    let payload = String::from_utf8_lossy(patch_reqs[0].body.as_deref().unwrap_or(&[]));
    assert!(payload.contains("new body"), "{payload}");
    assert_eq!(stored_comments()[0].body, "new body");

    // Another author's comment cannot be edited, even if targeted directly.
    plugin.handle("comments", msg(ViewMessage::Open { id: 43 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Edit { comment_id: 43, body: "hacked".into() }), &inv).unwrap();
    assert_eq!(
        mock.requests().iter().filter(|r| r.method.eq_ignore_ascii_case("PATCH")).count(),
        1,
        "no PATCH may be sent for another author's comment"
    );
    let patches: Vec<String> = mock.view_messages().into_iter().map(|(_, m)| m).collect();
    match serde_json::from_str::<ViewSnapshot>(patches.last().unwrap()).unwrap() {
        ViewSnapshot::Detail(d) => {
            assert!(d.error.as_deref().is_some_and(|e| e.contains("only edit your own comments")), "{:?}", d.error);
            assert_eq!(d.raw_body, "bob's");
        }
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    assert_eq!(stored_comments()[1].body, "bob's");
}

#[test]
fn gitcode_enrichment_sets_permalink_even_when_detail_fails() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), "https://gitcode.com/o/r.git".into())],
        ..Default::default()
    }]);
    mock.on_fetch(|req| {
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        if req.url.ends_with("/pulls/7/files") {
            return json_ok("[]");
        }
        if req.url.contains("/pulls/7/comments") {
            return json_ok(concat!(
                r#"[{"id":11,"body":"fix","comment_type":"diff_comment","discussion_id":"disc-a","#,
                r#""user":{"login":"alice"}}]"#
            ));
        }
        if req.url.contains("/pulls/comments/11") {
            return Ok(openidea_plugin::HttpResponse { status: 404, headers: Vec::new(), body: b"not found".to_vec() });
        }
        if req.url.ends_with("/user") {
            return json_ok(r#"{"login":"me"}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("1 detail lookups failed"), "{result}");
    let cs = stored_comments();
    assert_eq!(cs.len(), 1, "a failed detail lookup must not drop the comment");
    assert_eq!(cs[0].html_url, "https://gitcode.com/o/r/pull/7/diffs#discussion_disc-a");
    assert!(cs[0].path.is_empty());
}

#[test]
fn add_comment_persists_to_store_with_author_and_time() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.open_editor("/project/src/a.rs", "rust", "fn main() {}\n", &[(11, 0, 11, 0)]);
    mock.on_fetch(|req| {
        if req.method.eq_ignore_ascii_case("POST") && req.url.ends_with("/pulls/7/comments") {
            return json_ok(r#"{"id":55,"discussion_id":"disc-new"}"#);
        }
        if req.url.ends_with("/pulls/comments/55") {
            return json_ok(concat!(
                r#"{"id":55,"discussion_id":"disc-new","user":{"login":"alice"},"#,
                r#""html_url":"https://gitcode.com/o/r/pull/7/diffs#discussion_disc-new","#,
                r#""created_at":"2024-05-06T07:08:09Z","position":{"new_path":"src/a.rs","new_line":12}}"#
            ));
        }
        json_ok("[]")
    });
    seed_meta(Meta { pr: Some(7), source: Some(gitcode_source()), me: Some("alice".into()), ..Meta::default() });
    Store::open().set_diff(Some(DiffCache {
        host: Host::GitCode,
        repo: "o/r".into(),
        pr: 7,
        head_sha: "abc123".into(),
        files: vec![ChangedFile { path: "src/a.rs".into(), lines: vec![12] }],
    }));
    mock.answer_next_prompt(Some(&["looks good"]));

    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.render("comments", None, &inv).unwrap();
    let result = plugin.run_command("add-comment", &inv, Some("12")).unwrap().unwrap();
    assert!(result.contains("Comment posted on line 12"), "{result}");
    let posted = mock.requests().into_iter().find(|r| r.method.eq_ignore_ascii_case("POST")).unwrap();
    assert!(posted.url.ends_with("https://api.gitcode.com/api/v5/repos/o/r/pulls/7/comments"), "{}", posted.url);
    let payload: serde_json::Value = serde_json::from_slice(posted.body.as_deref().unwrap()).unwrap();
    assert_eq!((payload["path"].as_str(), payload["position"].as_u64()), (Some("src/a.rs"), Some(12)));
    let cs = stored_comments();
    assert_eq!(cs.len(), 1);
    assert_eq!(cs[0].comment_id, 55);
    assert_eq!(cs[0].discussion_id, "disc-new");
    assert_eq!(cs[0].author, "alice");
    assert_eq!(cs[0].created_at, "2024-05-06T07:08:09Z");
    assert_eq!(cs[0].html_url, "https://gitcode.com/o/r/pull/7/diffs#discussion_disc-new");
    // The open list frame receives a fresh snapshot with the new row.
    let msgs = mock.view_messages();
    match serde_json::from_str::<ViewSnapshot>(msgs.last().map(|(_, m)| m.as_str()).unwrap()).unwrap() {
        ViewSnapshot::List(l) => assert_eq!(l.rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![55]),
        other => panic!("expected list snapshot, got {other:?}"),
    }
}

#[test]
fn markdown_escapes_once_and_renders_blocks() {
    let html = detail_html::md_body(
        "**a & b** <x> `c<d`\n\n# Title\n- item\n1. first\n> quote\n---\n```rust\nlet x = 1 < 2;\n```",
    );
    assert!(html.contains("<strong>a &amp; b</strong>"), "{html}");
    assert!(html.contains("&lt;x&gt;"), "raw HTML must be escaped: {html}");
    assert!(html.contains("<code>c&lt;d</code>"), "{html}");
    assert!(html.contains("<h2>Title</h2>"), "{html}");
    assert!(html.contains("<div class=\"li\">item</div>"), "{html}");
    assert!(html.contains("<div class=\"li oli\"><span class=\"num\">1.</span> first</div>"), "{html}");
    assert!(html.contains("<blockquote>quote</blockquote>"), "{html}");
    assert!(html.contains("<hr>"), "{html}");
    assert!(html.contains("<pre><code class=\"lang-rust\">let x = 1 &lt; 2;\n</code></pre>"), "{html}");
    // Consecutive plain lines merge into one paragraph with <br>.
    assert_eq!(detail_html::md_body("one\ntwo"), "<p>one<br>two</p>");
    // Text is escaped exactly once: an entity in the source stays literal text.
    assert_eq!(detail_html::md_body("a &amp; b"), "<p>a &amp;amp; b</p>");
}

#[test]
fn layout_always_loads_as_a_json_object() {
    let mock = MockHost::install().with_capabilities(&["storage"]);
    assert_eq!(load_layout(), serde_json::json!({"order": [], "widths": {}}));
    openidea_plugin::host::storage::set("columns.layout", "not json").unwrap();
    assert_eq!(load_layout(), serde_json::json!({"order": [], "widths": {}}));
    let _ = mock;
}

#[test]
fn detached_head_vcs_event_drops_previous_branch_cache() {
    let mock = MockHost::install().with_capabilities(&["storage", "secrets", "project.read", "vcs.read"]);
    mock.set_setting("showInline", "true");
    // Detached HEAD: RepositoryInfo.branch is None.
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: None,
        remotes: vec![("origin".into(), "https://github.com/o/r.git".into())],
        ..Default::default()
    }]);
    seed_meta(Meta {
        pr: Some(7),
        branch: Some("feature/x".into()),
        source: Some(github_source()),
        ..Meta::default()
    });
    seed_comments(vec![Comment {
        comment_id: 1,
        path: "src/a.rs".into(),
        line: 3,
        author: "alice".into(),
        body: "stale".into(),
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.handle_events(&[openidea_plugin::Event::VcsChanged("checkout".into())], &inv);
    assert!(mock.requests().is_empty(), "detached HEAD must not attempt a network load");
    assert!(mock.notifications().is_empty(), "no repeated error notification: {:?}", mock.notifications());
    let meta = stored_meta();
    assert_eq!(meta.branch, None, "the previous branch cache must be dropped");
    assert_eq!(meta.pr, None);
    assert!(stored_comments().is_empty(), "stale rows must not survive a detached checkout");
    assert_eq!(mock.refreshed_views(), vec!["comments".to_owned()], "the open panel must be rebuilt");
    let doc = Document { path: "/project/src/a.rs".into(), language: "rust".into(), version: 1, text: String::new() };
    assert!(plugin.gutter_actions(&doc).is_empty(), "no gutter actions from the previous branch");
}

#[test]
fn fresh_cache_resolve_source_failure_is_not_retried_on_every_vcs_event() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("main".into()),
        remotes: vec![("origin".into(), "https://gitlab.com/o/r.git".into())],
        ..Default::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.handle_events(&[openidea_plugin::Event::VcsChanged("commit".into())], &inv);
    assert_eq!(mock.notifications().len(), 1, "the unsupported remote is reported once");
    assert_eq!(stored_meta().failed_branch.as_deref(), Some("main"));
    assert!(mock.requests().is_empty(), "no HTTP request is made for an unsupported remote");
    plugin.handle_events(&[openidea_plugin::Event::VcsChanged("commit".into())], &inv);
    assert_eq!(mock.notifications().len(), 1, "the same failing branch must not be retried on every event");
}

#[test]
fn partial_failure_does_not_reuse_old_cache_across_target_change() {
    let mock = github_pr7_mock("https://github.com/new/repo.git");
    mock.on_fetch(|req| {
        if req.url.contains("/issues/7/comments") {
            return Ok(openidea_plugin::HttpResponse { status: 403, headers: Vec::new(), body: b"forbidden".to_vec() });
        }
        if req.url.contains("/pulls/7/comments") {
            return json_ok(r#"[{"id":1,"path":"src/new.rs","line":9,"user":{"login":"bob"},"body":"fresh"}]"#);
        }
        json_ok("[]")
    });
    seed_meta(Meta {
        pr: Some(7),
        source: Some(RemoteInfo { owner: "old".into(), repo: "repo".into(), ..github_source() }),
        source_pinned: false,
        branch: Some("pr-7".into()),
        ..Meta::default()
    });
    seed_comments(vec![Comment {
        comment_id: 2,
        path: "src/old.rs".into(),
        line: 4,
        author: "alice".into(),
        body: "cached".into(),
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("endpoint(s) failed"), "{result}");
    let stored = stored_comments();
    assert_eq!(stored.len(), 1, "old-repo comments must not be paired with the new source: {stored:?}");
    assert_eq!((stored[0].comment_id, stored[0].body.as_str()), (1, "fresh"));
    assert_eq!(stored_meta().source.as_ref().map(|s| s.owner.as_str()), Some("new"));
}

#[test]
fn reload_failure_after_branch_drop_rebuilds_open_list() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    let repo = |branch: Option<&str>| openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: branch.map(str::to_owned),
        remotes: vec![("origin".into(), "https://github.com/l0ng-ai/openidea.git".into())],
        ..Default::default()
    };
    mock.set_vcs_repositories(vec![repo(Some("feat/no-pr"))]);
    mock.on_fetch(|_| json_ok("[]"));
    // The cached comments belong to the checked-out branch, so the panel opens
    // as a real list frame (not the branch-changed notice).
    seed_meta(Meta { pr: Some(7), branch: Some("feat/no-pr".into()), ..Meta::default() });
    seed_comments(vec![Comment {
        comment_id: 1,
        path: "src/old.rs".into(),
        line: 3,
        author: "alice".into(),
        body: "stale".into(),
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    match snapshot_of(&plugin.render("comments", None, &inv).unwrap()) {
        ViewSnapshot::List(l) => assert_eq!(l.rows.len(), 1, "the list frame is open with the cached row"),
        other => panic!("expected list snapshot, got {other:?}"),
    }
    // Checkout moves on without a vcs-changed event reaching the plugin.
    mock.set_vcs_repositories(vec![repo(Some("other-branch"))]);
    let before = mock.refreshed_views().len();
    plugin.handle("comments", msg(ViewMessage::Reload), &inv).unwrap();
    assert!(stored_comments().is_empty(), "the stale branch cache is dropped before resolution fails");
    assert_eq!(
        mock.refreshed_views().len(),
        before + 1,
        "the open list frame must be rebuilt once the cache it renders is gone"
    );
    match snapshot_of(&plugin.render("comments", None, &inv).unwrap()) {
        ViewSnapshot::List(l) => assert!(l.rows.is_empty(), "no stale rows after the rebuild: {:?}", l.rows),
        other => panic!("expected list snapshot, got {other:?}"),
    }
}

#[test]
fn load_replies_clears_previous_detail_error() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "gitcode_pat");
    seed_meta(Meta { pr: Some(7), source: Some(gitcode_source()), ..Meta::default() });
    seed_comments(vec![Comment {
        comment_id: 42,
        path: "src/a.rs".into(),
        line: 3,
        author: "alice".into(),
        body: "parent".into(),
        discussion_id: "disc-1".into(),
        ..Comment::default()
    }]);
    mock.on_fetch(|req| {
        if req.method.eq_ignore_ascii_case("PUT") {
            return Ok(openidea_plugin::HttpResponse { status: 500, headers: Vec::new(), body: b"boom".to_vec() });
        }
        if req.url.contains("/merge_requests/7/discussions") {
            return json_ok(concat!(
                r#"{"data":[{"id":"disc-1","notes":["#,
                r#"{"id":42,"system":false,"author":{"username":"alice"},"body":"parent"},"#,
                r#"{"id":43,"system":false,"author":{"username":"bob"},"body":"the reply"}"#,
                r#"]}]}"#
            ));
        }
        if req.url.ends_with("/user") {
            return json_ok(r#"{"login":"alice"}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::SetResolved { comment_id: 42, resolved: true }), &inv).unwrap();
    let msgs = mock.view_messages();
    match serde_json::from_str::<ViewSnapshot>(msgs.last().unwrap().1.as_str()).unwrap() {
        ViewSnapshot::Detail(d) => assert!(d.error.is_some(), "the failed resolve must show an error"),
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    plugin.run_command("load-replies", &inv, None).unwrap();
    let msgs = mock.view_messages();
    match serde_json::from_str::<ViewSnapshot>(msgs.last().unwrap().1.as_str()).unwrap() {
        ViewSnapshot::Detail(d) => {
            assert_eq!(d.replies.len(), 1);
            assert!(d.error.is_none(), "loading replies must clear the stale error: {:?}", d.error);
        }
        other => panic!("expected detail snapshot, got {other:?}"),
    }
}

#[test]
fn gutter_actions_respect_show_resolved() {
    let mock = MockHost::install();
    mock.set_setting("showResolved", "false");
    seed_meta(Meta::default());
    seed_comments(vec![
        Comment {
            comment_id: 1,
            path: "src/a.rs".into(),
            line: 2,
            author: "a".into(),
            body: "open".into(),
            ..Comment::default()
        },
        Comment {
            comment_id: 2,
            path: "src/a.rs".into(),
            line: 4,
            author: "b".into(),
            body: "done".into(),
            resolved: true,
            ..Comment::default()
        },
    ]);
    let mut plugin = PrReviewLens::default();
    let doc = Document { path: "/project/src/a.rs".into(), language: "rust".into(), version: 1, text: String::new() };
    let lines = |actions: Vec<openidea_plugin::language_features::GutterAction>| -> Vec<u32> {
        actions.iter().filter(|a| a.command == "show-comments").map(|a| a.line).collect()
    };
    assert_eq!(
        lines(plugin.gutter_actions(&doc)),
        vec![1],
        "resolved threads are hidden from the gutter when showResolved=false"
    );
    // Turning the setting back on must not be masked by the gutter cache.
    mock.set_setting("showResolved", "true");
    assert_eq!(lines(plugin.gutter_actions(&doc)), vec![1, 3]);
}

#[test]
fn back_from_scoped_list_rebuilds_the_document() {
    let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
    mock.open_editor("/project/src/a.rs", "rust", "line\n", &[(4, 0, 4, 0)]);
    seed_meta(Meta::default());
    seed_comments(vec![
        Comment {
            comment_id: 1,
            path: "src/a.rs".into(),
            line: 5,
            author: "a".into(),
            body: "one".into(),
            ..Comment::default()
        },
        Comment {
            comment_id: 2,
            path: "src/a.rs".into(),
            line: 5,
            author: "b".into(),
            body: "two".into(),
            ..Comment::default()
        },
        Comment {
            comment_id: 3,
            path: "src/b.rs".into(),
            line: 9,
            author: "c".into(),
            body: "other".into(),
            ..Comment::default()
        },
    ]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.run_command("show-comments", &inv, Some("5")).unwrap();
    match snapshot_of(&plugin.render("comments", None, &inv).unwrap()) {
        ViewSnapshot::List(l) => {
            assert!(l.has_back, "a line-scoped list shows the back button");
            assert_eq!(l.rows.len(), 2, "two comments on the line keep it a list");
        }
        other => panic!("expected list snapshot, got {other:?}"),
    }
    let before = mock.refreshed_views().len();
    plugin.handle("comments", msg(ViewMessage::Back), &inv).unwrap();
    assert_eq!(
        mock.refreshed_views().len(),
        before + 1,
        "Back from a scoped list must rebuild the list document"
    );
    match snapshot_of(&plugin.render("comments", None, &inv).unwrap()) {
        ViewSnapshot::List(l) => {
            assert!(!l.has_back, "the rebuilt list no longer has a back button");
            assert_eq!(l.rows.len(), 3, "all comments are listed again");
        }
        other => panic!("expected list snapshot, got {other:?}"),
    }
}

#[test]
fn apply_cached_clears_marker_when_comment_becomes_hidden() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_setting("showInline", "true");
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), "https://gitcode.com/o/r.git".into())],
        ..Default::default()
    }]);
    mock.on_fetch(|req| {
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        if req.url.contains("/pulls/7/comments") {
            return json_ok(concat!(
                r#"[{"id":11,"body":"done","comment_type":"diff_comment","discussion_id":"disc-a","#,
                r#""diff_file":"src/a.rs","diff_position":{"start_new_line":3},"user":{"login":"alice"},"#,
                r#""resolved":true}]"#
            ));
        }
        if req.url.ends_with("/user") {
            return json_ok(r#"{"login":"me"}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.run_command("reload", &inv, None).unwrap();
    let drawn = mock.markdown_decorations();
    assert!(
        drawn.iter().any(|((set, path), items)| set == SET && path.ends_with("src/a.rs") && !items.is_empty()),
        "the resolved comment draws a marker while showResolved is on: {drawn:?}"
    );
    mock.set_setting("showResolved", "false");
    plugin.handle_events(&[openidea_plugin::Event::FileOpened("/project/src/a.rs".into())], &inv);
    let after = mock.markdown_decorations();
    assert!(
        after
            .iter()
            .filter(|((set, path), _)| set == SET && path.ends_with("src/a.rs"))
            .all(|(_, items)| items.is_empty()),
        "apply_cached must clear the marker when the comment is hidden: {after:?}"
    );
}

#[test]
fn set_resolved_redraws_inline_markers() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_setting("showInline", "true");
    mock.set_setting("showResolved", "false");
    mock.set_secret(TOKEN_GITCODE, "gitcode_pat");
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), "https://gitcode.com/o/r.git".into())],
        ..Default::default()
    }]);
    mock.on_fetch(|req| {
        if req.method.eq_ignore_ascii_case("PUT") {
            return json_ok("{}");
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        if req.url.contains("/pulls/7/comments") {
            return json_ok(concat!(
                r#"[{"id":11,"body":"fix","comment_type":"diff_comment","discussion_id":"disc-a","#,
                r#""diff_file":"src/a.rs","diff_position":{"start_new_line":3},"user":{"login":"alice"}}]"#
            ));
        }
        if req.url.ends_with("/user") {
            return json_ok(r#"{"login":"alice"}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.run_command("reload", &inv, None).unwrap();
    assert!(
        mock.markdown_decorations()
            .iter()
            .any(|((set, path), items)| set == SET && path.ends_with("src/a.rs") && !items.is_empty()),
        "the unresolved comment draws a marker"
    );
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 11 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::SetResolved { comment_id: 11, resolved: true }), &inv).unwrap();
    assert!(stored_comments()[0].resolved);
    assert!(
        mock.markdown_decorations().is_empty(),
        "resolving must remove the now-hidden marker: {:?}",
        mock.markdown_decorations()
    );
}

#[test]
fn gitcode_discussions_tolerates_null_note_fields() {
    let page = r#"{"end_id":42,"end_system_id":41,"data":[
        {"id":9001,"notes":[{"id":9002,"system":true,"author":null,"body":null}]},
        {"id":"disc-a","notes":[
            {"id":11,"system":false,"author":{"username":"alice"},"body":"parent"},
            {"id":null,"system":false,"author":null,"body":"no id"},
            {"id":"12","system":null,"author":null,"body":null},
            {"id":13,"system":false,"author":{"username":null,"name":"Bob"},"body":"reply"}
        ]},
        {"id":null,"notes":null},
        {"id":"disc-null-notes","notes":null},
        {"id":"disc-bad-notes","notes":"bad"},
        {"id":"disc-missing-notes"},
        "not an object"
    ]}"#;
    let parsed = parse_gitcode_discussions_page(page).unwrap();
    assert_eq!(parsed.cursor, Some((42, 41)));
    assert_eq!(parsed.raw_count, 7, "every raw entry counts toward pagination");
    let discussions = parsed.discussions;
    assert_eq!(discussions.len(), 2, "malformed entries are skipped, valid ones kept: {discussions:?}");
    assert_eq!(discussions[0].id, "9001");
    assert!(discussions[0].notes.is_empty(), "system notes are dropped before validating fields");
    assert_eq!(discussions[1].id, "disc-a");
    assert_eq!(
        discussions[1].notes,
        vec![
            GcNote { id: 11, author: "alice".into(), body: "parent".into() },
            GcNote { id: 12, author: "unknown".into(), body: String::new() },
            GcNote { id: 13, author: "Bob".into(), body: "reply".into() },
        ]
    );
    // A non-array data payload (including an error envelope's null) is a parse
    // failure, not an empty page: callers must warn instead of silently
    // reporting a clean refresh.
    assert!(parse_gitcode_discussions_page(r#"{"data":null,"end_id":1,"end_system_id":2}"#).is_none());
}

#[test]
fn apply_gitcode_detail_does_not_mutate_on_missing_position() {
    let json = r#"[{"id":3,"discussion_id":"d","body":"stale","comment_type":"diff_comment",
        "user":{"login":"carol"},"is_outdated":true,"created_at":"2024-01-01T00:00:00Z"}]"#;
    let mut c = parse_gitcode_comments(json).remove(0);
    assert!(c.outdated);
    let before = c.clone();
    // A positionless detail must not overwrite author/outdated/created_at.
    assert!(!c.apply_gitcode_detail(r#"{"id":3,"comment_type":"diff_comment","user":{"login":"new"}}"#));
    assert_eq!(c, before, "a detail that cannot supply a position must leave the comment untouched");
    // A detail that omits is_outdated keeps the list endpoint's value.
    assert!(c.apply_gitcode_detail(r#"{"position":{"new_path":"src/a.rs","new_line":4}}"#));
    assert_eq!((c.path.as_str(), c.line), ("src/a.rs", 4));
    assert!(c.outdated, "an omitted is_outdated must not reset outdated to false");
    // An explicit is_outdated=false is applied.
    assert!(c.apply_gitcode_detail(r#"{"position":{"new_path":"src/a.rs","new_line":4},"is_outdated":false}"#));
    assert!(!c.outdated);
}

#[test]
fn detail_and_list_documents_always_render_toggleable_ruler_and_version() {
    let c = Comment {
        comment_id: 42,
        path: "a.rs".into(),
        line: 1,
        author: "a".into(),
        body: "b".into(),
        ..Comment::default()
    };
    let snap = DetailSnapshot {
        rev: 1,
        comment_id: 42,
        body_html: String::new(),
        raw_body: String::new(),
        replies: Vec::new(),
        resolved: false,
        can_reply: false,
        can_resolve: false,
        is_mine: false,
        has_url: false,
        is_general: false,
        error: None,
        error_source: None,
        clear_draft: false,
        show_ruler: false,
        show_version: false,
    };
    let html = detail_html::detail_html(&c, &snap);
    assert!(html.contains("<div id=\"ruler\"></div>"), "hidden ruler container must exist for later snapshots");
    assert!(
        html.contains("<span class=\"ver\">PR Review Lens v"),
        "hidden version span must exist for later snapshots"
    );
    let mut on = snap.clone();
    on.show_ruler = true;
    on.show_version = true;
    let html = detail_html::detail_html(&c, &on);
    assert!(html.contains("<div id=\"ruler\" class=\"on\"></div>"), "{html}");
    assert!(html.contains("<span class=\"ver on\">PR Review Lens v"), "{html}");
    let list = ListSnapshot {
        rev: 1,
        title: "t".into(),
        has_back: false,
        filter: ListFilter::All,
        sort: None,
        layout: serde_json::json!({"order": [], "widths": {}}),
        rows: Vec::new(),
        show_version: false,
    };
    assert!(list_html::list_html(&list).contains("<div class=\"ver\">PR Review Lens v"));
    let mut list_on = list.clone();
    list_on.show_version = true;
    assert!(list_html::list_html(&list_on).contains("<div class=\"ver on\">PR Review Lens v"));
}

#[test]
fn set_resolved_clears_markers_when_branch_changed_after_render() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_setting("showInline", "true");
    mock.set_secret(TOKEN_GITCODE, "gitcode_pat");
    let repo = |branch: Option<&str>| openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: branch.map(str::to_owned),
        remotes: vec![("origin".into(), "https://gitcode.com/o/r.git".into())],
        ..Default::default()
    };
    mock.set_vcs_repositories(vec![repo(Some("pr-7"))]);
    mock.on_fetch(|req| {
        if req.method.eq_ignore_ascii_case("PUT") {
            return json_ok("{}");
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        if req.url.contains("/pulls/7/comments") {
            return json_ok(concat!(
                r#"[{"id":11,"body":"fix","comment_type":"diff_comment","discussion_id":"disc-a","#,
                r#""diff_file":"src/a.rs","diff_position":{"start_new_line":3},"user":{"login":"alice"}}]"#
            ));
        }
        if req.url.ends_with("/user") {
            return json_ok(r#"{"login":"alice"}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.run_command("reload", &inv, None).unwrap();
    assert!(
        mock.markdown_decorations()
            .iter()
            .any(|((set, path), items)| set == SET && path.ends_with("src/a.rs") && !items.is_empty()),
        "the comment draws a marker on its branch"
    );
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 11 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    // The checkout moved on, but the old detail frame is still open and no
    // vcs-changed event has been processed yet.
    mock.set_vcs_repositories(vec![repo(Some("other-branch"))]);
    plugin.handle("comments", msg(ViewMessage::SetResolved { comment_id: 11, resolved: true }), &inv).unwrap();
    assert!(stored_comments()[0].resolved);
    assert!(
        mock.markdown_decorations().is_empty(),
        "resolving on a stale branch frame must clear markers without repainting them: {:?}",
        mock.markdown_decorations()
    );
}

#[test]
fn failed_branch_is_cleared_after_leaving_the_branch() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    let repo = |branch: Option<&str>, remote: &str| openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: branch.map(str::to_owned),
        remotes: vec![("origin".into(), remote.into())],
        ..Default::default()
    };
    // Fresh cache on `main` with an unsupported remote: the first automatic
    // load fails and remembers the branch.
    mock.set_vcs_repositories(vec![repo(Some("main"), "https://gitlab.com/o/r.git")]);
    mock.on_fetch(|_| json_ok("[]"));
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.handle_events(&[openidea_plugin::Event::VcsChanged("commit".into())], &inv);
    assert_eq!(mock.notifications().len(), 1);
    assert_eq!(stored_meta().failed_branch.as_deref(), Some("main"));
    // Detached HEAD: leaving the failed branch clears the suppression record.
    mock.set_vcs_repositories(vec![repo(None, "https://gitlab.com/o/r.git")]);
    plugin.handle_events(&[openidea_plugin::Event::VcsChanged("checkout".into())], &inv);
    assert_eq!(stored_meta().failed_branch, None, "detached HEAD leaves the failed branch");
    assert_eq!(mock.notifications().len(), 1, "no load is attempted on detached HEAD");
    // Back on `main` with a working remote: the automatic load retries.
    mock.set_vcs_repositories(vec![repo(Some("main"), "https://github.com/o/r.git")]);
    mock.on_fetch(|req| {
        if req.url.contains("/pulls?state=all&head=") || req.url.contains("/pulls?state=all&sort=") {
            return json_ok(r#"[{"number":7,"state":"open","head":{"ref":"main"}}]"#);
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        if req.url.contains("/pulls/7/comments") {
            return json_ok(r#"[{"id":1,"path":"src/a.rs","line":2,"user":{"login":"alice"},"body":"hi"}]"#);
        }
        json_ok("[]")
    });
    plugin.handle_events(&[openidea_plugin::Event::VcsChanged("checkout".into())], &inv);
    let meta = stored_meta();
    assert_eq!(meta.branch.as_deref(), Some("main"));
    assert_eq!(meta.pr, Some(7));
    assert_eq!(meta.failed_branch, None);
    assert_eq!(stored_comments().len(), 1, "returning to the branch retries automatically");
    assert_eq!(mock.notifications().len(), 1, "the successful retry must not notify an error");
}

#[test]
fn malformed_discussion_notes_preserve_cached_replies() {
    // A discussion whose notes field is null/missing/mistyped is dropped, not
    // treated as an empty thread: the parent must not be marked visited and
    // its cached replies must survive the reload.
    let page = r#"{"data":[{"id":"disc-a","notes":null}]}"#;
    let mock = gitcode_reload_mock(GITCODE_TWO_COMMENTS, move |_| page.to_owned());
    seed_cached_reply_state();
    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("Loaded 2 review comments"), "{result}");
    let a = stored_comments().into_iter().find(|c| c.comment_id == 11).unwrap();
    assert_eq!(a.replies.len(), 1, "malformed notes must not wipe the cached thread: {:?}", a.replies);
    assert_eq!(a.replies[0].body, "cached reply");
}

#[test]
fn malformed_discussion_entries_do_not_shorten_cursor_paging() {
    // A raw 100-entry page with one malformed entry is still a full page: the
    // cursor must be followed so replies on page 2 are not silently dropped.
    let page1 = discussions_page(
        98,
        vec![
            discussion("disc-a", &[(11, "alice", "parent a"), (13, "bob", "reply a")]),
            serde_json::json!({"id": null, "notes": null}),
        ],
        Some((1099, 1098)),
    );
    let page2 = discussions_page(
        0,
        vec![discussion("disc-b", &[(21, "carol", "parent b"), (22, "dave", "reply b")])],
        None,
    );
    let mock = gitcode_reload_mock(GITCODE_TWO_COMMENTS, move |url| {
        if url.contains("end_id=1099&end_system_id=1098") { page2.clone() } else { page1.clone() }
    });
    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("+ 2 reply threads"), "{result}");
    let comments = stored_comments();
    let b = comments.iter().find(|c| c.comment_id == 21).unwrap();
    assert_eq!(b.replies.len(), 1, "page 2 must be fetched after a full raw page: {:?}", b.replies);
    let disc_urls: Vec<String> = mock
        .requests()
        .into_iter()
        .map(|r| r.url)
        .filter(|u| u.contains("/discussions"))
        .collect();
    assert_eq!(disc_urls.len(), 2, "the cursor must be followed after 100 raw entries: {disc_urls:?}");
}

#[test]
fn target_change_does_not_carry_replies_to_matching_comment_ids() {
    let mock = github_pr7_mock("https://github.com/new/repo.git");
    mock.on_fetch(|req| {
        if req.url.contains("/pulls/7/comments") {
            return json_ok(r#"[{"id":11,"path":"src/new.rs","line":2,"user":{"login":"bob"},"body":"fresh"}]"#);
        }
        json_ok("[]")
    });
    seed_meta(Meta {
        pr: Some(7),
        source: Some(RemoteInfo { owner: "old".into(), repo: "repo".into(), ..github_source() }),
        source_pinned: false,
        branch: Some("pr-7".into()),
        me: Some("alice".into()),
        ..Meta::default()
    });
    seed_comments(vec![Comment {
        comment_id: 11,
        path: "src/old.rs".into(),
        line: 4,
        author: "alice".into(),
        body: "old target".into(),
        replies: vec![Reply { author: "bob".into(), body: "old reply".into(), note_id: 12 }],
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    let stored = stored_comments();
    assert_eq!(stored.len(), 1);
    assert_eq!((stored[0].comment_id, stored[0].body.as_str()), (11, "fresh"));
    assert!(
        stored[0].replies.is_empty(),
        "old-target replies must not leak onto the new target: {:?}",
        stored[0].replies
    );
    let meta = stored_meta();
    assert_eq!(meta.source.as_ref().map(|s| s.owner.as_str()), Some("new"));
    assert_eq!(meta.me, None, "the old target's login must not be reused for the new target");
}

#[test]
fn branch_mismatch_suppresses_gutter_actions_and_markers() {
    let mock = MockHost::install().with_capabilities(&["storage", "project.read", "vcs.read"]);
    mock.set_setting("showInline", "true");
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("branch-b".into()),
        remotes: vec![("origin".into(), "https://github.com/o/r.git".into())],
        ..Default::default()
    }]);
    seed_meta(Meta {
        pr: Some(7),
        branch: Some("branch-a".into()),
        source: Some(github_source()),
        ..Meta::default()
    });
    seed_comments(vec![Comment {
        comment_id: 1,
        path: "src/a.rs".into(),
        line: 3,
        author: "alice".into(),
        body: "branch a comment".into(),
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let doc = Document { path: "/project/src/a.rs".into(), language: "rust".into(), version: 1, text: String::new() };
    assert!(
        plugin.gutter_actions(&doc).is_empty(),
        "branch-a comments must not produce gutter actions on branch-b"
    );
    let inv = mock.invocation();
    plugin.handle_events(&[openidea_plugin::Event::FileOpened("/project/src/a.rs".into())], &inv);
    assert!(
        mock.markdown_decorations().is_empty(),
        "branch-a comments must not be drawn on branch-b: {:?}",
        mock.markdown_decorations()
    );
}

#[test]
fn show_comments_promotes_single_unresolved_when_resolved_hidden() {
    let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
    mock.set_setting("showResolved", "false");
    mock.open_editor("/project/src/a.rs", "rust", "line\n", &[(4, 0, 4, 0)]);
    seed_meta(Meta::default());
    seed_comments(vec![
        Comment {
            comment_id: 1,
            path: "src/a.rs".into(),
            line: 5,
            author: "a".into(),
            body: "open".into(),
            ..Comment::default()
        },
        Comment {
            comment_id: 2,
            path: "src/a.rs".into(),
            line: 5,
            author: "b".into(),
            body: "done".into(),
            resolved: true,
            ..Comment::default()
        },
    ]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.run_command("show-comments", &inv, Some("5")).unwrap();
    match snapshot_of(&plugin.render("comments", None, &inv).unwrap()) {
        ViewSnapshot::Detail(d) => assert_eq!(d.comment_id, 1, "the one visible comment opens directly"),
        other => panic!("expected the unresolved comment's detail, got {other:?}"),
    }
}
