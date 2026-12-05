//! worktree-add / worktree-remove / worktree-status 流水线（M2 实装，规格 §3.4/§3.5）。
//!
//! 计划内容：
//! - `worktree-add` 五步流水线：校验名称与目标路径 → 确保模板 → 注册空 worktree
//!   （`git worktree add --no-checkout`）→ reflink 克隆 + 单遍 fstat + DIRC v2 直写 →
//!   产物预热与干净度自检（`git status --porcelain --untracked-files=no`）；
//! - 第 2～6 步任一环节失败触发回滚闭包（`git worktree remove --force` 兜底
//!   `rm -rf` + `prune`，`--create-branch` 新建分支一并删除），保证零残留；
//! - `worktree-remove`：`git worktree remove --force` 最多重试 3 次，兜底
//!   `remove_dir_all` + `prune`；`worktree-status`：校验 `.git` 指向
//!   `<git_common_dir>/worktrees/` 的有效管理目录。
