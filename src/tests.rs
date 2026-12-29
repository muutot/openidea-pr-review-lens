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
    RemoteInfo { host: Host::GitCode, owner: "o".into(), repo: "r".into(), url_token: None, token_secret: None }
}
fn github_source() -> RemoteInfo {
    RemoteInfo { host: Host::GitHub, owner: "o".into(), repo: "r".into(), url_token: None, token_secret: None }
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

    let requests = mock.requests();
    let user = requests.iter().find(|r| r.url.ends_with("/user")).expect("load-replies re-checks the login");
    assert_eq!(user.timeout_ms, Some(crate::api::LOGIN_TIMEOUT_MS));
    assert!(
        mock.tasks().iter().any(|t| t.title == "Loading review replies" && t.ended),
        "load-replies runs inside a cancellable host task that ends with the command: {:?}",
        mock.tasks()
    );
    let disc_urls: Vec<String> = requests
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
        token_secret: None,
    };
    api_get("https://api.github.com/repos/o/r/pulls/42/comments", None, &info).unwrap();
    assert_eq!(bearer_of(&mock.requests()[0]), Some("gh_pat"));

    let gc = RemoteInfo { host: Host::GitCode, ..info };
    api_get("https://api.gitcode.com/api/v5/repos/o/r/pulls/42/comments", None, &gc).unwrap();
    assert_eq!(bearer_of(&mock.requests()[1]), Some("gitcode_pat"));
}

#[test]
fn set_source_migrated_url_token_is_sent_with_bearer_scheme() {
    // P2 regression: set-source stores a URL token in this project + source's
    // `source/<entry>` secret and clears url_token before reload; that reload
    // must still authenticate. The plugin-wide Settings secrets hold sentinel
    // values throughout, so a regression that writes or reads them is caught.
    const SETTINGS_GC: &str = "settings_gc_sentinel";
    const SETTINGS_GH: &str = "settings_gh_sentinel";
    let mock = MockHost::install().with_capabilities(&[
        "storage",
        "secrets",
        "net:api.gitcode.com",
        "net:api.github.com",
        "project.read",
        "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, SETTINGS_GC);
    mock.set_secret(TOKEN_GH, SETTINGS_GH);
    let source = remote_info("https://gitcode.com/o/r.git").unwrap();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&scoped);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-42".into()),
        remotes: vec![("origin".into(), "https://gitcode.com/o/r.git".into())],
        ..Default::default()
    }]);
    mock.on_fetch(|req| {
        let auth = bearer_of(req).unwrap_or("");
        if auth == "SYNTHETIC_TOKEN" || auth == SETTINGS_GC || auth == SETTINGS_GH {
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
    let meta = stored_meta();
    assert!(meta.source_pinned, "set-source must persist an explicit pin");
    assert!(meta.source_token_explicit, "a token pasted into Set source wins over the remote");
    assert_eq!(meta.credential_epoch, CREDENTIAL_EPOCH);
    assert_eq!(
        meta.source.as_ref().and_then(|s| s.token_secret.as_deref()),
        Some(scoped.as_str()),
        "the token is recorded as this project + source's scoped secret"
    );
    assert!(mock.requests().iter().all(|req| bearer_of(req) == Some("SYNTHETIC_TOKEN")));
    // The plugin-wide Settings secrets still hold their sentinels: a request
    // that falls back to them carries the sentinel, never the URL token.
    api_get("https://api.gitcode.com/api/v5/user", None, &gitcode_source()).unwrap();
    assert_eq!(bearer_of(mock.requests().last().unwrap()), Some(SETTINGS_GC));
    api_get("https://api.github.com/user", None, &github_info()).unwrap();
    assert_eq!(bearer_of(mock.requests().last().unwrap()), Some(SETTINGS_GH));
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
        token_secret: None,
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
        token_secret: None,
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
        token_secret: None,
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
    assert!(!meta.source_token_explicit);
    assert_eq!(meta.credential_epoch, 0, "migrated legacy state requires one Reload before writes");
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
        if req.url.ends_with("/user") {
            return json_ok(r#"{"login":"alice"}"#);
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
        if req.url.ends_with("/user") {
            return json_ok(r#"{"login":"bob"}"#);
        }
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
    let requests_before = mock.requests().len();
    plugin.handle("comments", msg(ViewMessage::Reply { comment_id: 42, body: "thanks".into() }), &inv).unwrap();
    let msgs = mock.view_messages();
    let patches: Vec<&str> = msgs[before..].iter().map(|(_, m)| m.as_str()).collect();
    assert_eq!(patches.len(), 1, "{patches:?}");
    // A failed write is the first sign of an account change: the reply still
    // fails, but the login is re-checked (bounded best-effort lookup) and the
    // open snapshot's Edit affordance follows the account behind the credential.
    let requests = mock.requests();
    let user = requests[requests_before..]
        .iter()
        .find(|r| r.url.ends_with("/user"))
        .expect("a failed reply re-checks the login");
    assert_eq!(user.timeout_ms, Some(crate::plugin::BEST_EFFORT_LOGIN_TIMEOUT_MS));
    assert_eq!(stored_meta().me.as_deref(), Some("bob"));
    assert!(
        mock.tasks().iter().any(|t| t.title == "Posting review reply" && t.ended),
        "the reply runs inside a host task that ends with the action: {:?}",
        mock.tasks()
    );
    match serde_json::from_str::<ViewSnapshot>(patches[0]).unwrap() {
        ViewSnapshot::Detail(d) => {
            assert!(d.replies.is_empty(), "a failed reply must not be appended");
            assert!(!d.clear_draft, "a failed reply keeps the draft for retry");
            assert!(d.error.as_deref().is_some_and(|e| e.contains("500")), "{:?}", d.error);
            assert!(!d.is_mine, "the refreshed login (bob) no longer owns alice's comment");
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
        if req.url.ends_with("/user") {
            return json_ok(r#"{"login":"alice"}"#);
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
    let requests = mock.requests();
    let user = requests.iter().find(|r| r.url.ends_with("/user")).expect("add-comment re-checks the login");
    assert_eq!(user.timeout_ms, Some(crate::api::LOGIN_TIMEOUT_MS));
    assert!(
        mock.tasks().iter().any(|t| t.title == "Posting review comment" && t.ended),
        "add-comment runs inside a host task that ends with the command: {:?}",
        mock.tasks()
    );
    let posted = requests.into_iter().find(|r| r.method.eq_ignore_ascii_case("POST")).unwrap();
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

#[test]
fn source_secret_names_are_scoped_deterministic_and_valid_entry_ids() {
    let gc = remote_info("https://gitcode.com/CANN/cann-ops.git").unwrap();
    let a = source_secret_name("scope-a", &gc);
    let b = source_secret_name("scope-b", &gc);
    assert_ne!(a, b, "the same repository in two projects must not share a secret entry");
    assert_eq!(a, source_secret_name("scope-a", &gc), "deterministic for the same scope + source");
    let upper = RemoteInfo { owner: "CANN".into(), repo: "CANN-OPS".into(), ..gc.clone() };
    assert_eq!(a, source_secret_name("scope-a", &upper), "owner/repo case does not change the entry");
    let gh = remote_info("https://github.com/cann/cann-ops.git").unwrap();
    assert_ne!(source_secret_name("scope-a", &gh), a, "different hosts use different entries");
    let entry = source_secret_entry("scope-a", &gc);
    assert!(entry.starts_with("gitcode-cann-cann-ops-"), "{entry}");
    assert_eq!(entry.len(), "gitcode-cann-cann-ops-".len() + 8);
    assert_eq!(a, format!("{SOURCE_SECRET_GROUP}/{entry}"));

    // Long or unusual names stay within the host's entry-id rules.
    let long = RemoteInfo {
        host: Host::GitHub,
        owner: "Owner.With:Odd_Chars-And-A-Long-Name".into(),
        repo: "a-very-long-repository-name-that-keeps-going".into(),
        url_token: None,
        token_secret: None,
    };
    let entry = source_secret_entry("scope", &long);
    assert!(entry.len() <= 64, "{entry}");
    assert!(entry.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit()), "{entry}");
    assert!(
        entry.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.')),
        "{entry}"
    );
    // Degenerate names still produce a usable entry id.
    let empty = RemoteInfo {
        host: Host::GitCode,
        owner: "///".into(),
        repo: String::new(),
        url_token: None,
        token_secret: None,
    };
    assert!(source_secret_entry("scope", &empty).starts_with("gitcode-owner-repo-"));

    // Two repositories or owners in the same project get distinct entries,
    // including names whose 20-char slugs collide.
    let base = RemoteInfo {
        host: Host::GitHub,
        owner: "acme".into(),
        repo: "widget".into(),
        url_token: None,
        token_secret: None,
    };
    let sibling = RemoteInfo { repo: "gadget".into(), ..base.clone() };
    let cousin = RemoteInfo { owner: "other".into(), ..base.clone() };
    let long_a = RemoteInfo {
        owner: "owner-with-a-very-long-shared-prefix-alpha".into(),
        repo: "repo-with-a-very-long-shared-prefix-one".into(),
        ..base.clone()
    };
    let long_b = RemoteInfo {
        owner: "owner-with-a-very-long-shared-prefix-beta".into(),
        repo: "repo-with-a-very-long-shared-prefix-two".into(),
        ..base.clone()
    };
    let entry_a = source_secret_entry("scope", &long_a);
    let entry_b = source_secret_entry("scope", &long_b);
    assert_eq!(
        entry_a.rsplit_once('-').map(|(prefix, _)| prefix),
        entry_b.rsplit_once('-').map(|(prefix, _)| prefix),
        "the colliding names share the same slug prefix: {entry_a} vs {entry_b}"
    );
    let distinct: std::collections::BTreeSet<String> =
        [&base, &sibling, &cousin, &long_a, &long_b].into_iter().map(|i| source_secret_entry("scope", i)).collect();
    assert_eq!(distinct.len(), 5, "repos and owners must never share one scoped entry: {distinct:?}");
}

#[test]
fn authorized_prefers_literal_token_then_scoped_secret_then_settings() {
    let mock = MockHost::install().with_capabilities(&["secrets", "net:api.gitcode.com", "net:api.github.com"]);
    mock.on_fetch(|_| json_ok("[]"));
    mock.set_secret(TOKEN_GITCODE, "settings_pat");
    mock.set_secret("source/gitcode-o-r-00000000", "scoped_pat");

    let scoped =
        RemoteInfo { token_secret: Some("source/gitcode-o-r-00000000".into()), ..gitcode_source() };
    api_get("https://api.gitcode.com/api/v5/user", None, &scoped).unwrap();
    assert_eq!(
        bearer_of(&mock.requests()[0]),
        Some("scoped_pat"),
        "the project + source scoped entry wins over the plugin-wide Settings secret"
    );

    let literal = RemoteInfo { url_token: Some("url_pat".into()), ..scoped.clone() };
    api_get("https://api.gitcode.com/api/v5/user", None, &literal).unwrap();
    assert_eq!(bearer_of(&mock.requests()[1]), Some("url_pat"), "an in-memory URL token wins over stored secrets");

    let missing = RemoteInfo { token_secret: Some("source/gitcode-o-r-ffffffff".into()), ..gitcode_source() };
    api_get("https://api.gitcode.com/api/v5/user", None, &missing).unwrap();
    assert_eq!(bearer_of(&mock.requests()[2]), Some("settings_pat"), "an unset scoped entry falls back to Settings");

    let gh = github_source();
    api_get("https://api.github.com/user", None, &gh).unwrap();
    assert_eq!(bearer_of(&mock.requests()[3]), None, "no credential means an anonymous request");
}

/// Reviewer regression: a token supplied to project B's Set source must stay
/// scoped to project B. Replying to project A's cached thread after visiting
/// B must authenticate with A's own token, never B's, and label the reply
/// with A's login.
#[test]
fn two_projects_keep_url_tokens_scoped_and_reply_with_their_own_credential() {
    const ALICE: &str = "alice_token";
    const BOB: &str = "bob_token";
    const SETTINGS_GC: &str = "settings_gc_sentinel";
    const SETTINGS_GH: &str = "settings_gh_sentinel";
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "net:api.github.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, SETTINGS_GC);
    mock.set_secret(TOKEN_GH, SETTINGS_GH);
    // Project A: remote URL carries Alice's token. Project B: plain remote,
    // Set source pastes Bob's token for the same repository and PR.
    mock.set_vcs_repositories(vec![
        openidea_plugin::RepositoryInfo {
            root: "/project-a".into(),
            branch: Some("pr-7".into()),
            remotes: vec![("origin".into(), format!("https://oauth2:{ALICE}@gitcode.com/o/r.git"))],
            ..Default::default()
        },
        openidea_plugin::RepositoryInfo {
            root: "/project-b".into(),
            branch: Some("main".into()),
            remotes: vec![("origin".into(), "https://gitcode.com/o/r.git".into())],
            ..Default::default()
        },
    ]);
    let source = remote_info("https://gitcode.com/o/r.git").unwrap();
    mock.set_project_root(Some("/project-a"));
    let name_a = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&name_a);
    mock.set_project_root(Some("/project-b"));
    let name_b = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&name_b);
    assert_ne!(name_a, name_b, "each project gets its own secret entry");
    mock.on_fetch(move |req| {
        let auth = bearer_of(req).unwrap_or("");
        let login = if auth == ALICE {
            "alice"
        } else if auth == BOB {
            "bob"
        } else if auth == SETTINGS_GC || auth == SETTINGS_GH {
            "settings"
        } else {
            return Ok(openidea_plugin::HttpResponse {
                status: 401,
                headers: Vec::new(),
                body: b"who are you".to_vec(),
            });
        };
        if req.url.ends_with("/user") {
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        if req.url.ends_with("/pulls/7/files") {
            return json_ok("[]");
        }
        if req.url.contains("/pulls/7/comments?") {
            return json_ok(concat!(
                r#"[{"id":11,"body":"parent","comment_type":"diff_comment","discussion_id":"disc-1","#,
                r#""diff_file":"src/a.rs","diff_position":{"start_new_line":3},"user":{"login":"alice"}}]"#
            ));
        }
        if req.method.eq_ignore_ascii_case("POST") && req.url.ends_with("/discussions/disc-1/comments") {
            return json_ok(r#"{"id":99}"#);
        }
        json_ok("[]")
    });

    let mut plugin = PrReviewLens::default();

    // 1. Project A loads as Alice from its remote URL token.
    mock.set_project_root(Some("/project-a"));
    let inv_a = mock.invocation();
    let result = plugin.run_command("reload", &inv_a, None).unwrap().unwrap();
    assert!(result.contains("Loaded 1 review comments from PR #7"), "{result}");
    let meta_a = stored_meta();
    assert_eq!(meta_a.me.as_deref(), Some("alice"));
    assert_eq!(meta_a.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(name_a.as_str()));
    assert!(openidea_plugin::host::secret_is_set(&name_a));
    assert!(mock.requests().iter().all(|r| bearer_of(r) == Some(ALICE)));

    // 2. Project B runs Set source with Bob's token on the same repository.
    mock.set_project_root(Some("/project-b"));
    let inv_b = mock.invocation();
    let bob_url = format!("https://oauth2:{BOB}@gitcode.com/o/r/pulls/7");
    mock.answer_next_prompt(Some(&[bob_url.as_str()]));
    let before_b = mock.requests().len();
    let result = plugin.run_command("set-source", &inv_b, None).unwrap().unwrap();
    assert!(result.contains("Source set to GitCode o/r PR #7"), "{result}");
    let meta_b = stored_meta();
    assert_eq!(meta_b.me.as_deref(), Some("bob"));
    assert_eq!(meta_b.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(name_b.as_str()));
    assert!(!mock.requests()[before_b..].is_empty());
    assert!(mock.requests()[before_b..].iter().all(|r| bearer_of(r) == Some(BOB)));

    // 3. Back in project A: the cached thread is replied to with A's token.
    mock.set_project_root(Some("/project-a"));
    let inv_a = mock.invocation();
    assert_eq!(stored_meta().me.as_deref(), Some("alice"), "B's account must not overwrite A's cached identity");
    plugin.render("comments", None, &inv_a).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 11 }), &inv_a).unwrap();
    plugin.render("comments", None, &inv_a).unwrap();
    let before_reply = mock.requests().len();
    plugin.handle("comments", msg(ViewMessage::Reply { comment_id: 11, body: "from A".into() }), &inv_a).unwrap();
    let after_reply = mock.requests();
    let posted = after_reply[before_reply..]
        .iter()
        .find(|r| r.method.eq_ignore_ascii_case("POST"))
        .expect("reply POST");
    assert_eq!(posted.url, "https://api.gitcode.com/api/v5/repos/o/r/pulls/7/discussions/disc-1/comments");
    assert_eq!(
        bearer_of(posted),
        Some(ALICE),
        "the reply must authenticate as project A's token, not project B's"
    );
    let comments = stored_comments();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].replies.len(), 1);
    assert_eq!(comments[0].replies[0].author, "alice", "the panel labels the reply with A's login");
    assert_eq!(comments[0].replies[0].body, "from A");
    // Neither token ever reached storage, and no request fell back to or wrote
    // the plugin-wide Settings secrets: they still hold their sentinels.
    let storage = mock.storage();
    assert!(
        storage.values().all(|v| !v.contains(ALICE) && !v.contains(BOB)),
        "a URL token leaked into persisted state: {storage:?}"
    );
    assert!(
        after_reply.iter().all(|r| bearer_of(r) != Some(SETTINGS_GC) && bearer_of(r) != Some(SETTINGS_GH)),
        "a load or reply fell back to the plugin-wide Settings secret"
    );
    api_get("https://api.gitcode.com/api/v5/user", None, &gitcode_source()).unwrap();
    assert_eq!(bearer_of(mock.requests().last().unwrap()), Some(SETTINGS_GC));
    api_get("https://api.github.com/user", None, &github_info()).unwrap();
    assert_eq!(bearer_of(mock.requests().last().unwrap()), Some(SETTINGS_GH));
}

#[test]
fn settings_secret_change_replaces_cached_identity_for_replies_and_edits() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "alice_pat");
    mock.on_fetch(|req| {
        let auth = bearer_of(req).unwrap_or("");
        if req.url.ends_with("/user") {
            let login = match auth {
                "alice_pat" => "alice",
                "bob_pat" => "bob",
                _ => {
                    return Ok(openidea_plugin::HttpResponse {
                        status: 401,
                        headers: Vec::new(),
                        body: b"denied".to_vec(),
                    });
                }
            };
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.method.eq_ignore_ascii_case("POST") && req.url.ends_with("/discussions/disc-1/comments") {
            return json_ok(r#"{"id":99}"#);
        }
        if req.method.eq_ignore_ascii_case("PATCH") && req.url.ends_with("/pulls/comments/42") {
            return json_ok(r#"{"id":42}"#);
        }
        json_ok("[]")
    });
    seed_meta(Meta { pr: Some(7), source: Some(gitcode_source()), me: Some("alice".into()), ..Meta::default() });
    seed_comments(vec![Comment {
        comment_id: 42,
        path: "src/a.rs".into(),
        line: 5,
        author: "alice".into(),
        body: "mine".into(),
        discussion_id: "disc-1".into(),
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();

    // The Settings secret is replaced by another account: the very next reply
    // uses the new account and is labelled with it, without a reload.
    mock.set_secret(TOKEN_GITCODE, "bob_pat");
    plugin.handle("comments", msg(ViewMessage::Reply { comment_id: 42, body: "hi".into() }), &inv).unwrap();
    let requests = mock.requests();
    let user = requests.iter().find(|r| r.url.ends_with("/user")).expect("reply re-checks the login for its label");
    assert_eq!(user.timeout_ms, Some(crate::api::LOGIN_TIMEOUT_MS));
    assert!(
        mock.tasks().iter().any(|t| t.title == "Posting review reply" && t.ended),
        "the reply runs inside a host task that ends with the action: {:?}",
        mock.tasks()
    );
    let post = requests.into_iter().find(|r| r.method.eq_ignore_ascii_case("POST")).expect("reply POST");
    assert_eq!(bearer_of(&post), Some("bob_pat"));
    let cs = stored_comments();
    assert_eq!(cs[0].replies.len(), 1);
    assert_eq!(cs[0].replies[0].author, "bob", "the reply is labelled with the account that posted it");
    assert_eq!(stored_meta().me.as_deref(), Some("bob"));

    // Editing is judged against the current account too: as bob, alice's
    // comment cannot be edited...
    plugin.handle("comments", msg(ViewMessage::Edit { comment_id: 42, body: "hijack".into() }), &inv).unwrap();
    assert_eq!(mock.requests().iter().filter(|r| r.method.eq_ignore_ascii_case("PATCH")).count(), 0);
    let last: String = mock.view_messages().last().unwrap().1.clone();
    match serde_json::from_str::<ViewSnapshot>(&last).unwrap() {
        ViewSnapshot::Detail(d) => {
            assert!(d.error.as_deref().is_some_and(|e| e.contains("only edit your own comments")), "{:?}", d.error);
            assert_eq!(d.raw_body, "mine");
        }
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    // ...and back as alice the edit is allowed and sent with alice's secret.
    mock.set_secret(TOKEN_GITCODE, "alice_pat");
    plugin.handle("comments", msg(ViewMessage::Edit { comment_id: 42, body: "updated".into() }), &inv).unwrap();
    let patch = mock.requests().into_iter().find(|r| r.method.eq_ignore_ascii_case("PATCH")).expect("PATCH");
    assert_eq!(bearer_of(&patch), Some("alice_pat"));
    assert_eq!(stored_comments()[0].body, "updated");
    assert_eq!(stored_meta().me.as_deref(), Some("alice"));
}

#[test]
fn remote_token_rotation_updates_scoped_secret_and_identity() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    let repo = |url: &str| {
        vec![openidea_plugin::RepositoryInfo {
            root: "/project".into(),
            branch: Some("pr-7".into()),
            remotes: vec![("origin".into(), url.to_owned())],
            ..Default::default()
        }]
    };
    mock.set_vcs_repositories(repo("https://oauth2:alice_token@gitcode.com/o/r.git"));
    let source = remote_info("https://gitcode.com/o/r.git").unwrap();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&scoped);
    mock.on_fetch(|req| {
        let auth = bearer_of(req).unwrap_or("");
        let login = match auth {
            "alice_token" | "settings_pat" => "alice",
            "bob_token" => "bob",
            _ => {
                return Ok(openidea_plugin::HttpResponse {
                    status: 401,
                    headers: Vec::new(),
                    body: b"denied".to_vec(),
                });
            }
        };
        if req.url.ends_with("/user") {
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 0 review comments from PR #7"), "{result}");
    assert_eq!(stored_meta().me.as_deref(), Some("alice"));
    assert_eq!(stored_meta().source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped.as_str()));
    assert!(mock.requests().iter().all(|r| bearer_of(r) == Some("alice_token")));
    assert!(
        mock.storage().values().all(|v| !v.contains("alice_token")),
        "the remote URL token leaked into persisted state"
    );
    // The scoped entry really holds ALICE's token: a request built from the
    // persisted source (not the in-memory URL token) authenticates as ALICE.
    assert!(openidea_plugin::host::secret_is_set(&scoped), "the remote token is stored in the scoped entry");
    let stored = stored_meta().source.clone().expect("stored source");
    assert_eq!(stored.token_secret.as_deref(), Some(scoped.as_str()));
    api_get("https://api.gitcode.com/api/v5/user", None, &stored).unwrap();
    assert_eq!(
        bearer_of(mock.requests().last().unwrap()),
        Some("alice_token"),
        "a request through the persisted source uses the stored ALICE token"
    );

    // The remote URL rotates to Bob's token: the next reload overwrites this
    // project + source's entry and re-derives the cached login.
    mock.set_vcs_repositories(repo("https://oauth2:bob_token@gitcode.com/o/r.git"));
    let before = mock.requests().len();
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 0 review comments from PR #7"), "{result}");
    assert_eq!(stored_meta().me.as_deref(), Some("bob"));
    assert_eq!(stored_meta().source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped.as_str()));
    assert!(mock.requests()[before..].iter().all(|r| bearer_of(r) == Some("bob_token")));
    assert!(
        mock.storage().values().all(|v| !v.contains("bob_token") && !v.contains("alice_token")),
        "a rotated remote URL token leaked into persisted state"
    );
    // The rotation really overwrote the scoped entry: a request through the
    // persisted source now authenticates as BOB, not the previous ALICE.
    assert!(openidea_plugin::host::secret_is_set(&scoped), "the rotated remote token overwrites the scoped entry");
    let stored = stored_meta().source.clone().expect("stored source");
    assert_eq!(stored.token_secret.as_deref(), Some(scoped.as_str()));
    api_get("https://api.gitcode.com/api/v5/user", None, &stored).unwrap();
    assert_eq!(
        bearer_of(mock.requests().last().unwrap()),
        Some("bob_token"),
        "a request through the persisted source uses the rotated BOB token"
    );

    // The remote loses its token: the scoped entry is dropped and the load
    // falls back to the Settings secret instead of the stale URL token.
    mock.set_vcs_repositories(repo("https://gitcode.com/o/r.git"));
    mock.set_secret(TOKEN_GITCODE, "settings_pat");
    let before = mock.requests().len();
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 0 review comments from PR #7"), "{result}");
    assert!(!openidea_plugin::host::secret_is_set(&scoped), "a remote without a token drops the stale entry");
    assert_eq!(stored_meta().source.as_ref().and_then(|s| s.token_secret.as_deref()), None);
    assert_eq!(stored_meta().me.as_deref(), Some("alice"));
    assert!(!mock.requests()[before..].is_empty());
    assert!(mock.requests()[before..].iter().all(|r| bearer_of(r) == Some("settings_pat")));
    assert!(
        mock.storage().values().all(|v| !v.contains("bob_token") && !v.contains("alice_token")),
        "a removed remote token must not stay in persisted state"
    );
}

#[test]
fn set_source_without_token_drops_the_sources_scoped_token() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "settings_pat");
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("main".into()),
        remotes: vec![("origin".into(), "https://gitcode.com/fork/r.git".into())],
        ..Default::default()
    }]);
    let source = remote_info("https://gitcode.com/o/r.git").unwrap();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&scoped);
    mock.on_fetch(|req| {
        let auth = bearer_of(req).unwrap_or("");
        let login = match auth {
            "alice_token" => "alice",
            "settings_pat" => "carol",
            _ => {
                return Ok(openidea_plugin::HttpResponse {
                    status: 401,
                    headers: Vec::new(),
                    body: b"denied".to_vec(),
                });
            }
        };
        if req.url.ends_with("/user") {
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();

    // Set source with a token URL pins the source and stores the token under
    // this project + source's entry only.
    mock.answer_next_prompt(Some(&["https://oauth2:alice_token@gitcode.com/o/r/pulls/7"]));
    let result = plugin.run_command("set-source", &inv, None).unwrap().unwrap();
    assert!(result.contains("Source set to GitCode o/r PR #7"), "{result}");
    let meta = stored_meta();
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped.as_str()));
    assert!(openidea_plugin::host::secret_is_set(&scoped));
    assert_eq!(meta.me.as_deref(), Some("alice"));
    assert!(mock.requests().iter().all(|r| bearer_of(r) == Some("alice_token")));

    // Pasting the same URL without a token drops this source's stored entry:
    // requests fall back to the Settings secret and the login follows it.
    mock.answer_next_prompt(Some(&["https://gitcode.com/o/r/pulls/7"]));
    let before = mock.requests().len();
    let result = plugin.run_command("set-source", &inv, None).unwrap().unwrap();
    assert!(result.contains("Source set to GitCode o/r PR #7"), "{result}");
    assert!(!openidea_plugin::host::secret_is_set(&scoped));
    assert_eq!(stored_meta().source.as_ref().and_then(|s| s.token_secret.as_deref()), None);
    assert_eq!(stored_meta().me.as_deref(), Some("carol"));
    assert!(!mock.requests()[before..].is_empty());
    assert!(mock.requests()[before..].iter().all(|r| bearer_of(r) == Some("settings_pat")));
}

#[test]
fn set_source_url_token_requires_a_storable_secret_entry() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("main".into()),
        remotes: vec![("origin".into(), "https://gitcode.com/o/r.git".into())],
        ..Default::default()
    }]);
    // The `source/<entry>` secret cannot be stored (keychain unavailable or
    // entry not allowed): refuse the token instead of silently using another
    // credential or continuing without it — and leave the previous pinned
    // source and its cached comments untouched.
    seed_meta(Meta {
        pr: Some(7),
        source: Some(gitcode_source()),
        forced_pr: Some(7),
        me: Some("alice".into()),
        branch: Some("main".into()),
        ..Meta::default()
    });
    seed_comments(vec![Comment {
        comment_id: 42,
        path: "src/a.rs".into(),
        line: 5,
        author: "alice".into(),
        body: "kept".into(),
        ..Comment::default()
    }]);
    let before_storage = mock.storage();
    mock.answer_next_prompt(Some(&["https://oauth2:alice_token@gitcode.com/r/s/pulls/9"]));
    let mut plugin = PrReviewLens::default();
    let err = plugin.run_command("set-source", &mock.invocation(), None).unwrap_err().to_string();
    assert!(err.contains("could not store this source's token in the host secret store"), "{err}");
    let meta = stored_meta();
    assert_eq!(
        meta.source.as_ref().map(|s| (s.owner.clone(), s.repo.clone())),
        Some(("o".to_owned(), "r".to_owned())),
        "a failed Set source must not replace the previous pinned source"
    );
    assert_eq!(meta.forced_pr, Some(7));
    let comments = stored_comments();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].body, "kept", "a failed Set source must not wipe cached comments");
    assert_eq!(mock.storage(), before_storage, "a failed Set source must not write storage");
    assert!(mock.requests().is_empty(), "no request may be made without the credential");
    assert!(mock.storage().values().all(|v| !v.contains("alice_token")));
}

#[test]
fn pinned_plain_source_follows_same_repo_remote_token_rotation() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    let repo = |url: &str| {
        vec![openidea_plugin::RepositoryInfo {
            root: "/project".into(),
            branch: Some("pr-7".into()),
            remotes: vec![("origin".into(), url.to_owned())],
            ..Default::default()
        }]
    };
    mock.set_vcs_repositories(repo("https://oauth2:alice_token@gitcode.com/o/r.git"));
    let source = remote_info("https://gitcode.com/o/r.git").unwrap();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&scoped);
    mock.on_fetch(|req| {
        let auth = bearer_of(req).unwrap_or("");
        let login = match auth {
            "alice_token" => "alice",
            "bob_token" => "bob",
            "settings_pat" => "carol",
            _ => {
                return Ok(openidea_plugin::HttpResponse {
                    status: 401,
                    headers: Vec::new(),
                    body: b"denied".to_vec(),
                });
            }
        };
        if req.url.ends_with("/user") {
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    // Set source with a plain URL: it owns no token, so the harvested remote
    // token is never frozen into the pinned source.
    mock.answer_next_prompt(Some(&["https://gitcode.com/o/r/pulls/7"]));
    let result = plugin.run_command("set-source", &inv, None).unwrap().unwrap();
    assert!(result.contains("Source set to GitCode o/r PR #7"), "{result}");
    let meta = stored_meta();
    assert!(meta.source_pinned);
    assert!(!meta.source_token_explicit, "a plain Set source does not own a token");
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped.as_str()));
    assert_eq!(meta.me.as_deref(), Some("alice"));
    assert!(mock.requests().iter().all(|r| bearer_of(r) == Some("alice_token")));

    // The remote URL rotates to Bob: the pinned source follows it.
    mock.set_vcs_repositories(repo("https://oauth2:bob_token@gitcode.com/o/r.git"));
    let before = mock.requests().len();
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 0 review comments from PR #7"), "{result}");
    let meta = stored_meta();
    assert!(meta.source_pinned, "reload keeps the pin");
    assert!(!meta.source_token_explicit);
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped.as_str()));
    assert_eq!(meta.me.as_deref(), Some("bob"));
    assert!(!mock.requests()[before..].is_empty());
    assert!(mock.requests()[before..].iter().all(|r| bearer_of(r) == Some("bob_token")));

    // The remote loses its token: the harvested entry is dropped and the
    // Settings secret applies.
    mock.set_vcs_repositories(repo("https://gitcode.com/o/r.git"));
    mock.set_secret(TOKEN_GITCODE, "settings_pat");
    let before = mock.requests().len();
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 0 review comments from PR #7"), "{result}");
    assert!(!openidea_plugin::host::secret_is_set(&scoped));
    let meta = stored_meta();
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), None);
    assert_eq!(meta.me.as_deref(), Some("carol"));
    assert!(!mock.requests()[before..].is_empty());
    assert!(mock.requests()[before..].iter().all(|r| bearer_of(r) == Some("settings_pat")));
}

#[test]
fn deleting_the_scoped_secret_falls_back_to_the_same_repo_remote() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![(
            "origin".into(),
            "https://oauth2:alice_token@gitcode.com/o/r.git".into(),
        )],
        ..Default::default()
    }]);
    let source = remote_info("https://gitcode.com/o/r.git").unwrap();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&scoped);
    mock.on_fetch(|req| {
        let auth = bearer_of(req).unwrap_or("");
        let login = match auth {
            "alice_token" => "alice",
            "bob_token" => "bob",
            _ => {
                return Ok(openidea_plugin::HttpResponse {
                    status: 401,
                    headers: Vec::new(),
                    body: b"denied".to_vec(),
                });
            }
        };
        if req.url.ends_with("/user") {
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    // Set source supplies Bob's token: it wins over the same-repo remote.
    mock.answer_next_prompt(Some(&["https://oauth2:bob_token@gitcode.com/o/r/pulls/7"]));
    let result = plugin.run_command("set-source", &inv, None).unwrap().unwrap();
    assert!(result.contains("Source set to GitCode o/r PR #7"), "{result}");
    let meta = stored_meta();
    assert!(meta.source_token_explicit);
    assert_eq!(meta.me.as_deref(), Some("bob"));
    assert!(mock.requests().iter().all(|r| bearer_of(r) == Some("bob_token")));

    // The user removes the scoped entry in Settings: the next Reload falls
    // back to the same-repo remote instead of the vanished token.
    assert!(openidea_plugin::host::secret_delete(&scoped).is_ok());
    let before = mock.requests().len();
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 0 review comments from PR #7"), "{result}");
    let meta = stored_meta();
    assert!(!meta.source_token_explicit, "the explicit token is gone; the source follows the remote again");
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped.as_str()));
    assert_eq!(meta.me.as_deref(), Some("alice"));
    assert!(!mock.requests()[before..].is_empty());
    assert!(mock.requests()[before..].iter().all(|r| bearer_of(r) == Some("alice_token")));
    assert!(openidea_plugin::host::secret_is_set(&scoped), "the remote token is stored again");
}

#[test]
fn reload_fails_when_the_url_token_cannot_be_stored() {
    const ALICE: &str = "alice_token";
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), format!("https://oauth2:{ALICE}@gitcode.com/o/r.git"))],
        ..Default::default()
    }]);
    // `source/<entry>` is not storable (keychain unavailable / undeclared):
    // the load must fail instead of committing a source that would later
    // write with another credential.
    mock.on_fetch(|req| {
        if bearer_of(req) == Some(ALICE) {
            json_ok("[]")
        } else {
            Ok(openidea_plugin::HttpResponse { status: 401, headers: Vec::new(), body: b"denied".to_vec() })
        }
    });
    let mut plugin = PrReviewLens::default();
    let err = plugin.run_command("reload", &mock.invocation(), None).unwrap_err().to_string();
    assert!(err.contains("could not store the token from the repository URL in the host secret store"), "{err}");
    let meta = stored_meta();
    assert!(meta.source.is_none(), "a failed load must not commit the source: {meta:?}");
    assert!(meta.pr.is_none());
    assert!(meta.me.is_none());
    assert_eq!(
        meta.failed_branch.as_deref(),
        Some("pr-7"),
        "a credential-store failure stops automatic retries on this branch"
    );
    assert!(mock.storage().values().all(|v| !v.contains(ALICE)), "the token leaked into persisted state");
    assert!(!mock.requests().is_empty(), "the load must fetch with the URL token before failing to store it");
    assert!(mock.requests().iter().all(|r| bearer_of(r) == Some(ALICE)));
}

#[test]
fn failed_reload_after_remote_token_rotation_keeps_previous_credential_and_identity() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    const ALICE: &str = "alice_token";
    const BOB: &str = "bob_token";
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    let repo = |url: &str| {
        vec![openidea_plugin::RepositoryInfo {
            root: "/project".into(),
            branch: Some("feat/x".into()),
            remotes: vec![("origin".into(), url.to_owned())],
            ..Default::default()
        }]
    };
    mock.set_vcs_repositories(repo(&format!("https://oauth2:{ALICE}@gitcode.com/o/r.git")));
    let source = remote_info("https://gitcode.com/o/r.git").unwrap();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&scoped);
    let fail_list = Arc::new(AtomicBool::new(false));
    let fail_flag = Arc::clone(&fail_list);
    mock.on_fetch(move |req| {
        let auth = bearer_of(req).unwrap_or("");
        let login = match auth {
            ALICE => "alice",
            BOB => "bob",
            _ => {
                return Ok(openidea_plugin::HttpResponse {
                    status: 401,
                    headers: Vec::new(),
                    body: b"denied".to_vec(),
                });
            }
        };
        if req.url.contains("/pulls?") {
            if fail_flag.load(Ordering::SeqCst) {
                return Ok(openidea_plugin::HttpResponse {
                    status: 500,
                    headers: Vec::new(),
                    body: b"boom".to_vec(),
                });
            }
            return json_ok(r#"[{"number":7,"state":"open","head":{"ref":"feat/x"}}]"#);
        }
        if req.url.ends_with("/user") {
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        if req.url.contains("/pulls/7/comments") {
            return json_ok(concat!(
                r#"[{"id":11,"body":"parent","comment_type":"diff_comment","discussion_id":"disc-1","#,
                r#""diff_file":"src/a.rs","diff_position":{"start_new_line":3},"user":{"login":"alice"}}]"#
            ));
        }
        if req.method.eq_ignore_ascii_case("POST") && req.url.ends_with("/discussions/disc-1/comments") {
            return json_ok(r#"{"id":99}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 1 review comments from PR #7"), "{result}");
    let meta = stored_meta();
    assert_eq!(meta.me.as_deref(), Some("alice"));
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped.as_str()));

    // The remote rotates to Bob, but the reload fails before committing (the
    // PR lookup returns 500): the previous credential and cached identity stay.
    mock.set_vcs_repositories(repo(&format!("https://oauth2:{BOB}@gitcode.com/o/r.git")));
    fail_list.store(true, Ordering::SeqCst);
    let before = mock.requests().len();
    let err = plugin.run_command("reload", &inv, None).unwrap_err().to_string();
    assert!(err.contains("500"), "{err}");
    assert!(
        mock.requests()[before..].iter().all(|r| bearer_of(r) == Some(BOB)),
        "the failed load itself used the rotated token"
    );
    let meta = stored_meta();
    assert_eq!(meta.me.as_deref(), Some("alice"), "a failed load must not change the cached identity");
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped.as_str()));
    assert!(openidea_plugin::host::secret_is_set(&scoped));

    // The next reply still posts with Alice's token and is labelled Alice.
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 11 }), &inv).unwrap();
    let before_reply = mock.requests().len();
    plugin.handle("comments", msg(ViewMessage::Reply { comment_id: 11, body: "still alice".into() }), &inv).unwrap();
    let after_reply = mock.requests();
    let posted = after_reply[before_reply..]
        .iter()
        .find(|r| r.method.eq_ignore_ascii_case("POST"))
        .expect("reply POST");
    assert_eq!(bearer_of(posted), Some(ALICE), "the reply must use the last committed credential");
    let cs = stored_comments();
    let c = cs.iter().find(|c| c.comment_id == 11).expect("comment 11");
    assert_eq!(c.replies.len(), 1);
    assert_eq!(c.replies[0].author, "alice");
    assert_eq!(stored_meta().me.as_deref(), Some("alice"));
}

#[test]
fn load_replies_refreshes_the_cached_identity_after_an_account_change() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "alice_pat");
    seed_meta(Meta {
        pr: Some(7),
        source: Some(gitcode_source()),
        me: Some("alice".into()),
        ..Meta::default()
    });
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
        if req.url.contains("/merge_requests/7/discussions") {
            return json_ok(concat!(
                r#"{"end_id":43,"end_system_id":42,"data":[{"id":"disc-1","notes":["#,
                r#"{"id":42,"system":false,"author":{"username":"alice"},"body":"parent"},"#,
                r#"{"id":43,"system":false,"author":{"username":"bob"},"body":"the reply"}"#,
                r#"]}]}"#
            ));
        }
        if req.url.ends_with("/user") {
            let login = match bearer_of(req).unwrap_or("") {
                "alice_pat" => "alice",
                "bob_pat" => "bob",
                _ => {
                    return Ok(openidea_plugin::HttpResponse {
                        status: 401,
                        headers: Vec::new(),
                        body: b"denied".to_vec(),
                    });
                }
            };
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.run_command("load-replies", &inv, None).unwrap().unwrap();
    assert_eq!(stored_meta().me.as_deref(), Some("alice"));
    assert_eq!(stored_comments()[0].replies.len(), 1);

    // The Settings secret now belongs to another account: load-replies
    // re-derives the login instead of keeping the cached one.
    mock.set_secret(TOKEN_GITCODE, "bob_pat");
    plugin.run_command("load-replies", &inv, None).unwrap().unwrap();
    assert_eq!(stored_meta().me.as_deref(), Some("bob"));

    // A credential the host rejects clears the cached identity rather than
    // leaving a stale login behind.
    mock.set_secret(TOKEN_GITCODE, "bad_pat");
    plugin.run_command("load-replies", &inv, None).unwrap().unwrap();
    assert_eq!(stored_meta().me, None);
}

#[test]
fn github_url_token_is_scoped_to_project_and_source() {
    const REMOTE_GH_PAT: &str = "gh_url_token";
    const SOURCE_TOKEN: &str = "gh_pasted_token";
    const PROJECT_B_TOKEN: &str = "project_b_github_token";
    const SETTINGS_GH: &str = "gh_settings_sentinel";
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.github.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GH, SETTINGS_GH);
    let repo = |root: &str, url: &str| openidea_plugin::RepositoryInfo {
        root: root.into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), url.to_owned())],
        ..Default::default()
    };
    let project_b_url = format!("https://oauth2:{PROJECT_B_TOKEN}@github.com/o/r.git");
    mock.set_vcs_repositories(vec![
        repo("/project", &format!("https://oauth2:{REMOTE_GH_PAT}@github.com/o/r.git")),
        repo("/project-b", &project_b_url),
    ]);
    let source = github_source();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&scoped);
    mock.on_fetch(|req| {
        let auth = bearer_of(req).unwrap_or("");
        if auth != REMOTE_GH_PAT
            && auth != SOURCE_TOKEN
            && auth != PROJECT_B_TOKEN
            && auth != SETTINGS_GH
        {
            return Ok(openidea_plugin::HttpResponse { status: 401, headers: Vec::new(), body: b"denied".to_vec() });
        }
        if req.url.ends_with("/pulls/7") {
            let accept = req
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("accept"))
                .map(|(_, value)| value.as_str())
                .unwrap_or("");
            if accept.contains("diff") {
                return json_ok("");
            }
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        if req.url.ends_with("/user") {
            return json_ok(r#"{"login":"settings"}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    let leaked = |token: &str| mock.storage().values().any(|v| v.contains(token));

    // 1. A GitHub remote URL token is stored under this project + source only.
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 0 review comments from PR #7"), "{result}");
    let meta = stored_meta();
    assert!(!meta.source_token_explicit);
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped.as_str()));
    assert!(openidea_plugin::host::secret_is_set(&scoped));
    assert!(!mock.requests().is_empty());
    assert!(mock.requests().iter().all(|r| bearer_of(r) == Some(REMOTE_GH_PAT)));
    assert!(!leaked(REMOTE_GH_PAT), "a GitHub URL token leaked into persisted state");
    api_get("https://api.github.com/user", None, &github_source()).unwrap();
    assert_eq!(
        bearer_of(mock.requests().last().unwrap()),
        Some(SETTINGS_GH),
        "the plugin-wide gh secret is untouched"
    );

    // 2. Set source with a token URL: the token is scoped to this source and
    // wins over the remote.
    mock.answer_next_prompt(Some(&[&format!("https://oauth2:{SOURCE_TOKEN}@github.com/o/r/pulls/7")]));
    let before = mock.requests().len();
    let result = plugin.run_command("set-source", &inv, None).unwrap().unwrap();
    assert!(result.contains("Source set to GitHub o/r PR #7"), "{result}");
    let meta = stored_meta();
    assert!(meta.source_token_explicit);
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped.as_str()));
    assert!(!mock.requests()[before..].is_empty());
    assert!(mock.requests()[before..].iter().all(|r| bearer_of(r) == Some(SOURCE_TOKEN)));
    assert!(!leaked(SOURCE_TOKEN), "the Set source token leaked into persisted state");

    // 2b. A second project with the same repository gets its own entry and
    // uses its own remote token, never project A's Set source token.
    mock.set_project_root(Some("/project-b"));
    let inv_b = mock.invocation();
    let scoped_b = source_secret_name(&state_scope(), &source);
    assert_ne!(scoped_b, scoped, "the same repository in another project must use another entry");
    mock.declare_secret(&scoped_b);
    let before_b = mock.requests().len();
    let result = plugin.run_command("reload", &inv_b, None).unwrap().unwrap();
    assert!(result.contains("Loaded 0 review comments from PR #7"), "{result}");
    let meta_b = stored_meta();
    assert_eq!(meta_b.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped_b.as_str()));
    assert!(openidea_plugin::host::secret_is_set(&scoped_b));
    assert!(openidea_plugin::host::secret_is_set(&scoped), "project A's entry is untouched");
    assert!(!mock.requests()[before_b..].is_empty());
    assert!(mock.requests()[before_b..].iter().all(|r| bearer_of(r) == Some(PROJECT_B_TOKEN)));
    assert!(!leaked(PROJECT_B_TOKEN), "project B's URL token leaked into persisted state");

    // 2c. Back in project A: its own explicit token is used again, not B's.
    mock.set_project_root(Some("/project"));
    let inv = mock.invocation();
    let before_a = mock.requests().len();
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 0 review comments from PR #7"), "{result}");
    let meta_a = stored_meta();
    assert_eq!(meta_a.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped.as_str()));
    assert!(!mock.requests()[before_a..].is_empty());
    assert!(
        mock.requests()[before_a..].iter().all(|r| bearer_of(r) == Some(SOURCE_TOKEN)),
        "project A's Set source token must not be replaced by project B's"
    );

    // 3. With the remote token gone, a plain Set source drops the scoped entry
    // and falls back to the gh Settings secret.
    mock.set_vcs_repositories(vec![
        repo("/project", "https://github.com/o/r.git"),
        repo("/project-b", &project_b_url),
    ]);
    mock.answer_next_prompt(Some(&["https://github.com/o/r/pulls/7"]));
    let before = mock.requests().len();
    let result = plugin.run_command("set-source", &inv, None).unwrap().unwrap();
    assert!(result.contains("Source set to GitHub o/r PR #7"), "{result}");
    assert!(!openidea_plugin::host::secret_is_set(&scoped), "a plain Set source drops the source's token");
    let meta = stored_meta();
    assert!(!meta.source_token_explicit);
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), None);
    assert!(!mock.requests()[before..].is_empty());
    assert!(mock.requests()[before..].iter().all(|r| bearer_of(r) == Some(SETTINGS_GH)));
    assert!(
        !leaked(REMOTE_GH_PAT) && !leaked(SOURCE_TOKEN) && !leaked(PROJECT_B_TOKEN),
        "no token may be persisted after a plain Set source"
    );
}

#[test]
fn opening_a_thread_refreshes_edit_affordance_after_account_change() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "alice_pat");
    mock.on_fetch(|req| {
        if req.url.ends_with("/user") {
            let login = match bearer_of(req).unwrap_or("") {
                "alice_pat" => "alice",
                "bob_pat" => "bob",
                _ => {
                    return Ok(openidea_plugin::HttpResponse {
                        status: 401,
                        headers: Vec::new(),
                        body: b"denied".to_vec(),
                    });
                }
            };
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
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
            body: "alice's".into(),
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
    let detail_snapshot = |plugin: &mut PrReviewLens| -> DetailSnapshot {
        plugin.handle("comments", msg(ViewMessage::SetFilter { filter: "all".into() }), &inv).unwrap();
        let last = mock.view_messages().last().unwrap().1.clone();
        match serde_json::from_str::<ViewSnapshot>(&last).unwrap() {
            ViewSnapshot::Detail(d) => d,
            other => panic!("expected detail snapshot, got {other:?}"),
        }
    };
    // Rendering a thread schedules one bounded login re-check; firing the
    // timer performs it outside render.
    let fire_identity_refresh = |plugin: &mut PrReviewLens| {
        let ev = mock
            .fire_timer(crate::plugin::IDENTITY_TIMER)
            .expect("rendering a thread frame must schedule the identity re-check");
        plugin.handle_events(&[ev], &inv);
    };
    let last_detail = || -> DetailSnapshot {
        let last = mock.view_messages().last().unwrap().1.clone();
        match serde_json::from_str::<ViewSnapshot>(&last).unwrap() {
            ViewSnapshot::Detail(d) => d,
            other => panic!("expected detail snapshot, got {other:?}"),
        }
    };

    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    assert_eq!(
        mock.timers().get(crate::plugin::IDENTITY_TIMER),
        Some(&crate::plugin::IDENTITY_REFRESH_DELAY_MS),
        "a thread render schedules the bounded identity re-check"
    );
    assert!(mock.requests().is_empty(), "render stays offline and only schedules the login re-check");
    fire_identity_refresh(&mut plugin);
    assert_eq!(mock.requests().len(), 1, "the timer performs one bounded login lookup");
    assert_eq!(
        mock.requests()[0].timeout_ms,
        Some(crate::plugin::BEST_EFFORT_LOGIN_TIMEOUT_MS),
        "the best-effort re-check is bounded well inside the 5 s event budget"
    );
    let d = detail_snapshot(&mut plugin);
    assert_eq!(d.comment_id, 42);
    assert!(d.is_mine, "as alice, alice's comment is editable");

    // The Settings account is replaced by bob: the re-check patches the open
    // snapshot with the new login without a reload.
    mock.set_secret(TOKEN_GITCODE, "bob_pat");
    plugin.handle("comments", msg(ViewMessage::Open { id: 43 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    fire_identity_refresh(&mut plugin);
    assert_eq!(stored_meta().me.as_deref(), Some("bob"));
    let d = last_detail();
    assert_eq!(d.comment_id, 43);
    assert!(d.is_mine, "the identity timer patches the open snapshot: as bob, bob's comment is editable");
    let d = detail_snapshot(&mut plugin);
    assert_eq!(d.comment_id, 43);
    assert!(d.is_mine, "as bob, bob's comment is editable");

    // Alice's thread is no longer editable as bob.
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    fire_identity_refresh(&mut plugin);
    let d = detail_snapshot(&mut plugin);
    assert_eq!(d.comment_id, 42);
    assert!(!d.is_mine, "as bob, alice's comment is not editable");

    // A failing login lookup keeps the last confirmed identity for the
    // affordance; writes still re-check strictly and refuse.
    mock.set_secret(TOKEN_GITCODE, "bad_pat");
    plugin.handle("comments", msg(ViewMessage::Open { id: 43 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    fire_identity_refresh(&mut plugin);
    assert_eq!(stored_meta().me.as_deref(), Some("bob"));
    let d = detail_snapshot(&mut plugin);
    assert_eq!(d.comment_id, 43);
    assert!(d.is_mine);
    let before_edit = mock.requests().len();
    plugin.handle("comments", msg(ViewMessage::Edit { comment_id: 43, body: "changed".into() }), &inv).unwrap();
    let after_edit = mock.requests();
    assert!(
        after_edit.iter().all(|r| !r.method.eq_ignore_ascii_case("PATCH")),
        "edit must not send a PATCH when the login cannot be determined"
    );
    assert!(after_edit[before_edit..].iter().any(|r| r.url.ends_with("/user")), "edit re-checks the login");
    let strict_user =
        after_edit[before_edit..].iter().find(|r| r.url.ends_with("/user")).expect("edit re-checks the login");
    assert_eq!(
        strict_user.timeout_ms,
        Some(crate::api::LOGIN_TIMEOUT_MS),
        "the strict write-path lookup uses its own timeout inside a 60 s task"
    );
    assert!(
        mock.tasks().iter().any(|t| t.title == "Saving review comment" && t.ended),
        "edit runs inside a host task that ends with the action: {:?}",
        mock.tasks()
    );
    let d = last_detail();
    assert!(
        d.error.as_deref().is_some_and(|e| e.contains("could not determine your login, so editing is disabled")),
        "{:?}",
        d.error
    );
    let stored = stored_comments();
    let c43 = stored.iter().find(|c| c.comment_id == 43).unwrap();
    assert_eq!(c43.body, "bob's", "a refused edit must not change the comment");

    // Re-opening a thread after an account change rebuilds the frame; render
    // still schedules a re-check that patches the open snapshot in place. The
    // failed edit cleared the cached login (None), so alice's thread flips
    // from not editable to editable when the timer confirms alice again.
    mock.set_secret(TOKEN_GITCODE, "alice_pat");
    mock.open_editor("/project/src/a.rs", "rust", "line\nline\nline\nline\nline\n", &[(5, 0, 5, 0)]);
    plugin.run_command("show-comments", &inv, Some("5")).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    let before_reopen = last_detail();
    assert_eq!(before_reopen.comment_id, 43);
    assert!(!before_reopen.is_mine, "the cached login is still unknown before the re-check");
    let messages_before = mock.view_messages().len();
    fire_identity_refresh(&mut plugin);
    assert_eq!(stored_meta().me.as_deref(), Some("alice"));
    assert_eq!(
        mock.view_messages().len(),
        messages_before + 1,
        "the timer patches the reopened thread's snapshot in place"
    );
    let d = last_detail();
    assert_eq!(d.comment_id, 42);
    assert!(d.is_mine, "re-opening the thread re-checks the login and patches its Edit affordance");
    assert!(d.rev > before_reopen.rev, "the patched snapshot is a fresh revision: {} vs {}", d.rev, before_reopen.rev);
}

#[test]
fn reopening_the_thread_already_on_screen_refreshes_its_edit_affordance() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "alice_pat");
    mock.on_fetch(|req| {
        if req.url.ends_with("/user") {
            let login = match bearer_of(req).unwrap_or("") {
                "alice_pat" => "alice",
                "bob_pat" => "bob",
                _ => {
                    return Ok(openidea_plugin::HttpResponse {
                        status: 401,
                        headers: Vec::new(),
                        body: b"denied".to_vec(),
                    });
                }
            };
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        json_ok("[]")
    });
    seed_meta(Meta { pr: Some(7), source: Some(gitcode_source()), me: Some("alice".into()), ..Meta::default() });
    seed_comments(vec![Comment {
        comment_id: 42,
        path: "src/a.rs".into(),
        line: 5,
        author: "alice".into(),
        body: "mine".into(),
        discussion_id: "disc-1".into(),
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    // The frame is now Detail(42). The Settings account changes while the
    // thread stays on screen; re-opening the same thread must re-check the
    // login and patch the snapshot even though the frame id is unchanged.
    mock.set_secret(TOKEN_GITCODE, "bob_pat");
    let requests_before = mock.requests().len();
    let messages_before = mock.view_messages().len();
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    let requests = mock.requests();
    let user = requests[requests_before..]
        .iter()
        .find(|r| r.url.ends_with("/user"))
        .expect("re-opening the open thread re-checks the login");
    assert_eq!(user.timeout_ms, Some(crate::plugin::BEST_EFFORT_LOGIN_TIMEOUT_MS));
    assert_eq!(stored_meta().me.as_deref(), Some("bob"));
    assert_eq!(mock.view_messages().len(), messages_before + 1, "the open snapshot is patched in place");
    let last = mock.view_messages().last().unwrap().1.clone();
    match serde_json::from_str::<ViewSnapshot>(&last).unwrap() {
        ViewSnapshot::Detail(d) => {
            assert_eq!(d.comment_id, 42);
            assert!(!d.is_mine, "the re-opened snapshot reflects the new account");
        }
        other => panic!("expected detail snapshot, got {other:?}"),
    }
}

#[test]
fn legacy_metadata_requires_one_reload_before_writes() {
    const ALICE: &str = "alice_token";
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "bob_pat");
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), format!("https://oauth2:{ALICE}@gitcode.com/o/r.git"))],
        ..Default::default()
    }]);
    let source = remote_info("https://gitcode.com/o/r.git").unwrap();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&scoped);
    mock.on_fetch(|req| {
        let auth = bearer_of(req).unwrap_or("");
        let login = match auth {
            ALICE => "alice",
            "bob_pat" => "bob",
            _ => {
                return Ok(openidea_plugin::HttpResponse {
                    status: 401,
                    headers: Vec::new(),
                    body: b"denied".to_vec(),
                });
            }
        };
        if req.url.ends_with("/user") {
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.method.eq_ignore_ascii_case("POST") && req.url.ends_with("/discussions/disc-1/comments") {
            return json_ok(r#"{"id":99}"#);
        }
        if req.method.eq_ignore_ascii_case("PUT") {
            return json_ok("{}");
        }
        if req.method.eq_ignore_ascii_case("POST") && req.url.ends_with("/pulls/7/comments") {
            return json_ok(r#"{"id":55,"discussion_id":"disc-new"}"#);
        }
        if req.url.ends_with("/pulls/7/files") {
            return json_ok(concat!(
                r#"[{"filename":"src/a.rs","patch":{"new_path":"src/a.rs","#,
                r#""diff":"@@ -1,4 +1,5 @@\n a\n b\n c\n d\n+added\n"}}]"#
            ));
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        if req.url.contains("/pulls/7/comments") {
            return json_ok(concat!(
                r#"[{"id":42,"body":"parent","comment_type":"diff_comment","discussion_id":"disc-1","#,
                r#""diff_file":"src/a.rs","diff_position":{"start_new_line":5},"user":{"login":"alice"}}]"#
            ));
        }
        json_ok("[]")
    });
    // Pre-1.3.1 metadata: no credential_epoch, no source_token_explicit, and a
    // source without token_secret (1.3.0 fell back to the plugin-wide secret).
    let scope = state_scope();
    let legacy_meta = serde_json::json!({
        "pr": 7,
        "source": {"host": "GitCode", "owner": "o", "repo": "r", "url_token": null},
        "forced_pr": null,
        "me": "alice",
        "branch": null,
        "failed_branch": null
    });
    openidea_plugin::host::storage::set(&crate::state::meta_key(&scope), &legacy_meta.to_string()).unwrap();
    seed_comments(vec![Comment {
        comment_id: 42,
        path: "src/a.rs".into(),
        line: 5,
        author: "alice".into(),
        body: "parent".into(),
        discussion_id: "disc-1".into(),
        ..Comment::default()
    }]);

    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    assert!(mock.requests().is_empty(), "epoch-0 state must not use a credential before Reload");

    plugin.handle("comments", msg(ViewMessage::Reply { comment_id: 42, body: "hi".into() }), &inv).unwrap();
    let last = mock.view_messages().last().unwrap().1.clone();
    match serde_json::from_str::<ViewSnapshot>(&last).unwrap() {
        ViewSnapshot::Detail(d) => {
            assert!(d.error.as_deref().is_some_and(|e| e.contains("run Reload once after upgrading")), "{:?}", d.error);
        }
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    plugin.handle("comments", msg(ViewMessage::Edit { comment_id: 42, body: "updated".into() }), &inv).unwrap();
    let last = mock.view_messages().last().unwrap().1.clone();
    match serde_json::from_str::<ViewSnapshot>(&last).unwrap() {
        ViewSnapshot::Detail(d) => {
            assert!(d.error.as_deref().is_some_and(|e| e.contains("run Reload once after upgrading")), "{:?}", d.error);
            assert_eq!(d.raw_body, "parent");
        }
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    // Resolving and new comments are refused from epoch-0 state too.
    plugin.handle("comments", msg(ViewMessage::SetResolved { comment_id: 42, resolved: true }), &inv).unwrap();
    let last = mock.view_messages().last().unwrap().1.clone();
    match serde_json::from_str::<ViewSnapshot>(&last).unwrap() {
        ViewSnapshot::Detail(d) => {
            assert!(d.error.as_deref().is_some_and(|e| e.contains("run Reload once after upgrading")), "{:?}", d.error);
        }
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    assert!(!stored_comments()[0].resolved, "a refused resolve must not flip the cached thread");
    mock.open_editor("/project/src/a.rs", "rust", "fn main() {}\n", &[(4, 0, 4, 0)]);
    let err = plugin.run_command("add-comment", &inv, Some("5")).unwrap_err().to_string();
    assert!(err.contains("run Reload once after upgrading"), "{err}");
    let err = plugin.run_command("load-replies", &inv, None).unwrap_err().to_string();
    assert!(err.contains("run Reload once after upgrading"), "{err}");
    assert!(mock.requests().is_empty(), "no write or refresh may be sent from epoch-0 state");

    // One Reload re-resolves the source under the scoped credential rules.
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 1 review comments from PR #7"), "{result}");
    let meta = stored_meta();
    assert_eq!(meta.credential_epoch, CREDENTIAL_EPOCH);
    assert_eq!(meta.me.as_deref(), Some("alice"));
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped.as_str()));
    assert!(!meta.source_token_explicit);
    assert!(openidea_plugin::host::secret_is_set(&scoped));
    assert!(mock.requests().iter().all(|r| bearer_of(r) == Some(ALICE)), "the reload must not use the stale bob_pat");
    assert!(mock.storage().values().all(|v| !v.contains(ALICE)), "the token leaked into persisted state");

    // Writes work again and use the re-resolved credential.
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    let before = mock.requests().len();
    plugin.handle("comments", msg(ViewMessage::Reply { comment_id: 42, body: "now alice".into() }), &inv).unwrap();
    let after = mock.requests();
    let posted = after[before..]
        .iter()
        .find(|r| r.method.eq_ignore_ascii_case("POST"))
        .expect("reply POST");
    assert_eq!(bearer_of(posted), Some(ALICE));
    assert_eq!(stored_comments()[0].replies.last().unwrap().author, "alice");

    // Resolve and new comments work again with the re-resolved credential.
    plugin.handle("comments", msg(ViewMessage::SetResolved { comment_id: 42, resolved: true }), &inv).unwrap();
    assert!(stored_comments()[0].resolved);
    let all_requests = mock.requests();
    let put = all_requests.iter().rev().find(|r| r.method.eq_ignore_ascii_case("PUT")).expect("resolve PUT");
    assert_eq!(bearer_of(put), Some(ALICE));
    mock.answer_next_prompt(Some(&["from the upgraded flow"]));
    let before_add = mock.requests().len();
    let result = plugin.run_command("add-comment", &inv, Some("5")).unwrap().unwrap();
    assert!(result.contains("Comment posted on line 5"), "{result}");
    let add_requests = mock.requests();
    let posted = add_requests[before_add..]
        .iter()
        .find(|r| r.method.eq_ignore_ascii_case("POST"))
        .expect("new comment POST");
    assert_eq!(bearer_of(posted), Some(ALICE));
    let cs = stored_comments();
    let added = cs.iter().find(|c| c.comment_id == 55).expect("new comment");
    assert_eq!(added.author, "alice");
}

#[test]
fn reload_keeps_you_replies_when_the_account_changed() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    const ALICE: &str = "alice_token";
    const BOB: &str = "bob_token";
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_setting("refreshRepliesOnReload", "false");
    let repo = |url: &str| {
        vec![openidea_plugin::RepositoryInfo {
            root: "/project".into(),
            branch: Some("pr-7".into()),
            remotes: vec![("origin".into(), url.to_owned())],
            ..Default::default()
        }]
    };
    mock.set_vcs_repositories(repo(&format!("https://oauth2:{ALICE}@gitcode.com/o/r.git")));
    let source = remote_info("https://gitcode.com/o/r.git").unwrap();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&scoped);
    let user_ok = Arc::new(AtomicBool::new(false));
    let user_flag = Arc::clone(&user_ok);
    mock.on_fetch(move |req| {
        let auth = bearer_of(req).unwrap_or("");
        let login = match auth {
            ALICE => "alice",
            BOB => "bob",
            _ => {
                return Ok(openidea_plugin::HttpResponse {
                    status: 401,
                    headers: Vec::new(),
                    body: b"denied".to_vec(),
                });
            }
        };
        if req.url.ends_with("/user") {
            if !user_flag.load(Ordering::SeqCst) {
                return Ok(openidea_plugin::HttpResponse {
                    status: 500,
                    headers: Vec::new(),
                    body: b"down".to_vec(),
                });
            }
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.method.eq_ignore_ascii_case("POST") && req.url.ends_with("/discussions/disc-1/comments") {
            return json_ok(r#"{"id":99}"#);
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        if req.url.contains("/pulls/7/comments") {
            return json_ok(concat!(
                r#"[{"id":11,"body":"parent","comment_type":"diff_comment","discussion_id":"disc-1","#,
                r#""diff_file":"src/a.rs","diff_position":{"start_new_line":3},"user":{"login":"alice"}}]"#
            ));
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();

    // Alice loads, but the login lookup fails: meta.me stays unknown.
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 1 review comments from PR #7"), "{result}");
    assert_eq!(stored_meta().me, None);

    // A reply posted without a known login is labelled "you".
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 11 }), &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Reply { comment_id: 11, body: "local".into() }), &inv).unwrap();
    assert_eq!(stored_comments()[0].replies[0].author, "you");

    // The remote rotates to Bob and the login lookup recovers: the same reload
    // must not attribute the previous "you" reply to Bob.
    mock.set_vcs_repositories(repo(&format!("https://oauth2:{BOB}@gitcode.com/o/r.git")));
    user_ok.store(true, Ordering::SeqCst);
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 1 review comments from PR #7"), "{result}");
    assert_eq!(stored_meta().me.as_deref(), Some("bob"));
    let cs = stored_comments();
    let c = cs.iter().find(|c| c.comment_id == 11).expect("comment 11");
    assert_eq!(c.replies.len(), 1);
    assert_eq!(c.replies[0].author, "you", "an old 'you' reply must not be relabelled to a different account");

    // A second reload now sees meta.me == "bob" (rewritten by the first one):
    // the stored "you" still names no account and must stay unattributed.
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 1 review comments from PR #7"), "{result}");
    assert_eq!(stored_meta().me.as_deref(), Some("bob"));
    let cs = stored_comments();
    let c = cs.iter().find(|c| c.comment_id == 11).expect("comment 11");
    assert_eq!(c.replies.len(), 1);
    assert_eq!(c.replies[0].author, "you", "a later reload must not relabel an unattributed 'you' reply either");
}

#[test]
fn reload_never_relabels_you_replies_even_when_the_same_account_is_confirmed() {
    const ALICE: &str = "alice_token";
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_setting("refreshRepliesOnReload", "false");
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), format!("https://oauth2:{ALICE}@gitcode.com/o/r.git"))],
        ..Default::default()
    }]);
    let source = gitcode_source();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.set_secret(&scoped, ALICE);
    mock.on_fetch(|req| {
        let auth = bearer_of(req).unwrap_or("");
        if auth != ALICE {
            return Ok(openidea_plugin::HttpResponse { status: 401, headers: Vec::new(), body: b"denied".to_vec() });
        }
        if req.url.ends_with("/user") {
            return json_ok(r#"{"login":"alice"}"#);
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        if req.url.contains("/pulls/7/comments") {
            return json_ok(concat!(
                r#"[{"id":11,"body":"parent","comment_type":"diff_comment","discussion_id":"disc-1","#,
                r#""diff_file":"src/a.rs","diff_position":{"start_new_line":3},"user":{"login":"alice"}}]"#
            ));
        }
        json_ok("[]")
    });
    seed_meta(Meta {
        pr: Some(7),
        source: Some(RemoteInfo { token_secret: Some(scoped.clone()), ..source }),
        me: Some("alice".into()),
        ..Meta::default()
    });
    seed_comments(vec![Comment {
        comment_id: 11,
        path: "src/a.rs".into(),
        line: 3,
        author: "alice".into(),
        body: "parent".into(),
        discussion_id: "disc-1".into(),
        replies: vec![Reply { author: "you".into(), body: "local reply".into(), note_id: 0 }],
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let result = plugin.run_command("reload", &mock.invocation(), None).unwrap().unwrap();
    assert!(result.contains("Loaded 1 review comments from PR #7"), "{result}");
    assert_eq!(stored_meta().me.as_deref(), Some("alice"));
    let cs = stored_comments();
    let c = cs.iter().find(|c| c.comment_id == 11).expect("comment 11");
    assert_eq!(c.replies.len(), 1);
    assert_eq!(
        c.replies[0].author, "you",
        "'you' records no author, so even a confirmed login must not attribute the cached reply"
    );
    assert_eq!(c.replies[0].body, "local reply");
}

#[test]
fn reload_never_relabels_you_replies_to_a_different_known_account() {
    const ALICE: &str = "alice_token";
    const BOB: &str = "bob_token";
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_setting("refreshRepliesOnReload", "false");
    let repo = |url: &str| {
        vec![openidea_plugin::RepositoryInfo {
            root: "/project".into(),
            branch: Some("pr-7".into()),
            remotes: vec![("origin".into(), url.to_owned())],
            ..Default::default()
        }]
    };
    mock.set_vcs_repositories(repo(&format!("https://oauth2:{BOB}@gitcode.com/o/r.git")));
    let source = gitcode_source();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&scoped);
    mock.on_fetch(|req| {
        let auth = bearer_of(req).unwrap_or("");
        let login = match auth {
            ALICE => "alice",
            BOB => "bob",
            _ => {
                return Ok(openidea_plugin::HttpResponse {
                    status: 401,
                    headers: Vec::new(),
                    body: b"denied".to_vec(),
                });
            }
        };
        if req.url.ends_with("/user") {
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        if req.url.contains("/pulls/7/comments") {
            return json_ok(concat!(
                r#"[{"id":11,"body":"parent","comment_type":"diff_comment","discussion_id":"disc-1","#,
                r#""diff_file":"src/a.rs","diff_position":{"start_new_line":3},"user":{"login":"alice"}}]"#
            ));
        }
        json_ok("[]")
    });
    // The cached identity is a known account (alice) and so is the rotated
    // remote token's (bob); the cached "you" reply predates both and records
    // no author, so it must not be attributed to either.
    seed_meta(Meta {
        pr: Some(7),
        source: Some(RemoteInfo { token_secret: Some(scoped.clone()), ..source }),
        source_pinned: false,
        me: Some("alice".into()),
        ..Meta::default()
    });
    seed_comments(vec![Comment {
        comment_id: 11,
        path: "src/a.rs".into(),
        line: 3,
        author: "alice".into(),
        body: "parent".into(),
        discussion_id: "disc-1".into(),
        replies: vec![Reply { author: "you".into(), body: "alice's local reply".into(), note_id: 0 }],
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 1 review comments from PR #7"), "{result}");
    assert_eq!(stored_meta().me.as_deref(), Some("bob"));
    let cs = stored_comments();
    let c = cs.iter().find(|c| c.comment_id == 11).expect("comment 11");
    assert_eq!(c.replies.len(), 1);
    assert_eq!(c.replies[0].author, "you", "alice's cached reply must not be attributed to bob");
    // A second reload (bob -> bob) must not attribute it either.
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 1 review comments from PR #7"), "{result}");
    let cs = stored_comments();
    let c = cs.iter().find(|c| c.comment_id == 11).expect("comment 11");
    assert_eq!(c.replies[0].author, "you");
}

#[test]
fn add_comment_refreshes_identity_and_labels_with_the_posting_account() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "bob_pat");
    mock.open_editor("/project/src/a.rs", "rust", "fn main() {}\n", &[(11, 0, 11, 0)]);
    mock.on_fetch(|req| {
        let auth = bearer_of(req).unwrap_or("");
        if req.url.ends_with("/user") {
            if auth == "bob_pat" {
                return json_ok(r#"{"login":"bob"}"#);
            }
            return Ok(openidea_plugin::HttpResponse { status: 401, headers: Vec::new(), body: b"denied".to_vec() });
        }
        if req.method.eq_ignore_ascii_case("POST") && req.url.ends_with("/pulls/7/comments") {
            return json_ok(r#"{"id":55,"discussion_id":"disc-new"}"#);
        }
        if req.url.ends_with("/pulls/comments/55") {
            return Ok(openidea_plugin::HttpResponse { status: 404, headers: Vec::new(), body: b"not found".to_vec() });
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
    let posted = mock.requests().into_iter().find(|r| r.method.eq_ignore_ascii_case("POST")).expect("POST");
    assert_eq!(bearer_of(&posted), Some("bob_pat"), "the comment is posted with the active account's secret");
    let cs = stored_comments();
    assert_eq!(cs.len(), 1);
    assert_eq!(cs[0].comment_id, 55);
    assert_eq!(cs[0].author, "bob", "the new comment is labelled with the account that posted it");
    assert_eq!(stored_meta().me.as_deref(), Some("bob"), "the cached identity follows the posting account");
}

#[test]
fn reload_with_rejected_login_clears_cached_identity_and_hides_edit() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_setting("refreshRepliesOnReload", "false");
    mock.set_secret(TOKEN_GITCODE, "bad_pat");
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), "https://gitcode.com/o/r.git".into())],
        ..Default::default()
    }]);
    mock.on_fetch(|req| {
        if req.url.ends_with("/user") {
            return Ok(openidea_plugin::HttpResponse { status: 401, headers: Vec::new(), body: b"denied".to_vec() });
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        if req.url.contains("/pulls/7/comments") {
            return json_ok(concat!(
                r#"[{"id":11,"body":"parent","comment_type":"diff_comment","discussion_id":"disc-1","#,
                r#""diff_file":"src/a.rs","diff_position":{"start_new_line":3},"user":{"login":"alice"}}]"#
            ));
        }
        json_ok("[]")
    });
    seed_meta(Meta { pr: Some(7), source: Some(gitcode_source()), me: Some("alice".into()), ..Meta::default() });
    seed_comments(vec![Comment {
        comment_id: 11,
        path: "src/a.rs".into(),
        line: 3,
        author: "alice".into(),
        body: "parent".into(),
        discussion_id: "disc-1".into(),
        replies: vec![Reply { author: "you".into(), body: "local reply".into(), note_id: 0 }],
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    // The login lookup is rejected: the old cached login must not survive the
    // reload, and the cached "you" reply must not be attributed to it.
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 1 review comments from PR #7"), "{result}");
    assert_eq!(stored_meta().me, None, "a rejected login clears the cached identity");
    let cs = stored_comments();
    let c = cs.iter().find(|c| c.comment_id == 11).expect("comment 11");
    assert_eq!(c.replies.len(), 1);
    assert_eq!(c.replies[0].author, "you");

    // The thread offers no Edit affordance without a confirmed login...
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 11 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::SetFilter { filter: "all".into() }), &inv).unwrap();
    let last = mock.view_messages().last().unwrap().1.clone();
    match serde_json::from_str::<ViewSnapshot>(&last).unwrap() {
        ViewSnapshot::Detail(d) => assert!(!d.is_mine, "no confirmed login must not show the comment as editable"),
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    // ...and Edit re-checks strictly, refusing instead of trusting a cached login.
    plugin.handle("comments", msg(ViewMessage::Edit { comment_id: 11, body: "changed".into() }), &inv).unwrap();
    assert_eq!(
        mock.requests().iter().filter(|r| r.method.eq_ignore_ascii_case("PATCH")).count(),
        0,
        "an edit must not be sent when the login cannot be determined"
    );
    let last = mock.view_messages().last().unwrap().1.clone();
    match serde_json::from_str::<ViewSnapshot>(&last).unwrap() {
        ViewSnapshot::Detail(d) => assert!(
            d.error.as_deref().is_some_and(|e| e.contains("could not determine your login, so editing is disabled")),
            "{:?}",
            d.error
        ),
        other => panic!("expected detail snapshot, got {other:?}"),
    }
    assert_eq!(stored_comments()[0].body, "parent");
}

#[test]
fn resolve_refreshes_the_edit_affordance_in_place() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "alice_pat");
    mock.on_fetch(|req| {
        if req.url.ends_with("/user") {
            let login = match bearer_of(req).unwrap_or("") {
                "alice_pat" => "alice",
                "bob_pat" => "bob",
                _ => {
                    return Ok(openidea_plugin::HttpResponse {
                        status: 401,
                        headers: Vec::new(),
                        body: b"denied".to_vec(),
                    });
                }
            };
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.method.eq_ignore_ascii_case("PUT") {
            return json_ok("{}");
        }
        json_ok("[]")
    });
    seed_meta(Meta { pr: Some(7), source: Some(gitcode_source()), me: Some("alice".into()), ..Meta::default() });
    seed_comments(vec![Comment {
        comment_id: 42,
        path: "src/a.rs".into(),
        line: 5,
        author: "alice".into(),
        body: "mine".into(),
        discussion_id: "disc-1".into(),
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.render("comments", None, &inv).unwrap();
    plugin.handle("comments", msg(ViewMessage::Open { id: 42 }), &inv).unwrap();
    plugin.render("comments", None, &inv).unwrap();
    assert_eq!(
        mock.timers().get(crate::plugin::IDENTITY_TIMER),
        Some(&crate::plugin::IDENTITY_REFRESH_DELAY_MS),
        "a thread render schedules the bounded identity re-check"
    );
    let before_timer = mock.requests().len();
    let ev = mock
        .fire_timer(crate::plugin::IDENTITY_TIMER)
        .expect("rendering a thread frame must schedule the identity re-check");
    plugin.handle_events(&[ev], &inv);
    let after_timer = mock.requests();
    assert_eq!(after_timer.len(), before_timer + 1, "the timer performs exactly one login lookup");
    assert!(after_timer[before_timer].url.ends_with("/user"));
    assert_eq!(after_timer[before_timer].timeout_ms, Some(crate::plugin::BEST_EFFORT_LOGIN_TIMEOUT_MS));
    plugin.handle("comments", msg(ViewMessage::SetFilter { filter: "all".into() }), &inv).unwrap();
    let last = mock.view_messages().last().unwrap().1.clone();
    match serde_json::from_str::<ViewSnapshot>(&last).unwrap() {
        ViewSnapshot::Detail(d) => assert!(d.is_mine, "as alice, alice's comment is editable"),
        other => panic!("expected detail snapshot, got {other:?}"),
    }

    // The Settings account changes while the thread stays open. Resolving is
    // authorized by the new credential, and the in-place snapshot must use the
    // new login for its Edit affordance too.
    mock.set_secret(TOKEN_GITCODE, "bob_pat");
    let before = mock.requests().len();
    plugin.handle("comments", msg(ViewMessage::SetResolved { comment_id: 42, resolved: true }), &inv).unwrap();
    let after = mock.requests();
    let put = after[before..].iter().find(|r| r.method.eq_ignore_ascii_case("PUT")).expect("resolve PUT");
    assert_eq!(bearer_of(put), Some("bob_pat"));
    let refresh = after[before..].iter().find(|r| r.url.ends_with("/user")).expect("resolve re-checks the login");
    assert_eq!(refresh.timeout_ms, Some(crate::plugin::BEST_EFFORT_LOGIN_TIMEOUT_MS));
    assert!(
        mock.tasks().iter().any(|t| t.title == "Updating review thread" && t.ended),
        "resolve runs inside a host task that ends with the action: {:?}",
        mock.tasks()
    );
    assert!(stored_comments()[0].resolved);
    assert_eq!(stored_meta().me.as_deref(), Some("bob"), "resolving re-checks the login behind the active credential");
    let last = mock.view_messages().last().unwrap().1.clone();
    match serde_json::from_str::<ViewSnapshot>(&last).unwrap() {
        ViewSnapshot::Detail(d) => assert!(!d.is_mine, "the in-place snapshot must reflect the new account"),
        other => panic!("expected detail snapshot, got {other:?}"),
    }
}

#[test]
fn pinned_plain_source_follows_same_repo_remote_token_case_insensitively() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    let repo = |url: &str| {
        vec![openidea_plugin::RepositoryInfo {
            root: "/project".into(),
            branch: Some("pr-7".into()),
            remotes: vec![("origin".into(), url.to_owned())],
            ..Default::default()
        }]
    };
    mock.set_vcs_repositories(repo("https://oauth2:alice_token@gitcode.com/Acme/Widget.git"));
    let source = remote_info("https://gitcode.com/acme/widget.git").unwrap();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&scoped);
    mock.on_fetch(|req| {
        let auth = bearer_of(req).unwrap_or("");
        let login = match auth {
            "alice_token" => "alice",
            "bob_token" => "bob",
            "settings_pat" => "carol",
            _ => {
                return Ok(openidea_plugin::HttpResponse {
                    status: 401,
                    headers: Vec::new(),
                    body: b"denied".to_vec(),
                });
            }
        };
        if req.url.ends_with("/user") {
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    // Set source with a plain lowercase URL while the remote uses different
    // casing: the same repository must still follow the remote's token.
    mock.answer_next_prompt(Some(&["https://gitcode.com/acme/widget/pulls/7"]));
    let result = plugin.run_command("set-source", &inv, None).unwrap().unwrap();
    assert!(result.contains("Source set to GitCode acme/widget PR #7"), "{result}");
    let meta = stored_meta();
    assert!(meta.source_pinned);
    assert!(!meta.source_token_explicit);
    assert_eq!(
        meta.source.as_ref().and_then(|s| s.token_secret.as_deref()),
        Some(scoped.as_str()),
        "the remote URL token is adopted even though owner/repo casing differs"
    );
    assert_eq!(meta.me.as_deref(), Some("alice"));
    assert!(!mock.requests().is_empty());
    assert!(mock.requests().iter().all(|r| bearer_of(r) == Some("alice_token")));

    // Rotation is followed across the casing difference too.
    mock.set_vcs_repositories(repo("https://oauth2:bob_token@gitcode.com/ACME/WIDGET.git"));
    let before = mock.requests().len();
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 0 review comments from PR #7"), "{result}");
    let meta = stored_meta();
    assert!(!meta.source_token_explicit);
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(scoped.as_str()));
    assert_eq!(meta.me.as_deref(), Some("bob"));
    assert!(!mock.requests()[before..].is_empty());
    assert!(mock.requests()[before..].iter().all(|r| bearer_of(r) == Some("bob_token")));

    // And removal: the harvested entry is dropped and Settings applies.
    mock.set_vcs_repositories(repo("https://gitcode.com/acme/widget.git"));
    mock.set_secret(TOKEN_GITCODE, "settings_pat");
    let before = mock.requests().len();
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 0 review comments from PR #7"), "{result}");
    assert!(!openidea_plugin::host::secret_is_set(&scoped));
    let meta = stored_meta();
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), None);
    assert_eq!(meta.me.as_deref(), Some("carol"));
    assert!(!mock.requests()[before..].is_empty());
    assert!(mock.requests()[before..].iter().all(|r| bearer_of(r) == Some("settings_pat")));
}

#[test]
fn plain_pinned_source_never_adopts_a_leftover_scoped_entry() {
    const ALICE: &str = "alice_token";
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_secret(TOKEN_GITCODE, "settings_pat");
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("pr-7".into()),
        remotes: vec![("origin".into(), "https://gitcode.com/fork/r.git".into())],
        ..Default::default()
    }]);
    let source = gitcode_source();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.declare_secret(&scoped);
    mock.set_secret(&scoped, ALICE);
    mock.on_fetch(|req| {
        let auth = bearer_of(req).unwrap_or("");
        let login = match auth {
            ALICE => "alice",
            "settings_pat" => "carol",
            _ => {
                return Ok(openidea_plugin::HttpResponse {
                    status: 401,
                    headers: Vec::new(),
                    body: b"denied".to_vec(),
                });
            }
        };
        if req.url.ends_with("/user") {
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        json_ok("[]")
    });
    // A pinned plain source o/r with no credential of its own; the remote
    // points at another repository (fork/r), so the leftover source entry for
    // o/r belongs to nothing this load resolved and must not be adopted.
    seed_meta(Meta {
        pr: Some(7),
        source: Some(source.clone()),
        source_pinned: true,
        source_token_explicit: false,
        me: Some("alice".into()),
        ..Meta::default()
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    let result = plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(result.contains("Loaded 0 review comments from PR #7"), "{result}");
    let meta = stored_meta();
    assert_eq!(
        meta.source.as_ref().and_then(|s| s.token_secret.as_deref()),
        None,
        "a plain pinned source must not adopt a leftover scoped entry"
    );
    assert_eq!(meta.me.as_deref(), Some("carol"), "the login follows the Settings credential");
    assert!(!mock.requests().is_empty());
    assert!(mock.requests().iter().all(|r| bearer_of(r) == Some("settings_pat")));
    assert!(openidea_plugin::host::secret_is_set(&scoped), "the unrelated leftover entry is left untouched");
}

#[test]
fn legacy_state_migrates_a_url_token_into_the_scoped_secret() {
    const LEGACY_TOKEN: &str = "legacy_url_token_sentinel";
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read",
    ]);
    let scope = state_scope();
    let legacy = crate::state::legacy_key(&scope);
    let source = remote_info("https://gitcode.com/o/r.git").unwrap();
    let scoped = source_secret_name(&scope, &source);
    mock.declare_secret(&scoped);
    mock.on_fetch(|_| json_ok(r#"{"login":"alice"}"#));
    let blob = serde_json::json!({
        "pr": 7,
        "comments": null,
        "source": {"host": "GitCode", "owner": "o", "repo": "r", "url_token": LEGACY_TOKEN},
        "forced_pr": null,
        "me": "alice",
        "branch": null,
        "failed_branch": null,
        "diff": null
    });
    openidea_plugin::host::storage::set(&legacy, &blob.to_string()).unwrap();

    let meta = Store::open().meta().clone();
    let migrated = meta.source.clone().expect("migrated source");
    assert_eq!(migrated.url_token, None, "a raw URL token must never be written into meta");
    assert_eq!(migrated.token_secret.as_deref(), Some(scoped.as_str()));
    assert!(meta.source_token_explicit, "a legacy Set source token is an explicit credential");
    assert_eq!(meta.credential_epoch, 0, "the first Reload still re-resolves the legacy source");
    assert!(openidea_plugin::host::secret_is_set(&scoped));
    let storage = mock.storage();
    assert!(!storage.contains_key(&legacy), "the legacy blob is deleted after migration");
    assert!(
        storage.values().all(|v| !v.contains(LEGACY_TOKEN)),
        "the legacy URL token leaked into persisted state: {storage:?}"
    );
    // The migrated entry is usable through the scoped placeholder.
    api_get("https://api.gitcode.com/api/v5/user", None, &migrated).unwrap();
    assert_eq!(bearer_of(mock.requests().last().unwrap()), Some(LEGACY_TOKEN));
}

#[test]
fn legacy_state_url_token_is_dropped_when_the_host_cannot_store_it() {
    const LEGACY_TOKEN: &str = "legacy_url_token_sentinel_two";
    let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
    let scope = state_scope();
    let legacy = crate::state::legacy_key(&scope);
    let blob = serde_json::json!({
        "pr": 7,
        "comments": null,
        "source": {"host": "GitCode", "owner": "o", "repo": "r", "url_token": LEGACY_TOKEN},
        "forced_pr": null,
        "me": null,
        "branch": null,
        "failed_branch": null,
        "diff": null
    });
    openidea_plugin::host::storage::set(&legacy, &blob.to_string()).unwrap();

    let meta = Store::open().meta().clone();
    let migrated = meta.source.clone().expect("migrated source");
    assert_eq!(migrated.url_token, None);
    assert_eq!(migrated.token_secret, None, "the token must not be kept when it cannot be stored");
    assert!(!meta.source_token_explicit);
    assert_eq!(meta.credential_epoch, 0);
    let storage = mock.storage();
    assert!(!storage.contains_key(&legacy));
    assert!(
        storage.values().all(|v| !v.contains(LEGACY_TOKEN)),
        "an unstorable legacy URL token leaked into persisted state: {storage:?}"
    );
    assert!(!openidea_plugin::host::secret_is_set(&source_secret_name(&scope, &migrated)));
}

#[test]
fn stored_meta_with_a_raw_url_token_is_sanitized_on_read() {
    const TOKEN: &str = "raw_meta_token_sentinel";
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read",
    ]);
    let scope = state_scope();
    let source = remote_info("https://gitcode.com/o/r.git").unwrap();
    let scoped = source_secret_name(&scope, &source);
    mock.declare_secret(&scoped);
    mock.on_fetch(|_| json_ok(r#"{"login":"alice"}"#));
    // 1.3.0's legacy migration copied a raw URL token into `meta:<scope>`.
    let raw_meta = serde_json::json!({
        "pr": 7,
        "source": {"host": "GitCode", "owner": "o", "repo": "r", "url_token": TOKEN},
        "source_pinned": true,
        "forced_pr": null,
        "me": "alice",
        "branch": "main",
        "failed_branch": null
    });
    openidea_plugin::host::storage::set(&crate::state::meta_key(&scope), &raw_meta.to_string()).unwrap();

    let meta = Store::open().meta().clone();
    let saved = meta.source.clone().expect("source");
    assert_eq!(saved.url_token, None, "a raw token must never stay in persisted meta");
    assert_eq!(saved.token_secret.as_deref(), Some(scoped.as_str()));
    assert!(meta.source_token_explicit);
    assert_eq!(meta.credential_epoch, 0, "pre-1.3.1 meta still needs one Reload before writes");
    assert!(openidea_plugin::host::secret_is_set(&scoped));
    let storage = mock.storage();
    assert!(
        storage.values().all(|v| !v.contains(TOKEN)),
        "the raw token leaked into persisted state: {storage:?}"
    );
    // Any later update re-persists the stripped meta only.
    Store::open().update_meta(|m| m.failed_branch = Some("pr-7".into()));
    let storage = mock.storage();
    assert!(storage.values().all(|v| !v.contains(TOKEN)), "{storage:?}");
    // The migrated entry is usable through the scoped placeholder.
    api_get("https://api.gitcode.com/api/v5/user", None, &saved).unwrap();
    assert_eq!(bearer_of(mock.requests().last().unwrap()), Some(TOKEN));
}

#[test]
fn bare_v010_legacy_state_token_is_removed_from_project_storage() {
    const TOKEN: &str = "bare_state_token_sentinel";
    let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
    // v0.1.0 wrote the bare `state` key before state was split per project.
    let blob = serde_json::json!({
        "pr": 7,
        "comments": null,
        "source": {"host": "GitCode", "owner": "o", "repo": "r", "url_token": TOKEN},
        "forced_pr": null,
        "me": null,
        "branch": null,
        "failed_branch": null,
        "diff": null
    });
    openidea_plugin::host::storage::set("state", &blob.to_string()).unwrap();

    // Any project-scoped access strips the raw token from the bare blob; the
    // blob belongs to no project, so the token is not attributed to this one.
    let meta = Store::open().meta().clone();
    assert!(meta.source.is_none(), "bare v0.1.0 state is not attributed to whichever project opens");
    let storage = mock.storage();
    assert!(
        storage.values().all(|v| !v.contains(TOKEN)),
        "the v0.1.0 token stayed in storage: {storage:?}"
    );
    let bare = storage.get("state").expect("bare state blob kept for projectless reads");
    assert!(bare.contains("\"url_token\":null"), "{bare}");
    assert!(bare.contains("\"pr\":7"), "unrelated legacy fields survive: {bare}");

    // Clear does not leave a token behind either.
    openidea_plugin::host::storage::set("state", &blob.to_string()).unwrap();
    Store::open().clear();
    let storage = mock.storage();
    assert!(storage.values().all(|v| !v.contains(TOKEN)), "{storage:?}");
}

#[test]
fn set_source_to_another_repository_removes_the_previous_scoped_entry() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    mock.set_vcs_repositories(vec![openidea_plugin::RepositoryInfo {
        root: "/project".into(),
        branch: Some("main".into()),
        remotes: vec![("origin".into(), "https://gitcode.com/o/r.git".into())],
        ..Default::default()
    }]);
    let x = remote_info("https://gitcode.com/o/x.git").unwrap();
    let y = remote_info("https://gitcode.com/o/y.git").unwrap();
    let z = remote_info("https://gitcode.com/o/z.git").unwrap();
    let name_x = source_secret_name(&state_scope(), &x);
    let name_y = source_secret_name(&state_scope(), &y);
    let name_z = source_secret_name(&state_scope(), &z);
    mock.declare_secret(&name_x);
    mock.declare_secret(&name_y);
    mock.declare_secret(&name_z);
    mock.on_fetch(|req| {
        if req.url.ends_with("/user") {
            return json_ok(r#"{"login":"alice"}"#);
        }
        if req.url.ends_with("/pulls/1") || req.url.ends_with("/pulls/2") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    mock.answer_next_prompt(Some(&["https://oauth2:x_pat@gitcode.com/o/x/pulls/1"]));
    plugin.run_command("set-source", &inv, None).unwrap().unwrap();
    assert!(openidea_plugin::host::secret_is_set(&name_x));
    assert_eq!(stored_meta().source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(name_x.as_str()));

    // Pinning a different source with a token replaces the previous entry.
    mock.answer_next_prompt(Some(&["https://oauth2:y_pat@gitcode.com/o/y/pulls/2"]));
    plugin.run_command("set-source", &inv, None).unwrap().unwrap();
    assert!(!openidea_plugin::host::secret_is_set(&name_x), "the previous source's entry is removed");
    assert!(openidea_plugin::host::secret_is_set(&name_y));
    assert_eq!(stored_meta().source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(name_y.as_str()));

    // A plain URL for yet another repository also drops the previous entry.
    mock.answer_next_prompt(Some(&["https://gitcode.com/o/z/pulls/3"]));
    plugin.run_command("set-source", &inv, None).unwrap().unwrap();
    assert!(!openidea_plugin::host::secret_is_set(&name_y), "the previous token entry is removed");
    assert!(!openidea_plugin::host::secret_is_set(&name_z));
    let meta = stored_meta();
    assert_eq!(meta.source.as_ref().map(|s| s.repo.as_str()), Some("z"));
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), None);
}

#[test]
fn clear_command_removes_the_stored_scoped_entry() {
    let mock = MockHost::install().with_capabilities(&["storage", "secrets", "project.read", "vcs.read"]);
    let source = remote_info("https://gitcode.com/o/r.git").unwrap();
    let scoped = source_secret_name(&state_scope(), &source);
    mock.set_secret(&scoped, "x_pat");
    seed_meta(Meta {
        pr: Some(7),
        source: Some(RemoteInfo { token_secret: Some(scoped.clone()), ..source }),
        source_token_explicit: true,
        me: Some("alice".into()),
        ..Meta::default()
    });
    seed_comments(vec![Comment {
        comment_id: 1,
        path: "src/a.rs".into(),
        line: 1,
        author: "alice".into(),
        body: "x".into(),
        ..Comment::default()
    }]);
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.run_command("clear", &inv, None).unwrap().unwrap();
    assert!(!openidea_plugin::host::secret_is_set(&scoped), "clear drops the project's scoped token entry");
    assert!(stored_comments().is_empty());
    assert!(stored_meta().source.is_none());
}

#[test]
fn reload_after_the_remote_repository_changes_removes_the_previous_scoped_entry() {
    let mock = MockHost::install().with_capabilities(&[
        "storage", "secrets", "net:api.gitcode.com", "project.read", "vcs.read",
    ]);
    let repo = |url: &str| {
        vec![openidea_plugin::RepositoryInfo {
            root: "/project".into(),
            branch: Some("pr-7".into()),
            remotes: vec![("origin".into(), url.to_owned())],
            ..Default::default()
        }]
    };
    mock.set_vcs_repositories(repo("https://oauth2:x_pat@gitcode.com/o/x.git"));
    let x = remote_info("https://gitcode.com/o/x.git").unwrap();
    let y = remote_info("https://gitcode.com/o/y.git").unwrap();
    let name_x = source_secret_name(&state_scope(), &x);
    let name_y = source_secret_name(&state_scope(), &y);
    mock.declare_secret(&name_x);
    mock.declare_secret(&name_y);
    mock.on_fetch(|req| {
        let login = match bearer_of(req).unwrap_or("") {
            "x_pat" => "alice",
            "y_pat" => "bob",
            _ => {
                return Ok(openidea_plugin::HttpResponse {
                    status: 401,
                    headers: Vec::new(),
                    body: b"denied".to_vec(),
                });
            }
        };
        if req.url.ends_with("/user") {
            return json_ok(&format!(r#"{{"login":"{login}"}}"#));
        }
        if req.url.ends_with("/pulls/7") {
            return json_ok(r#"{"head":{"sha":"abc"}}"#);
        }
        json_ok("[]")
    });
    let mut plugin = PrReviewLens::default();
    let inv = mock.invocation();
    plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(openidea_plugin::host::secret_is_set(&name_x));
    assert_eq!(stored_meta().source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(name_x.as_str()));

    // The git remote now points at another repository with its own token.
    mock.set_vcs_repositories(repo("https://oauth2:y_pat@gitcode.com/o/y.git"));
    let before = mock.requests().len();
    plugin.run_command("reload", &inv, None).unwrap().unwrap();
    assert!(!openidea_plugin::host::secret_is_set(&name_x), "the previous repository's entry is removed");
    assert!(openidea_plugin::host::secret_is_set(&name_y));
    let meta = stored_meta();
    assert_eq!(meta.source.as_ref().and_then(|s| s.token_secret.as_deref()), Some(name_y.as_str()));
    assert_eq!(meta.me.as_deref(), Some("bob"));
    let after = mock.requests();
    assert!(!after[before..].is_empty());
    assert!(after[before..].iter().all(|r| bearer_of(r) == Some("y_pat")));
}

#[test]
fn plugin_manifest_declares_the_source_secret_group() {
    let manifest = include_str!("../plugin.toml");
    // Scoped tokens live under `source/<entry>`; the host only accepts names
    // declared in contributes.secretGroups, so the manifest must match.
    assert!(manifest.contains("[[contributes.secretGroups]]"), "manifest must declare a secret group");
    let group_block = manifest
        .split("[[contributes.secretGroups]]")
        .nth(1)
        .and_then(|rest| rest.split("\n[").next())
        .expect("secretGroups table");
    assert!(group_block.contains(&format!("name = \"{SOURCE_SECRET_GROUP}\"")), "{group_block}");
    assert!(manifest.contains("engines.openidea = \"^1.26\""), "secretGroups need plugin API 1.26");
    // Generated entry ids obey the host's entry-id rules for unusual names.
    let names = [("Acme.Corp", "My_Repo"), ("///", ""), ("Ünïcode-owner", "répo.name"), (&"x".repeat(100), &"y".repeat(100))];
    for (owner, repo) in names {
        let info = RemoteInfo {
            host: Host::GitHub,
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            url_token: None,
            token_secret: None,
        };
        let entry = source_secret_entry("scope", &info);
        assert!(!entry.is_empty() && entry.len() <= 64, "{entry}");
        assert!(entry.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit()), "{entry}");
        assert!(
            entry.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')),
            "{entry}"
        );
    }
}
