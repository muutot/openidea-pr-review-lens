---
name: openidea-plugin-release
description: Build, test, package, publish, and registry-list an OpenIDEA community plugin; includes pr-review-lens conventions and view partial-refresh architecture.
---

# OpenIDEA plugin release workflow

Use this for work on `muutot.pr-review-lens` and other community plugins that
publish to `l0ng-ai/openidea-plugins`. It captures the source-repo workflow,
the view patch protocol, and the registry release path.

## Two repositories, two different pushes

1. **Source repository**: `https://github.com/muutot/openidea-pr-review-lens`
   - Holds Rust source, `plugin.toml`, `README.md`, `dist/plugin.wasm`.
   - Ordinary code commits and `git push origin main` go here.
2. **Plugin registry repository**: `https://github.com/l0ng-ai/openidea-plugins`
   - Holds `plugins/<publisher>.<name>.toml` and `publishers/<id>.toml`.
   - A new version is a PR adding a `[[versions]]` table with the package URL
     and SHA-256. Reference example: PR #659 for PR Review Lens 1.0.3.
   - Pushing the source repository does **not** update the marketplace.

If the user says “插件仓库” and links `l0ng-ai/openidea-plugins`, they mean the
registry PR, not the source repo.

## Source repo build/test loop

From `B:\Program\Project\Plugins\pr-review-lens`:

```sh
cargo test --offline
cargo build --release --target wasm32-wasip2 --offline
cp target/wasm32-wasip2/release/pr_review_lens.wasm dist/plugin.wasm
sha256sum target/wasm32-wasip2/release/pr_review_lens.wasm dist/plugin.wasm
```

Use `mcp__fastsh__run` / `run_batch` for local commands. Keep output compact.

Current source layout after modularization:

```text
src/
  lib.rs                  // crate root, re-exports, register_plugin!
  model/mod.rs            // Host, RemoteInfo, Comment, parsers, decorations
  api/mod.rs              // HTTP, token injection, PR resolution
  diff/mod.rs             // PR-head diff parsing/cache
  state/mod.rs            // storage keys, SavedState, settings helpers
  views/
    list.rs               // sandboxed HTML list
    detail.rs             // sandboxed HTML detail + patch messages
  plugin/
    mod.rs                // PrReviewLens state + core logic
    commands.rs           // impl Plugin
    language_features.rs  // impl LanguageFeatures
    views.rs              // impl Views
  tests.rs
```

Do not collapse these back into a single `lib.rs`.

## View partial-refresh architecture

The comment panel must not rebuild the whole iframe for every small change.
`host::refresh_view("comments")` reloads the sandboxed frame and causes visual
flash/focus loss. Use view messages and patch the frame DOM instead.

Rust-side helpers live in `src/plugin/mod.rs`:

- `post_view_json(value)` — wraps `host::post_view_message("comments", ...)`
- `push_list_comments()` — sends `{"type":"list-comments","comments":[...]}`
- `push_detail(error)` — sends `detail_html::detail_patch(c, error)`
- `reload_from_view()` — loads data, pushes list/detail patches; full refresh
  only if the selected detail comment disappeared

HTML-side protocols:

- `src/views/list.rs`: `openidea.onMessage` handles `list-comments`,
  `list-filter`, `list-sort`, `list-layout`.
- `src/views/detail.rs`: `openidea.onMessage` handles `detail`,
  `reply-appended`, `detail-error`, `body-updated`, `resolved`, `cleared`.
- `window.__DETAIL__` carries the initial mutable detail state.
- **Invariant:** `window.__DETAIL__.replies` MUST be a JSON array of reply-card
  HTML strings, even for the initial render. `renderReplies()` calls
  `(data.replies || []).join("")` during startup; embedding a concatenated
  String throws `TypeError`, stops before `openidea.onMessage` is registered,
  and silently disables reply/edit/resolve/reload patches on threads that
  already have replies.
- `detail_html()` should build `Vec<String>` reply cards, use the joined String
  only for initial DOM markup, and serialize the Vec into `window.__DETAIL__`.
- All embedded JSON must use `json_for_script` escaping (`<`, `>`, `&`, U+2028/9)
  so a comment body containing `</script>` cannot break out.

Full HTML rebuild is acceptable only for structural changes:
- list ↔ detail navigation
- branch changed
- detail comment vanished after reload

Regression tests to preserve:
- `view_events_patch_frames_without_full_refresh`
- `detail_html_carries_patch_state` (must parse the embedded
  `window.__DETAIL__` JSON and assert `replies.is_array()` with the expected
  length, so the string-vs-array regression cannot return)
- `json_for_script_escapes_script_breakout`
- `list_html_embeds_escaped_comment_json`

## Agent edit-path performance

`gutter_actions` is an editor edit-path provider, not a background command.
OpenIDEA waits only ~50 ms (soft) / 500 ms (hard) for it and retries plugins
that answer late, so a slow provider makes agent-driven document updates feel
sticky. This plugin registers `gutter-actions` for `languages = ["*"]`, so it is
called for every document an agent touches.

Invariants:

- `gutter_actions()` must avoid storage/JSON parsing on unchanged documents.
  Cache by `(project root, doc.path)` and return cached actions immediately.
- Any command that changes cached PR state must invalidate the gutter cache:
  reload, set-source, branch-change auto-reload, load-replies, edit, reply,
  add-comment, resolve, clear.
- `apply_cached()` must check `showInline` before `load_state()`; with inline
  markers off (default) file-open/editor-focus must not read or parse storage.
- `decorations()` must maintain a running count instead of summing `by_line`
  for each comment.

Regression to keep: `gutter_actions_cache_avoids_storage_on_same_document`
deletes storage after the first call and expects the second same-document call
to return the cached actions.

## Release + registry path

Before registry PR:

1. Bump `plugin.toml` and `Cargo.toml` versions together.
2. Update `change-notes` in `plugin.toml`.
3. Run tests and rebuild `dist/plugin.wasm`.
4. Build the signed `.oiplugin` package with the registered publisher key.

The plugin id is `muutot.pr-review-lens`; publisher `muutot` is listed in
`l0ng-ai/openidea-plugins/publishers/muutot.toml`. The registry expects:

```toml
repository = "https://github.com/muutot/openidea-pr-review-lens"

[[versions]]
version = "1.1.2"
package = "https://github.com/muutot/openidea-pr-review-lens/releases/download/v1.1.2/muutot.pr-review-lens-1.1.2.oiplugin"
sha256 = "<sha256 of signed .oiplugin>"
```

Steps:

1. Attach `muutot.pr-review-lens-<version>.oiplugin` to a GitHub Release in
   `muutot/openidea-pr-review-lens`.
2. Compute SHA-256 of the package file (`shasum -a 256` / `sha256sum`).
3. Fork or branch `l0ng-ai/openidea-plugins`, edit
   `plugins/muutot.pr-review-lens.toml`, append the new `[[versions]]` table;
   keep older versions.
4. Open PR here with a description that names the plugin, version, package,
   signature/publisher key, and local checks run.
5. Ensure registry CI passes (`openidea-plugin check`, package download,
   SHA-256, signature verification).

Reference PRs:
- https://github.com/l0ng-ai/openidea-plugins/pull/659 — 1.0.3
  - Title: `List PR Review Lens 1.0.3`
  - Changed only `plugins/muutot.pr-review-lens.toml`
  - Added a `[[versions]]` entry with package URL and SHA-256
  - Package attached to `https://github.com/muutot/openidea-pr-review-lens/releases/tag/v1.0.3`
  - Signed with a publisher key already registered in `publishers/muutot.toml`
- https://github.com/l0ng-ai/openidea-plugins/pull/671 — proposed 1.1.1, closed
  - Review found the initial `window.__DETAIL__.replies` string/array bug.
  - It also hit a registry conflict because the local branch was based on the
    old `release/pr-review-lens-1.0.3` branch after #659 had already merged
    1.0.3 into `main` as a squash commit. Rebase onto latest `origin/main`
    before opening registry PRs.
- https://github.com/l0ng-ai/openidea-plugins/pull/674 — 1.1.2
  - Supersedes #671 after fixing the replies payload bug.
  - Keeps 1.0.3 in the registry and appends 1.1.2 with its own SHA-256.
  - Do not reuse a public version when the published package was wrong and a
    corrected version can be bumped; bump to the next version and close the
    superseded PR.

Do not submit a registry PR until the signed package and release asset exist.

## Tooling caveat

- CLI found locally at `B:\Program\Project\Open\_research\cli-target\release\openidea-plugin.exe`
- Private signing key used for current releases:
  `B:\Program\Project\Open\.verify-assets\publisher\muutot-new.key`
- `openidea-plugin keygen <existing-key-file>` creates a NEW key; it does not
  print the public key of an existing key. Do not use it to identify a key.
- `openidea-plugin pack ... --key <private> --publisher muutot` printing
  `signed by muutot` and `openidea-plugin check <package>` passing are the
  practical pre-registry checks.
- `publishers/muutot.toml` contains public keys only, never private keys.

Private signing key location must be provided by the user; never commit it.
