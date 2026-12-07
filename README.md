# PR Review Lens

Clone 一个 PR 分支后，把托管平台上**针对某一行的 review 评论**贴回编辑器：行尾 `💬 @作者 · N comments`，hover 是 Markdown 卡片（作者、正文、原评论链接）。打开文件/编辑器聚焦时从缓存重贴，不重复打网络。

**同时支持 GitHub 和 GitCode**——后端按 git remote 的 host 自动选。

## 支持的平台

| 平台 | Remote 形式 | API | 行号来源 | Token |
|---|---|---|---|---|
| GitHub | `github.com/...` / `git@github.com:` | REST v3 `api.github.com` | `line` / `original_line` | keychain secret `gh`（可选） |
| GitCode | `gitcode.com/...` / `git@gitcode.com:` | REST v5 `api.gitcode.com/api/v5` | `diff_position.start_new_line` | **优先从 remote URL 提取**，否则 keychain secret `gitcode` |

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
   - GitHub：`GET /pulls?head={owner}:{branch}`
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

命令：Reload / Clear / Set token / Set source repo / PR URL…。设置：Show resolved comments、Max comments per file。

## 限制（说实话）

- **行号**：GitCode 用 `start_new_line`，GitHub 用 `line`。若 checkout 的是合并后代码而非 PR head，行号可能对不上——这是平台 review comment 的性质。
- **GitCode 只拉第一页 100 条**评论。
- **没在真 IDE 上对真实 PR 跑过端到端**：验证只到单测 + `openidea-plugin check`。需要你装了之后确认（真机验证会起应用，按你的规矩先问）。
- **GitHub Enterprise / GitCode 私有化部署**：URL 写死公共 API，不支持。
- **token 在 remote URL 里是明文**：这是你选的策略；注意别把带 token 的 remote 推到公开地方。

## 验证

```sh
cargo test --manifest-path plugins/official/pr-review-lens/Cargo.toml       # 6 passed
cargo run -p ide-host --bin openidea-plugin -- check plugins/official/pr-review-lens  # ok
```

7 个单测：分支解析、remote 解析（含 URL token）、源 URL/PR 链接解析、GitHub 评论解析、GitCode 评论解析（含对象型 diff_file）、Markdown hover、同行多评论合并。
