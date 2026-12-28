# PR Review Lens

Clone 一个 PR 分支后，把托管平台上**针对某一行的 review 评论**贴回编辑器：评论所在行有 gutter 图标（可选行尾 `💬 @作者 · N comments`），hover 是 Markdown 卡片（作者、正文、原评论链接）；右侧 **Review Comments** 面板提供可过滤、排序、拖动列宽/列序的评论列表，以及单个评论线程的详情（回复、编辑、resolve、右侧导航尺）。打开文件/编辑器聚焦时从缓存重贴，不重复打网络。

**同时支持 GitHub 和 GitCode**——后端按 git remote 的 host 自动选。

## 支持的平台

| 平台 | Remote 形式 | API | 行号来源 | Token |
|---|---|---|---|---|
| GitHub | `https://github.com/...` / `git@github.com:` / `ssh://[git@]github.com[:port]/...` / `ssh://[git@]ssh.github.com:443/...` | REST v3 `api.github.com` | `line` / `original_line` | keychain secret `gh`（可选） |
| GitCode | `https://gitcode.com/...` / `git@gitcode.com:` / `ssh://[git@]gitcode.com/...` | REST v5 `api.gitcode.com/api/v5` | `diff_position.start_new_line` | **优先从 remote URL 提取**，否则 keychain secret `gitcode` |

GitCode 的评论字段跟 GitHub 完全不同（行级评论是 `comment_type=diff_comment` + `diff_file` + `diff_position.start_new_line`），插件分别解析，不做假设。

## Token（GitCode 重点）

你选的策略：**token 优先从 git remote URL 抠出来**，跟你之前 CANN/GitCode 的实践一致：

```
https://oauth2:TOKEN@gitcode.com/owner/repo.git   →  自动用 TOKEN
git@gitcode.com:owner/repo.git                    →  用 keychain 的 gitcode secret
```

- URL 里的 token 只在**发起请求时**作为 `Authorization: Bearer` 用，不写进 storage。
- 没嵌 token 时，用 Settings › Plugins › PR Review Lens › Secrets 里的 `gitcode`（或 GitHub 的 `gh`）。
- 全都不设也能跑公开仓库，但 GitCode/GitHub 都有匿名限流。

## PR 号怎么找

1. 分支名带数字：`pr-123`、`pull/456`、`refs/pull/789/head`、`pr/12-xxx` → 直接解析。
2. 否则按平台反查：
   - GitHub：先按候选 **head owner** 逐个查 `GET /repos/{base_owner}/{repo}/pulls?state=all&head={head_owner}:{branch}`（候选顺序：分支 tracking remote → `origin` → 源仓库 owner → 其他同 host remote，owner 来自 remote URL，含 `ssh://` 形式）。fork PR 的 head owner 不是 base owner，只用 base owner 会漏。
   - GitHub 都没命中时：分页扫描 `GET /pulls?state=all&sort=updated&direction=desc&per_page=100&page=N`（最多 5 页），按 `head.ref == 分支名` 匹配。匹配结果优先 open：探测/翻页遇到 open 立即采用，遇到 closed 会继续探测和翻页找 open；同一响应内取编号最大的。
   - GitCode：`GET /pulls?state=all&per_page=100`，按 `head.ref == 分支名` 匹配

## 主动指定源仓库（fork / 上游场景）

clone 的 remote 是 fork、PR 其实提在上游时，自动推断会指错仓库。运行命令 **PR Review Lens: Set source repo / PR URL…**，粘贴以下任一形式即可覆盖：

```
https://github.com/l0ng-ai/openidea/pull/8153          # GitHub PR
https://gitcode.com/cann/cann-ops/pulls/42             # GitCode PR
https://oauth2:TOKEN@gitcode.com/cann/cann-ops.git     # 带 token 的仓库
https://github.com/l0ng-ai/openidea                    # 纯仓库（PR 仍按分支反查）
```

- 带 `/pull/123` 或 `/pulls/123` → PR 号被**钉住**，不再按分支反查。
- 纯仓库 URL → 只覆盖仓库地址，PR 号仍走分支反查。
- 指定的 source 存进插件 storage，`Clear` 命令会清掉、恢复自动推断。

## 用

clone / checkout PR 分支 → `vcs-changed` 事件触发自动加载；或运行命令 **PR Review Lens: Reload comments for this PR**。打开评论所在文件会自动贴。

列表/详情面板采用 **typed snapshot 协议**：Rust 是视图状态的唯一所有者（当前列表/详情、过滤、排序、选中评论、错误及其来源与一次性的草稿清除标志），iframe 只渲染最新快照，并把用户操作编码成类型化消息（`open` / `back` / `reload` / `set-filter` / `set-sort` / `save-layout` / `reply` / `edit` / `set-resolved` / `goto-line` / `open-url` / `open-external`）回传。每条快照带单调递增的 `rev`，详情快照还带 `comment_id` 与错误来源 `error_source`（`reply` / `edit` / `resolve` / `other`）；`reply`/`edit`/`set-resolved`/`goto-line`/`open-url` 都携带目标 `comment_id`，iframe 会丢弃过期或目标不符的快照，并只根据对应来源的快照结束挂起中的回复/编辑状态，Rust 侧也拒绝与当前选中评论不符的目标消息，因此旧面板永远不会误操作已切换的评论。Reload、排序、过滤、回复、编辑、resolve 都只向已打开的 iframe 推送新快照，不再重建整份 HTML；只有列表 ↔ 详情切换、分支切换、scoped 列表 Back，以及 Reload 失败后缓存已清空（或仍停留在分支变更提示页）时会重建面板文档。持久化按项目 scope 拆成 `meta` / `comments` / `diff` 三个 key，旧版合并 `state` 数据首次访问时自动迁移一次后删除。

### 在 PR 改动行上直接评论

1. 运行 **Reload**（只在 Reload 时拉取 PR head 的 diff 并缓存，文件打开/侧边栏不联网）。
2. 打开改动的文件，真正被 PR 新增/修改的行左侧会出现绿色「+」gutter 按钮。
3. 点击「+」→ 输入评论（多行，Ctrl/Cmd+Enter 确认）→ 发布为 GitHub/GitCode 的行级 review comment。

- 行号始终按 **PR head** 计算，不受本地未提交改动影响；本地文件与 head 不一致时，行侧图标位置可能与 PR 上的行不完全对应。
- 发布用与读取评论相同的 token 策略；GitHub PAT 需要该仓库的写权限（公开仓库也要 `public_repo` 及以上），匿名/只读 token 会被平台拒绝。
- GitCode 的创建接口把 `position` 作为代码行号；目前按 PR head 的绝对新侧行号提交。

命令：Reload / Clear / Set token / Set source repo / PR URL…、Load review replies (GitCode)、Show comments on this line、Add review comment on this line。设置：Inline line-end markers（行尾 💬，默认关）、Show resolved comments（是否在行尾标记、gutter 和计数里包含已 resolve 的评论；列表用面板自己的 Filter）、Max comments per file、Refresh replies on reload（GitCode，默认开：Reload 时从 v4 discussions 拉取评论回复并随评论缓存；关闭后 Reload 只保留缓存回复，可用 Load review replies 命令按需刷新，刷新后会就地更新已打开的列表/详情面板）、Show comment ruler（详情面板右侧导航条，默认关）、Show plugin version（面板显示版本号，默认关）。

## 限制（说实话）

- **行号**：GitCode 用 `start_new_line`，GitHub 用 `line`。若 checkout 的是合并后代码而非 PR head，行号可能对不上——这是平台 review comment 的性质。
- **评论分页**：评论列表最多拉取 20 页（每页 100 条）；GitCode 行评论优先用列表里的 `diff_file`/`diff_position`，缺失时才逐条 detail 请求。GitCode 的评论回复来自 v4 `merge_requests/{n}/discussions`：该接口忽略 `page` 参数，插件用响应里的 `end_id`/`end_system_id` 游标翻页，最多 10 页（每页 100 个 discussion，含系统事件）；GitHub 的回复随 `/pulls/{n}/comments` 列表一起返回，跨页回复会按 `in_reply_to_id` 合并到父评论。
- **PR 反查**：GitHub 的候选 head owner 最多探测 4 个，未命中时只回退扫描最近更新的 5 页（500 条）PR，因此一次反查最多 4 次 head 探测 + 5 页列表（9 个请求）；没有 PR 的分支自动重载失败后，同一分支上的 `vcs-changed` 事件不会反复重扫（手动 Reload 或切换分支会重试），匿名限流下建议配置 `gh` token。更老的 PR 请用 **Set source repo / PR URL…** 钉住 PR URL，或把分支命名成 `pr-<号>`。

- **没在真 IDE 上对真实 PR 跑过端到端**：验证只到单测 + `openidea-plugin check`。需要你装了之后确认（真机验证会起应用，按你的规矩先问）。
- **GitHub Enterprise / GitCode 私有化部署**：URL 写死公共 API，不支持。
- **token 在 remote URL 里是明文**：这是你选的策略；注意别把带 token 的 remote 推到公开地方。

## 代码结构

`src/` 按职责组装，不再依赖三个巨型单文件：

- `model/`：数据类型、remote/branch 解析、GitHub/GitCode payload 解析
- `api/`：HTTP 与 PR 解析
- `diff/`：PR head diff 解析与改动行缓存
- `state/`：分 key 持久化（`meta`/`comments`/`diff` + 旧数据迁移）、会话级 `Store`、Rust 持有的视图状态 `UiState`、布局与设置读取
- `views/`：沙箱 HTML 列表/详情文档和 typed snapshot 协议（`ViewSnapshot` / `ViewMessage`）
- `plugin/`：host 入口，按 trait 再分成 `commands` / `language_features` / `views`

## 验证

```sh
cargo test --manifest-path Cargo.toml    # 94 passed
cargo build --target wasm32-wasip2 --release
```

单测覆盖：分支解析、remote 解析（含 ssh:// 与 URL token）、源 URL/PR 链接解析、PR 反查（候选 head owner、编码 `head=` 探针、分页回退与跨响应 open 优先、取消/请求上限、空分支与错误提示、PR-less 分支自动重试抑制、失败分支离开（含 detached HEAD）后清除抑制并自动重试、GitCode 单请求兼容）、GitHub 评论解析、GitCode 评论解析（含对象型 diff_file、detail 无 position 时不改动原评论、缺省 `is_outdated` 不覆盖列表值）、GitCode 回复拉取（默认开启、v4 discussions `end_id`/`end_system_id` 游标翻页、系统 note 过滤、null/畸形 note 单条跳过不丢整页、原始页满时即使有条目被跳过也继续游标翻页、`notes` 缺失/非数组的 discussion 丢弃且不抹掉缓存回复、`data` 非数组（含错误信封）视为解析失败、`load-replies` 就地更新已打开详情/列表并清除旧错误）、Markdown hover 与正文渲染（单次转义、标题/列表/引用/代码块/表格行）、同行多评论合并、unified diff / GitCode patch 的改动行解析、PR head SHA 解析、两平台新建评论 payload、持久化（`meta`/`comments`/`diff` 拆分读写、旧 `state` 迁移一次并删除、`clear` 清空、pinned vs 推断 source 在 remote 变化时的行为）、分支切换先清缓存再加载（失败也不留旧评论/装饰；detached HEAD 的 `vcs-changed` 直接丢弃旧分支缓存并重建面板；`resolve_source` 失败按分支记住失败，避免每个 VCS 事件重复报错）、部分失败时缓存/装饰/计数一致（目标仓库/PR 变化时不复用旧仓库缓存、旧回复与旧登录）、行尾标记重绘（resolve 后立即更新，`showResolved=false` 隐藏后清掉旧标记；分支已切换的旧详情帧 resolve 只清不重绘）、gutter 按 `showResolved` 过滤、分支不匹配时不返回 gutter 动作/不画行尾标记、`showResolved=false` 时 `show-comments` 单条可见评论直接进详情、列表过滤排序（Rust 侧）、列头键盘排序与拖动列序、scoped 列表 Back 重建文档、typed snapshot 协议（无 iframe 重建、`rev` 单调、详情/回复目标校验、列表↔详情切换重建文档、回复/编辑/resolve 的 store 更新与草稿清除、失败不翻转状态、`error_source` 只结束对应挂起请求、编辑失败/保存期间继续输入不丢文本、Reload 失败清空缓存后重建已打开的列表、短页 ruler 不高亮最后一条、ruler/版本号可动态开关、JSON 转义）。
