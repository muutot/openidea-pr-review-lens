//! Self-contained HTML for the PR Review Lens comment list, with a native-
//! looking filter dropdown (All / Unresolved / Resolved / Not outdated) over
//! the comment table.
//!
//! Rendered in the sandboxed iframe: inline CSS/JS only, `--openidea-*` theme
//! vars injected, state exchange via `openidea.postMessage` / `onMessage`.
//! The iframe only projects the latest [`ListSnapshot`]: rows arrive already
//! filtered and sorted by Rust. Columns are data-driven so they can be dragged
//! to reorder and resized.

use super::{ListSnapshot, ViewSnapshot, json_for_script};

const STYLE: &str = r#"
html, body { margin: 0; padding: 0; scrollbar-width: none; -ms-overflow-style: none; }
html::-webkit-scrollbar, body::-webkit-scrollbar { display: none !important; width: 0 !important; height: 0 !important; }
.wrap { padding: 4px 2px 12px; font-family: var(--openidea-font-ui, system-ui, sans-serif); font-size: 13px; color: var(--openidea-fg); }
.bar { display: flex; align-items: center; gap: 6px; margin-bottom: 8px; }
.btn { display: inline-flex; align-items: center; gap: 5px; background: transparent; border: 1px solid var(--openidea-border); color: var(--openidea-fg); border-radius: 6px; padding: 4px 10px; font: inherit; font-size: 0.9em; cursor: pointer; }
.btn:hover { background: var(--openidea-bg-hover); }
.btn:focus-visible, th:focus-visible, tr.row:focus-visible { outline: 1px solid var(--openidea-accent); outline-offset: -1px; }
.filter-wrap { position: relative; }
.menu { display: none; position: absolute; top: calc(100% + 4px); left: 0; z-index: 100; min-width: 150px; white-space: nowrap; background: var(--openidea-bg-elevated); border: 1px solid var(--openidea-border); border-radius: 8px; padding: 4px; box-shadow: 0 6px 20px rgba(0,0,0,.3); }
.menu.open { display: block; }
.menu button { display: block; width: 100%; text-align: left; background: transparent; border: 0; color: var(--openidea-fg); border-radius: 5px; padding: 6px 10px; font: inherit; font-size: 0.9em; cursor: pointer; }
.menu button:hover { background: var(--openidea-bg-hover); }
.menu button.sel { color: var(--openidea-accent); font-weight: 600; }
table { width: 100%; table-layout: fixed; border-collapse: collapse; font-size: 0.9em; }
th, td { border-left: 1px solid var(--openidea-border); }
th:first-child, td:first-child { border-left: none; }
th { position: relative; text-align: center; font-weight: 600; color: var(--openidea-fg-muted); padding: 5px 6px; border-bottom: 1px solid var(--openidea-border); cursor: grab; user-select: none; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
th:active { cursor: grabbing; }
th:hover { color: var(--openidea-fg); }
th[aria-sort="ascending"]::after { content: " \25B2"; font-size: 0.75em; }
th[aria-sort="descending"]::after { content: " \25BC"; font-size: 0.75em; }
th.dragging { opacity: .4; }
th.drag-over { box-shadow: inset 3px 0 0 var(--openidea-accent); }
.col-resize { position: absolute; top: 0; right: 0; width: 7px; height: 100%; cursor: col-resize; z-index: 2; }
.col-resize:hover, .col-resize.active { background: var(--openidea-accent); opacity: .5; }
td { padding: 5px 6px; border-bottom: 1px solid var(--openidea-border); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
tr.row { cursor: pointer; }
tr.row:hover { background: var(--openidea-bg-hover); }
tr.row:focus { background: var(--openidea-bg-hover); outline: none; }
.tag { font-size: 0.85em; padding: 1px 6px; border-radius: 999px; border: 1px solid var(--openidea-border); }
.tag.resolved { color: var(--openidea-success); border-color: color-mix(in srgb, var(--openidea-success) 45%, transparent); background: color-mix(in srgb, var(--openidea-success) 12%, transparent); }
.tag.outdated { color: var(--openidea-warning); border-color: color-mix(in srgb, var(--openidea-warning) 45%, transparent); background: color-mix(in srgb, var(--openidea-warning) 12%, transparent); }
.empty { color: var(--openidea-fg-muted); padding: 24px 8px; text-align: center; white-space: normal; }
.ver { display: none; margin-top: 10px; font-size: 0.75em; color: var(--openidea-fg-muted); opacity: .6; text-align: right; }
.ver.on { display: block; }
"#;

const SCRIPT: &str = r#"
(function () {
  var send = function (msg) { openidea.postMessage(JSON.stringify(msg)); };
  var state = window.__VIEW__ || { view: "list", rev: 0, rows: [], filter: "all", sort: null, layout: null, has_back: false };
  // Column model — order, title and width. Persisted through SaveLayout.
  var cols = [
    { key: "body",       title: "Comment", pct: 0.36 },
    { key: "author",     title: "Author",  pct: 0.13 },
    { key: "path",       title: "Path",    pct: 0.19 },
    { key: "line",       title: "Line",    pct: 0.06 },
    { key: "created_at", title: "Time",    pct: 0.12 },
    { key: "resolved",   title: "Status",  pct: 0.09 },
    { key: "replies",    title: "Replies", pct: 0.05 }
  ];
  var filterLabels = { "all": "All", "unresolved": "Unresolved", "resolved": "Resolved", "not-outdated": "Not outdated" };
  var suppressClick = false;
  function suppressNextClick() {
    suppressClick = true;
    setTimeout(function () { suppressClick = false; }, 0);
  }
  // Persisted column layout (order + widths) survives tab switches / reloads.
  function applyLayout(lay) {
    if (!lay || !Array.isArray(lay.order)) return;
    var valid = {}, byKey = {};
    cols.forEach(function (c) { valid[c.key] = true; byKey[c.key] = c; });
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
    send({ type: "save-layout", layout: { order: order, widths: widths } });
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
  // Fit a column to its widest cell (double-click on the resize grip).
  function fitColumn(i) {
    var rows = document.getElementById("rows").children;
    var max = 46;
    for (var r = 0; r < rows.length; r++) {
      var td = rows[r].children[i];
      if (!td || td.colSpan > 1) continue;
      var om = td.style.maxWidth, oo = td.style.overflow;
      td.style.maxWidth = "none"; td.style.overflow = "visible";
      var w = td.scrollWidth;
      td.style.maxWidth = om; td.style.overflow = oo;
      if (w > max) max = w;
    }
    cols[i].w = Math.max(40, Math.min(max + 14, 700));
    applyWidths();
  }
  function escHtml(s) { return String(s == null ? "" : s).replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;"); }
  function escAttr(s) { return escHtml(s).replace(/"/g,"&quot;"); }
  function whenText(iso) {
    iso = iso || "";
    return iso.length >= 19 ? iso.slice(5, 10) + " " + iso.slice(11, 19) : iso;
  }
  function cell(row, key) {
    var path = row.is_general ? "PR conversation" : row.path;
    var line = row.is_general ? "" : String(row.line);
    var tag = row.is_general ? "" :
      ((row.resolved ? '<span class="tag resolved">resolved</span>' : '<span class="tag">open</span>') +
       (row.outdated ? ' <span class="tag outdated">outdated</span>' : ''));
    switch (key) {
      case "body": return { h: escHtml(row.body), t: row.body };
      case "author": return { h: escHtml(row.author), t: "" };
      case "path": return { h: escHtml(path), t: path };
      case "line": return { h: line, t: "" };
      case "created_at": return { h: escHtml(whenText(row.created_at)), t: "" };
      case "resolved": return { h: tag, t: "" };
      case "replies": return { h: String(row.reply_count || 0), t: "" };
    }
    return { h: "", t: "" };
  }
  function renderRows() {
    var rows = state.rows || [];
    var body = document.getElementById("rows");
    if (!rows.length) {
      var msg;
      if (state.filter && state.filter !== "all") msg = "No comments match this filter.";
      else if (state.has_back) msg = "No review comments for this file/line.";
      else msg = "No review comments loaded.";
      body.innerHTML = '<tr><td colspan="' + cols.length + '" class="empty">' + msg + '</td></tr>';
      return;
    }
    body.innerHTML = rows.map(function (row) {
      return '<tr class="row" tabindex="0" data-id="' + row.id + '">' + cols.map(function (col) {
        var v = cell(row, col.key);
        return '<td' + (v.t ? ' title="' + escAttr(v.t) + '"' : '') + '>' + v.h + '</td>';
      }).join("") + '</tr>';
    }).join("");
  }
  function renderFilter() {
    var label = document.getElementById("filter-label");
    if (label) label.textContent = filterLabels[state.filter] || "All";
    Array.prototype.forEach.call(document.getElementById("menu").querySelectorAll("button"), function (b) {
      b.classList.toggle("sel", b.getAttribute("data-filter") === state.filter);
    });
  }
  function renderSort() {
    var sort = state.sort || null;
    Array.prototype.forEach.call(document.getElementById("head").children, function (th) {
      var key = th.getAttribute("data-key");
      if (sort && key === sort.key) th.setAttribute("aria-sort", sort.descending ? "descending" : "ascending");
      else th.removeAttribute("aria-sort");
    });
  }
  function renderVersion() {
    var ver = document.querySelector(".ver");
    if (ver) ver.classList.toggle("on", !!state.show_version);
  }
  function render() { renderRows(); renderFilter(); renderSort(); renderVersion(); }
  function renderHead() {
    var cg = document.getElementById("cols");
    var tr = document.getElementById("head");
    cg.innerHTML = ""; tr.innerHTML = "";
    cols.forEach(function (col, i) {
      var cel = document.createElement("col"); cg.appendChild(cel);
      var th = document.createElement("th");
      th.setAttribute("data-col", i);
      th.setAttribute("data-key", col.key);
      th.setAttribute("tabindex", "0");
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
          if (moved) { suppressNextClick(); saveLayout(); }
          grip.classList.remove("active");
          document.removeEventListener("mousemove", move);
          document.removeEventListener("mouseup", up);
        }
        document.addEventListener("mousemove", move);
        document.addEventListener("mouseup", up);
      });
      grip.addEventListener("click", function (e) { e.stopPropagation(); });
      grip.addEventListener("dblclick", function (e) { e.preventDefault(); e.stopPropagation(); fitColumn(i); saveLayout(); });
      th.appendChild(grip);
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
        function up() {
          document.removeEventListener("mousemove", move);
          document.removeEventListener("mouseup", up);
          th.classList.remove("dragging");
          if (!moved) return;
          suppressNextClick();
          var ths = document.getElementById("head").children;
          var target = -1;
          for (var j = 0; j < ths.length; j++) {
            if (ths[j].classList.contains("drag-over")) { target = j; break; }
          }
          Array.prototype.forEach.call(ths, function (o) { o.classList.remove("drag-over"); });
          if (target >= 0 && target !== i) {
            // Dropping on a header to the left inserts before it; dropping on
            // one to the right inserts after it (the dragged column is removed
            // first, so `target` is its final slot either way).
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
      // Click (no drag) asks the host to sort rows by this column.
      th.addEventListener("click", function () {
        if (suppressClick) { suppressClick = false; return; }
        var cur = state.sort;
        var desc = cur && cur.key === col.key ? !cur.descending : false;
        send({ type: "set-sort", key: col.key, descending: desc });
      });
      th.addEventListener("keydown", function (e) {
        if (e.key === "Enter" || e.key === " ") { e.preventDefault(); th.click(); }
      });
      tr.appendChild(th);
    });
    applyWidths();
    renderSort();
  }
  var menu = document.getElementById("menu");
  var filterBtn = document.getElementById("filter-btn");
  filterBtn.addEventListener("click", function (e) {
    e.stopPropagation();
    var open = menu.classList.toggle("open");
    filterBtn.setAttribute("aria-expanded", open ? "true" : "false");
  });
  Array.prototype.forEach.call(menu.querySelectorAll("button"), function (b) {
    b.addEventListener("click", function () {
      menu.classList.remove("open");
      filterBtn.setAttribute("aria-expanded", "false");
      send({ type: "set-filter", filter: b.getAttribute("data-filter") });
    });
  });
  document.addEventListener("click", function () {
    menu.classList.remove("open");
    filterBtn.setAttribute("aria-expanded", "false");
  });
  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape") {
      menu.classList.remove("open");
      filterBtn.setAttribute("aria-expanded", "false");
    }
  });
  document.getElementById("reload").addEventListener("click", function () { send({ type: "reload" }); });
  var back = document.getElementById("back");
  if (back) back.addEventListener("click", function () { send({ type: "back" }); });
  var rowsBody = document.getElementById("rows");
  rowsBody.addEventListener("click", function (e) {
    var tr = e.target && e.target.closest ? e.target.closest("tr.row") : null;
    if (tr) send({ type: "open", id: Number(tr.getAttribute("data-id")) });
  });
  rowsBody.addEventListener("keydown", function (e) {
    if (e.key !== "Enter") return;
    var tr = e.target && e.target.closest ? e.target.closest("tr.row") : null;
    if (tr) { e.preventDefault(); send({ type: "open", id: Number(tr.getAttribute("data-id")) }); }
  });
  applyLayout(state.layout);
  initWidths();
  renderHead();
  render();
  openidea.onMessage(function (text) {
    try {
      var m = JSON.parse(text);
      if (!m || m.view !== "list" || typeof m.rev !== "number" || m.rev <= state.rev) return;
      state = m;
      render();
    } catch (e) {}
  });
})();
"#;

/// Build the comment-list document from a [`ListSnapshot`].
pub fn list_html(snapshot: &ListSnapshot) -> String {
    let back = if snapshot.has_back {
        "<button id=\"back\" class=\"btn\" title=\"All comments\">← All</button>".to_owned()
    } else {
        String::new()
    };
    let snapshot_json =
        serde_json::to_string(&ViewSnapshot::List(snapshot.clone())).unwrap_or_else(|_| "{}".into());
    let ver_html = format!(
        "<div class=\"ver{}\">PR Review Lens v{}</div>",
        if snapshot.show_version { " on" } else { "" },
        env!("CARGO_PKG_VERSION")
    );
    format!(
        "<style>{STYLE}</style>\
         <div class=\"wrap\">\
           <div class=\"bar\">\
             {back}\
             <div class=\"filter-wrap\" id=\"filter-wrap\">\
               <button id=\"filter-btn\" class=\"btn\" aria-haspopup=\"true\" aria-expanded=\"false\">Filter: <span id=\"filter-label\">All</span> ▾</button>\
               <div id=\"menu\" class=\"menu\" role=\"menu\">\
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
         <script>window.__VIEW__ = {snapshot_js};</script>\
         <script>{SCRIPT}</script>",
        STYLE = STYLE,
        SCRIPT = SCRIPT,
        back = back,
        snapshot_js = json_for_script(&snapshot_json),
        ver_html = ver_html,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::json_for_script;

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
    fn drag_reorder_drops_at_the_target_slot_and_headers_are_keyboard_sortable() {
        assert!(
            SCRIPT.contains("var moving = cols.splice(i, 1)[0];\n            cols.splice(target, 0, moving);"),
            "the dragged column is removed first, then placed at the target's final slot"
        );
        assert!(!SCRIPT.contains("target - 1"), "rightward drops must not insert before the target");
        assert!(SCRIPT.contains("th.setAttribute(\"tabindex\", \"0\")"), "headers must be focusable");
        assert!(
            SCRIPT.contains("if (e.key === \"Enter\" || e.key === \" \") { e.preventDefault(); th.click(); }"),
            "headers must sort from the keyboard"
        );
        assert!(SCRIPT.contains("classList.toggle(\"on\", !!state.show_version)"), "version visibility is live");
        assert!(
            SCRIPT.contains("function render() { renderRows(); renderFilter(); renderSort(); renderVersion(); }"),
            "render() must call renderVersion() so snapshot toggles apply"
        );
        assert!(
            SCRIPT.contains("state = m;\n      render();"),
            "each newer snapshot must go through render()"
        );
    }

    #[test]
    fn list_html_embeds_escaped_snapshot_json() {
        let snap = ListSnapshot {
            rev: 1,
            title: "All review comments".into(),
            has_back: false,
            filter: crate::views::ListFilter::All,
            sort: None,
            layout: serde_json::json!({ "order": [], "widths": {} }),
            rows: vec![crate::views::ListRow {
                id: 7,
                path: "a.rs".into(),
                line: 3,
                author: "alice".into(),
                body: "hi</script><script>evil()</script>".into(),
                created_at: String::new(),
                resolved: false,
                outdated: false,
                is_general: false,
                reply_count: 0,
            }],
            show_version: false,
        };
        let html = list_html(&snap);
        // The only `</script>` tokens are the two real closing tags.
        assert_eq!(html.matches("</script>").count(), 2, "unexpected script close count");
        assert!(!html.contains("<script>evil()"), "injected script survived");
        assert!(html.contains("\\u003c/script\\u003e"), "comment body not escaped");
        assert!(html.contains("window.__VIEW__ = "), "snapshot not embedded");
    }
}
