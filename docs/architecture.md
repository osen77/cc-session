# Claude Code Sync 架构与模块参考

> 本文档从 `CLAUDE.md` 拆出，记录模块目录、数据流、核心子系统设计与测试覆盖细节，按需查阅。

## 模块分层

```
claude-code-sync/
├── src/
│   ├── main.rs              # CLI 入口
│   ├── lib.rs               # 库入口
│   ├── sync/                # 同步核心模块
│   │   ├── discovery.rs     # 项目发现和匹配逻辑
│   │   ├── pull.rs          # 拉取远程变更
│   │   ├── session_write.rs # snapshot 基线、append-only 与 no-clobber 写入
│   │   ├── pull_guard.rs    # 未完成 pull 的远端 revision 推送保护
│   │   ├── push.rs          # 推送本地变更
│   │   ├── delete_unlock.rs # 限时删除放行窗口
│   │   ├── init.rs          # 仓库初始化
│   │   ├── state.rs         # 同步状态管理
│   │   └── remote.rs        # 远程操作
│   ├── parser.rs            # JSONL 文件解析
│   ├── session_model.rs     # 多来源 session identity 与摘要模型
│   ├── session_cache.rs     # 可重建的 session index cache（v5）
│   ├── session_maintenance/ # 测试会话分类、生命周期、状态与回收事务
│   │   ├── classifier.rs    # 保守纯分类器与硬保护
│   │   ├── state.rs         # source-qualified registry、锁与 pending journal
│   │   └── recycle.rs       # 三来源 no-clobber 回收/恢复/purge
│   ├── scm/                 # 版本控制抽象层（git.rs / hg.rs / lfs.rs）
│   ├── merge.rs / conflict.rs / interactive_conflict.rs
│   ├── nav_select.rs        # 自研交互菜单组件
│   ├── handlers/            # setup / update / automate / config_sync / platform_filter / session / hooks / wrapper / unlock_delete
│   ├── history/ / undo/ / filter.rs / config.rs
└── docs/
    └── user-guide.md        # 用户指南
```

## 关键数据流

1. **Push**：`~/.claude/projects/` → `discovery.rs` → `parser.rs` → `filter.rs` → `push.rs` → `scm`
2. **Pull**：`remote repo` → `pull.rs` → `discovery.rs`（匹配本地项目）→ `merge.rs` → 写入 `~/.claude/projects/`

## 核心模块说明

### 1. 项目名匹配与多设备模式 (`sync/discovery.rs`, `parser.rs`)
- `find_local_project_by_name()`：第一遍从编码目录名提取；第二遍从 JSONL `cwd` 提取真实项目名（处理中文等非 ASCII 字符）。跳过无 `cwd` 文件（如快照），继续尝试其他 JSONL。
- `ConversationSession::project_name()`：用 `cwd.split(&['/', '\\']).filter(|s| !s.is_empty()).last()` 兼容跨平台路径。
- `use_project_name_only = true`：仅使用项目名作为目录名，支持跨设备不同绝对路径。
- `check_directory_structure_consistency()`：在 `push.rs` / `filter.rs` / `setup.rs` 检查仓库是否混用完整路径与项目名格式。

### 2. 四类会话来源 (`handlers/session.rs`, `codex.rs`, `omp.rs`, `agy.rs`)
- `CC`：Claude Code (`~/.claude/projects/`)
- `CX`：Codex (`~/.codex/sessions/`，标题辅助 `~/.codex/history.jsonl`)
- `OM`：OMP (`~/.omp/agent/sessions/`)
- `AG`：Google Antigravity CLI (`~/.gemini/antigravity-cli/conversation_summaries.db` WAL-safe SQLite + FTS5，正文 `brain/<id>/.system_generated/logs/transcript_full.jsonl` 回退 `transcript.jsonl`)

| 来源 | 查询 | 打开 | 重命名 | 显式删除 | 本地维护 | 参与同步 |
|---|---|---|---|---|---|---|
| Claude Code | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Codex | ✅ | ❌ | ❌ | ❌ | ✅ | ❌ |
| OMP | ✅ | ✅ | ❌ | ❌ | ✅ | ❌ |
| Agy | ✅ | ✅ | ❌ | ❌ | ❌（只读） | ❌ |

Codex/OMP/Agy 均不参与同步（`repo_relative_path` 返回 `None`）；Agy 不进入 `session_index.json` 缓存。

### 3. 测试会话维护 (`session_maintenance/`)
- 默认开启（`SessionMaintenanceSettings::enabled` 缺省 `true`）；由 `list/projects/overview/interactive` 惰性推进，无 daemon；`search/show` 为 `ObserveOnly`。
- 生命周期：活动满 24h → Hidden；首次隐藏满 7d → Recycled；首次隐藏满 30d → PurgedLocal；每次最多 50 个文件动作。
- `list/projects/overview/interactive` 默认隐藏 Hidden/Recycled（`--include-hidden` 显示）；`search` 默认包含（`--active-only` 排除）。
- 回收事务在触碰 source 前写 pending journal，校验 trusted-root、regular non-symlink、fingerprint 与 no-clobber。
- 自动维护不写 tombstone；Claude Recycled/PurgedLocal 对同 remote fingerprint 做 pull suppression，changed revision 延迟到单文件落地后 CAS 清 suppression。`purged_local` 仅清本机回收副本，跨设备永久删除只允许显式 `session delete` 或手动 `push --prune`。
- `RepeatedTitleBurst`（跨会话信号）：同一逐字标题 60 分钟内 ≥3 次才计分，由 `repeated_title_bursts()` 预扫描，classifier 保持纯函数。

### 4. 自动同步 (`handlers/automate.rs`, `hooks.rs`, `wrapper.rs`)
- Hooks 写入 `~/.claude/settings.json`：`SessionStart`（仅 `Known(1)`、`source=startup` 且 5 分钟 cooldown 外才 pull，其余 fail closed）、`Stop`（后台节流 5 分钟 push，连败 3 次下一轮提示）、`UserPromptSubmit`（检测新项目拉取）。
- Wrapper：`claude-sync` 包装脚本（与 `ccs` 同目录），启动前自动 `ccs pull`。
- 状态文件（位于 `config_dir`）：`push-hook.lock`、`push-hook-state.json`、`push-hook.stamp`、`last-session-pull.lock`、`last-session-pull`；调试日志 `~/Library/Application Support/claude-code-sync/hook-debug.log`。

### 5. 配置同步 (`handlers/config_sync.rs`, `platform_filter.rs`)
- `push` 默认联动配置同步（`push_with_config = true`，`--no-config` 跳过），配置在 `~/.claude/filter.toml` `[config_sync]`。
- 同步 `settings.json`（过滤 hooks）、`CLAUDE.md`（支持 `<!-- platform:macos -->` / `<!-- end-platform -->` 平台块过滤合并）、`installed_skills.json`；`hooks/` 默认禁用。
- 仓库路径：`sync-repo/_configs/<device>/`；设备名非 ASCII 替换为 `-`。

### 6. 交互会话管理与 Push 删除保护 (`handlers/session.rs`, `nav_select.rs`, `sync/delete_unlock.rs`)
- 交互菜单用自研 `src/nav_select.rs`（`←` 返回，`→/Enter` 进入，支持子串过滤与 CJK 2 列宽度截断）；按键逻辑在纯 `NavState`；菜单下标由 `session_menu_slot` 与 `build_session_menu_options` 保持同步。
- 会话标题提取（`parser.rs::title()`）跳过 `<ide_opened_file>`、`<ide_selection>`、`Warmup`。
- `ccs unlock-delete`（默认 15 分钟，存 `config_dir/delete-unlock.json`）：被动过期、fail-safe（文件损坏/缺失回退保护），窗口期内 push 自动等价 `--prune` 不写 tombstone。

## 单元测试与调试清单

- 关键测试覆盖：`parser.rs`、`sync/discovery.rs`、`merge.rs`、`codex.rs`/`omp.rs`、`session_maintenance/{classifier,state,recycle}.rs`、`tests/session_maintenance_{cli,concurrency}_tests.rs`、`sync/{pull,push}.rs`。
- 调试命令：`RUST_LOG=debug ccs pull 2>&1 | grep "project_name\|MATCH"`、`RUST_LOG=trace ccs sync`、`cat file.jsonl | jq .`。
- 相关仓库：主仓库 `https://github.com/osen77/cc-session`，上游 `https://github.com/perfectra1n/claude-code-sync`。
