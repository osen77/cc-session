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
│   │   ├── memory.rs        # memory 文件三方判断：上次同步的内容、本机、仓库
│   │   ├── scope.rs         # 按需同步：检出范围计算与写仓库前的扩圈保护
│   │   ├── delete_unlock.rs # 限时删除放行窗口
│   │   ├── init.rs          # 仓库初始化
│   │   ├── state.rs         # 同步状态管理
│   │   └── remote.rs        # 远程操作
│   ├── parser.rs            # JSONL 文件解析
│   ├── session_model.rs     # 多来源 session identity 与摘要模型
│   ├── session_cache.rs     # 可重建的 session index cache（v6）
│   ├── session_search.rs    # search 文本索引（增量）、原始字节预过滤、当前项目识别
│   ├── session_cleanup.rs   # session clean 的分类与保护规则（纯函数）
│   ├── session_ignore.rs    # search 忽略规则（路径组件前缀 / 项目名）
│   ├── session_maintenance/ # 测试会话分类、生命周期、状态与回收事务
│   │   ├── classifier.rs    # 保守纯分类器与硬保护
│   │   ├── state.rs         # source-qualified registry、锁与 pending journal
│   │   ├── sidecar.rs       # 会话附属目录的搬移（可重复执行，不覆盖）
│   │   └── recycle.rs       # 三来源 no-clobber 回收/恢复/purge
│   ├── scm/                 # 版本控制抽象层（git.rs / hg.rs / lfs.rs / sparse.rs）
│   ├── merge.rs / conflict.rs / interactive_conflict.rs
│   ├── nav_select.rs        # 自研交互菜单组件
│   ├── handlers/            # session/{search,ignore,clean}.rs 为子模块；setup / scope / update / automate / config_sync / platform_filter / session / hooks / wrapper / unlock_delete
│   ├── history/ / undo/ / filter.rs / config.rs
└── docs/
    └── user-guide.md        # 用户指南
```

## 关键数据流

1. **Push**：`~/.claude/projects/` → `discovery.rs` → `parser.rs` → `filter.rs` → `push.rs` → `scm`
2. **Pull**：`remote repo` → `pull.rs` → `discovery.rs`（匹配本地项目）→ `merge.rs` → 写入 `~/.claude/projects/`

## 核心模块说明

### 1. 项目名匹配与多设备模式 (`sync/discovery.rs`, `parser.rs`)
- `local_projects_by_name()`：一次操作只建一次的“项目名 → 本机目录”表。优先用 JSONL `cwd` 的真实项目名（处理中文等非 ASCII 字符，跳过无 `cwd` 的快照文件），没有才从编码目录名提取。
- `pick_local_project()`：同名目录有多个时，先按会话 `cwd` 编码后的目录名匹配，再取唯一以项目名结尾的目录（排除 worktree），都不行就不猜。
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
- `list/projects/overview/interactive` 默认隐藏 Hidden/Recycled（`--include-hidden` 显示）；`search` 默认包含 Hidden、把 Recycled 折叠成条数（`--include-hidden` 展开，`--active-only` 全部排除）。
- 回收事务在触碰 source 前写 pending journal，校验 trusted-root、regular non-symlink、fingerprint 与 no-clobber。
- 外置项目根：`recycle.rs::MutationAccess` 区分发起者。`Automatic`（`run_maintenance`、`keep`）对外置 Claude 项目一律拒绝；`UserRequested` 只给 `session clean` / `session restore`，经 `project_roots::file_boundary` 取得已验证的物理根。不要把前者放开：积压的回收记录会在下一次 `list` 时被永久清除。
- 附属目录 `<session_id>/` 只由显式 clean 带走，存为回收副本旁的 `<fingerprint>.sidecar`。顺序是 journal → 附属目录 → 主文件 → 删除源附属目录；主文件移动前失败则原路退回，之后由 `reconcile_pending` 完成。自动回收不移动附属目录，恢复和 purge 见到就一并处理。跨卷时先检查剩余空间。
- `MaintenanceState::cleaned` 记录 clean 时同步仓库里“不比本地多内容”的副本指纹。push 会改写字节，只比对本地指纹会让下一次 pull 把会话拉回来。
- 自动维护不写 tombstone；Claude Recycled/PurgedLocal 对同 remote fingerprint 做 pull suppression，changed revision 延迟到单文件落地后 CAS 清 suppression。`purged_local` 仅清本机回收副本，跨设备永久删除只允许显式 `session delete` 或手动 `push --prune`。
- `RepeatedTitleBurst`（跨会话信号）：同一逐字标题 60 分钟内 ≥3 次才计分，由 `repeated_title_bursts()` 预扫描，classifier 保持纯函数。

### 4. 自动同步 (`handlers/automate.rs`, `hooks.rs`, `wrapper.rs`)
- Hooks 写入 `~/.claude/settings.json`：`SessionStart`（仅 `Known(1)`、`source=startup` 且 5 分钟 cooldown 外才 pull，其余 fail closed）、`Stop`（后台节流 5 分钟 push，连败 3 次下一轮提示）、`UserPromptSubmit`（检测新项目拉取）。
- `ccs automate` 和 `setup` 三选一：hooks、定时推送（仅 macOS）、手动；选 hooks 会解除 `hooks disable` 的暂停。
- Wrapper：旧的 `claude-sync` 启动脚本，不再默认安装，只由 `ccs wrapper` 管理；可能有别名指向它，不能擅自删除。
- 状态文件（位于 `config_dir`）：`push-hook.lock`、`push-hook-state.json`、`push-hook.stamp`、`last-session-pull.lock`、`last-session-pull`；调试日志 `~/Library/Application Support/claude-code-sync/hook-debug.log`。

### 5. 配置同步 (`handlers/config_sync.rs`, `platform_filter.rs`)
- `push` 默认联动配置同步（`push_with_config = true`，`--no-config` 跳过），配置在 `~/.claude/filter.toml` `[config_sync]`。
- 同步 `settings.json`（过滤 hooks）、`CLAUDE.md`（支持 `<!-- platform:macos -->` / `<!-- end-platform -->` 平台块过滤合并）、`installed_skills.json`；`hooks/` 默认禁用。
- 仓库路径：`sync-repo/_configs/<device>/`；设备名非 ASCII 替换为 `-`。

### 6. 交互会话管理与 Push 删除保护 (`handlers/session.rs`, `nav_select.rs`, `sync/delete_unlock.rs`)
- 交互菜单用自研 `src/nav_select.rs`（`←` 返回，`→/Enter` 进入，支持子串过滤与 CJK 2 列宽度截断）；按键逻辑在纯 `NavState`；菜单下标由 `session_menu_slot` 与 `build_session_menu_options` 保持同步。
- 会话标题（`parser.rs::title()`）优先级：`custom-title` > 最后一条非空 `ai-title` > 第一条真实用户消息（跳过 `<ide_opened_file>`、`<ide_selection>`、`Warmup` 等）。标题取自 `ai-title` 时，`SessionSummary::first_prompt_title` 保留首句，维护分类与 `is_valid` 走 `classification_title()`，展示标题变化不影响隐藏/回收判定。
- `ccs unlock-delete`（默认 15 分钟，存 `config_dir/delete-unlock.json`）：被动过期、fail-safe（文件损坏/缺失回退保护），窗口期内 push 自动等价 `--prune` 不写 tombstone。
- `session clean`（`handlers/session/clean.rs`）用 ObserveOnly 扫描后读索引缓存得到清单，因为列表会略去空会话；`entrypoint` 流式读取，不进缓存。长短按 JSONL 的 user/assistant 记录数算，不用 `message_count`：后者按轮次计，一句提示跑几百次工具调用也只算 2 条。`--remote` 复用 `commit_batch_deletion` 单次提交；`restore` 先移除 tombstone 再移回文件，否则下次 pull 会再次删除。

### 7. 会话检索 (`handlers/session/search.rs`, `session_search.rs`)
- 内容分三档（`ContentMode`）：`Compact` 给终端阅读，工具调用折叠成一行；`Full` 给 JSON 和钻取，保留全文和工具输入，即 `ConversationSession::tool_use_search_text` 里的命令/路径/pattern/prompt；`Search` = `Full` 再加上隐藏的 `tool_output`，只用来匹配，不输出。
- 第 1 遍：消息和工具输入从 `SearchTextIndex` 读，位置 `{config_dir}/search-index/`，每个源文件对应 `meta.json` + `jsonl` 两个文件，rayon 并行。Claude 文件 append-only 增长时，用头部 64KB 哈希确认是追加，然后只解析新增的完整行；其他情况重建这一条。`records_len` 用来截掉中断的追加。抽取规则一变就要 bump `INDEX_FORMAT_VERSION`。工具输出里的报错行以 `role = "tool"` 存进索引（`tool_result_error_lines`，Read/Grep/Glob 的输出除外），命中时归入 ToolOutput 档。Agy 多个会话共用一个 SQLite，不进索引，继续走 FTS5 预过滤。每个会话的扫描只在消息 AND 命中凑满 20 条时提前结束，OR 部分命中不会挡住后面的全命中。
- 第 2 遍：工具输出。条件是 `--deep`，或第 1 遍零命中且识别出当前项目；第 1 遍已命中的会话跳过。先用 `KeywordPrefilter`（aho-corasick、ASCII 大小写不敏感、8MB 分块带重叠）在原始字节上判断 All/Some/None，再按 `Search` 模式解析。JSON 转义字符或有大小写的非 ASCII 字符没法在字节层判断，这类关键词一律当作"存在"，宁可多扫一个文件，不漏判。
- 排序依次比较：AND 优先于 OR，消息证据优先于只有工具输出的证据，当前会话（`CLAUDE_CODE_SESSION_ID`）排最后，最后按 score（时间、命中量、邻近度，当前项目 +0.15）。
- 项目范围：`-p` 与交互菜单的项目内搜索走 `ProjectSearchScope`，范围是项目本身，再加上 cwd 落在该项目某个 cwd 子目录下的会话。cwd 按 `/` 和 `\` 拆分做组件前缀比较，home 及其祖先不作为根。因此 `-p` 时先全量扫描再过滤。`list`/计数仍走 `project_name_matches` 精确匹配。
- 忽略：`[session_search] ignore` 在 `-p` 过滤之后由 `session_ignore::split_ignored` 分出，影响会话、memory 和 fallback；`-p`、交互菜单（已选定项目）与 `--include-ignored` 不忽略。当前项目识别用完整列表；GC 的存活集合必须包含被忽略的会话，否则它们的索引会被当成孤儿删掉。
- 输出：`-n` 按会话数截断，每个会话最多 3 条；零命中时给 `fallback`（当前项目最近会话）和 `hint`。只有在全来源、无 `-p`、非 `--active-only`、扫描没降级时才 GC 孤儿索引。

### 8. 按需同步 (`sync/scope.rs`, `scm/sparse.rs`, `handlers/scope.rs`)
- 配置 `[sync_scope]`（`mode = all | used`、`pinned`）只在本机。范围 = 本机已有项目 ∪ `pinned`，项目名口径与 push 的 `compute_relative_path` 一致。实现是 git 部分克隆加 cone 稀疏检出。
- **不变量**：任何读写仓库 `projects/` 的路径，必须先调用 `scope::ensure_projects`（或 `ensure_files` / `prepare_restore`），再 discover，再写。圈外路径能写成功，但 `git add -A` 不报错也不暂存，推送看似成功实际漏传；之后一旦扩圈，这份旧内容会被提交，覆盖远端历史。扩圈失败即返回错误，不写仓库。现有调用点：push、pull（fetch 之后、读 tombstone 之前）、会话删除、批量清理、restore。
- 保护看仓库的实际稀疏状态，不看配置，所以配置丢失或手改也不会失效；全量检出时直接返回，all 模式行为不变。扩圈只增不减，只有 `ccs scope used` 会缩圈。
- cone 固定包含 `_configs` 和 `.ccs`（`deletions.json` 在 `.ccs/` 下，不在仓库根）。ccs 若要写仓库的其他顶层目录，必须加进 `BASE_DIRS`。
- 圈外文件在工作区里已被改动时拒绝扩圈，因为 `git sparse-checkout add` 会保留那份内容。
- 判断“仓库里有没有”用 `scope::repo_projects`（读 git tree），不能看工作区。部分克隆的 `git pull` 带 `--no-stat`，否则 diffstat 会把圈外变更的内容也下载下来。
- 后端不支持时 `Scm::sparse()` 返回 `None`，used 模式直接报错。

### 会话指纹复用 (`session_cache.rs`, `unchanged_files.rs`)
- 24 小时外的文件：索引里的长度 + 秒级 mtime 一致即复用指纹。
- 24 小时内的文件：`{config_dir}/recent-fingerprints-{source}.json` 记录 inode、长度、纳秒级 mtime 和 ctime，全部一致才复用。程序无法回拨 ctime，所以同长度改写并恢复 mtime 也能识别。3 秒内刚变过的不记录；Windows 没有 ctime，照旧每次重读。
- `session overview` 的最近提问用同一机制存在 `{config_dir}/recent-messages.json`，避免磁盘缓存冷时倒读长会话。Agy 有独立日志文件，不缓存；空结果可能是读取失败，也不缓存。
- 回收、清理等改动文件的动作仍在执行时重新计算指纹。
- 会话每写入一次，下一条命令要完整哈希它三遍（扫描、写索引前后各一遍校验）。次数不能减，所以 4MB 以上的文件用多线程 blake3，摘要值不变。Agy 没有索引，每次全部解析，先并行预解析再按序记录诊断。

### 9. 同步比较与拉取 (`sync/{discovery,pull,push,memory}.rs`)
- 远端失败一律返回错误，不拿旧仓库继续：`update_from_remote` 先 `--ff-only` 拉取，两边都有新提交时 rebase 到远端之上，合不上就中止 rebase、保留本机提交并报出冲突文件。push 没有新改动时也会补推以前没推上去的提交。
- push 和 pull 都只在内存里留 `SessionDigest`（ID、内容哈希、时间、条数、`cwd`），冲突、新增和写入时才重读全文。保留全文会让真实历史占到 10GB 以上。`SourceVersion`（长度 + mtime，解析前取）相同即视为没变，不再解析第二遍；有损坏行的文件不设此标记，照旧完整复核。
- 摘要存在 `{config_dir}/digests-{local,repo}.json`，用与上面指纹相同的证据判断文件没变才复用；换版本即作废，删掉只会变慢。损坏文件不缓存，定时推送的严格扫描不用缓存。
- `subagents/`、`agent-*.jsonl` 与父会话共用 `sessionId`，不参与发现，也不同步。
- 本机根目录一律经 `project_roots::enumerate` 取 `physical_root`。对 `~/.claude/projects` 直接调 `validate_directory_root` 会在外置盘（软链根）上失败。
- `PullIncomplete` 只表示合并没做完。被本机过滤排除、同名项目无法定位的会话写入 pull-guard 但不算失败；后者本机没有副本，不存在被覆盖的可能。
- 墓碑：最后一条消息晚于 `deleted_at` 的本机会话保留；仓库里残留的已删会话不再拉回。`session restore` 必须先撤销墓碑，否则下一次 pull 会再删一遍。
- memory：`{config_dir}/memory-sync.json` 记录双方上次一致的哈希。没有记录时用 `Scm::was_committed` 查该内容是否出现在 git 历史里，出现过就是旧版。push 只删除本机曾经同步过的文件。双方都改时，push 不写，由 pull 从 git 历史取回上次一致的内容做三方合并（`Scm::merge_text`）；同处纯新增的行全部保留，改了同一行则保留本机版本并提示。
- 合并对没有 UUID 的重复行按出现次数匹配，不能用集合去重，否则活跃会话每次 pull 都会产生 `-conflict-` 副本。

## 单元测试与调试清单

- 关键测试覆盖：`parser.rs`、`sync/discovery.rs`、`merge.rs`、`codex.rs`/`omp.rs`、`session_maintenance/{classifier,state,recycle}.rs`、`tests/session_maintenance_{cli,concurrency}_tests.rs`、`sync/{pull,push}.rs`；跨设备场景用 `tests/two_devices/` 夹具（真实二进制、两台隔离设备、一个本地裸仓库），见 `scope_cli_tests.rs` 和 `cross_device_cli_tests.rs`。
- 调试命令：`RUST_LOG=debug ccs pull 2>&1 | grep "project_name\|MATCH"`、`RUST_LOG=trace ccs sync`、`cat file.jsonl | jq .`。
- 相关仓库：主仓库 `https://github.com/osen77/cc-session`，上游 `https://github.com/perfectra1n/claude-code-sync`。
