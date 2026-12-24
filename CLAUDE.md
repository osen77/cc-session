# Claude Code Sync (`ccs`)

Rust 2021 CLI，同步 Claude Code 对话历史与配置到 Git/Hg 仓库，并提供跨来源会话查询（`ccs session` 支持 Claude Code / Codex / OMP / Agy）。

## 按需阅读
- 模块目录、数据流与子系统详解：[docs/architecture.md](docs/architecture.md)
- 用户安装与命令指南：[docs/user-guide.md](docs/user-guide.md)
- 问题与变更追踪：`local/notes.md`（排查问题先查它；构建失败、Bug 根因、重大变更、性能/依赖问题必须记录到此）

## 常用命令
```bash
cargo build / cargo build --release
cargo test / cargo test --test '*'
cargo clippy -- -D warnings && cargo fmt
cargo install --path . --force
./scripts/release.sh
```

## 红线与真坑

### 1. 测试隔离（严禁破坏用户真实配置）
- **禁止**在测试中读写真实配置目录（`~/Library/Application Support/claude-code-sync/`）或真实用户 session。
- `.cargo/config.toml` 把 `cargo test` / `cargo run` 的配置目录兜底指到 `target/isolated-config`，不得删除；直接运行 `target/*/ccs` 不受它保护，要自己设变量。
- **禁止**用 `XDG_CONFIG_HOME` 隔离（macOS 上 `config_dir()` 不读该变量）；统一用 `CLAUDE_CODE_SYNC_CONFIG_DIR` + `#[serial]` + `setup_test_config_env()` / `cleanup_test_config_env()`（子进程优先 `Command.env`）。
- **测试维护默认开启**（`SessionMaintenanceSettings::enabled` 默认 `true`），会隐藏临时目录 cwd 或 `cc-taskN` fixture。非维护主题的测试必须在 `{config_dir}/config.toml`（不是 `~/.claude/filter.toml`）显式写 `enabled = false`。
- 新增模块/子命令不能只看既有 `cargo test` 通过：必须补 `#[cfg(test)]` 单测并用真实数据实跑 CLI 路径；写断言前先核实代码真实行为。

### 2. 跨平台与 JSONL 扫描
- **禁止**用 `std::path::Path::file_name()` 处理跨平台路径（Mac/Linux 不认 Windows `\`）；统一用 `split(&['/', '\\'])`。
- 中文/非 ASCII 项目目录名会被编码为 `-`，必须从 JSONL 内部 `cwd` 提取真实项目名。
- 目录中混有对话、快照（无 `cwd`）、子 agent 文件；遇无效 JSONL 继续遍历，禁止提前 `break`。

### 3. 冲突合并与活跃会话安全（Fail-Closed）
- **已有会话文件禁止原子替换或 truncate**：Claude Code 可能仍持有原 inode fd，换 inode 会导致后续消息写进不可见旧文件、`--resume` 截断。
- 自动 Smart Merge 只接受 `O_APPEND` 的 append-only 计划（snapshot 内已有 entry 逐项不变、当前文件以 snapshot 原始 bytes 为前缀）；需要改写已有 entry 或基线/identity/cycle/UUID 守恒校验失败时一律 fail closed：保留本地 canonical 文件不动，远端存 no-clobber KeepBoth 副本并写 revision-scoped `pull-guard.json`。
- 显式 KeepRemote 同样不得替换活跃会话 inode；`pull-guard.json` 存在期间，同 session/path 的 push 和所有 prune 始终阻断；任一会话合并未完成时 `pull` 返回 `PullIncomplete`，`sync` 停在 push 前（被本机过滤排除、同名项目无法定位的只加 guard，不算未完成）。
- 按需同步：读写仓库 `projects/` 前必须先过 `scope::ensure_projects`，否则圈外写入会静默漏传或覆盖远端历史。
- 跨设备覆盖或删除 memory 前必须问 `sync/memory.rs` 哪边更新；本机项目根一律经 `project_roots::enumerate` 取得，禁止假设 `~/.claude/projects` 不是软链。

### 4. Session Maintenance 与性能约束
- `SessionIdentity` 必须始终使用 `(source, session_id)`；所有 mutation 在锁内 reload，degraded scan 禁止 destructive action。
- `TemporaryCwd` / `FixtureTemporaryCwd` 必须读 `MaintenanceCandidate::cwd`，**禁止**读 `project_dir`。
- Session index cache 为 v6（含 `cwd`、`first_prompt_title`）；mtime 早于 24h 的 `trusted_fingerprint` 复用扫描指纹；24h 内的只在 `unchanged_files` 证明 inode、长度、纳秒级 mtime 与 ctime 全部未变时复用，禁止放宽成只看长度和 mtime；禁止维护流程再独立全量 `fingerprint_file`，且回收时的动作时指纹校验不得移除（改动前先读 `local/notes.md` 2026-08-21 条目）。
- `session search` 读 `{config_dir}/search-index/` 增量文本索引：改了 `tool_use_search_text` / `entry_search_text` / `tool_result_error_lines` / `extract_display_content_full` 的抽取规则，必须 bump `session_search::INDEX_FORMAT_VERSION`，否则旧索引会继续用旧规则的结果；工具输出不进索引，只在 `--deep` 或零命中时按项目深扫。
- 计数/展示类需求禁止走 `discover_sessions` 全量解析，改用 `count_unique_sessions` / `parser::first_entry_value` 流式早退；push 的 `content_hash` 保持循环外 rayon 并行预计算。

### 5. 复用与扩展点收敛
- 新增平行模块（如新 session source 或 SCM 后端）先 Grep 相邻模块提取 `pub(crate)` 共享 helper，禁止逐字节复制。
- 新增字符串/枚举分派值（如 `source`）前先全局 Grep 所有分派点核对清单，防某条路径静默失效。
- 用户可见文案一律写 `crate::tr!("中文", "English")`；新增命令或参数要在 `src/i18n/help.rs` 补中文（漏了测试会失败）。禁止靠文案判断逻辑，用枚举、索引或错误类型。日志、提交说明、JSON 的键和值不翻译。
- 代码规范：错误用 `anyhow::Result`，日志用 `log` crate，公共 API 写 `///`。
