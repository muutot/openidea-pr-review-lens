# PR Review Lens — agent guide

## Git workflow

- Work and commit directly on `main` unless the user explicitly asks for a separate branch or worktree.
- Before starting, check `git branch --show-current`; never create a fix/feature branch on your own initiative.
- Keep unrelated pre-existing worktree changes (for example `.gitignore` edits or `.openidea/` state) out of commits.
