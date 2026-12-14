//! Self-contained HTML for the PR Review Lens comment list, with a native-
//! looking filter dropdown (All / Unresolved / Resolved) over the comment table.
//!
//! Rendered in the sandboxed iframe: inline CSS/JS only, `--openidea-*` theme
//! vars injected, state exchange via `openidea.postMessage` / `onMessage`.
//! Columns are data-driven so they can be dragged to reorder.

const STYLE: &str = r#"
html, body { margin: 0; padding: 0; scrollbar-width: none; -ms-overflow-style: none; }
html::-webkit-scrollbar, body::-webkit-scrollbar, *::-webkit-scrollbar { display: none !important; width: 0 !important; height: 0 !important; }
.wrap { padding: 4px 2px 12px; font-family: var(--openidea-font-ui, system-ui, sans-serif); font-size: 13px; color: var(--openidea-fg); }
.bar { display: flex; align-items: center; gap: 6px; margin-bottom: 8px; }
.bar .title { font-weight: 600; font-size: 0.9em; color: var(--openidea-fg-muted); margin-right: auto; }
.btn { display: inline-flex; align-items: center; gap: 5px; background: transparent; border: 1px solid var(--openidea-border); color: var(--openidea-fg); border-radius: 6px; padding: 4px 10px; font: inherit; font-size: 0.9em; cursor: pointer; }
.btn:hover { background: var(--openidea-bg-hover); }
.filter-wrap { position: relative; }
.menu { display: none; position: absolute; top: calc(100% + 4px); left: 0; z-index: 100; min-width: 150px; white-space: nowrap; background: var(--openidea-bg-elevated); border: 1px solid var(--openidea-border); border-radius: 8px; padding: 4px; box-shadow: 0 6px 20px rgba(0,0,0,.3); }
.menu.open { display: block; }
.menu button { display: block; width: 100%; text-align: left; background: transparent; border: 0; color: var(--openidea-fg); border-radius: 5px; padding: 6px 10px; font: inherit; font-size: 0.9em; cursor: pointer; }
.menu button:hover { background: var(--openidea-bg-hover); }
.menu button.sel { color: var(--openidea-accent); font-weight: 600; }
table { width: 100%; table-layout: fixed; border-collapse: collapse; font-size: 0.9em; }
th, td { border-left: 1px solid var(--openidea-border); }
th:first-child, td:first-child { border-left: none; }
th { position: relative; text-align: center; font-weight: 600; color: var(--openidea-fg-muted); padding: 5px 6px; border-bottom: 1px solid var(--openidea-border); cursor: grab; user-select: none; white-space: nowrap; overflow: hidden; }
th:active { cursor: grabbing; }
th.dragging { opacity: .4; }
th.drag-over { box-shadow: inset 3px 0 0 var(--openidea-accent); }
th:hover { color: var(--openidea-fg); }
.col-resize { position: absolute; top: 0; right: -3px; width: 7px; height: 100%; cursor: col-resize; z-index: 2; }
.col-resize:hover, .col-resize.active { background: var(--openidea-accent); opacity: .5; }
td { padding: 5px 6px; border-bottom: 1px solid var(--openidea-border); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; max-width: 340px; }
tr.row { cursor: pointer; }
tr.row:hover { background: var(--openidea-bg-hover); }
.tag { font-size: 0.85em; padding: 1px 6px; border-radius: 999px; border: 1px solid var(--openidea-border); }
.tag.resolved { color: var(--openidea-success); border-color: color-mix(in srgb, var(--openidea-success) 45%, transparent); background: color-mix(in srgb, var(--openidea-success) 12%, transparent); }
.tag.outdated { color: var(--openidea-warning); border-color: color-mix(in srgb, var(--openidea-warning) 45%, transparent); background: color-mix(in srgb, var(--openidea-warning) 12%, transparent); }
.empty { color: var(--openidea-fg-muted); padding: 24px 8px; text-align: center; }
.ver { margin-top: 10px; font-size: 0.75em; color: var(--openidea-fg-muted); opacity: .6; text-align: right; }
"#;

const SCRIPT: &str = r#"
(function () {
  var send = function (type, text) { openidea.postMessage(JSON.stringify({ type: type, text: text || "" })); };
  var all = window.__COMMENTS__ || [];
  var filter = "all";
  var sortCol = null, sortDesc = false;
  var setComments = function (cs) { all = cs || []; renderRows(); };
  var setFilter = function (f) {
    filter = f || "all";
    var btn = document.querySelector('[data-filter="' + filter + '"]');
    var label = document.getElementById("filter-label");
    if (label) label.textContent = btn ? btn.textContent : "All";
    Array.prototype.forEach.call(document.getElementById("menu").querySelectorAll("button"), function (x) {
      x.classList.toggle("sel", x === btn);
    });
    renderRows();
  };
  var setSort = function (s) {
    sortCol = s && typeof s.column === "number" ? s.column : null;
    sortDesc = !!(s && s.descending);
    renderRows();
  };
  // Column model — the single source of truth for order, title and width.
  var cols = [
    { key: "body",       title: "Comment", pct: 0.36 },
    { key: "author",     title: "Author",  pct: 0.13 },
    { key: "path",       title: "Path",    pct: 0.19 },
    { key: "line",       title: "Line",    pct: 0.06 },
    { key: "created_at", title: "Time",    pct: 0.12 },
    { key: "resolved",   title: "Status",  pct: 0.09 },
    { key: "replies",    title: "Replies", pct: 0.05 }
  ];
  // Persisted column layout (order + widths) survives tab switches / reloads.
  function applyLayout() {
    var lay = window.__LAYOUT__;
    if (!lay || !Array.isArray(lay.order)) return;
    var valid = {};
    cols.forEach(function (c) { valid[c.key] = true; });
    var byKey = {};
    cols.forEach(function (c) { byKey[c.key] = c; });
    var ordered = [];
    lay.order.forEach(function (k) { if (typeof k === "string" && valid[k] && byKey[k]) { ordered.push(byKey[k]); delete byKey[k]; } });
    Object.keys(byKey).forEach(function (k) { ordered.push(byKey[k]); });
    cols = ordered;
    if (lay.widths && typeof lay.widths === "object") cols.forEach(function (c) {
      var w = lay.widths[c.key];
      if (typeof w === "number" && isFinite(w) && w >= 40 && w <= 2000) c.w = w;
    });
  }
  function saveLayout() {
    var order = cols.map(function (c) { return c.key; });
    var widths = {};
    cols.forEach(function (c) { widths[c.key] = c.w; });
    send("layout", JSON.stringify({ order: order, widths: widths }));
  }
  function initWidths() {
    var table = document.querySelector("table");
    var total = table.clientWidth || 600;
    cols.forEach(function (c) { if (typeof c.w !== "number") c.w = Math.max(40, Math.round(total * c.pct)); });
    applyWidths();
  }
  function applyWidths() {
    var colEls = document.getElementById("cols").children;
    for (var i = 0; i < colEls.length; i++) colEls[i].style.width = cols[i].w + "px";
  }
  // Fit a column to its widest cell (used on double-click of the resize grip).
  function fitColumn(i) {
    var rows = document.getElementById("rows").children;
    var max = 46;
    for (var r = 0; r < rows.length; r++) {
      var td = rows[r].children[i];
      if (!td) continue;
      var om = td.style.maxWidth, oo = td.style.overflow;
      td.style.maxWidth = "none"; td.style.overflow = "visible";
      var w = td.scrollWidth;
      td.style.maxWidth = om; td.style.overflow = oo;
      if (w > max) max = w;
    }
    cols[i].w = Math.max(40, Math.min(max + 14, 700));
    applyWidths();
  }
  function matches(c) {
    // Resolved/unresolved only applies to inline (line) comments. General
    // PR-conversation comments have no resolved state and are excluded.
    if (filter === "unresolved") return !c.is_general && !c.resolved;
    if (filter === "resolved") return !c.is_general && c.resolved;
    if (filter === "not-outdated") return !c.is_general && !c.outdated;
    return true;
  }
  function oneLine(s) { return (s || "").split(/\s+/).join(" ").trim(); }
  function escHtml(s) { return String(s).replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;"); }
  function escAttr(s) { return escHtml(s).replace(/"/g,"&quot;"); }
  function cell(c, key) {
    var path = c.is_general ? "PR conversation" : c.path;
    var line = c.is_general ? "" : c.line;
    var iso = c.created_at || "";
    var when = iso.length >= 19 ? iso.slice(5, 10) + " " + iso.slice(11, 19) : iso;
    var tag = c.is_general ? '' :
      ((c.resolved ? '<span class="tag resolved">resolved</span>' : '<span class="tag">open</span>') +
       (c.outdated ? ' <span class="tag outdated">outdated</span>' : ''));
    switch (key) {
      case "body": return { h: escHtml(oneLine(c.body)), t: oneLine(c.body) };
      case "author": return { h: escHtml(c.author), t: "" };
      case "path": return { h: escHtml(path), t: path };
      case "line": return { h: String(line), t: "" };
      case "created_at": return { h: when, t: "" };
      case "resolved": return { h: tag, t: "" };
      case "replies": return { h: String(c.replies ? c.replies.length : 0), t: "" };
    }
    return { h: "", t: "" };
  }
  function sortValue(c, key) {
    if (key === "replies") return c.replies ? c.replies.length : 0;
    if (key === "resolved") return c.is_general ? "" : (c.resolved ? "resolved" : "open");
    return c[key];
  }
  function renderRows() {
    var rows = all.filter(matches);
    if (sortCol) {
      rows.sort(function (a, b) {
        var x = sortValue(a, sortCol), y = sortValue(b, sortCol);
        if (typeof x === "number" && typeof y === "number") return sortDesc ? y - x : x - y;
        x = String(x); y = String(y);
        return sortDesc ? (x < y ? 1 : x > y ? -1 : 0) : (x < y ? -1 : x > y ? 1 : 0);
      });
    }
    var body = document.getElementById("rows");
    if (!rows.length) {
      body.innerHTML = '<tr><td colspan="' + cols.length + '" class="empty">No comments match this filter.</td></tr>';
      return;
    }
    body.innerHTML = rows.map(function (c) {
      return '<tr class="row" data-id="' + c.comment_id + '">' + cols.map(function (col) {
        var v = cell(c, col.key);
        return '<td' + (v.t ? ' title="' + escAttr(v.t) + '"' : '') + '>' + v.h + '</td>';
      }).join("") + '</tr>';
    }).join("");
    Array.prototype.forEach.call(body.querySelectorAll("tr.row"), function (tr) {
      tr.addEventListener("click", function () { send("open", tr.getAttribute("data-id")); });
    });
  }
  function renderHead() {
    var cg = document.getElementById("cols");
    var tr = document.getElementById("head");
    cg.innerHTML = ""; tr.innerHTML = "";
    cols.forEach(function (col, i) {
      var cel = document.createElement("col"); cg.appendChild(cel);
      var th = document.createElement("th");
      th.setAttribute("data-col", i);
      th.textContent = col.title;
      // Resize grip on the right edge (does not reorder or sort).
      var grip = document.createElement("div");
      grip.className = "col-resize";
      grip.addEventListener("mousedown", function (e) {
        e.preventDefault(); e.stopPropagation();
        var startX = e.clientX, startW = cols[i].w, moved = false;
        grip.classList.add("active");
        function move(ev) { moved = true; cols[i].w = Math.max(40, startW + ev.clientX - startX); applyWidths(); }
        function up() {
          // The post-drag click may target the th even though mousedown was on
          // the grip (pointer left the 7px strip) — suppress that sort click.
          suppressClick = moved;
          grip.classList.remove("active");
          if (moved) saveLayout();
          document.removeEventListener("mousemove", move);
          document.removeEventListener("mouseup", up);
        }
        document.addEventListener("mousemove", move);
        document.addEventListener("mouseup", up);
      });
      // A click on the grip must never reach the header's sort handler.
      grip.addEventListener("click", function (e) { e.stopPropagation(); });
      // Double-click the grip to auto-fit the column to its content.
      grip.addEventListener("dblclick", function (e) { e.preventDefault(); e.stopPropagation(); fitColumn(i); saveLayout(); });
      th.appendChild(grip);
      var suppressClick = false;
      // Drag the column header itself to reorder columns.
      th.addEventListener("mousedown", function (e) {
        if (e.target === grip) return;
        var startX = e.clientX, moved = false;
        function move(ev) {
          if (Math.abs(ev.clientX - startX) > 4) {
            moved = true;
            th.classList.add("dragging");
          }
          if (moved) {
            var ths = document.getElementById("head").children;
            Array.prototype.forEach.call(ths, function (other) {
              other.classList.remove("drag-over");
              if (other === th) return;
              var r = other.getBoundingClientRect();
              if (ev.clientX >= r.left && ev.clientX < r.right) other.classList.add("drag-over");
            });
          }
        }
        function up(ev) {
          document.removeEventListener("mousemove", move);
          document.removeEventListener("mouseup", up);
          th.classList.remove("dragging");
          if (!moved) return;
          suppressClick = true;
          var ths = document.getElementById("head").children;
          var target = -1;
          for (var j = 0; j < ths.length; j++) {
            if (ths[j].classList.contains("drag-over")) { target = j; break; }
          }
          Array.prototype.forEach.call(ths, function (o) { o.classList.remove("drag-over"); });
          if (target >= 0 && target !== i) {
            var moving = cols.splice(i, 1)[0];
            cols.splice(target, 0, moving);
            renderHead();
            renderRows();
            saveLayout();
          }
        }
        document.addEventListener("mousemove", move);
        document.addEventListener("mouseup", up);
      });
      // Click (no drag) sorts rows by this column.
      th.addEventListener("click", function () {
        if (suppressClick) { suppressClick = false; return; }
        if (sortCol === col.key) sortDesc = !sortDesc; else { sortCol = col.key; sortDesc = false; }
        renderRows();
      });
      tr.appendChild(th);
    });
    applyWidths();
  }
  var fw = document.getElementById("filter-wrap");
  var menu = document.getElementById("menu");
  document.getElementById("filter-btn").addEventListener("click", function (e) { e.stopPropagation(); menu.classList.toggle("open"); });
  Array.prototype.forEach.call(menu.querySelectorAll("button"), function (b) {
    b.addEventListener("click", function () {
      filter = b.getAttribute("data-filter");
      document.getElementById("filter-label").textContent = b.textContent;
      Array.prototype.forEach.call(menu.querySelectorAll("button"), function (x) { x.classList.remove("sel"); });
      b.classList.add("sel");
      menu.classList.remove("open");
      setFilter(filter);
      send("filter", filter);
    });
  });
  document.addEventListener("click", function () { menu.classList.remove("open"); });
  applyLayout();
  initWidths();
  renderHead();
  document.getElementById("reload").addEventListener("click", function () { send("reload"); });
  var back = document.getElementById("back");
  if (back) back.addEventListener("click", function () { send("back"); });
  renderRows();
  // Diagnostic: report the real scroll metrics so we can tell whether the
  // visible scrollbar belongs to this iframe document or the host container.
  (function () {
    var v = document.querySelector(".ver");
    if (!v) return;
    var se = document.scrollingElement || document.documentElement;
    v.textContent = v.textContent + " | doc=" + se.scrollHeight + " view=" + window.innerHeight +
      " body=" + document.body.scrollHeight;
  })();
  var isList = !!document.getElementById("rows");
  if (isList) {
    openidea.onMessage(function (text) {
      try {
        var m = JSON.parse(text);
        if (m.type === "list-comments") setComments(m.comments);
        if (m.type === "list-filter") setFilter(m.filter);
        if (m.type === "list-sort") setSort(m.sort);
        if (m.type === "list-layout") {
          window.__LAYOUT__ = m.layout;
          applyLayout(); renderHead(); renderRows();
        }
        if (m.type === "status" && document.getElementById("filter-btn")) {
          var label = document.getElementById("filter-label");
          if (label) label.setAttribute("title", m.text || "");
        }
      } catch (e) {}
    });
  }
})();
"#;

/// Build the comment-list document. `comments_json` is a JSON array of Comment
/// objects; `title` is the context label (e.g. "All review comments").
/// JSON safe to embed inside an inline `<script>`: escaping `<` (as `\u003c`)
/// and the JS line separators keeps a review body containing `</script>` from
/// terminating the script block or injecting code through the frame bridge.
pub(crate) fn json_for_script(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(c),
        }
    }
    out
}

pub fn list_html(comments_json: &str, _title: &str, has_back: bool, layout_json: &str, show_version: bool) -> String {
    let back = if has_back {
        "<button id=\"back\" class=\"btn\" title=\"All comments\">← All</button>".to_owned()
    } else {
        String::new()
    };
    format!(
        "<style>{STYLE}</style>\
         <div class=\"wrap\">\
           <div class=\"bar\">\
             {back}\
             <div class=\"filter-wrap\" id=\"filter-wrap\">\
               <button id=\"filter-btn\" class=\"btn\">Filter: <span id=\"filter-label\">All</span> ▾</button>\
               <div id=\"menu\" class=\"menu\">\
                 <button data-filter=\"all\" class=\"sel\">All</button>\
                 <button data-filter=\"unresolved\">Unresolved</button>\
                 <button data-filter=\"resolved\">Resolved</button>\
                 <button data-filter=\"not-outdated\">Not outdated</button>\
               </div>\
             </div>\
             <button id=\"reload\" class=\"btn\" title=\"Reload\">Reload</button>\
           </div>\
           <table><colgroup id=\"cols\"></colgroup><thead><tr id=\"head\"></tr></thead><tbody id=\"rows\"></tbody></table>\
         {ver_html}\
         </div>\
         <script>window.__LAYOUT__ = {layout_js};</script>\
         <script>window.__COMMENTS__ = {comments_js};</script>\
         <script>{SCRIPT}</script>",
        STYLE = STYLE,
        SCRIPT = SCRIPT,
        back = back,
        comments_js = json_for_script(comments_json),
        layout_js = json_for_script(&layout_json),
        ver_html = if show_version {
            format!("<div class=\"ver\">PR Review Lens v{}</div>", env!("CARGO_PKG_VERSION"))
        } else {
            String::new()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_for_script_escapes_script_breakout() {
        // A review body containing `</script>` must not close the inline script
        // block, and `<`/`&` must not survive as elements or entities.
        let body = "{\"body\":\"x</script><img src=x onerror=alert(1)> & co \u{2028} \u{2029}\"}".to_string();
        let out = json_for_script(&body);
        assert!(!out.contains("</script>"), "literal close tag leaked: {out}");
        assert!(!out.contains('<'), "raw '<' leaked: {out}");
        assert!(!out.contains('>'), "raw '>' leaked: {out}");
        assert!(!out.contains('&'), "raw '&' leaked: {out}");
        assert!(out.contains("\\u003c/script\\u003e"), "expected \\u003c escaping: {out}");
        assert!(out.contains("\\u2028"), "U+2028 must be escaped: {out}");
        assert!(out.contains("\\u2029"), "U+2029 must be escaped: {out}");
        assert!(!out.contains('\u{2028}'), "raw U+2028 leaked: {out}");
        assert!(!out.contains('\u{2029}'), "raw U+2029 leaked: {out}");
    }

    #[test]
    fn list_html_embeds_escaped_comment_json() {
        let comments = r#"[{"body":"hi</script><script>evil()</script>"}]"#;
        let html = list_html(comments, "t", false, "{}", false);
        // The only `</script>` tokens are the three real closing tags.
        assert_eq!(html.matches("</script>").count(), 3, "unexpected script close count");
        assert!(!html.contains("<script>evil()"), "injected script survived");
        assert!(html.contains("\\u003c/script\\u003e"), "comment body not escaped");
    }
}
