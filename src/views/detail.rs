//! Self-contained HTML for the PR Review Lens detail panel.
//!
//! Rendered in the plugin view's sandboxed iframe: only inline CSS/JS and
//! `data:` resources are allowed, and the IDE injects `--openidea-*` theme
//! variables. All state exchange goes through `openidea.postMessage` /
//! `openidea.onMessage` as JSON strings.

use crate::{Comment, Reply};
use super::list::json_for_script;

/// Escape text for HTML text nodes / attributes (quotes included).
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Inline markdown: `code`, **bold**, [text](url). Input is raw text; HTML is
/// escaped at every interpolation site.
fn inline(raw: &str) -> String {
    let e = esc(raw);
    let c: Vec<char> = e.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        // inline code
        if c[i] == '`' {
            if let Some(j) = (i + 1..c.len()).find(|&j| c[j] == '`') {
                out.push_str("<code>");
                out.extend(c[i + 1..j].iter());
                out.push_str("</code>");
                i = j + 1;
                continue;
            }
        }
        // bold
        if i + 1 < c.len() && c[i] == '*' && c[i + 1] == '*' {
            if let Some(j) = (i + 2..c.len()).find(|&j| c[j] == '*' && c.get(j + 1) == Some(&'*')) {
                out.push_str("<strong>");
                out.extend(c[i + 2..j].iter());
                out.push_str("</strong>");
                i = j + 2;
                continue;
            }
        }
        // link [text](url) — only safe schemes; click is routed to the IDE.
        if c[i] == '[' {
            if let Some(close) = (i + 1..c.len()).find(|&j| c[j] == ']') {
                if c.get(close + 1) == Some(&'(') {
                    if let Some(end) = (close + 2..c.len()).find(|&j| c[j] == ')') {
                        let text: String = c[i + 1..close].iter().collect();
                        let url: String = c[close + 2..end].iter().collect();
                        // URL is escaped input. Reject whitespace/control chars
                        // and quotes so an entity-decoded quote cannot become
                        // an attribute boundary in the browser.
                        let url_clean = url.chars().all(|ch| !ch.is_whitespace()
                            && !matches!(ch, '"' | '\'' | '&' | '<' | '>')
                            && !ch.is_control());
                        let safe = url_clean && (url.starts_with("http://") || url.starts_with("https://"));
                        if safe {
                            out.push_str(&format!("<a href=\"{}\">{}</a>", url, text));
                        } else {
                            out.push_str(&text);
                        }
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

/// A small markdown renderer for review bodies (fenced/inline code, bold,
/// headings, lists, tables-as-rows, links). Everything is escaped first.
fn md(s: &str) -> String {
    let mut out = String::new();
    let mut in_code = false;
    let mut lang = String::new();
    let mut buf = String::new();
    for line in s.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            if in_code {
                out.push_str("<pre><code");
                if !lang.is_empty() {
                    out.push_str(&format!(" class=\"lang-{}\"", esc(&lang)));
                }
                out.push('>');
                out.push_str(&esc(&buf));
                out.push_str("</code></pre>");
                buf.clear();
                in_code = false;
            } else {
                lang = t.trim_start_matches('`').trim().to_string();
                in_code = true;
            }
            continue;
        }
        if in_code {
            buf.push_str(line);
            buf.push('\n');
            continue;
        }
        if t.is_empty() {
            continue;
        }
        if let Some(rest) = t.strip_prefix("### ") {
            out.push_str(&format!("<h4>{}</h4>", inline(rest)));
        } else if let Some(rest) = t.strip_prefix("## ") {
            out.push_str(&format!("<h3>{}</h3>", inline(rest)));
        } else if let Some(rest) = t.strip_prefix("# ") {
            out.push_str(&format!("<h2>{}</h2>", inline(rest)));
        } else if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            out.push_str(&format!("<div class=\"li\">{}</div>", inline(rest)));
        } else if t.starts_with('|') {
            out.push_str(&format!("<div class=\"trow\">{}</div>", inline(t)));
        } else {
            out.push_str(&format!("<p>{}</p>", inline(line)));
        }
    }
    if in_code {
        out.push_str("<pre><code>");
        out.push_str(&esc(&buf));
        out.push_str("</code></pre>");
    }
    out
}

/// Initials for the avatar bubble (first letter, uppercased).
fn initials(name: &str) -> String {
    name.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into())
}

const STYLE: &str = r#"
html, body { margin: 0; padding: 0; scrollbar-width: none; -ms-overflow-style: none; }
html::-webkit-scrollbar, body::-webkit-scrollbar, *::-webkit-scrollbar { display: none !important; width: 0 !important; height: 0 !important; }
.wrap { padding: 2px 8px 180px; font-family: var(--openidea-font-ui, system-ui, sans-serif); font-size: 14px; color: var(--openidea-fg); }
.toolbar { display: flex; justify-content: flex-end; gap: 2px; margin-bottom: 4px; }
.icon-btn { width: 26px; height: 26px; display: grid; place-items: center; background: transparent; border: 1px solid transparent; border-radius: 6px; color: var(--openidea-fg-muted); cursor: pointer; padding: 0; }
.icon-btn svg { width: 15px; height: 15px; stroke: currentColor; fill: none; stroke-width: 1.6; stroke-linecap: round; stroke-linejoin: round; }
.icon-btn:hover { background: var(--openidea-bg-hover); color: var(--openidea-fg); border-color: var(--openidea-border); }
.ver { margin-right: auto; align-self: center; font-size: 0.75em; color: var(--openidea-fg-muted); opacity: .6; text-align: left; white-space: nowrap; }
#ruler { position: fixed; right: 0; top: 0; width: 16px; height: 100%; z-index: 6; display: flex; flex-direction: column; justify-content: center; gap: 4px; padding: 4px 0; box-sizing: border-box; }
#ruler .tick { width: 100%; min-height: 2px; height: 2px; background: var(--openidea-fg-muted); opacity: .5; cursor: pointer; }
#ruler .tick:hover { opacity: 1; background: var(--openidea-fg-strong); }
#ruler .tick.current { width: 100%; height: 2px; min-height: 2px; background: var(--openidea-fg); opacity: 1; }
.loc { font-size: 0.92em; color: var(--openidea-fg-muted); margin: 0 0 10px 2px; word-break: break-all; overflow-wrap: anywhere; }
.card { border: 1px solid var(--openidea-border); border-radius: 9px; background: var(--openidea-bg-elevated); overflow: hidden; margin-bottom: 8px; }
.card-head { display: flex; align-items: center; gap: 8px; padding: 8px 11px; border-bottom: 1px solid var(--openidea-border); }
.avatar { width: 22px; height: 22px; border-radius: 50%; display: grid; place-items: center; font-size: 11px; font-weight: 700; background: var(--openidea-accent); color: var(--openidea-fg-on-accent); flex: none; }
.who { font-weight: 600; font-size: 1em; }
.badge { margin-left: auto; font-size: 0.76em; padding: 2px 8px; border-radius: 999px; border: 1px solid var(--openidea-border); color: var(--openidea-fg-muted); }
.badges { margin-left: auto; display: flex; gap: 5px; }
.badges .badge { margin-left: 0; }
.badge.resolved { color: var(--openidea-success); border-color: color-mix(in srgb, var(--openidea-success) 45%, transparent); background: color-mix(in srgb, var(--openidea-success) 12%, transparent); }
.badge.outdated { color: var(--openidea-warning); border-color: color-mix(in srgb, var(--openidea-warning) 45%, transparent); background: color-mix(in srgb, var(--openidea-warning) 12%, transparent); }
.card-body { padding: 11px 12px; font-size: 1em; line-height: 1.65; }
.card-body p { margin: 0 0 8px; }
.card-body p:last-child { margin-bottom: 0; }
.card-body h2, .card-body h3, .card-body h4 { margin: 8px 0 4px; font-size: 1.05em; }
.card-body .li { padding-left: 14px; position: relative; }
.card-body .li::before { content: "•"; position: absolute; left: 2px; color: var(--openidea-fg-muted); }
.card-body .trow { font-family: var(--openidea-font-mono, monospace); font-size: 0.92em; white-space: pre-wrap; overflow-wrap: anywhere; }
.card-body pre { background: var(--openidea-bg); border: 1px solid var(--openidea-border); border-radius: 7px; padding: 9px 11px; margin: 8px 0 0; font-family: var(--openidea-font-mono, monospace); font-size: 0.95em; line-height: 1.6; white-space: pre-wrap; overflow-wrap: anywhere; word-break: break-word; }
.card-body code { font-family: var(--openidea-font-mono, monospace); background: var(--openidea-bg-hover); padding: 1px 4px; border-radius: 4px; font-size: 0.95em; }
.card-body pre code { background: transparent; padding: 0; }
.card-body a { color: var(--openidea-link); cursor: pointer; }
.reply .avatar { background: var(--openidea-bg-hover); color: var(--openidea-fg); border: 1px solid var(--openidea-border); }
.error { color: var(--openidea-danger); margin: 10px 0; font-size: 0.9em; }
.composer { position: fixed; bottom: 0; left: 0; right: 0; margin: 0; padding: 10px 8px 12px; background: var(--openidea-bg); border-top: 1px solid var(--openidea-border); z-index: 5; }
textarea { width: 100%; box-sizing: border-box; background: transparent; color: var(--openidea-fg); border: 1px solid var(--openidea-border); border-radius: 9px; padding: 10px 12px; font: inherit; resize: vertical; outline: none; transition: border-color .15s, box-shadow .15s; }
textarea::placeholder { color: var(--openidea-fg-muted); }
textarea:focus { border-color: var(--openidea-accent); box-shadow: 0 0 0 3px color-mix(in srgb, var(--openidea-accent) 22%, transparent); }
.composer-actions { display: flex; justify-content: space-between; align-items: center; margin-top: 8px; }
.actions-right { display: flex; align-items: center; gap: 8px; }
.hint { color: var(--openidea-fg-muted); font-size: 0.85em; }
.action-btn { border-radius: 4px; padding: 3px 10px; font: inherit; font-size: 0.85em; font-weight: 400; cursor: pointer; white-space: nowrap; background: transparent; border: 1px solid var(--openidea-border); color: var(--openidea-fg); }
.action-btn:hover:not(:disabled) { background: var(--openidea-bg-hover); }
.resolve-btn { background: transparent; border: 1px solid var(--openidea-border); color: var(--openidea-fg); }
.resolve-btn:hover { background: var(--openidea-bg-hover); border-color: var(--openidea-accent); }
.send { border-color: var(--openidea-accent); color: var(--openidea-accent); }
.edit-actions { display: flex; justify-content: flex-end; gap: 6px; margin-top: 6px; }
.edit-actions .action-btn { cursor: pointer; }
.send:hover:not(:disabled) { background: color-mix(in srgb, var(--openidea-accent) 12%, transparent); }
.send:disabled { color: var(--openidea-fg-muted); border-color: var(--openidea-border); cursor: default; }
"#;

const SCRIPT: &str = r#"
(function () {
  var send = function (type, text) {
    openidea.postMessage(JSON.stringify({ type: type, text: text || "" }));
  };
  var data = window.__DETAIL__ || { replies: [], resolved: false, error: "" };
  var ta = document.getElementById("reply-text");
  var btn = document.getElementById("reply-send");
  var sync = function () { if (btn) btn.disabled = !ta.value.trim(); };
  if (ta) {
    ta.addEventListener("input", function () { sync(); send("draft", ta.value); });
    ta.addEventListener("keydown", function (e) {
      if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); if (ta.value.trim()) send("reply", ta.value); }
    });
    sync();
  }
  if (btn) btn.addEventListener("click", function () { if (ta && ta.value.trim()) send("reply", ta.value); });
  var back = document.getElementById("back");
  if (back) back.addEventListener("click", function () { send("back"); });
  var go = document.getElementById("goto");
  if (go) go.addEventListener("click", function () { send("goto"); });
  var ob = document.getElementById("open-url");
  if (ob) ob.addEventListener("click", function () { send("open-url"); });
  // Links inside the iframe cannot navigate (sandbox/CSP); route them to the IDE.
  Array.prototype.forEach.call(document.querySelectorAll(".card-body a"), function (a) {
    a.addEventListener("click", function (e) { e.preventDefault(); send("open-link", a.getAttribute("href")); });
  });
  // Edit own comment: swap the rendered body for a textarea, then PATCH via the host.
  var editBtn = document.getElementById("edit");
  if (editBtn) editBtn.addEventListener("click", function () {
    var body = document.getElementById("card-body");
    if (!body || body.querySelector("textarea")) return;
    var raw = body.getAttribute("data-raw") || "";
    body.innerHTML = '<textarea id="edit-text" rows="6">' + raw.replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;") + '</textarea>' +
      '<div class="edit-actions"><button id="edit-cancel" class="action-btn">Cancel</button>' +
      '<button id="edit-save" class="action-btn send">Save</button></div>';
    document.getElementById("edit-cancel").addEventListener("click", function () { location.reload(); });
    document.getElementById("edit-save").addEventListener("click", function () {
      var t = document.getElementById("edit-text");
      if (t && t.value.trim()) send("edit", t.value);
    });
  });
  // Data-driven patching: the host can update the thread, body or status
  // without rebuilding the iframe (which would lose focus and scroll).
  var esc = function (s) {
    return String(s == null ? "" : s).replace(/&/g,"&amp;").replace(/</g,"&lt;")
      .replace(/>/g,"&gt;").replace(/"/g,"&quot;").replace(/'/g,"&#39;");
  };
  var renderReplies = function () {
    var host = document.getElementById("thread-replies");
    if (!host) return;
    host.innerHTML = (data.replies || []).join("");
    // Keep the right-edge ruler in sync when replies arrive.
    var ruler = document.getElementById("ruler");
    if (!ruler) return;
    ruler.innerHTML = "";
    var segs = document.querySelectorAll('[id^="seg-"]');
    Array.prototype.forEach.call(segs, function (seg, i) {
      var tick = document.createElement("div");
      tick.className = "tick" + (i === 0 ? " current" : "");
      var who = seg.querySelector(".who");
      var body = seg.querySelector(".card-body");
      tick.title = (who ? who.textContent : "Comment") + ": " +
        (body ? body.textContent.slice(0, 60) : "");
      tick.addEventListener("click", function () {
        seg.scrollIntoView({ behavior: "smooth", block: "start" });
      });
      ruler.appendChild(tick);
    });
  };
  var renderBody = function () {
    var body = document.getElementById("card-body");
    // Never clobber an in-progress edit.
    if (!body || body.querySelector("textarea")) return;
    if (typeof data.bodyHtml === "string") body.innerHTML = data.bodyHtml;
    if (typeof data.rawBody === "string") body.setAttribute("data-raw", data.rawBody);
  };
  var renderStatus = function () {
    var badge = document.getElementById("status-badge");
    if (badge) {
      badge.classList.toggle("resolved", !!data.resolved);
      badge.textContent = data.resolved ? "resolved" : "open";
    }
    var b = document.getElementById("resolve") || document.getElementById("unresolve");
    if (!b) return;
    b.id = data.resolved ? "unresolve" : "resolve";
    b.textContent = data.resolved ? "↺ Mark as unresolved" : "✓ Mark as resolved";
  };
  var wireResolve = function (b) {
    if (!b) return;
    b.addEventListener("click", function () { send(data.resolved ? "unresolve" : "resolve"); });
  };
  wireResolve(document.getElementById("resolve"));
  wireResolve(document.getElementById("unresolve"));
  var renderError = function () {
    var box = document.getElementById("detail-error");
    if (!box) return;
    var msg = data.error || "";
    box.innerHTML = "";
    box.style.display = msg ? "block" : "none";
    if (msg) {
      var escaped = document.createElement("div");
      escaped.textContent = msg;
      box.appendChild(escaped);
    }
  };
  renderReplies(); renderStatus(); renderError();
  var applyDetail = function (d) {
    if (!d) return;
    if (d.commentId && data.commentId && d.commentId !== data.commentId) return;
    ["bodyHtml", "rawBody", "replies", "resolved", "error"].forEach(function (k) {
      if (Object.prototype.hasOwnProperty.call(d, k)) data[k] = d[k];
    });
    renderBody(); renderReplies(); renderStatus(); renderError();
  };
  var applyReply = function (html, clearDraft) {
    if (!html) return;
    data.replies = (data.replies || []).concat([html]);
    renderReplies();
    if (clearDraft && ta) { ta.value = ""; sync(); }
  };
  var applyError = function (error) { data.error = error || ""; renderError(); };
  openidea.onMessage(function (text) {
    try {
      var m = JSON.parse(text);
      if (m.type === "cleared" && ta) { ta.value = ""; sync(); }
      if (m.type === "detail") applyDetail(m.comment);
      if (m.type === "reply-appended") applyReply(m.html, m.clearDraft);
      if (m.type === "detail-error") applyError(m.error);
      if (m.type === "body-updated") {
        data.bodyHtml = m.html; data.rawBody = m.raw;
        // The edit flow leaves a textarea in the body; the save result must
        // replace it, while ordinary patches must not clobber an open editor.
        var body = document.getElementById("card-body");
        if (body && body.querySelector("textarea")) {
          body.innerHTML = m.html; body.setAttribute("data-raw", m.raw);
        } else renderBody();
        applyError(m.error || "");
      }
      // Older resolve messages are still accepted by hosts with cached HTML.
      if (m.type === "resolved") {
        data.resolved = !!m.resolved;
        data.error = m.error || "";
        renderStatus(); renderError();
      }
    } catch (e) {}
  });
})();
"#;

/// JSON message that replaces the detail frame's mutable state in place.
pub(crate) fn detail_patch(c: &Comment, error: Option<&str>) -> String {
    serde_json::json!({
        "type": "detail",
        "comment": {
            "commentId": c.comment_id,
            "replies": c.replies.iter().enumerate().map(|(i, r)| reply_card(i + 1, r)).collect::<Vec<_>>(),
            "bodyHtml": md(c.body.trim()),
            "rawBody": c.body.trim(),
            "resolved": c.resolved,
            "error": error.unwrap_or_default(),
        }
    })
    .to_string()
}

/// JSON message appending one reply card without rebuilding the detail frame.
pub(crate) fn reply_appended_patch(index: usize, r: &Reply, clear_draft: bool) -> String {
    serde_json::json!({
        "type": "reply-appended",
        "html": reply_card(index, r),
        "clearDraft": clear_draft,
    })
    .to_string()
}

/// JSON message updating just the main comment body after an edit.
pub(crate) fn body_updated_patch(body: &str, error: Option<&str>) -> String {
    serde_json::json!({
        "type": "body-updated",
        "html": md(body.trim()),
        "raw": body.trim(),
        "error": error.unwrap_or_default(),
    })
    .to_string()
}

/// Build one reply card (`seg-N`) for the detail thread.
fn reply_card(i: usize, r: &Reply) -> String {
    format!(
        "<div class=\"reply\" id=\"seg-{}\"><div class=\"card\">\
         <div class=\"card-head\"><span class=\"avatar\">{}</span><span class=\"who\">@{}</span>\
         <span class=\"badge\">reply</span></div>\
         <div class=\"card-body\">{}</div></div></div>",
        i,
        esc(&initials(&r.author)),
        esc(&r.author),
        md(r.body.trim()),
    )
}

/// Build the detail panel document body for one comment.
pub fn detail_html(
    c: &Comment,
    can_reply: bool,
    can_resolve: bool,
    is_mine: bool,
    show_version: bool,
    show_ruler: bool,
    draft: &str,
    reply_error: Option<&str>,
) -> String {
    let location = if c.is_general { "PR conversation".to_owned() } else { esc(&format!("{}:{}", c.path, c.line)) };
    let author = esc(&c.author);
    let body_md = md(c.body.trim());
    let status_span = if c.is_general {
        String::new()
    } else {
        format!(
            "<span id=\"status-badge\" class=\"badge{}\">{}</span>",
            if c.resolved { " resolved" } else { "" },
            if c.resolved { "resolved" } else { "open" }
        )
    };
    let outdated_badge = if c.outdated && !c.is_general {
        "<span id=\"outdated-badge\" class=\"badge outdated\">outdated</span>".to_owned()
    } else {
        String::new()
    };
    let mut replies = String::new();
    let reply_cards: Vec<String> = c.replies.iter().enumerate().map(|(i, r)| reply_card(i + 1, r)).collect();
    for card in &reply_cards {
        replies.push_str(card);
    }
    let error_html = reply_error.unwrap_or_default();
    let error_display = if error_html.is_empty() { "none" } else { "block" };
    let raw_body = c.body.trim();
    let resolve_btn = if can_resolve && c.resolved {
        "<button id=\"unresolve\" class=\"action-btn resolve-btn\">↺ Mark as unresolved</button>".to_owned()
    } else if can_resolve {
        "<button id=\"resolve\" class=\"action-btn resolve-btn\">✓ Mark as resolved</button>".to_owned()
    } else {
        String::new()
    };

    let reply_box = if can_reply {
        format!(
            "<div class=\"composer\">\
             <textarea id=\"reply-text\" rows=\"3\" placeholder=\"Write a reply…\">{}</textarea>\
             <div class=\"composer-actions\"><span class=\"hint\">Enter to send · Shift+Enter for newline</span>\
              <div class=\"actions-right\">{resolve_btn}<button id=\"reply-send\" class=\"action-btn send\" disabled>Reply</button></div></div></div>",
            esc(draft),
            resolve_btn = resolve_btn,
        )
    } else {
        String::new()
    };
    let open_btn = if c.html_url.is_empty() {
        String::new()
    } else {
        "<button id=\"open-url\" class=\"icon-btn\" title=\"Open in browser\">\
           <svg viewBox=\"0 0 16 16\"><path d=\"M6 3H3v10h10v-3\"/><path d=\"M9 3h4v4\"/><path d=\"M13 3 7 9\"/></svg>\
         </button>"
            .to_owned()
    };
    let goto_btn = if c.is_general {
        String::new()
    } else {
        "<button id=\"goto\" class=\"icon-btn\" title=\"Go to line\">\
           <svg viewBox=\"0 0 16 16\"><circle cx=\"8\" cy=\"8\" r=\"3\"/><path d=\"M8 1v2M8 13v2M1 8h2M13 8h2\"/></svg>\
         </button>"
            .to_owned()
    };
    format!(
        "<style>{STYLE}</style>\
         <div class=\"wrap\">\
         {ruler_div}\
           <div class=\"toolbar\">\
             {ver_html}\
             <button id=\"back\" class=\"icon-btn\" title=\"Back to list\">\
               <svg viewBox=\"0 0 16 16\"><path d=\"M10 3 5 8l5 5\"/></svg>\
             </button>\
             {goto_btn}\
             {open_btn}\
           </div>\
           <div class=\"loc\">{location}</div>\
           <div class=\"card\" id=\"seg-0\">\
             <div class=\"card-head\"><span class=\"avatar\">{avatar}</span><span class=\"who\">@{author}</span>\
               <div class=\"badges\">{status_span}{outdated_badge}</div>{edit_btn}</div>\
             <div class=\"card-body\" id=\"card-body\" data-raw=\"{raw_body}\">{body_md}</div>\
           </div>\
           <div id=\"thread-replies\">{replies}</div>\
           <div id=\"detail-error\" class=\"error\" style=\"display:{error_display}\">{error_html}</div>\
           {reply_box}\
         </div>\
         <script>window.__DETAIL__ = {detail_js};</script>\
         <script>{SCRIPT}</script>",
        STYLE = STYLE,
        SCRIPT = SCRIPT,
        goto_btn = goto_btn,
        open_btn = open_btn,
        location = location,
        avatar = esc(&initials(&c.author)),
        author = author,
        status_span = status_span,
        outdated_badge = outdated_badge,
        error_html = esc(error_html),
        error_display = error_display,
        detail_js = json_for_script(&serde_json::json!({
            "commentId": c.comment_id,
            "replies": reply_cards,
            "bodyHtml": body_md,
            "rawBody": raw_body,
            "resolved": c.resolved,
            "error": error_html,
        }).to_string()),
        edit_btn = if is_mine {
            "<button id=\"edit\" class=\"action-btn\">✎ Edit</button>".to_owned()
        } else {
            String::new()
        },
        raw_body = esc(raw_body),
        body_md = body_md,
        replies = replies,
        reply_box = reply_box,
        ruler_div = if show_ruler { "<div id=\"ruler\"></div>".to_owned() } else { String::new() },
        ver_html = if show_version {
            format!("<span class=\"ver\">PR Review Lens v{}</span>", env!("CARGO_PKG_VERSION"))
        } else {
            String::new()
        },
    )
}
