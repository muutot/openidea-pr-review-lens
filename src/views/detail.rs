//! Self-contained HTML for the PR Review Lens detail panel.
//!
//! Rendered in the plugin view's sandboxed iframe: only inline CSS/JS and
//! `data:` resources are allowed, and the IDE injects `--openidea-*` theme
//! variables. The document embeds a [`DetailSnapshot`] (`window.__VIEW__`);
//! the script is a pure projection of the latest snapshot plus client-local UI
//! (reply draft, edit textarea) and sends typed [`ViewMessage`]s back.

use super::{DetailSnapshot, ViewSnapshot, json_for_script};
use crate::Comment;

/// Escape text for HTML text nodes / attributes (quotes included).
pub(crate) fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        push_escaped(&mut out, ch);
    }
    out
}

fn push_escaped(out: &mut String, ch: char) {
    match ch {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' => out.push_str("&quot;"),
        '\'' => out.push_str("&#39;"),
        _ => out.push(ch),
    }
}

fn push_escaped_slice(out: &mut String, chars: &[char]) {
    for &ch in chars {
        push_escaped(out, ch);
    }
}

/// Inline markdown: `code`, **bold**, [text](url). Input is raw text and every
/// character is escaped exactly once here (so `&` in a link query string
/// becomes `&amp;` once, not twice). Next-occurrence tables keep the scan
/// linear: rescanning for a closing marker on every unmatched `[`/`` ` ``/`**`
/// made a crafted comment quadratic.
fn inline(raw: &str) -> String {
    let c: Vec<char> = raw.chars().collect();
    let n = c.len();
    const NONE: usize = usize::MAX;
    let mut next_tick = vec![NONE; n + 1];
    let mut next_rbracket = vec![NONE; n + 1];
    let mut next_rparen = vec![NONE; n + 1];
    let mut next_bold = vec![NONE; n + 1];
    for i in (0..n).rev() {
        next_tick[i] = if c[i] == '`' { i } else { next_tick[i + 1] };
        next_rbracket[i] = if c[i] == ']' { i } else { next_rbracket[i + 1] };
        next_rparen[i] = if c[i] == ')' { i } else { next_rparen[i + 1] };
        next_bold[i] = if c[i] == '*' && c.get(i + 1) == Some(&'*') { i } else { next_bold[i + 1] };
    }
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < n {
        if c[i] == '`' {
            let j = next_tick[i + 1];
            if j != NONE {
                out.push_str("<code>");
                push_escaped_slice(&mut out, &c[i + 1..j]);
                out.push_str("</code>");
                i = j + 1;
                continue;
            }
        }
        if c[i] == '*' && c.get(i + 1) == Some(&'*') {
            let j = next_bold[i + 2];
            if j != NONE {
                out.push_str("<strong>");
                push_escaped_slice(&mut out, &c[i + 2..j]);
                out.push_str("</strong>");
                i = j + 2;
                continue;
            }
        }
        if c[i] == '[' {
            let close = next_rbracket[i + 1];
            if close != NONE && c.get(close + 1) == Some(&'(') {
                let end = next_rparen[close + 2];
                if end != NONE {
                    let text: String = c[i + 1..close].iter().collect();
                    let url: String = c[close + 2..end].iter().collect();
                    let url_clean = url.chars().all(|ch| {
                        !ch.is_whitespace() && !ch.is_control() && !matches!(ch, '"' | '\'' | '<' | '>')
                    });
                    let safe = url_clean && (url.starts_with("http://") || url.starts_with("https://"));
                    if safe {
                        out.push_str("<a href=\"");
                        out.push_str(&esc(&url));
                        out.push_str("\">");
                        out.push_str(&esc(&text));
                        out.push_str("</a>");
                    } else {
                        out.push_str(&esc(&text));
                    }
                    i = end + 1;
                    continue;
                }
            }
        }
        push_escaped(&mut out, c[i]);
        i += 1;
    }
    out
}

fn flush_para(out: &mut String, para: &mut Vec<String>) {
    if para.is_empty() {
        return;
    }
    out.push_str("<p>");
    out.push_str(&para.join("<br>"));
    out.push_str("</p>");
    para.clear();
}

/// `1. item` / `12) item` → `Some(("1", "item"))`.
fn ordered_item(t: &str) -> Option<(&str, &str)> {
    let digits = t.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let rest = t[digits..].strip_prefix(". ").or_else(|| t[digits..].strip_prefix(") "))?;
    Some((&t[..digits], rest))
}

/// A small markdown renderer for review bodies (fenced/inline code, bold,
/// headings, lists, blockquotes, tables-as-rows, links). Text is escaped once
/// inside `inline()`; fenced code is escaped here. Consecutive plain lines are
/// merged into one paragraph with `<br>` line breaks so multi-line comments do
/// not turn into a stack of separately spaced paragraphs.
fn md(s: &str) -> String {
    let mut out = String::new();
    let mut in_code = false;
    let mut lang = String::new();
    let mut buf = String::new();
    let mut para: Vec<String> = Vec::new();
    let flush_code = |out: &mut String, buf: &mut String, lang: &mut String| {
        out.push_str("<pre><code");
        if !lang.is_empty() {
            out.push_str(&format!(" class=\"lang-{}\"", esc(lang)));
        }
        out.push('>');
        out.push_str(&esc(buf));
        out.push_str("</code></pre>");
        buf.clear();
        lang.clear();
    };
    for line in s.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            if in_code {
                flush_code(&mut out, &mut buf, &mut lang);
                in_code = false;
            } else {
                flush_para(&mut out, &mut para);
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
            flush_para(&mut out, &mut para);
            continue;
        }
        if let Some(rest) = t.strip_prefix("### ") {
            flush_para(&mut out, &mut para);
            out.push_str(&format!("<h4>{}</h4>", inline(rest)));
        } else if let Some(rest) = t.strip_prefix("## ") {
            flush_para(&mut out, &mut para);
            out.push_str(&format!("<h3>{}</h3>", inline(rest)));
        } else if let Some(rest) = t.strip_prefix("# ") {
            flush_para(&mut out, &mut para);
            out.push_str(&format!("<h2>{}</h2>", inline(rest)));
        } else if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            flush_para(&mut out, &mut para);
            out.push_str(&format!("<div class=\"li\">{}</div>", inline(rest)));
        } else if let Some(rest) = t.strip_prefix("> ") {
            flush_para(&mut out, &mut para);
            out.push_str(&format!("<blockquote>{}</blockquote>", inline(rest)));
        } else if t == "---" || t == "***" {
            flush_para(&mut out, &mut para);
            out.push_str("<hr>");
        } else if t.starts_with('|') {
            flush_para(&mut out, &mut para);
            out.push_str(&format!("<div class=\"trow\">{}</div>", inline(t)));
        } else if let Some((num, rest)) = ordered_item(t) {
            flush_para(&mut out, &mut para);
            out.push_str(&format!("<div class=\"li oli\"><span class=\"num\">{num}.</span> {}</div>", inline(rest)));
        } else {
            para.push(inline(line));
        }
    }
    if in_code {
        flush_code(&mut out, &mut buf, &mut lang);
    }
    flush_para(&mut out, &mut para);
    out
}

/// Render a comment or reply body as HTML (trimmed markdown).
pub(crate) fn md_body(s: &str) -> String {
    md(s.trim())
}

/// Initials for the avatar bubble (first alphanumeric, uppercased).
fn initials(name: &str) -> String {
    name.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into())
}

const STYLE: &str = r#"
html, body { margin: 0; padding: 0; scrollbar-width: none; -ms-overflow-style: none; }
html::-webkit-scrollbar, body::-webkit-scrollbar { display: none !important; width: 0 !important; height: 0 !important; }
.wrap { padding: 2px 8px 16px; font-family: var(--openidea-font-ui, system-ui, sans-serif); font-size: 14px; color: var(--openidea-fg); }
.wrap.has-composer { padding-bottom: 180px; }
.wrap.has-ruler { padding-right: 24px; }
.toolbar { display: flex; justify-content: flex-end; gap: 2px; margin-bottom: 4px; }
.icon-btn { width: 26px; height: 26px; display: grid; place-items: center; background: transparent; border: 1px solid transparent; border-radius: 6px; color: var(--openidea-fg-muted); cursor: pointer; padding: 0; }
.icon-btn svg { width: 15px; height: 15px; stroke: currentColor; fill: none; stroke-width: 1.6; stroke-linecap: round; stroke-linejoin: round; }
.icon-btn:hover { background: var(--openidea-bg-hover); color: var(--openidea-fg); border-color: var(--openidea-border); }
.icon-btn:focus-visible, .action-btn:focus-visible, .card-body a:focus-visible { outline: 1px solid var(--openidea-accent); outline-offset: 1px; }
.ver { display: none; margin-right: auto; align-self: center; font-size: 0.75em; color: var(--openidea-fg-muted); opacity: .6; text-align: left; white-space: nowrap; }
.ver.on { display: inline-block; }
#ruler { position: fixed; right: 0; top: 0; width: 16px; height: 100%; z-index: 6; display: none; flex-direction: column; justify-content: center; gap: 4px; padding: 4px 0; box-sizing: border-box; }
#ruler.on { display: flex; }
#ruler .tick { width: 100%; min-height: 2px; height: 2px; background: var(--openidea-fg-muted); opacity: .5; cursor: pointer; }
#ruler .tick:hover { opacity: 1; background: var(--openidea-fg-strong); }
#ruler .tick.current { width: 100%; height: 2px; min-height: 2px; background: var(--openidea-fg); opacity: 1; }
.loc { font-size: 0.92em; color: var(--openidea-fg-muted); margin: 0 0 10px 2px; word-break: break-all; overflow-wrap: anywhere; }
.card { border: 1px solid var(--openidea-border); border-radius: 9px; background: var(--openidea-bg-elevated); overflow: hidden; margin-bottom: 8px; }
.card-head { display: flex; align-items: center; gap: 8px; padding: 8px 11px; border-bottom: 1px solid var(--openidea-border); min-width: 0; }
.avatar { width: 22px; height: 22px; border-radius: 50%; display: grid; place-items: center; font-size: 11px; font-weight: 700; background: var(--openidea-accent); color: var(--openidea-fg-on-accent); flex: none; }
.who { font-weight: 600; font-size: 1em; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.badge { margin-left: auto; font-size: 0.76em; padding: 2px 8px; border-radius: 999px; border: 1px solid var(--openidea-border); color: var(--openidea-fg-muted); flex: none; }
.badges { margin-left: auto; display: flex; gap: 5px; flex: none; }
.badges .badge { margin-left: 0; }
.badge.resolved { color: var(--openidea-success); border-color: color-mix(in srgb, var(--openidea-success) 45%, transparent); background: color-mix(in srgb, var(--openidea-success) 12%, transparent); }
.badge.outdated { color: var(--openidea-warning); border-color: color-mix(in srgb, var(--openidea-warning) 45%, transparent); background: color-mix(in srgb, var(--openidea-warning) 12%, transparent); }
.card-body { padding: 11px 12px; font-size: 1em; line-height: 1.65; overflow-wrap: anywhere; }
.card-body p { margin: 0 0 8px; }
.card-body p:last-child { margin-bottom: 0; }
.card-body h2, .card-body h3, .card-body h4 { margin: 8px 0 4px; font-size: 1.05em; }
.card-body .li { padding-left: 14px; position: relative; }
.card-body .li::before { content: "•"; position: absolute; left: 2px; color: var(--openidea-fg-muted); }
.card-body .li.oli { padding-left: 0; }
.card-body .li.oli::before { content: none; }
.card-body .li .num { color: var(--openidea-fg-muted); margin-right: 4px; }
.card-body blockquote { margin: 6px 0; padding: 2px 10px; border-left: 3px solid var(--openidea-border); color: var(--openidea-fg-muted); }
.card-body hr { border: 0; border-top: 1px solid var(--openidea-border); margin: 10px 0; }
.card-body .trow { font-family: var(--openidea-font-mono, monospace); font-size: 0.92em; white-space: pre-wrap; overflow-wrap: anywhere; }
.card-body pre { background: var(--openidea-bg); border: 1px solid var(--openidea-border); border-radius: 7px; padding: 9px 11px; margin: 8px 0 0; font-family: var(--openidea-font-mono, monospace); font-size: 0.95em; line-height: 1.6; white-space: pre-wrap; overflow-wrap: anywhere; word-break: break-word; }
.card-body code { font-family: var(--openidea-font-mono, monospace); background: var(--openidea-bg-hover); padding: 1px 4px; border-radius: 4px; font-size: 0.95em; }
.card-body pre code { background: transparent; padding: 0; }
.card-body a { color: var(--openidea-link); cursor: pointer; }
.reply .avatar { background: var(--openidea-bg-hover); color: var(--openidea-fg); border: 1px solid var(--openidea-border); }
.error { color: var(--openidea-danger); margin: 10px 0; font-size: 0.9em; }
.composer { position: fixed; bottom: 0; left: 0; right: 0; margin: 0; padding: 10px 8px 12px; background: var(--openidea-bg); border-top: 1px solid var(--openidea-border); z-index: 5; }
.wrap.has-ruler .composer { right: 16px; }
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
  var send = function (msg) { openidea.postMessage(JSON.stringify(msg)); };
  var state = window.__VIEW__ || {
    view: "detail", rev: 0, comment_id: 0, body_html: "", raw_body: "",
    replies: [], resolved: false, can_reply: false, can_resolve: false,
    is_mine: false, has_url: false, is_general: false, error: null,
    clear_draft: false, show_ruler: false, show_version: false, error_source: null
  };
  var ta = document.getElementById("reply-text");
  var btn = document.getElementById("reply-send");
  var sending = false;
  var editSaving = false;
  var editSavingText = null;
  var sync = function () { if (btn) btn.disabled = sending || !ta || !ta.value.trim(); };
  var sendReply = function () {
    if (sending || !ta || !ta.value.trim()) return;
    sending = true;
    sync();
    send({ type: "reply", comment_id: state.comment_id, body: ta.value });
  };
  if (ta) {
    ta.addEventListener("input", sync);
    ta.addEventListener("keydown", function (e) {
      // IME composition: Enter confirms the candidate, it must not send.
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); sendReply(); }
    });
    sync();
  }
  var esc = function (s) {
    return String(s == null ? "" : s).replace(/&/g,"&amp;").replace(/</g,"&lt;")
      .replace(/>/g,"&gt;").replace(/"/g,"&quot;").replace(/'/g,"&#39;");
  };
  var initials = function (name) {
    var m = String(name || "").match(/[0-9A-Za-z\u00C0-\uFFFF]/);
    return m ? m[0].toUpperCase() : "?";
  };
  var bodyEl = function () { return document.getElementById("card-body"); };
  var isEditing = function () { var b = bodyEl(); return !!(b && b.querySelector("textarea")); };
  var renderBody = function (force) {
    var body = bodyEl();
    if (!body) return;
    // Never clobber an in-progress edit unless its save just succeeded.
    if (!force && isEditing()) return;
    body.innerHTML = state.body_html || "";
    body.setAttribute("data-raw", state.raw_body || "");
  };
  var startEdit = function () {
    var body = bodyEl();
    if (!body || isEditing()) return;
    body.innerHTML = '<textarea id="edit-text" rows="6">' + esc(state.raw_body || "") + '</textarea>' +
      '<div class="edit-actions"><button class="action-btn" data-action="edit-cancel">Cancel</button>' +
      '<button class="action-btn send" data-action="edit-save">Save</button></div>';
    var box = document.getElementById("edit-text");
    if (box) { box.focus(); box.setSelectionRange(box.value.length, box.value.length); }
  };
  var cancelEdit = function () {
    editSaving = false;
    editSavingText = null;
    renderBody(true);
  };
  var updateCurrentTick = function () {
    var ruler = document.getElementById("ruler");
    if (!ruler || !state.show_ruler) return;
    var segs = document.querySelectorAll('[id^="seg-"]');
    if (!segs.length) return;
    var current = 0;
    var doc = document.documentElement;
    if (doc.scrollHeight > window.innerHeight + 2 && window.scrollY + window.innerHeight >= doc.scrollHeight - 2) {
      // At the bottom the last segment can be below the reference line but is
      // still the one being read. Only applies when the page can scroll; a
      // short page that fits the viewport highlights by the top rule.
      current = segs.length - 1;
    } else {
      for (var i = 0; i < segs.length; i++) {
        if (segs[i].getBoundingClientRect().top <= 48) current = i;
      }
    }
    Array.prototype.forEach.call(ruler.children, function (t, j) { t.classList.toggle("current", j === current); });
  };
  var renderReplies = function () {
    var host = document.getElementById("thread-replies");
    if (!host) return;
    host.innerHTML = (state.replies || []).map(function (r, i) {
      return '<div class="reply" id="seg-' + (i + 1) + '" data-reply-key="' + esc(r.key) + '">' +
        '<div class="card"><div class="card-head"><span class="avatar">' + esc(initials(r.author)) + '</span>' +
        '<span class="who">@' + esc(r.author) + '</span><span class="badge">reply</span></div>' +
        '<div class="card-body">' + (r.html || "") + '</div></div></div>';
    }).join("");
    var ruler = document.getElementById("ruler");
    if (!ruler) return;
    ruler.classList.toggle("on", !!state.show_ruler);
    ruler.innerHTML = "";
    if (!state.show_ruler) return;
    var segs = document.querySelectorAll('[id^="seg-"]');
    Array.prototype.forEach.call(segs, function (seg) {
      var tick = document.createElement("div");
      tick.className = "tick";
      var who = seg.querySelector(".who");
      var body = seg.querySelector(".card-body");
      tick.title = (who ? who.textContent : "Comment") + ": " + (body ? body.textContent.slice(0, 60) : "");
      tick.addEventListener("click", function () { seg.scrollIntoView({ behavior: "smooth", block: "start" }); });
      ruler.appendChild(tick);
    });
    updateCurrentTick();
  };
  var renderStatus = function () {
    var badge = document.getElementById("status-badge");
    if (badge) {
      badge.classList.toggle("resolved", !!state.resolved);
      badge.textContent = state.resolved ? "resolved" : "open";
      badge.style.display = state.is_general ? "none" : "";
    }
    var b = document.getElementById("toggle-resolve");
    if (b) {
      b.style.display = state.can_resolve ? "" : "none";
      b.textContent = state.resolved ? "↺ Mark as unresolved" : "✓ Mark as resolved";
    }
    var edit = document.getElementById("edit");
    if (edit) edit.style.display = state.is_mine ? "" : "none";
    var composer = document.getElementById("composer");
    if (composer) composer.style.display = state.can_reply ? "" : "none";
    var goto = document.getElementById("goto");
    if (goto) goto.style.display = state.is_general ? "none" : "";
    var open = document.getElementById("open-url");
    if (open) open.style.display = state.has_url ? "" : "none";
    var wrap = document.querySelector(".wrap");
    if (wrap) {
      wrap.classList.toggle("has-composer", !!state.can_reply);
      wrap.classList.toggle("has-ruler", !!state.show_ruler);
    }
    var ruler = document.getElementById("ruler");
    if (ruler) ruler.classList.toggle("on", !!state.show_ruler);
    var ver = document.querySelector(".ver");
    if (ver) ver.classList.toggle("on", !!state.show_version);
  };
  var renderError = function () {
    var box = document.getElementById("detail-error");
    if (!box) return;
    var msg = state.error || "";
    box.textContent = msg;
    box.style.display = msg ? "block" : "none";
  };
  var apply = function (m) {
    if (!m || m.view !== "detail") return;
    if (typeof m.rev !== "number" || m.rev <= state.rev) return;
    if (state.comment_id && m.comment_id !== state.comment_id) return;
    // Only a snapshot carrying the exact text that was saved acknowledges the
    // edit; unrelated snapshots must not close the editor or drop typed text.
    // An edit's own failure (tagged error_source "edit") ends the pending save
    // without touching the textarea, and if the user typed more while the save
    // was in flight the editor stays open instead of being clobbered.
    var editDone = editSaving && !m.error && m.raw_body === editSavingText;
    var editFailed = editSaving && m.error != null && m.error_source === "edit";
    var editBox = document.getElementById("edit-text");
    var keepEditing = editDone && editBox && editBox.value.trim() !== editSavingText;
    if (editDone || editFailed) { editSaving = false; editSavingText = null; }
    // A reply request ends on success (draft cleared) or on its own error; an
    // unrelated snapshot must not re-enable Reply while the POST is pending.
    if (m.clear_draft || (m.error != null && m.error_source === "reply")) sending = false;
    state = m;
    if (ta && m.clear_draft) ta.value = "";
    sync();
    renderBody(editDone && !keepEditing);
    renderReplies();
    renderStatus();
    renderError();
  };
  // One delegated listener: link routing and action buttons survive any
  // innerHTML replacement of the body or replies.
  document.addEventListener("click", function (e) {
    var target = e.target;
    if (!target || !target.closest) return;
    var a = target.closest("a[href]");
    if (a) { e.preventDefault(); send({ type: "open-external", url: a.getAttribute("href") || "" }); return; }
    var el = target.closest("[data-action]");
    if (!el) return;
    var action = el.getAttribute("data-action");
    if (action === "back") send({ type: "back" });
    else if (action === "goto") send({ type: "goto-line", comment_id: state.comment_id });
    else if (action === "open-url") send({ type: "open-url", comment_id: state.comment_id });
    else if (action === "reply") sendReply();
    else if (action === "toggle-resolve") send({ type: "set-resolved", comment_id: state.comment_id, resolved: !state.resolved });
    else if (action === "edit") startEdit();
    else if (action === "edit-cancel") cancelEdit();
    else if (action === "edit-save") {
      var box = document.getElementById("edit-text");
      if (box && box.value.trim()) {
        editSaving = true;
        editSavingText = box.value.trim();
        send({ type: "edit", comment_id: state.comment_id, body: box.value });
      }
    }
  });
  window.addEventListener("scroll", updateCurrentTick, { passive: true });
  renderReplies();
  renderStatus();
  renderError();
  sync();
  openidea.onMessage(function (text) {
    try { apply(JSON.parse(text)); } catch (e) {}
  });
})();
"#;

/// Build the detail panel document for one comment from its snapshot. The
/// snapshot is the single source of truth for everything the script updates;
/// static header fields (author, location) come from the comment.
pub fn detail_html(c: &Comment, snap: &DetailSnapshot) -> String {
    let location = if c.is_general { "PR conversation".to_owned() } else { esc(&format!("{}:{}", c.path, c.line)) };
    let author = esc(&c.author);
    let avatar = esc(&initials(&c.author));
    let body_md = &snap.body_html;
    let raw_body = &snap.raw_body;
    let show = |on: bool| if on { "" } else { " style=\"display:none\"" };
    let status_span = format!(
        "<span id=\"status-badge\" class=\"badge{}\"{}>{}</span>",
        if snap.resolved { " resolved" } else { "" },
        show(!snap.is_general),
        if snap.resolved { "resolved" } else { "open" }
    );
    let outdated_badge = if c.outdated && !c.is_general {
        "<span id=\"outdated-badge\" class=\"badge outdated\">outdated</span>".to_owned()
    } else {
        String::new()
    };
    let error_html = snap.error.as_deref().unwrap_or_default();
    let error_display = if error_html.is_empty() { "none" } else { "block" };
    let resolve_btn = format!(
        "<button id=\"toggle-resolve\" class=\"action-btn resolve-btn\" data-action=\"toggle-resolve\"{}>{}</button>",
        show(snap.can_resolve),
        if snap.resolved { "↺ Mark as unresolved" } else { "✓ Mark as resolved" }
    );
    let edit_btn = format!(
        "<button id=\"edit\" class=\"action-btn\" data-action=\"edit\"{}>✎ Edit</button>",
        show(snap.is_mine)
    );
    let open_btn = format!(
        "<button id=\"open-url\" class=\"icon-btn\" title=\"Open in browser\" data-action=\"open-url\"{}>\
           <svg viewBox=\"0 0 16 16\"><path d=\"M6 3H3v10h10v-3\"/><path d=\"M9 3h4v4\"/><path d=\"M13 3 7 9\"/></svg>\
         </button>",
        show(snap.has_url)
    );
    let goto_btn = format!(
        "<button id=\"goto\" class=\"icon-btn\" title=\"Go to line\" data-action=\"goto\"{}>\
           <svg viewBox=\"0 0 16 16\"><circle cx=\"8\" cy=\"8\" r=\"3\"/><path d=\"M8 1v2M8 13v2M1 8h2M13 8h2\"/></svg>\
         </button>",
        show(!snap.is_general)
    );
    let ruler_div =
        format!("<div id=\"ruler\"{}></div>", if snap.show_ruler { " class=\"on\"" } else { "" });
    let ver_html = format!(
        "<span class=\"ver{}\">PR Review Lens v{}</span>",
        if snap.show_version { " on" } else { "" },
        env!("CARGO_PKG_VERSION")
    );
    let wrap_class = format!(
        "wrap{}{}",
        if snap.can_reply { " has-composer" } else { "" },
        if snap.show_ruler { " has-ruler" } else { "" }
    );
    let snapshot_json =
        serde_json::to_string(&ViewSnapshot::Detail(snap.clone())).unwrap_or_else(|_| "{}".into());
    format!(
        "<style>{STYLE}</style>\
         <div class=\"{wrap_class}\">\
         {ruler_div}\
           <div class=\"toolbar\">\
             {ver_html}\
             <button id=\"back\" class=\"icon-btn\" title=\"Back to list\" data-action=\"back\">\
               <svg viewBox=\"0 0 16 16\"><path d=\"M10 3 5 8l5 5\"/></svg>\
             </button>\
             {goto_btn}\
             {open_btn}\
           </div>\
           <div class=\"loc\">{location}</div>\
           <div class=\"card\" id=\"seg-0\">\
             <div class=\"card-head\"><span class=\"avatar\">{avatar}</span><span class=\"who\">@{author}</span>\
               <div class=\"badges\">{status_span}{outdated_badge}</div>{edit_btn}</div>\
             <div class=\"card-body\" id=\"card-body\" data-raw=\"{raw_body_attr}\">{body_md}</div>\
           </div>\
           <div id=\"thread-replies\"></div>\
           <div id=\"detail-error\" class=\"error\" style=\"display:{error_display}\">{error_html}</div>\
           <div class=\"composer\" id=\"composer\"{composer_display}>\
             <textarea id=\"reply-text\" rows=\"3\" placeholder=\"Write a reply…\"></textarea>\
             <div class=\"composer-actions\"><span class=\"hint\">Enter to send · Shift+Enter for newline</span>\
              <div class=\"actions-right\">{resolve_btn}<button id=\"reply-send\" class=\"action-btn send\" data-action=\"reply\" disabled>Reply</button></div></div>\
           </div>\
         </div>\
         <script>window.__VIEW__ = {view_js};</script>\
         <script>{SCRIPT}</script>",
        STYLE = STYLE,
        SCRIPT = SCRIPT,
        wrap_class = wrap_class,
        ruler_div = ruler_div,
        ver_html = ver_html,
        goto_btn = goto_btn,
        open_btn = open_btn,
        location = location,
        avatar = avatar,
        author = author,
        status_span = status_span,
        outdated_badge = outdated_badge,
        edit_btn = edit_btn,
        raw_body_attr = esc(raw_body),
        body_md = body_md,
        error_display = error_display,
        error_html = esc(error_html),
        composer_display = show(snap.can_reply),
        resolve_btn = resolve_btn,
        view_js = json_for_script(&snapshot_json),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_correlates_edit_and_reply_state_with_snapshots() {
        assert!(!SCRIPT.contains("forceBody"), "unrelated snapshots must not force-render the body");
        assert!(
            SCRIPT.contains("m.raw_body === editSavingText"),
            "an edit is acknowledged only by the snapshot carrying the saved body"
        );
        assert!(
            SCRIPT.contains(r#"m.error != null && m.error_source === "edit""#),
            "only an edit-tagged error ends a pending edit save"
        );
        assert!(
            SCRIPT.contains(r#"m.error != null && m.error_source === "reply""#),
            "only a reply-tagged error ends a pending reply"
        );
        assert!(
            !SCRIPT.contains("if (m.clear_draft || m.error) sending = false;"),
            "unrelated error snapshots must not re-enable Reply mid-POST"
        );
        assert!(
            SCRIPT.contains("editBox.value.trim() !== editSavingText"),
            "text typed while a save is in flight keeps the editor open"
        );
        assert!(
            SCRIPT.contains("renderBody(editDone && !keepEditing)"),
            "a kept-open editor must not be replaced by the snapshot body"
        );
        assert!(SCRIPT.contains("comment_id: state.comment_id, body: ta.value"), "replies carry the target id");
        assert!(
            SCRIPT.contains("doc.scrollHeight > window.innerHeight + 2 && window.scrollY + window.innerHeight >= doc.scrollHeight - 2"),
            "ruler scrollspy only takes the end-of-document rule on scrollable pages"
        );
        assert!(SCRIPT.contains("renderReplies();\n    renderStatus();\n    renderError();"), "apply refreshes status");
        assert!(SCRIPT.contains("ruler.classList.toggle(\"on\", !!state.show_ruler)"));
        assert!(SCRIPT.contains("ver.classList.toggle(\"on\", !!state.show_version)"));
    }
}
