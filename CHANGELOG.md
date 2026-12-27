# 变更日志

本项目所有重要变更都会记录在此文件中。格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循 [Semantic Versioning](https://semver.org/lang/zh-CN/)。

## [0.0.1] - 2026-12-27

Initial tagged release. It records the current runtime through Phase 23 D-T2, including
declarative agents and sub-session orchestration, authenticated operation review and bounded
read-only reconciliation, the Supervisor, and the isolated-session run readiness gate.

## [Unreleased]

### Changed

- **配置文件统一为严格 YAML**（RFC 0269 §4b 实施期修订）。破坏性变更：操作者设置文件与
  `octog-supervisor run | anchor --config <file>` 都只接受 YAML；设置解析入口由 `*_from_toml`
  改为 `*_from_yaml`，Supervisor 配置改为 `supervisor:` 映射与可选 `probe:` 子映射。不提供 TOML
  兼容层；已有部署必须迁移文件内容。Supervisor 的 R1 依赖白名单仅增加与根包同一精确版本的
  `yaml_serde =0.10.7`，并由 `v72_supervisor_yaml_serde_allowed` /
  `v73_supervisor_unlisted_dep_denied` 固定边界。
- 仓库与产品统一更名为 **octog**（RFC 0293）。破坏性变更：根包 / 库 / 二进制 `nature` → `octog`，crate 与二进制
  `nature-supervisor` → `octog-supervisor`，门禁二进制 `nature-archcheck` → `octog-archcheck`，环境变量前缀
  `NATURE_` → `OCTOG_`，默认数据目录 `~/.nature/workspace` → `~/.octog/workspace`，
  `config/nature.example.env` → `config/octog.example.env`，Scoped Token 前缀 `nature_scoped_` → `octog_scoped_`，
  Prometheus 指标名前缀 `nature_` → `octog_`，`[workspace.metadata.nature]` → `[workspace.metadata.octog]`。
  同样改名的外部标识：MCP `_meta` 键 `io.nature/authToken` → `io.octog/authToken` 与 MCP 服务器实现名
  `nature-mcp` → `octog-mcp`、数据库与 lease 文件 `nature.db` / `nature.lock` → `octog.db` / `octog.lock`、
  留存审计游标的签名域、Skill 审计提交作者 `octog <octog@localhost>`、受管仓库内的 `.octog/`、Supervisor 默认
  重建命令 `-p octog`。
  不提供旧名兼容别名：已有部署需同步修改环境变量、路径与监控查询，旧前缀 Token 失效。更早的 CHANGELOG
  条目中的名称已随本次更名为当前名称，仅指代同一对象。

### Removed

- 删除根目录 `NOTICE` 与 README 中的上游归属声明；对应的只读参考快照与复用清单早已移除。
- 删除 `docs/PHASE0_REPORT.md`～`docs/PHASE17_REPORT.md` 阶段报告文件；各阶段验收证据（精确 SHA、
  PASS / FAIL / BLOCKED / NOT_RUN）记录在对应 GitHub Issue 的关闭评论中。
- 删除根目录 `ARCHITECTURE.md` 与 `IMPLEMENTATION_PLAN.md`；分层、门禁与阶段计划统一由
  `AGENTS.md` 与 `docs/PROJECT_SPEC.md` 承载，历史 CHANGELOG 条目中的文件名作为当时记录保留。
- 删除 Phase 9～17 的 9 份薄边界 RFC（`0100`、`0125`、`0126`、`0127`、`0128`、`0176`、`0185`、
  `0186`、`0205`，中英各一份）；这些边界已完整落在规格 §16 与源码中，保留的 RFC 索引同步收窄。

### Added

- **Phase 7：部署与发布准备**：新增服务生命周期配置、健康检查、优雅停机、指标/审计导出、
  配置样例、部署/回滚文档与 Phase 7 报告入口。
- Phase 7 收口报告记录最终 main 基线、CI 证据与 Windows 环境噪声边界。

### Fixed

- 架构门禁的 Phase 3～6 依赖清单补齐从 Phase 2 继承的 `getrandom`，并新增 Phase 3 语料。
- Chat Prompt 取消现在会传播到 Engine；Turn 已结束后调用方再取消不会调用 Engine `cancel()`，
  且 Session 活动状态保持到 Turn 返回。
- Background Track 调度器在停止时会等待已运行任务完成，不会中止这些任务。
- Engine Turn panic 时会同步释放 Session 活动标记，后续 Prompt 不再永久 `SessionBusy`。
- 取消排队中的 Task 会唤醒调度器并立即返回 `Cancelled`，同时修正批量启动时的资源占用判定。
- `BackgroundTrack` 克隆 drop 不再停止调度器，只有最后一个克隆停止后台循环。
- `run_until_idle` 改为协作语义：不中止运行中任务，等待其正常交付结果；shutdown 会协作传播取消并清理未启动任务。
- Background Track 普通空闲不再退出；`run_until_idle` 会等待已接受但尚未被调度器接收的提交，不会在排空前停止。
- 批量启动同时计入同批类别与资源占用；任务在启动前取消时不会遗留并发名额，被跳过的可运行任务会重新调度。
- Task Runner panic 会返回 `EngineUnavailable`，并释放类别名额、资源键与 Task ID；相同 Task 可在观察结果后重新提交。
- `ChatPrompt::wait` 在调用方取消与 Engine 结果同时就绪时优先返回 `Cancelled`；`result()` 的 Engine 结果语义不变。
- Background Track 运行表按执行实例清理，旧任务的 guard 不会删除观察结果后重新提交的同 ID 任务。
- Scheduler 收到 Stop 后立即关闭并排空提交通道；已接受的停止后提交返回 `Cancelled`，不会遗留 pending 或丢失结果。

### Added

- **Phase 3：双 Track 与调度**：新增 `runtime/chat_pool.rs`（同 Session 活动 Prompt 互斥）、
  `runtime/interactive_track.rs`（Chat 只读工具执行边界与 Task 派发）、`runtime/background_track.rs`
  （Express / Standard / Batch 三级队列、默认 6/3/1 并发上限、冲突跳过、防饥饿与取消）。

### Documentation

- 完成 Phase 3 文档收口：新增 `docs/PHASE3_REPORT.md`，同步 README（中英）、
  `IMPLEMENTATION_PLAN.md` 与 `docs/README.md`。

### Fixed

- Phase 2 复查修复：MCP 工具调用不再在权限允许后伪造成功结果，而是明确返回生产
  ToolExecutor 尚未配置；身份校验改用 Token 自身绑定的 Task / Track，不再信任客户端
  `taskId`，且无效 Token 对已注册与未注册工具返回一致错误，避免枚举注册状态；
  `McpServerHandle::shutdown` 会同时等待 accept 循环与连接任务退出。

### Documentation

- 完成 Phase 2 文档收口：新增 `docs/PHASE2_REPORT.md`，同步 README（中英）、
  `IMPLEMENTATION_PLAN.md` 与 `docs/README.md`；修正 Scoped Token 未绑定 `session_id` 的
  文档表述。

### Added

- **Phase 2：MCP 与权限**：`InternalToolSpec` 注册表、进程内 Scoped Token 生命周期、官方
  `rmcp` 本地 MCP Server、暴露 / 执行双重授权与 fail-closed 权限边界；工具执行仍等待
  后续阶段接入生产 ToolExecutor。

### Documentation

- 完成 Phase 1 文档收口：新增 `docs/PHASE1_REPORT.md`（后已移除），记录双引擎、
  取消传播、验收矩阵、CI/本地验证证据与真实 Engine / 模型供应商 `NOT_RUN` 边界；同步更新
  README（中英）、`AGENTS.md`、`CONTRIBUTING.md`、`IMPLEMENTATION_PLAN.md` 与 `docs/README.md`。
- 修正 LLM Engine id 文档语义：配置模型供应商后按 `<kind>:<dialect>:<name>` 注册（例如
  `llm:openai:chat`），同步规格与 RFC 0012 中英文。

### Added

- [RFC 0012](docs/rfcs/0012-dual-engine.md)：Phase 1 双引擎设计提案（中英双份），定义 Engine id 与
  注册表、绑定不可变与 fallback 语义、ACP 子进程隔离与终止顺序、`call_mcp_tool` 归一化、
  `ToolExecutor` 扩展点与 `reasoning_effort` 能力表。


- **Phase 1：ModelProviderEngine**（RFC 0012 §5）：
  - 新增 `adapters/engines/llm/`：`POST {base_url}/chat/completions`，`stream: true`，按行解析 SSE
    （`data:` 前缀、`[DONE]` 结束，跨 chunk 的半行不会提前解析）；`delta.content` → `TextDelta`，
    配置了 `reasoning_field` 时该字段 → `ThoughtDelta`，未配置则完全不解析。
  - 工具调用循环：每轮先查取消令牌，`tool_calls` 按 `index` 聚合碎片，执行后以 `role=tool`
    回填再请求；`max_steps`（默认 8）用尽返回新增的 `AgentError::ToolLoopExceeded { steps }`——
    超限是失败，不返回半成品结果。工具被拒或执行器缺失时结束该轮，不把拒绝当作重试机会。
  - 新增 `ToolExecutor` Port 与 `ToolCallRequest` / `ToolCallOutcome` / `ToolError`：参数以 JSON
    **字符串**承载，Port 签名上不出现无约束的 `Value`。Phase 1 的实现只在测试里（脚本化工具集），
    生产装配随 Phase 2 的 MCP 接入。
  - `reasoning_effort` 能力协商按 `(供应商, 模型族)` 白名单查表：`openai` 的 o 系列（`o` + 数字）
    与 `gpt-5*` 支持，`openai-compatible` 仅在显式声明时支持；不支持时请求体里**完全不出现**该字段，
    `set_effort` 仍返回 `Ok(())` 并记 debug 日志。
  - `capability` / `config` / `stream` 三个子模块与 `ModelProviderEngine`、`LlmSession`：超时、
    HTTP 错误（带供应商 `error.message`，上限 300 字符）、凭据只从环境变量名读取、从不记录。
  - 引入 `reqwest`（`rustls-tls` / `json` / `stream`，无 OpenSSL）；`serde_json` 由 dev-dependency
    提升为正式依赖。
  - `bootstrap/config.rs`：新增 `LlmSettings`（纯值，不含适配器类型）与
    `OCTOG_LLM_BASE_URL` / `OCTOG_LLM_MODEL` / `OCTOG_LLM_API_KEY_ENV` / `OCTOG_LLM_PROVIDER`；
    端点与模型必须成对出现，缺一在加载期报错；未配置则注册表里没有 LLM Engine。
  - `bootstrap/composition_root.rs`：配置了供应商时注册 `llm:openai` 或 `llm:openai-compatible`，
    并在此完成 `LlmSettings` → `LlmEngineConfig` 的映射（`config.rs` 不许命名适配器，门禁已强制）。
  - 测试：`tests/llm_tool_loop.rs`（工具轮次与回填、步数超限、拒绝即终止、无执行器、非法 wrapper 名、
    HTTP 错误、静默供应商超时）、`tests/llm_effort.rs`（含/不含 `reasoning_effort` 的请求体与白名单）、
    `tests/common/mod.rs`（本地回环的脚本化 SSE 端点，不依赖真实 API Key）。

- **Phase 1：ACP Engine**（RFC 0012 §4）：
  - 新增 `adapters/engines/acp/`：子进程由本项目启动（`env_clear()` + 显式白名单），只放开
    `PATH` / `LANG` / `LC_ALL` / `TERM`，`HOME`、`XDG_*`、`TMPDIR` 全部重定向到
    `${data_dir}/agents/<name>/`；stdin/stdout 交给 SDK 的 `ByteStreams`，不用 SDK 的
    `AcpAgent`——它只会 `envs(...)` 追加而不清空，且没有 `current_dir`，会把宿主环境与用户档案
    带进本该隔离的 agent。
  - `preset`：`acp:claude-code`（`@agentclientprotocol/claude-agent-acp@0.117.1`）与
    `acp:codex`（`@agentclientprotocol/codex-acp@2.14.1`），经 `npx -y` 启动并钉到确切版本。
    旧名 `@zed-industries/claude-code-acp` 已弃用，不再使用。
  - 失败可诊断：子进程秒退时错误里带退出状态与 stderr 字节数（`[withheld: N bytes]`），不含 stderr
    文本——stderr 来自不可信进程，只统计字节数、不保留文本，因此没有文本上限与截断标记；握手/`session/new`
    超时报 `AgentError::Timeout` 而不是挂起，超时前若 agent 写过 stderr，日志同样只记录字节数；SDK 在
    连接闭包执行前就失败时，由驱动任务补齐同样的退出状态 + 字节数，不退回通用的「连接已关闭」。
  - 回收：stdin EOF → `SIGTERM` → `SIGKILL`，每级有时限，且针对整个进程组（`rustix`，避免 `unsafe`），
    `close()` 后不留孙进程。
  - 工具名先归一化再判权限（`mcp__server__tool` 展开、段内 `__` 拒绝），无法归一化的名字直接
    `HardDeny`，不询问权限处理器；权限选项只按 `PermissionOptionKind` 选，不看 name/id。
  - `kernel/tool_name.rs`（归一化规则）、`kernel/permission.rs`（`DenyAllTools`）：Phase 1 尚无审批流，
    权限策略取 fail-closed——agent 能跑、首个工具调用被拒且原因写明缺少策略。
  - `bootstrap/composition_root.rs`：登记上述两个 ACP Engine；登记只构造配置，不启动任何进程。
  - 根 `Cargo.toml` 的 `[workspace.metadata.octog] phase` 由 `0` 改为 `1`（引入
    `agent-client-protocol`）。
  - 测试：`tests/acp_process.rs`（真子进程：秒退带 stderr/退出码、静默超时、环境隔离、相对 workdir
    拒绝、health_check、缺失环境变量）、`tests/tool_name.rs`，以及 `process.rs` 的终止升级单测。
- **Phase 1：Engine 注册表与路由器**（RFC 0012）：
  - `adapters/engines/registry.rs`：按 id 注册与查找，重复注册返回 `EngineError::DuplicateId`，
    形态不合 `<acp|llm>:<name>` 的 id 在注册时即被拒绝（`EngineError::InvalidId`）。
  - `adapters/engines/router.rs`：按 Track 选择 Engine 并创建 Session；返回 Engine 自己的
    `AgentSession` 而不包装，因此「已创建 Session 中途换 Engine」在类型层面无法表达；fallback 只在
    显式配置的 Track 上、只在创建路径上发生，`DomainEvent::EngineFallback` + WARN 记录，且替换失败
    不掩盖原始失败。
  - `kernel/routing.rs`：`EngineRouting`（每 Track 的 Engine id）与 `FallbackPolicy`（每 Track 的
    可选替代，`None` 即关闭）。
  - `bootstrap/composition_root.rs`：唯一装配点；ACP 适配器落地后在此登记两个 ACP preset，
    LLM 适配器落地时同样在此登记。
  - `contracts/`：新增 `EngineKind`、`EngineBinding`、`DomainEvent::EngineFallback`、
    `EngineError::{DuplicateId, InvalidId}`、`AgentError::Engine`。
  - 配置：`OCTOG_ENGINE_CHAT` / `OCTOG_ENGINE_TASK` / `OCTOG_ENGINE_FALLBACK_CHAT` /
    `OCTOG_ENGINE_FALLBACK_TASK`，默认 `llm:openai` 与 `acp:claude-code`，非法 id 在加载期报错。
  - 测试：`tests/engine_catalog.rs`、`tests/engine_router.rs`，`tests/config.rs` 补引擎路由用例。

- **Phase 0 交付**：Cargo Workspace（`members = ["crates/octog-core", "tools/archcheck"]`、
  `exclude = ["reference"]`）、`crates/octog-core` 骨架与 `workspace/.gitkeep`。
- 契约层 `contracts/`：`AgentEvent`（强类型、内部标签序列化）、`DomainEvent`、
  `Track` / `EffortTier` / `TaskStatus` / `TaskId` 等模型、权限契约、7 个分层错误，
  以及 `ExecutionEnginePort` / `AgentSession` / `PermissionHandler` 三个 Ports。
- `domain/task_fsm.rs`：按规格 §8.2 实现状态机（当时记录为 15 条合法迁移，其中
  `WaitingApproval -> Running` 后经 §8.1 校正为非法并移除，见本版 `Fixed`），非法迁移返回
  `TaskError::IllegalTransition` 且不改状态。
- `kernel/effort_router.rs`：轨道 + 复杂度 + 显式指令 + 策略上限的路由，输出带原因的档位；
  配套 Mock Engine 验证 `set_effort` 降级语义（不支持时返回 `Ok(())`、不中断会话）。
- `bootstrap/config.rs`：数据目录解析（`OCTOG_DATA_DIR` → `~/.octog/workspace`）与
  `${data_dir}/octog.db` 路径；测试用 `TempDir`，不碰用户默认目录。
- `tools/archcheck`（二进制 `octog-archcheck`）：分层依赖方向、`contracts/` 纯度、存储驱动位置、
  Phase 0 依赖范围与 workspace `exclude` 五项检查。
- `ARCHITECTURE.md`、`IMPLEMENTATION_PLAN.md`。
- 集成测试 5 个文件：`task_fsm`、`effort_router`、`mock_engine_set_effort`、`agent_event`、`config`。
- 引入项目规格 [docs/PROJECT_SPEC.md](docs/PROJECT_SPEC.md)：18 节中文规格，定义双引擎、双 Track、Task 状态机、确定性资源锁、审批与安全恢复、SQLite 事件账本 / Outbox / Operations 副作用账本、崩溃对账与 Phase 0～6 交付计划。
- 引入 [docs/MIGRATION.md](docs/MIGRATION.md)：快照来源、提交、排除项、许可处理与复核方式。
- 重写 [AGENTS.md](AGENTS.md) 为 octog 的协作与执行规则：规格单一事实源、六边形依赖方向、Ports 纯度、原子事务、副作用账本、Phase 0 禁止项、`reference/` 只读规则与验收命令。`CLAUDE.md` 仍只导入该文件。
- 建立 `.github/`：`ci.yml`（fmt / clippy / test / 架构门禁，workspace、门禁脚本或 sqlx 元数据缺失时直接失败，不跳过）、`CODEOWNERS`、issue / PR 模板、`dependabot.yml`、`workflows/AGENTS.md`。
- 新增 `.gitattributes`：仓库文本统一 LF，`reference/**` 标记为非文本以保证快照逐字节保真。
- 引入 [docs/rfcs/](docs/rfcs/README.md)：重大设计提案的流程与模板。
- 新增 `docs/PHASE0_REPORT.md`（后已移除）：按规格 §18.4 的 Phase 0 交付报告（交付物、落位、
  工具链、核心接口、状态机表、EffortRouter 规则、`set_effort` 降级、依赖与边界、验收结果、未实现项）。
- 新增英文版 README（现 [README.md](README.md)，中文版见 [README.zh-CN.md](README.zh-CN.md)），两版顶部带语言切换链接。
- RFC 改为中英双语：[docs/rfcs/README.en.md](docs/rfcs/README.en.md) 与 [docs/rfcs/0000_example.en.md](docs/rfcs/0000_example.en.md)，流程文档新增「语言要求」一节。

### Changed

- **Interactive Track 的默认引擎跟随供应商方言**：配置 `OCTOG_LLM_PROVIDER=openai-compatible` 时注册的是
  `llm:openai-compatible`，而路由默认值仍是 `llm:openai`，于是配置齐全的 Interactive Track 每次创建
  Session 都报 "not found"。现在未显式配置 Chat 引擎时，默认值取该方言对应的 id；显式配置的 id
  一律不改写（错的显式配置必须可见地失败）。映射集中在 `kernel::routing::llm_engine_id`，由配置
  加载与装配共用，避免默认值与被注册的 id 各写一份而漂移。
- 规格新增 §8.4「Task / Attempt / Session / Operation 的生命周期分离」：Task 是「要完成的工作」，
  Attempt 是「一次实际执行」，Session 是「一次对话上下文」，Operation 是「一次外部副作用」。四者
  生命周期不同，不能用一个标识把长期任务与单次执行混在一起。Phase 3 落地 `attempts` 与 Attempt
  生命周期，Phase 4 与审批、账本对齐；**当前代码尚未实现**，本节是 Phase 3 起的约束。
- 架构门禁的依赖允许清单改为**按阶段**判定：当前阶段由根 `Cargo.toml` 的
  `[workspace.metadata.octog] phase` 声明（缺键等同 Phase 0），`PHASE_SCOPES` 按 Phase 0～6 给出
  累积依赖与 dev-dependency 清单；非整数或 §16 未定义的阶段直接 `exit 1`。此前清单是硬编码的
  Phase 0，引入下一阶段依赖只能二选一：卡住，或把清单一次性放宽到所有阶段。回归语料升至 33 组
  （新增 `v28_phase1_allowlist`、`v29_phase1_denied`、`v30_phase_undefined`、
  `v31_phase_not_integer`），成功摘要按当前阶段输出。
- 架构门禁的依赖解析覆盖全部四类依赖表：除 `[dependencies]` / `[dev-dependencies]` 外，
  `[build-dependencies]` 与 `[target.<spec>…]` 下的三类表同样纳入阶段判定，条件表的诊断会标注
  target；`[workspace.dependencies]` 明确不计入（根上声明版本不构成产品 crate 的依赖）。
  此前 `crates/octog-core` 的 `[target.'cfg(unix)'.dependencies] rustix` 从未被检查，architecture
  job 显示通过，而该依赖已经编译进产品。回归语料升至 37 组（新增 `v32_target_dep_denied`、
  `v33_target_dev_dep_denied`、`v34_build_dep_denied`、`v35_phase_undeclared`）。
- 架构门禁补齐 crate 别名归一：`use crate as k;`、`extern crate self as k;`、`use crate::{self as k}`、
  `pub use crate as k;` 之后，`k::adapters::…` 与 `crate::adapters::…` 同等判定，`k::*` 按所有已注册层
  展开；指向 `self` / `super` 的别名按书写处的模块解析，`::` 之后的同名词仍按路径段处理。此前别名会
  静默解析为空，是比普通写法更省事的绕过方式；回归语料增至 29 组（新增 `v27_crate_alias`）。
- 架构门禁补齐 `self::` 与根 glob 判定：`self::…` 按书写处模块解析，宏 token tree 内仍因
  展开点未定不判定；`crate::*` / `self::*` / `super::*` 及 `{*}` 分组形式不再被静默跳过，
  根 glob 按所有已注册产品层展开。回归语料增至 28 组（新增 `v25_self_path`、`v26_root_glob`）。
- 修正文档中“`tools/archcheck` 只扫描 `crates/octog-core/src`”的过期描述，并同步
  `reference/README.md`、`docs/MIGRATION.md` 与 `tools/archcheck/FIXTURES.md` 的语料来源。
- 架构门禁展开花括号分组路径：`crate::{adapters::storage}`、嵌套分组与分组内的 `super` 链
  现在等同于逐条平铺写法，分组中每一项都会被判定，同一根下重复的目标层只报一次；回归语料
  增至 26 组（新增 `v24_brace_group`）。此前分组路径被静默跳过，可绕过 §3.2 依赖方向。
- 修正过期文档：`docs/MIGRATION.md` 不再声称 CI 在 workspace 出现前自动跳过构建检查，
  `reference/README.md` 的 workspace `members` 示例补齐 `tools/archcheck`。
- 架构门禁改为按产品 crate 判定范围：扫描 `crates/` 下每个声明了 `Cargo.toml` 的目录（不再
  硬编码 `crates/octog-core`），新增产品 crate 无需修改门禁即自动纳入，缺 `src/` 的 crate
  目录直接失败；路径段中的 raw identifier 先归一再判定（`crate::r#adapters` 等同
  `crate::adapters`）。语料扩到 21 组（新增 `v18_raw_identifier`、`v19_second_crate`）。
- 架构门禁的 `super` 解析改为**按书写位置**：内联 `mod name { … }` 块算作一级，块内的
  `super` 从块出发计数，而不是从文件路径出发。影响是双向的：① 去掉假阳性——块内的
  `super::super::adapters`（实际是 `crate::domain::adapters`，即自身层级）原被误报成
  `crate::adapters`；② **新增检出**——`src/lib.rs` / `src/main.rs` 的模块路径为空，旧实现里
  任何 `super` 链都因 `pops > module.len()` 被跳过，crate 根文件里的反向依赖从来不会被报出，
  现在会。同时：宏 token tree 里的 `mod` 不再按定义处当成模块，宏体内的 `super` 因展开点未定
  不做判定（`crate::` 路径仍判定）；模块名按 Unicode 标识符读取（`mod λόγος` 与 `mod nested`
  同等）。语料扩到 25 组（新增 `v20_inline_mod_super`、`v21_crate_root_inline_mod`、
  `v22_macro_mod_def_site`、`v23_unicode_mod_name`），单测新增 8 条。链长足以触顶的 `super`
  在两种解析下都会命中，因为链中每个 `super` 也各自作为链头解析。
- `AGENTS.md` 的语言自查命令补 `close ARGV if eof`：`perl` 的 `$.` 在多个文件间不归零，
  缺这一步时第二个文件起报的是累积行号。
- CI 的 sqlx 离线元数据检测现在也识别 `[dependencies.sqlx]` 表头声明；步骤内加入三种合法
  TOML 写法与注释行的回归断言，避免 Phase 4 漏提交 `.sqlx/` 时被静默跳过。
  `IMPLEMENTATION_PLAN.md` 与 `.gitattributes` 中的验收命令同步为规格 §18.3 的完整形式。
- 架构门禁改为按代码判定：`tools/archcheck` 现在从剥离注释与字面量后的整份源码读取分层引用，
  表达式里的 `crate::adapters::…`、`super` 链与 `use` 语句同等对待；
  `bootstrap/` 只有 `composition_root.rs` 可以引用 `adapters/`（§3.2 第 6 条落到文件粒度）；
  `contracts/` 的外部 crate 白名单同时检查 `use` 与内联路径。
- 修正字面量与注释扫描：注释、字符串、字符与 `r##"…"##` 原始字符串单遍扫描，解决原实现中
  「字符串里的 `//` 吞掉同一行后续代码」与「多 `#` 原始字符串只剥离到第一个引号」两个假阴性；
  块注释按 Rust 语义嵌套。语料扩到 19 组（新增内联路径、`super` 逃逸、装配点、内联依赖、
  原始字符串、嵌套注释 6 组）并逐条记录「改坏哪条检查会让哪个用例失败」。
- CI 门禁改为 fail-closed：workspace、架构门禁或 sqlx 元数据缺失时直接失败，不再跳过；
  clippy / test / archcheck 验收命令加 `--locked`，并补充 `push`、超时与工具链缓存键；
  同步修正 `CODEOWNERS` 与代码文档中已过期的架构门禁引用。
- 启用 `.github/dependabot.yml` 的 `cargo` 更新块：Phase 0 已交付 `Cargo.toml`，依赖更新
  应当以 PR 形式进入仓库。
- `default_data_dir` 在 Windows 优先使用 `USERPROFILE`，并拒绝非绝对路径的 home 变量
  （Git Bash 的 `HOME=/c/Users/<name>` 会让数据目录落到当前盘）；新增 `default_data_dir_from`
  以便注入环境测试，`ConfigError` 增加 `RelativeHome`。
- `AGENTS.md` 的语言自查命令改用 `perl`（POSIX / macOS / Git Bash 通用），不再依赖
  GNU `grep -P`。
- 架构门禁由 Python 迁到 Rust：新增 `tools/archcheck`（二进制 `octog-archcheck`，依赖 `regex`、`toml`，仅工具 crate），以 19 组语料 + 负控测试锁定判定行为；删除 `scripts/check_architecture.py`，§18.3 验收命令改为 `cargo run --locked --quiet -p octog-archcheck`，CI 架构 job 不再需要 Python 解释器。规格 §3.1 目录树、§16 依赖范围（工具 crate 不占产品清单）、§18.2 交付物同步更新，语料来源见 `tools/archcheck/FIXTURES.md`。
- 代码语言统一为英文：`crates/` 的注释、文档注释、日志与断言消息，`scripts/check_architecture.py` 的说明与告警，以及 `Cargo.toml`、`rust-toolchain.toml`、`.gitattributes`、CI 与 issue 模板中的中文文本全部改为英文。语言规则写入 [AGENTS.md](AGENTS.md)「语言规则」。
- 存储驱动定为 **`sqlx 0.9`**（`sqlite-bundled`），写事务统一 `BEGIN IMMEDIATE`；规格 §11.1 给出连接配置、迁移与 `SQLX_OFFLINE` 要求。
- `PROJECT_SPEC.md` 移入 `docs/`，规格 §3.1 目录树同步更新。
- 根许可证落款改为 `octog Authors`；`NOTICE` 记录快照归属与移植清单。
- 根级与 `.github` 的 CRLF 文件统一为 LF（`LICENSE`、`CODE_OF_CONDUCT.md`、`CLAUDE.md`、`.github/dependabot.yml`）；快照 `reference/` 保持原样。

### Fixed

- **Session 只允许一个活动 Prompt，取消只作用于当前 Turn**（规格 §7.2、§4.3）：
  - `LlmSession::prompt()` 没有互斥。两个并发 Prompt 各自记录回滚检查点，一个失败后
    `rollback_to()` 会把另一个已写入的消息一起截掉——调用方被告知「这一轮失败了」，历史却被
    第三方改写。现在 Session 持有单个 Turn 槽位，第二个 Prompt 立即返回 `SessionBusy`（规格
    §7.2 指定名），不排队、不隐式串行化；槽位由 RAII 守卫释放，提前返回也不会泄漏。
  - 取消令牌原本挂在 Session 上，`cancel()` 之后**该 Session 的每个后续 Prompt 都立即返回
    `Cancelled`**。令牌现在归当前 Turn 所有：`cancel()` 只停正在跑的那一轮，下一轮拿到全新令牌；
    `close()` 同时标记关闭并取消在跑的 Turn，不再向无人读取的通道继续推事件。
  - `AgentSession::prompt` / `cancel` 的 Port 文档写明这两条契约（§7.2 与 §4.3），此前只在规格
    里，Port 上没有。
- **ACP `close()` 的关闭预算覆盖整段流程**（规格 §5.2）：
  - 原实现先无界等待驱动的 close 回执，之后才启动 `shutdown_grace * 3` 的计时。驱动若卡在向
    已停止读取的子进程写 stdin，回执永远不来，`close()` 就永久阻塞——而它对外宣称的宽限期从未
    生效。现在整段关闭共用一个 deadline，投递、回执、进程树回收三步都受它约束，超时只记警告。
  - 同一 Session 上的第二个 Prompt 改用 `AgentError::SessionBusy`（规格 §7.2 指定的错误名），
    不再借用 `Protocol` 表达「已有回合在跑」。
- **ACP 桥接包固定到确切版本**：`npx -y <name>` 会在每次启动时解析 `latest`，同一个 `octog`
  二进制可能在不同时间面对不同版本的 ACP 方言。两个 preset 现在钉到 `@0.117.1` 与 `@2.14.1`
  （与 `agent-client-protocol` 5.9.0 一并对齐），并有单元测试防止再次退化为浮动标签。

- **ACP Engine 的三条安全边界**（规格 §5.2、§5.3），都属于「看起来在工作、实际没有生效」的路径：
  - `allow` 选项选择会把 `AllowOnce` 回退成 `AllowAlways`：agent 不提供一次性选项时，一次授权被
    扩成长期授权。现在审批只接受 `AllowOnce`，拿不到就拒绝，绝不扩大授权范围；拒绝则优先
    `RejectOnce`，不让一次拒绝变成长期策略。
  - 权限请求先按 `tool_call_id` 取缓存工具名，且与请求自身的工具名从未比对。`tool_call_id` 由
    agent 指定，缓存名因此可以借给另一次调用。现在以请求自身的结构化输入为准，两者不一致即硬
    拒绝；只有请求未给出名称时才回退到缓存。
  - `Cancel` / `Close` 在 Prompt 执行期间完全不生效：命令循环被 `run_prompt` 占住，取消通知只能
    排在队尾。现在用 `select!` 让命令与回合并发推进，取消直达 agent；关闭立即返回并回收进程；
    同一 Session 上的第二个 Prompt 直接报错而不是排队。
- **Windows 下的 ACP 子进程隔离与回收**（规格 §5.2）：
  - 只设 `HOME` 不足以隔离 Node CLI 的用户配置，现补 `USERPROFILE`、`APPDATA`、`LOCALAPPDATA`、
    `TEMP`、`TMP`，并预先创建对应目录：变量指向不存在的目录时，agent 会自己挑一个能写的位置，
    隔离就静默失效。
  - 只有 `start_kill()` 会留下孙进程：`npx -> node` 的 `node` 继续持有管道，传输层永远等不到
    EOF。现在 Windows 用 `taskkill /PID <pid> /T /F` 回收整棵树。本 crate 禁止 unsafe，而创建
    Job Object 的 API 全部是 unsafe，这是安全 Rust 下的等价机制。
  - 可执行文件解析只试 `dir.join("npx")`，而 Windows 上 npm 装的是 `npx.cmd`：`health_check` 会把
    装好的 agent 报告成缺失，spawn 同样失败。现在按 `PATHEXT` 试扩展名，并把解析结果用于实际
    启动，于是健康检查与启动判定同一个事实。
  - 新增回归用例：`terminate_reclaims_grandchildren_that_hold_the_pipes`（以管道能否 EOF 判定整棵
    树是否回收）、`a_windows_cmd_file_is_found_for_a_bare_name`、子进程环境指向隔离 profile 的断言。
- **Task 状态机移除非法边 `WaitingApproval -> Running`**：规格 §8.1 规定审批通过后只能回到
  `Queued`，由 Scheduler 重新抢锁并重新校验（§10.3、§17.4 同口径），但 `LEGAL_TRANSITIONS`
  一直带着这条边，等于允许 Approval Handler 直接启动 Task。现已删除，合法边由 15 条收敛为 14 条，
  `is_allowed` 与测试表同步；新增回归测试 `tests/task_fsm.rs::waiting_approval_cannot_jump_to_running`。
- **文档与规格对齐**（`docs/PROJECT_SPEC.md` 为唯一需求事实源）：`ARCHITECTURE.md` 的状态机表、
  门禁描述（二进制而非脚本、当前阶段依赖清单）与配置章节；`AGENTS.md` 的根目录清单、
  「`docs/` 是文档默认位置」表述、取消传播的阶段边界、Phase 1 依赖允许范围；`docs/README.md`
  的阅读顺序补入入口三件套；`CONTRIBUTING.md` 的当前阶段表述；`docs/PHASE0_REPORT.md`
  的状态机边数更正与取消机制阶段。

- ModelProviderEngine 的 Turn 语义补全（RFC 0012 §5.1、§5.5），四条都属于「调用方看着成功、
  实际已经出错」的路径：
  - **跨 chunk UTF-8**：SSE 解码改为按字节缓冲，只在行结束时解码；此前每个 chunk 独立
    `from_utf8_lossy`，一个三字节字符被切断会在两侧各留一个 U+FFFD，而 JSON 解析无法修复。
  - **取消传播**：`CancellationToken` 参与初始请求、流读取与工具执行的等待（`tokio::select!`，
    为此 `tokio` 开启 `macros` feature）。此前只在 chunk 之间轮询，供应商中途停止发送数据时
    `cancel()` 要等到请求超时才返回 `Timeout` 而不是 `Cancelled`。
  - **失败 Turn 回滚**：失败的 prompt 不再把 user 消息留在历史里；此前失败留下的 user 消息
    （以及缺配对的 assistant `tool_calls`）会进入下一次请求体，使后续请求无效。
  - **截断判定**：`finish_reason=length` 与 `content_filter` 返回 `AgentError::Protocol` 并说明原因；
    此前两者与 `stop` 一样被当作正常完成，调用方拿到截断答案却无法察觉。
  - 测试：新增 `tests/llm_turn_semantics.rs`（五个用例，每个都做过回退负控），`stream.rs` 增加
    跨 chunk 多字节字符、非法 UTF-8、`finish_reason` 保真三组单元测试。

### Removed

- 移除从上游迁入的 `Cargo.toml` / `Cargo.lock`：前者指向不存在的上游 crate 成员，后者锁定 `rusqlite` 等与本项目技术决策冲突的依赖。两者由 Phase 0 按规格 §3.1 重新创建。

### Notes

- Phase 0 与 Phase 1 已交付，Phase 2 待开工：契约层、Task FSM、EffortRouter、架构门禁、双引擎、
  统一装配点与取消机制已交付。持久化（SQLite）、调度器、资源锁、审批与恢复尚未实现，属于
  Phase 3～4。阶段进度见 `IMPLEMENTATION_PLAN.md`（后已移除），需求与验收口径见
  [docs/PROJECT_SPEC.md](docs/PROJECT_SPEC.md)，Phase 1 收口证据见
  `docs/PHASE1_REPORT.md`（后已移除）。
