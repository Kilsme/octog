# octog — Native Rust Personal Agent Runtime

## 1. 项目目标

`octog` 是一个 Rust 原生的 Personal Agent Runtime，负责 Agent 执行过程中的调度、权限、安全、资源管理、审批、状态持久化和崩溃恢复。

`octog` 不只是模型 SDK，也不是某一个 Coding Agent 的包装器。具体 Agent 能力通过可插拔 Engine 提供，Runtime 管理执行生命周期和安全边界。

核心能力：

- ACP Engine 与 ModelProviderEngine 双引擎。
- Interactive Track 与 Background Track 双执行轨道。
- MCP 工具接入和统一权限拦截。
- 确定性资源锁和原子批量获取。
- Human-in-the-loop 审批与安全恢复。
- SQLite 事件账本、Outbox 和副作用操作账本。
- Task 生命周期管理、取消和崩溃恢复。
- Context、Memory 和 Worktree。
- 生产装配完整性：规格声明为可运行的能力必须从唯一 Composition Root 接入服务生命周期，并有端到端可达性证据。
- 可选的 Zero-Cost 外部信号感知、安静优先主动触达与受控能力进化；这些能力在 Phase 19～22 分阶段实现，默认关闭且不得绕过既有权限、审批和副作用账本。
- 可选的声明式多 Agent 与子会话编排（Phase 23）：目录级 YAML 声明一个 Agent，每个子 agent 是带父子谱系的持久化子 Task；派发与工具调用必须经过既有权限、审批、一次性票据与副作用账本，崩溃后不自动重放（RFC 0006）。

设计原则：

1. Rust Stable，采用 Rust 原生架构。
2. Hexagonal Architecture，核心领域不依赖具体基础设施。
3. ACP/MCP 优先使用官方 Rust SDK，不重复实现协议。
4. 安全约束必须落实为接口、状态机、事务和测试。
5. 外部副作用结果不确定时，禁止自动重放。
6. Phase 0～4 构成第一个 MVP。
7. Phase 0～6 构成第二版完整运行时；Phase 7 聚焦部署、观测与端到端发布准备。
8. Phase 8 完成 Operation Ledger 人工核验与不确定副作用的 fail-closed 收口。
9. Phase 9 为 Operation Review 定义可信宿主接入契约；认证、授权与身份脱敏由宿主拥有，运行时不新增身份存储或权限模型。
10. Phase 10 为已核验 Operation 定义宿主拥有的保留与清除契约；脱敏审查身份、脱敏证据引用、核验结论与核验时间是必须保留的最小审计记录。
11. Phase 11 为 Phase 10 的宿主清除执行定义结果边界；宿主继续拥有目标选择、不可逆删除和失败证据，运行时不自动重试或改写人工核验事实。
12. Phase 0～23 必须按顺序实施，前一阶段验收通过后才能进入下一阶段。
13. Phase 0～17 是已完成的历史交付基线；后续阶段不得通过重写旧阶段定义来掩盖装配或验证缺口。
14. “契约存在”“库级实现”“生产装配”“真实外部验证”是四种不同状态，文档与阶段验收记录必须分别声明，不得把专项测试通过表述为主服务可达或生产可用。
15. 主动性默认静默，自我进化默认禁止修改核心源码；任何新能力都必须先经过确定性门控，再进入既有 Permission、Approval、Operation Ledger 和人工核验边界。

## 2. 总体架构

### 2.1 逻辑架构

```text
                         User / Client
                               |
                      Chat Interface / API
                               |
                       +---------------+
                       |   Interactive Track   |
                       |               |
                       | ChatSession   |
                       | EffortRouter  |
                       | Task Dispatch |
                       +-------+-------+
                               |
                               v
                       +---------------+
                       |   Background Track   |
                       |               |
                       | Task Scheduler|
                       | Resource Locks|
                       | Approval Gate |
                       | Recovery      |
                       +-------+-------+
                               |
                               v
                       +---------------+
                       | Agent Runtime |
                       |               |
                       | Engine Router |
                       | Permission    |
                       | Tool Registry |
                       | Event Handling|
                       +-------+-------+
                               |
                 +-------------+-------------+
                 |                           |
                 v                           v
          +-------------+             +-------------+
          |  ACP Engine |             |  LLM Engine |
          |             |             |             |
          | Codex       |             | OpenAI API  |
          | Claude Code |             | Tool Loop   |
          | Gemini CLI  |             |             |
          +------+------+             +------+------+
                 |                           |
                 +-------------+-------------+
                               |
                         MCP Tool Layer
                               |
                 +-------------+-------------+
                 |                           |
                 v                           v
          Internal Tools               External MCP
                 |                           |
                 +-------------+-------------+
                               |
                      Permission Interceptor
                               |
                 +-------------+-------------+
                 |                           |
                 v                           v
          Resource Manager             Worktree Port
                 |                           |
                 +-------------+-------------+
                               |
                         Persistence
                               |
             +-----------------+------------------+
             |                 |                  |
             v                 v                  v
          SQLite            Event Ledger       Outbox
```

Phase 18～23 在上述执行主链之外增加三条受控链路，但不改变既有依赖方向：

```text
External Sources -> Signal Watcher -> Signal Ledger -> Notification Policy -> Notice Outbox -> Delivery Adapters
                                           |
                                           +-> Inbox / Deferred Queue

Evolution Request -> Tier Classifier -> Skill Tier / Tool Tier / Core Tier
                                              |          |
                                              |          +-> Worktree + Approval + Operation Ledger
                                              +-> Restricted Process

Process Supervisor -> boot identity health check -> one bounded rollback decision -> stop or stable service

Agent directory (YAML) -> AgentSpec -> Orchestrator -> child Tasks (lineage, own worktree) -> Inbox -> parent wake-up
```

约束：

- Signal Watcher、Notification Policy 和 Evolution 分类只做确定性本地计算，不得为常驻轮询调用模型。
- Notice Delivery 与任何进化执行都是外部副作用，必须复用 Operations Ledger；崩溃后无法确认结果时进入 `Unknown`，禁止自动重放。
- Skill/Tool/Core 是能力变更等级，不替代 §14.1 的 Worktree/受限子进程隔离等级。
- 子 Task 派发、`sys_*` 编排工具与外部 MCP 工具都是外部副作用，必须先经过 `PermissionHandler` 与 Operations Ledger；Agent 声明中任何关闭审批或沙箱的键在校验期拒绝（RFC 0006）。
- Process Supervisor 与 Task Watchdog 是两个不同组件：前者监督服务进程启动与版本回退，后者只处理 Task 超时状态迁移。
- 所有新增生产组件仍只能在 `bootstrap/composition_root.rs` 装配；“模块存在但主服务不可达”不得计为阶段交付完成。

### 2.2 双引擎

**ACP Engine**

通过官方 `agent-client-protocol` Rust SDK 接入外部 Agent CLI，例如 Codex、Claude Code、Gemini CLI。

负责：

- ACP 子进程启动和生命周期管理。
- ACP 握手、Session 创建和 Prompt 转发。
- ACP 事件转换为统一 `AgentEvent`。
- Tool Call 归一化和权限请求转换。
- Cancellation、超时和进程退出处理。

**ModelProviderEngine**

通过 OpenAI-compatible API 接入模型服务。

负责：

- Model API 请求与流式响应。
- Tool Calling Loop。
- Tool Registry 查询。
- Permission Handler 调用。
- 最大循环次数、超时和 Cancellation。
- 模型供应商特有参数适配。

**EngineSelector**

在 Session 创建时根据 Track 选择 Engine：

```toml
[engine.routing]
chat = "llm"
task = "acp"
```

约束：

- Engine 在 Session 创建时确定。
- 已创建的 Session 不允许静默切换 Engine。
- Engine 不可用时，是否允许 fallback 必须由显式配置决定。
- fallback 必须产生可观察事件和日志。
- 未显式配置 Interactive Track 引擎时，默认引擎取所配置供应商方言与名称生成的 id（例如
  `llm:openai:chat` 或 `llm:openai-compatible:chat`）。显式配置的 id 不会被改写：错的显式配置
  必须可见地失败，而不是被自动纠正。

### 2.3 EffortRouter

`EffortRouter` 是本地规则路由器，根据任务类型、用户指令和运行策略选择推理档位：

```rust
pub enum EffortTier {
    Low,
    Medium,
    High,
}
```

`AgentSession::set_effort()` 是统一接口，但底层 Engine 不一定支持动态修改推理档位。

行为约定：

- Engine 支持动态修改时，执行对应适配逻辑。
- Engine 不支持时，返回 `Ok(())`，忽略本次设置，并通过 `tracing::debug!` 记录 Engine、Session 和 EffortTier。
- 不得因为底层不支持 `set_effort` 而中断会话。
- ModelProviderEngine 只有在明确确认模型供应商支持时，才发送 `reasoning_effort` 等参数。
- 不支持的模型参数不得盲目传递。
- `Ok(())` 表示 Runtime 接受了设置请求，不代表底层模型一定执行了对应推理档位。

## 3. 工程结构与数据隔离

### 3.1 Cargo Workspace

```text
octog/
├── Cargo.toml          # 根包 octog（[package] + [workspace]）
├── Cargo.lock
├── rust-toolchain.toml
├── .gitignore
├── .gitattributes
├── AGENTS.md
├── build.rs
│
├── config/             # 示例环境配置
│   └── octog.example.env
│
├── src/                # 产品包 octog：contracts / kernel / domain / runtime / adapters / bootstrap
│   ├── adapters/
│   │   ├── engines/
│   │   │   ├── acp/
│   │   │   │   ├── config.rs
│   │   │   │   ├── events.rs
│   │   │   │   ├── mod.rs
│   │   │   │   ├── preset.rs
│   │   │   │   └── process.rs
│   │   │   ├── llm/
│   │   │   │   ├── capability.rs
│   │   │   │   ├── config.rs
│   │   │   │   ├── mod.rs
│   │   │   │   └── stream.rs
│   │   │   ├── mod.rs
│   │   │   ├── registry.rs
│   │   │   └── engine_selector.rs
│   │   ├── gates/
│   │   │   ├── cargo.rs
│   │   │   └── mod.rs
│   │   ├── http/
│   │   │   ├── health_api.rs
│   │   │   ├── inbox_api.rs
│   │   │   ├── mod.rs
│   │   │   ├── protocol.rs
│   │   │   ├── status_api.rs
│   │   │   ├── task_api.rs
│   │   │   └── watchdog_api.rs
│   │   ├── mcp/
│   │   │   ├── mod.rs
│   │   │   └── server.rs
│   │   ├── memory/
│   │   │   ├── markdown.rs
│   │   │   └── mod.rs
│   │   ├── signals/
│   │   │   ├── directory/
│   │   │   │   ├── unix/
│   │   │   │   │   └── tests.rs
│   │   │   │   ├── windows/
│   │   │   │   │   └── tests.rs
│   │   │   │   ├── unix.rs
│   │   │   │   ├── unsupported.rs
│   │   │   │   └── windows.rs
│   │   │   ├── address.rs
│   │   │   ├── directory.rs
│   │   │   ├── feed.rs
│   │   │   └── mod.rs
│   │   ├── skills/
│   │   │   ├── audit_repo.rs
│   │   │   ├── paths.rs
│   │   │   ├── mod.rs
│   │   │   └── store.rs
│   │   ├── storage/
│   │   │   ├── sqlite/
│   │   │   │   ├── approvals.rs
│   │   │   │   ├── evolution.rs
│   │   │   │   ├── ledger.rs
│   │   │   │   ├── memory_fts.rs
│   │   │   │   ├── mod.rs
│   │   │   │   ├── notices.rs
│   │   │   │   ├── operation_reviews.rs
│   │   │   │   ├── pool.rs
│   │   │   │   ├── recovery.rs
│   │   │   │   ├── resource_locks.rs
│   │   │   │   ├── retention_orchestration.rs
│   │   │   │   └── signals.rs
│   │   │   └── mod.rs
│   │   ├── worktree/
│   │   │   ├── git.rs
│   │   │   ├── core.rs
│   │   │   └── mod.rs
│   │   ├── mod.rs
│   │   └── sandbox.rs
│   ├── bootstrap/
│   │   ├── boot_identity.rs
│   │   ├── composition_root.rs
│   │   ├── config.rs
│   │   ├── data_dir_lease.rs
│   │   └── mod.rs
│   ├── contracts/
│   │   ├── errors.rs
│   │   ├── events.rs
│   │   ├── evolution.rs
│   │   ├── evolution_skill.rs
│   │   ├── evolution_core.rs
│   │   ├── memory.rs
│   │   ├── mod.rs
│   │   ├── models.rs
│   │   ├── monitoring.rs
│   │   ├── notices.rs
│   │   ├── permissions.rs
│   │   ├── ports.rs
│   │   ├── sandbox.rs
│   │   └── signals.rs
│   ├── domain/
│   │   ├── mod.rs
│   │   └── task_fsm.rs
│   ├── kernel/
│   │   ├── context_budget.rs
│   │   ├── effort_router.rs
│   │   ├── json_digest.rs
│   │   ├── mod.rs
│   │   ├── notice_headline.rs
│   │   ├── permission.rs
│   │   ├── retention_audit.rs
│   │   ├── routing.rs
│   │   ├── scoped_token.rs
│   │   ├── signal_headline.rs
│   │   ├── tool_name.rs
│   │   └── tool_registry.rs
│   ├── runtime/
│   │   ├── approval_control.rs
│   │   ├── interactive_track.rs
│   │   ├── chat_pool.rs
│   │   ├── context_manager.rs
│   │   ├── evolution_skill.rs
│   │   ├── evolution_tool.rs
│   │   ├── evolution_core.rs
│   │   ├── memory_manager.rs
│   │   ├── mod.rs
│   │   ├── notice_worker.rs
│   │   ├── observability.rs
│   │   ├── operation_retention_host.rs
│   │   ├── operation_review_host.rs
│   │   ├── outbox_publisher.rs
│   │   ├── notification_policy.rs
│   │   ├── resource_lock.rs
│   │   ├── retention_execution_attempt.rs
│   │   ├── retention_orchestration_api.rs
│   │   ├── retention_orchestration_audit.rs
│   │   ├── retention_orchestration_host.rs
│   │   ├── retention_orchestration_http.rs
│   │   ├── service_lifecycle.rs
│   │   ├── signal_monitor.rs
│   │   ├── status_monitor.rs
│   │   ├── background_track.rs
│   │   ├── task_manager.rs
│   │   ├── tool_ledger.rs
│   │   └── watchdog.rs
│   ├── lib.rs
│   └── main.rs
│
├── migrations/         # SQLite 迁移（随产品包）
├── tests/              # 产品包的跨组件验收测试
├── docs/
│   ├── README.md
│   ├── PROJECT_SPEC.md
│   ├── DEPLOYMENT.md
│   └── rfcs/
│
├── crates/
│   └── octog-supervisor/   # 独立产品 crate（RFC 0269，与业务 Runtime 隔离）
│       ├── Cargo.toml
│       ├── src/
│       └── tests/
│
├── tools/
│   └── archcheck/          # Rust 二进制 octog-archcheck
│       ├── Cargo.toml
│       ├── FIXTURES.md
│       ├── src/
│       └── tests/
```

目录结构按阶段逐步实现。条目注释中带 `[planned]` 的路径表示尚未实现，`octog-archcheck` 校验 §3.1 时跳过该条目并计数；其余条目必须与仓库中实际存在的路径和类型（文件或目录）一致，违反时报告本文件行号与实际路径。
产品包位于仓库根目录（包名与二进制名均为 `octog`，库同名），`crates/` 只放需要与业务
Runtime 隔离的产品 crate；`tools/archcheck` 同时发现根包（根 `Cargo.toml` 声明了 `[package]`）
与 `crates/` 下的每个产品 crate（RFC 0291）。
根目录另有一批项目级元数据文件（`README.md` / `README.zh-CN.md`、`LICENSE`、
`CONTRIBUTING.md`、`CODE_OF_CONDUCT.md`、`REVIEW.md`、`SECURITY.md`、`CHANGELOG.md`、
`CLAUDE.md`），树中不逐一列出；`AGENTS.md` 与本文件构成「改代码前必读」的一层，
不另设独立的架构与实施计划文档。

`.gitattributes` 负责统一 LF。

### 3.2 架构依赖规则

必须遵守以下依赖方向：

1. `contracts/` 不得依赖具体基础设施 Crate。
2. `kernel/` 和 `domain/` 不得依赖 `runtime/` 或 `adapters/`。
3. `runtime/` 只能依赖 `contracts/`、`kernel/` 和 `domain/`。
4. `adapters/` 实现 `contracts/` 定义的 Ports。
5. SQLite 访问只能出现在 `adapters/storage/`。
6. `bootstrap/composition_root.rs` 是唯一允许进行具体 Adapter 装配的地方。
7. `main.rs` 只负责配置加载和启动，不承载业务逻辑。
8. 禁止绕过 Permission Handler 直接调用高风险工具。
9. 长时间运行的异步流程必须支持协作式取消；从 Phase 1 起统一使用 `CancellationToken` 并传播取消信号。Phase 0 不要求实现该机制，也不得为了满足这一约束提前引入 `tokio-util`。
10. 生产装配不得把底层 `ToolExecutor` 直接交给 Engine 使用。所有可能产生外部副作用的调用必须经过统一的账本化执行入口，由该入口按 §11.5 完成 Permission、票据、Operation 与事件/Outbox 事务后再调用底层工具。测试可以用受控 Adapter 显式绕过，但生产路径不得存在第二条入口。

Phase 0 使用 `tools/archcheck` 中的 Rust 二进制 `octog-archcheck` 检查源码依赖边界：

```bash
cargo run --locked --quiet -p octog-archcheck
```

不能只依赖开发者自觉遵守。

门禁的判定口径必须与本节一致，不得弱化：

- **按代码判定，不按 `use` 判定**：注释与字符串之外，凡是以 `crate::`、`octog::` 出现的路径都算依赖。`super` 链按书写位置的模块路径解析；内联 `mod name { ... }` 块算作一个层级，模块名按 Unicode 标识符读取。表达式里的 `crate::adapters::storage::SqliteRepo::new()` 与 `use crate::adapters::storage;` 等价。
- **宏 token tree 不算当前位置的代码**：`macro_rules!` 定义体与 `name!(...)` 调用体里的 `mod` 只在展开处成立，不得按定义处解析；其中的 `super` / `self` 链因展开点未定而不作判定。这是已知覆盖缺口，门禁不展开宏。但其中的 `crate::` / 自身 crate 名路径仍须判定，因为它们与展开位置无关。
- **按文件判定装配点**：第 6 条限制落在文件粒度上，`bootstrap/` 中只有 `composition_root.rs` 可以引用 `adapters/`；`bootstrap/` 的其他文件只允许 `contracts`、`kernel`、`domain`、`runtime` 与自身。
- **字面量不算依赖**：任何形式的字符串/字符字面量（含 `r##"..."##` 原始字符串）与嵌套块注释里的文本都不参与判定，既不得漏报代码，也不得把文档示例当违规。
- **按产品 crate 判定范围**：仓库根目录的 `Cargo.toml` 声明了 `[package]` 时，根目录是一个产品 crate；此外 `crates/` 下每个声明了 `Cargo.toml` 的目录也都是产品 crate。门禁逐个扫描其 `src/` 并对各自的 manifest 跑依赖清单检查；不得把扫描路径硬编码成某个 crate 名。新增产品 crate 无需修改门禁即自动纳入，缺 `src/` 的产品 crate（含根包）必须直接失败。`tools/` 下是工具 crate，不属于产品，不参与扫描。
- **raw identifier 归一**：`crate::r#adapters` 与 `crate::adapters` 是同一依赖；`use r#serde_json::json;` 与 `use serde_json::json;` 也是同一外部 crate。判定前必须先剥离 `r#` 前缀，否则这种合法写法会比普通写法更容易绕过门禁。
- **crate 别名归一**：`use crate as k;`、`extern crate self as k;`、`use self as k;`、`use super as k;` 以及分组形式 `use crate::{self as k}` 之后，`k::...` 与别名所指向路径是同一依赖。指向 crate 根的别名按 crate 根解析（含 `k::*` 按所有已注册层展开）；指向 `self` / `super` 的别名按书写处的模块路径解析。别名作用域按文件近似——同一文件（含其中各内联 `mod`）内可见——只允许多报，不得漏报。出现在 `::` 之后的同名词是路径段而非别名根。
- **`self` 与根 glob**：`self::...` 按书写处的模块路径解析；`crate::*` / 自身 crate 名后的裸 `*`（含 `{*}` 分组形式）表示导入 crate 根全部条目，按所有已注册产品层展开。`self::*` / `super::*` 先解析到当前 / 父模块：仍在该文件所属层内时只算该层，落到 crate 根时按所有已注册层展开；crate 根下的内联 `mod` 属于根层，不会因其名字被当成同名产品层。宏 token tree 内的 `self` / `super` 因展开点未定不作判定；`crate::*` 仍在宏内判定。

以上各条都必须在 `tools/archcheck/tests/` 中有对应用例；改坏任一条时该用例必须失败。

**Cancellation 约束的阶段边界：**

- Phase 0 只建立基础异步运行环境和核心接口，不实现协作式取消机制。
- Phase 1 引入 `tokio-util`，并在 ACP Engine、ModelProviderEngine 和 Session 生命周期中建立统一取消机制。
- `octog-archcheck` 负责静态架构依赖边界与依赖白名单检查，不负责判断业务代码是否正确传播 `CancellationToken`。
- Cancellation 的行为正确性由 Phase 1 及后续阶段的测试矩阵保证。

### 3.3 数据目录配置

必须严格区分程序目录和运行数据目录。

运行数据统一通过 `OCTOG_DATA_DIR` 环境变量配置：

```text
OCTOG_DATA_DIR=/var/lib/octog/data
```

约定：

- 默认数据目录为 `~/.octog/workspace`。
- 支持通过 `OCTOG_DATA_DIR` 显式指定；当前主服务不读取 `[storage]` 表，也不提供独立的命令行
  数据目录参数。
- 本地开发可显式指向仓库外目录；如果启用 Evolution Core，数据目录必须位于任何 Git 工作区之外。
- 仓库已通过 `.gitignore` 排除 `*.db`、`*.db-wal`、`*.db-shm` 和 `/workspace/*`，但 `octog.lock`、
  `supervisor/`、`worktrees/` 等运行数据没有完整覆盖；不要把 `OCTOG_DATA_DIR` 指到仓库内。
- SQLite 数据库路径为 `${OCTOG_DATA_DIR}/octog.db`；lease 文件为 `${OCTOG_DATA_DIR}/octog.lock`。
- Memory、Artifacts、Worktree 与 Evolution 配置路径均位于数据目录下；具体布局见
  [DATA_LAYOUT.md](DATA_LAYOUT.md)。
- 程序源码回滚或清理不得删除用户长期数据。

测试隔离：

- 所有涉及 SQLite、Worktree、Artifacts 的测试必须使用 `tempfile::TempDir`。
- 不允许测试默认读写用户的 `~/.octog/workspace`。
- 测试完成后由临时目录自动清理。
- 测试不得依赖开发机器上已经存在的 Git 仓库、数据库或 Agent CLI 状态。

## 4. 核心 Contracts

### 4.1 AgentEvent

`AgentEvent` 必须使用强类型枚举。禁止使用 `kind: String + payload: serde_json::Value` 作为核心事件契约。

```rust
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum AgentEvent {
    TextDelta {
        text: String,
    },
    ThoughtDelta {
        text: String,
    },
    ToolStarted {
        call_id: String,
        normalized_name: String,
    },
    ToolCompleted {
        call_id: String,
        ok: bool,
    },
    Completed,
    Failed {
        message: String,
    },
}
```

要求：

- 事件类型在编译期确定。
- Adapter 负责将 ACP 或 Model API 的原始事件转换为统一事件。
- 不允许将事件类型退化为自由字符串。
- 附加字段按具体事件定义，不使用无约束的 `Value` 作为核心契约。
- 持久化格式演进必须考虑兼容性。

`AgentEvent` 表示 Agent Session 执行事件；`DomainEvent` 表示 Task、Approval、Operation 等领域状态变化。两者不能混用。

### 4.2 基础模型

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track {
    Chat,
    Task,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortTier {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Created,
    Queued,
    Running,
    WaitingApproval,
    Completed,
    Failed,
    Cancelled,
    NeedsHumanCheck,
}
```

### 4.3 Session 与 Engine Ports

```rust
#[async_trait]
pub trait AgentSession: Send + Sync {
    fn session_id(&self) -> &str;

    async fn prompt(
        &self,
        input: String,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<String, AgentError>;

    async fn set_effort(
        &self,
        tier: EffortTier,
    ) -> Result<(), AgentError>;

    async fn cancel(&self) -> Result<(), AgentError>;

    async fn close(&self) -> Result<(), AgentError>;
}

#[async_trait]
pub trait ExecutionEnginePort: Send + Sync {
    fn id(&self) -> &'static str;

    async fn create_session(
        &self,
        options: SessionOptions,
    ) -> Result<Box<dyn AgentSession>, AgentError>;

    async fn health_check(&self) -> Result<(), AgentError>;
}
```

具体接口可根据官方 SDK 的实际 API 调整，但不得改变上述架构职责和行为契约。

### 4.4 Permission Contracts

```rust
pub enum PermissionDecision {
    AllowOnce,
    Deny { reason: String },
}

pub enum PermissionLevel {
    AutoAllow,
    HardDeny,
    AskHuman,
}
```

`PermissionRequest` 至少包含：

- `session_id`
- `task_id`（Interactive Track 可以为空）
- `track`
- `normalized_tool_name`
- `raw_input`
- `workdir`
- 所属 MCP Server（如适用）

权限判定必须使用归一化后的工具名称，不能使用未经验证的原始名称。

### 4.5 错误模型

定义分层错误：

- `AgentError`
- `EngineError`
- `PermissionError`
- `TaskError`
- `StorageError`
- `LockError`
- `ApprovalError`

核心 Contracts 不应直接暴露 SQLx（`sqlx::Error`、`SqlitePool`、`Transaction`）、Reqwest、RMCP 或 ACP SDK 的具体类型。Adapter 将底层错误映射为领域错误，并保留必要上下文。

### 4.6 Ports 签名约束

`contracts/` 中 trait 的参数与返回值只允许出现：

- 基础类型：`String`、`u64`、`i64`、`bool`、`Option`、`Vec`、`BTreeMap`；
- 领域枚举与 newtype：`TaskId`、`SessionId`、`OperationId`、`Track`、`TaskState` 等；
- §4.5 定义的领域错误，以及 `Result<T, E>`。

禁止出现下列具体基础设施类型：

```text
sqlx::Pool          sqlx::SqlitePool    sqlx::Transaction
sqlx::Row           sqlx::Error         rusqlite::Connection
reqwest::*          rmcp::*             agent_client_protocol::*
```

理由：Ports 是核心与基础设施之间的边界。签名一旦出现具体驱动类型，换驱动（例如把 `sqlx` 换回 `rusqlite`，或改为只在测试里用内存实现）就要动核心代码，§3.2 第 1 条也就形同虚设。

事务边界同样不得外泄：

- Ports 不得返回或在参数中传入事务句柄。
- 需要「同一事务」语义时，用端口方法自身的原子语义表达，例如 `acquire_batch` 必须在实现内部使用单个 `BEGIN IMMEDIATE` 完成，而不是把 `Transaction` 交给调用方。
- 需要调用方组合多个写操作时，由 Adapter 提供一个语义明确的高层方法（如 `commit_transition`），而不是暴露底层句柄。

`tools/archcheck` 必须对 `contracts/` 维护上述禁止清单（`sqlx`、`rusqlite`、`reqwest`、`rmcp`、`agent_client_protocol`），并检查 `contracts/` 不出现 sqlx 的宏或类型路径（`sqlx::query!`、`SqlitePool::connect` 这类内联路径与 `use sqlx::...` 同样对待）。

`contracts/` 引用的外部 crate 还必须落在 §16 允许清单内的白名单里，`use` 与内联路径同时检查；注释、字符串与块注释里的同名词不算引用。

Phase 0 落地 `contracts/ports.rs` 时即适用。

## 5. ACP Engine 安全要求

使用官方 `agent-client-protocol` Rust SDK。

必须实现：

1. 子进程启动和生命周期管理。
2. `env_clear()` 清空继承环境。
3. 只注入显式白名单环境变量。
4. 为不同 Agent 配置隔离的 HOME/profile。
5. 握手必须有超时。
6. 握手期间同时监控子进程是否提前退出。
7. 子进程提前退出时必须持续读取 stderr 并统计其字节数，但不得保留、返回或记录 stderr 的文本（stderr 来自不可信进程，可能含凭据、私有路径或转录内容）；错误与日志只报告退出状态与字节数（`[withheld: N bytes]`）。
8. 正确传播 Cancellation。
9. Session 关闭时清理子进程及相关资源。

### 5.1 MCP Tool Name 归一化

ACP 可能通过包装工具暴露 MCP 工具，例如：

```text
call_mcp_tool
```

权限系统不能直接将 `call_mcp_tool` 当作实际工具名。

必须从 ACP 对应的结构化参数中解析：

- `ServerName`
- `ToolName`

然后归一化：

```text
mcp__<server>__<tool>
```

ServerName 和 ToolName 分别通过以下规则校验：

```regex
^[a-zA-Z0-9._-]+$
```

任何一段不合法：

- 不得执行工具。
- 直接 HardDeny。
- 记录安全审计日志。
- 不允许回退到原始工具名继续执行。

禁止通过字符串拼接或未经校验的原始参数绕过权限判断。

### 5.2 Windows 子进程隔离

Windows 环境下，ACP Adapter 必须隔离 Agent CLI 的用户配置和临时目录，至少处理：

- `USERPROFILE`
- `APPDATA`
- `LOCALAPPDATA`
- `TEMP`
- `TMP`

仅设置 `HOME` 不足以实现 Windows 用户配置隔离。

启动子进程时：

- 使用 `env_clear()`，只注入显式允许的环境变量。
- 正确处理 npm/npx 在 Windows 下的 `.cmd` 启动入口。
- 子进程退出或 Session 关闭时，必须回收完整子进程树。
- 优先使用 Windows Job Object 或等价机制管理进程树。
- `cancel()` 和 `close()` 不得被正在执行的 Prompt 无限期阻塞。

关于 Job Object 的取舍：本 crate 声明 `#![forbid(unsafe_code)]`，而创建与绑定 Job Object 的
Windows API 全部是 `unsafe`。Phase 1 因此采用 `taskkill /PID <pid> /T /F` 作为「等价机制」，它按
父进程 id 遍历整棵树；若将来放宽 unsafe 约束，应改回 Job Object，`taskkill` 无法覆盖根进程先死的
情形（树已被断开，孤儿进程不再可达）。

### 5.3 ACP Permission 安全

- `AllowOnce` 不得被降级或扩展为 `AllowAlways`。
- 不得仅凭未经核对的 `tool_call_id` 缓存工具名并据此授权。
- 每次工具执行前必须校验当前请求的结构化输入，并重新计算归一化工具名。
- 工具名、参数和权限上下文不一致时必须拒绝执行。

## 6. MCP Server 与 Scoped Token

使用官方 Rust MCP SDK `rmcp`。

### 6.1 传输与监听

Phase 2 首先实现本地 MCP Server：

- 默认监听 `127.0.0.1`。
- 端口支持随机分配或显式配置。
- 不默认监听 `0.0.0.0`。
- 传输方式由 Adapter 封装，优先使用 SDK 已支持的成熟传输实现。
- 不自行实现 MCP 协议帧和 JSON-RPC 解析。

### 6.2 Token 生命周期与跨 Task 隔离

每个 Task 签发独立 Bearer Token。

```rust
struct ScopedToken {
    task_id: TaskId,
    allowed_scopes: HashSet<String>,
    expires_at: DateTime<Utc>,
}
```

运行时维护：

```text
token -> ScopedToken
```

要求：

1. Token 使用密码学安全随机数生成。
2. Token 不得使用 Task ID 或可预测字符串生成。
3. 日志不得输出完整 Token。
4. 每个 Task 的 Token 独立。
5. Chat Token 与 Task Token 隔离。
6. Task Token 绑定唯一 `task_id` 和明确的 `allowed_scopes`。
7. Token 必须有过期时间。
8. Task 进入 `Completed`、`Failed`、`Cancelled` 或 `NeedsHumanCheck` 时立即吊销 Token。
9. Task 进入 `WaitingApproval` 时立即吊销所有 Active Token，审批等待期间不得继续使用旧 Token。
10. 任务取消、恢复失败或被人工接管时，也必须撤销 Token。
11. 任务恢复后签发新 Token，不复用已撤销 Token。

Token 的撤销状态必须持久化。服务端每次调用都必须检查持久化撤销状态，不能只依赖进程内缓存。

### 6.3 每次工具调用的服务端校验

MCP Server 必须在工具执行前校验：

1. Bearer Token 是否存在。
2. Token 是否过期。
3. Token 是否已撤销。
4. Token 绑定的 Task 是否与当前调用上下文一致。
5. Task 是否仍允许执行。
6. 当前工具是否属于 `allowed_scopes`。
7. 当前工具的 `track_scope` 是否与调用 Track 匹配。
8. Permission Handler 是否允许本次操作。

Token 归属和 `track_scope` 必须双重匹配。不能仅凭客户端传入的 Task ID 或工具参数建立身份。

Token 认证失败时直接拒绝，不得降级为匿名访问。

### 6.4 工具权限

`InternalToolSpec` 是工具定义的单一事实源，至少包含：

- `name`
- `description`
- `track_scope`
- `permission_level`
- `side_effect`
- `required_scopes`

工具暴露阶段和实际执行阶段都必须进行权限检查，防止只在工具列表过滤时检查一次。

### 6.5 外部 MCP 凭据注入

本节是启用外部 MCP Server 凭据注入的前置契约。在当前已交付能力之外引入外部 MCP 凭据注入时，
必须先在对应阶段或 RFC 中定义 Adapter 依赖、SecretsPort 实现和验收矩阵。

外部 MCP Server 的配置不得包含明文凭据。配置只允许记录密钥引用名称，例如环境变量名或
SecretsPort 的引用键；实际 Token、API Key 或密码必须在装配 Session 时解析，并仅注入到
对应的 HTTP Header 或子进程环境变量。

当前已交付的 ModelProvider 使用 `api_key_env` 环境变量引用，属于本契约的最小实现形态；
不得把明文密钥写入配置文件或领域模型。外部 MCP 凭据注入本身尚未交付；引入它时必须按上述
前置契约进入对应阶段或 RFC 验收。

## 7. Interactive Track 与 Background Track

### 7.1 Interactive Track

职责：

- 日常对话。
- 低风险只读工具调用。
- 预热 Session 管理。
- EffortRouter。
- 上下文管理。
- 将需要副作用的任务派发到 Background Track。

约束：

- 默认工作区为 只读（Read-Only）。
- 不允许直接修改工作区。
- 不允许直接执行高风险命令。
- 高风险工具不仅要隐藏，还必须在执行层拒绝。
- Interactive Track 不持有 Task 资源锁。
- Chat Token 不得调用 Task 专属工具。

### 7.2 ChatSessionPool

负责：

- 预热 Session。
- Session 复用。
- Session 轮换。
- 异常 Session 清理。
- Cancellation 传播。

**同一个 AgentSession 在任何时刻最多允许一个活动 Prompt，这是硬性约束，不提供配置项放开。**

行为规则：

- 当 Session 已有活动 Prompt 时，新 Prompt 必须立即拒绝。
- 返回明确的 `SessionBusy` 错误。
- 不得在 Session 内部排队。
- 不得隐式串行化 Prompt。
- 调用方收到 `SessionBusy` 后可以自行决定是否重试。
- 不同 AgentSession 之间允许并发执行 Prompt。

该约束由 Session 层强制执行，不能只依赖 ChatSessionPool 的调用约定。

### 7.3 Background Track

负责：

- 后台任务执行。
- 资源锁管理。
- 审批。
- 任务状态持久化。
- 取消与恢复。

队列分为三个等级：

| Queue | 默认并发 | 用途 |
|---|---:|---|
| Express | 6 | 轻量任务 |
| Standard | 3 | 工作区读写任务 |
| Batch | 1 | 重型任务 |

并发数必须可配置。

调度策略：

- 同一队列内 FIFO。
- 资源锁冲突时允许跳过阻塞任务，调度其他不冲突任务。
- 必须有防饥饿策略。
- 锁获取必须原子完成。
- 任务取消必须传播到 Engine、Tool Call 和子进程。
- Task 进入终态后释放所有资源。

## 8. Task State Machine

### 8.0 标识与并发语义

`TaskId` 是外部可输入的持久标识，进入 URL、事件、日志、锁键与数据库前必须在运行时边界统一校验：

```regex
^[A-Za-z0-9][A-Za-z0-9._-]{0,254}$
```

- 首字符必须是字母或数字；总长度按 UTF-8 字节数计算，不得超过 255。
- 拒绝控制字符、空白、路径分隔符、URL 保留字符以及包含 `__` 的值，避免同一段被解析成多个标识。
- 校验必须发生在 `TaskManager` / HTTP / MCP 等入口，而不是依赖存储引擎的行为；仓储继续保留唯一性与长度约束作为最后防线。

取消与终态竞争必须以一次原子条件更新裁决，调用方提供的 `timestamp_millis` 只能记录事件时间，不得作为裁决依据。并发竞争失败的一方返回 `Conflict`，响应不得把另一个请求已提交的状态伪装成自己的结果。若需要支持乐观并发，必须在 RFC 中定义 revision / ETag 语义；不得为单字段 PATCH 引入无服务端语义的客户端时间戳比较。

### 8.1 状态定义

```text
Created
   |
   v
Queued
   |
   v
Running
   |
   +-------> WaitingApproval
   |                |
   |                +-------> Queued
   |                |
   |                +-------> NeedsHumanCheck
   |
   +-------> WaitingChildren   (Phase 23，RFC 0006)
   |                |
   |                +-------> Queued
   |                |
   |                +-------> NeedsHumanCheck
   |                |
   |                +-------> Cancelled
   |
   +-------> Completed
   |
   +-------> Failed
   |
   +-------> Cancelled
   |
   +-------> NeedsHumanCheck

NeedsHumanCheck
   |
   +-------> Queued      (人工确认并完成重新规划/恢复校验)
   |
   +-------> Cancelled   (人工决定取消)
```

`WaitingApproval` 审批通过后只能回到 `Queued`，不能直接转为 `Running`。后续由 Scheduler 重新调度。

### 8.2 状态转换规则

| 当前状态 | 目标状态 | 条件 |
|---|---|---|
| Created | Queued | Task 入队 |
| Queued | Running | Scheduler 成功获取全部资源锁并完成启动校验 |
| Running | WaitingApproval | 需要人工审批 |
| WaitingApproval | Queued | 审批通过，等待 Scheduler 重新调度 |
| WaitingApproval | NeedsHumanCheck | 工作区漂移或恢复条件不满足 |
| Running | Completed | 执行成功 |
| Running | Failed | 执行失败 |
| Created / Queued / Running / WaitingApproval | Cancelled | 用户取消且取消流程完成 |
| Running / WaitingApproval | NeedsHumanCheck | 无法安全自动恢复或需要人工判断 |
| Running | WaitingChildren | Phase 23：brain turn 结束且仍有非终态子 Task（RFC 0006） |
| WaitingChildren | Queued | Phase 23：子 Task 失败，或子 Task 完成且全部后代已终态；同批次合并为一次唤醒（RFC 0006） |
| WaitingChildren | Cancelled | Phase 23：用户取消，且取消已向全部非终态后代传播 |
| WaitingChildren | NeedsHumanCheck | Phase 23：等待超时、后代状态对账异常或取消无法完成 |
| NeedsHumanCheck | Queued | 人工决定恢复且重新校验通过，或 §12.4 的核验事务确认成功 |
| NeedsHumanCheck | Cancelled | 人工决定取消，或 §12.4 的核验事务确认失败 |

所有非法状态转换必须由 `domain/task_fsm.rs` 拒绝。

`WaitingChildren`（Phase 23，RFC 0006）是父 Task 等待子 Task 的挂起态：进入时父 Attempt 已结束、资源锁已释放，
唤醒后只能经 `Queued → Running` 由 Scheduler 重新获取锁并启动新 Attempt。子 Task 进入 `NeedsHumanCheck` 不是终态，
不唤醒父 Task；子 Task 完成但仍有其他后代未终态时同样保持 `WaitingChildren`，事件只写入收件箱；同一批次多个子 Task 终态只合并为一次唤醒。
`WaitingChildren` 没有人工恢复入口：人工介入经等待超时或对账异常转入 `NeedsHumanCheck`，再按 `NeedsHumanCheck → Queued` 恢复。
挂起态没有执行权限，因此不存在
`WaitingChildren → Completed` 直接边：父 Task 完成（要求全部后代终态）发生在被唤醒的新 Attempt 内，走既有的
`Running → Completed`。

`NeedsHumanCheck` 是挂起检查态。Scheduler 不得自行重新入队。除 §12.4（RFC 0095）的只读核验外，
只有人工作出显式决策并完成必要的重新规划、状态核验和安全检查后，才允许转入 `Queued`。
人工也可以显式决定取消并转入 `Cancelled`。任何路径都不得从挂起态直接继续执行原操作。

### 8.3 终态、人工挂起态与资源清理

以下状态为 Task 终态：

- `Completed`
- `Failed`
- `Cancelled`

`NeedsHumanCheck` 是非终态。Task 停止自动执行，等待人工决策或 §12.4 限定的只读核验。

Task 进入 `WaitingApproval` 或 `NeedsHumanCheck` 时：

- 立即撤销所有 Active Task Token。
- 释放所有资源锁。
- 停止继续发起副作用操作。
- 持久化状态、原因、相关 Operation/Approval 上下文及人工处理所需信息。
- 等待审批或人工明确决定重新规划、恢复或取消。仅对 `NeedsHumanCheck` 适用 §12.4 的例外。
- 恢复时必须重新校验工作区、资源锁、权限和相关审批上下文；不得直接从挂起点盲目续跑。

### 8.4 Task / Attempt / Session / Operation 的生命周期分离

用一个标识同时表示「用户想完成的工作」和「这一次执行」，会让重试、恢复、审计三件事互相污染：
重试拿不到干净的起点，恢复分不清该续哪一次执行，审计也说不清某个副作用属于哪一轮。四个实体的
生命周期因此必须分开：

| 实体 | 表示 | 生命周期边界 |
| --- | --- | --- |
| Task | 用户希望完成的工作 | 创建到终态（`Completed` / `Failed` / `Cancelled`），可跨多次执行 |
| Attempt | 某一次实际执行 | 一次调度尝试：从被选中执行到结束（成功、失败、取消、转挂起） |
| Session | 一次 Agent 对话上下文 | 一次连接；Attempt 结束即关闭，不跨 Attempt 复用 |
| Operation | 一次外部副作用 | 一次工具调用；属于某个 Attempt，是账本与对账的最小单位 |

约束：

- 一个 Task 可以有多次 Attempt；重试**新建** Attempt，不把失败的那次「重置」为进行中。
- Attempt 必须记录：所属 Task、Session、触发原因（首次执行 / 重试 / 人工恢复）、开始与结束时间、
  结束原因，以及终止时的 `task_events.seq` 位置，使恢复能定位到确定的重放起点。
- Operation 与 Approval 都挂在 Attempt 上：判断「某次副作用是否已发生」不能跨 Attempt 借证据。
- 进入 `NeedsHumanCheck` 后重新执行，属于新的 Attempt，而不是原 Attempt 的续跑。
- Session 复用只允许发生在同一个 Attempt 内（Interactive Track 的会话池不受此约束，它没有 Task）。
  唯一例外是 Phase 23 子 Task 的命名续聊：新 Attempt 可经 ACP session resume 恢复上一 Attempt 的会话上下文；
  上一 Attempt 的 Token、权限上下文与 fencing token 不随之迁移（RFC 0006）。

Phase 4 随持久化引入 `attempts` 表与 Attempt 生命周期，并将审批、一次性票据与 Operations 账本
对齐到 Attempt。Phase 3 及此前阶段的代码里**没有** Attempt 这一实体，状态机仍以 Task 为唯一主体。

## 9. ResourceArbiter

### 9.1 锁模型

SQLite 表：

```sql
CREATE TABLE resource_locks (
    key TEXT PRIMARY KEY,
    owner_task_id TEXT NOT NULL,
    owner_attempt_id TEXT NOT NULL,
    expires_at INTEGER NOT NULL
);
```

资源锁使用租约机制：

- TTL。
- 续期。
- 主动释放。
- `release_all(task_id, attempt_id)`。
- 过期锁清理。

锁所有权属于 Task 的一次 Attempt，而不是整个 Task。`AttemptId` 就是所有权代次；同一 Task 的新
Attempt 与旧 Attempt 是不同所有者。只有同一 Attempt 重复获取才是幂等操作。
Attempt 级所有权与续期校验由 RFC 0071 引入。

默认参数：

| 参数 | 默认值 |
|---|---:|
| Lock TTL | 120 秒 |
| 续期间隔 | 40 秒 |
| 锁等待超时 | 60 秒 |

参数允许配置，但必须满足续期周期小于 TTL。

### 9.2 确定性排序

输入资源键必须：

1. Trim。
2. 去重。
3. 按 UTF-8 字节序排序。

禁止依赖系统 Locale 排序。

### 9.3 原子批量获取

`LockRepository::acquire_batch` 必须在单个 `BEGIN IMMEDIATE` 事务内完成：

1. 校验请求中的 Attempt 存在、属于当前 Task 且 `ended_at IS NULL`；否则整体拒绝，且不修改现有租约。
2. 清理过期锁。
3. 检查所有目标资源键。
4. 任意资源已被其他 Attempt 持有时，整体返回冲突，不得留下部分锁。
5. 全部可用时，一次性插入所有锁。
6. 对同一 Attempt 重复获取时，定义幂等语义。
7. 对已有锁的续期或重新获取，必须验证锁所有权。

SQLite WAL 不代表多写者并发。仍需考虑 SQLite 单写者特征、`busy_timeout` 和事务竞争。

锁表索引：

```sql
CREATE INDEX idx_resource_locks_owner ON resource_locks(owner_task_id, owner_attempt_id);
CREATE INDEX idx_resource_locks_expires ON resource_locks(expires_at);
```

`acquire_batch` 实现骨架：

```rust
// 写路径必须 IMMEDIATE：DEFERRED 会先以读者身份进入，检查后再升级写锁，
// 并发下可能直接 SQLITE_BUSY，busy_timeout 无法解决这种锁升级冲突。
let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

// 1. 校验 Attempt 存在、属于当前 Task 且未结束。
let active = sqlx::query_scalar::<_, i64>(
    "SELECT EXISTS(
       SELECT 1 FROM attempts
       WHERE id = ? AND task_id = ? AND ended_at IS NULL
     )",
)
.bind(attempt_id)
.bind(task_id)
.fetch_one(&mut *tx)
.await?;
if active != 1 {
    tx.rollback().await?;
    return Err(LockError::AttemptNotActive { /* 当前 Task 与 Attempt */ });
}

// 2. 清理过期锁。
sqlx::query("DELETE FROM resource_locks WHERE expires_at <= ?")
    .bind(now)
    .execute(&mut *tx)
    .await?;

// 3. 查询已存在的持有者。
let rows = sqlx::query_as::<_, (String, String, String)>(
    "SELECT key, owner_task_id, owner_attempt_id
     FROM resource_locks
     WHERE key IN (SELECT value FROM json_each(?))",
)
.bind(serde_json::to_string(&keys)?)
.fetch_all(&mut *tx)
.await?;

// 4. 任一目标键被其他 Attempt 占用，整体回滚。
if rows.iter().any(|(_, owner, attempt)| owner != task_id || attempt != attempt_id) {
    tx.rollback().await?;
    return Err(LockError::Conflict { /* 被占用的键 */ });
}

// 5. 全部可用：新增键归属当前 Attempt，已有键只刷新租约。
for key in keys {
    sqlx::query(
        "INSERT INTO resource_locks (key, owner_task_id, owner_attempt_id, expires_at)
         VALUES (?, ?, ?, ?)
         ON CONFLICT(key) DO UPDATE SET expires_at = excluded.expires_at
         WHERE resource_locks.owner_task_id = excluded.owner_task_id
           AND resource_locks.owner_attempt_id = excluded.owner_attempt_id",
    )
    .bind(key.as_str())
    .bind(task_id.as_str())
    .bind(attempt_id.as_str())
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;
}

tx.commit().await?;
```

要点：

- `ON CONFLICT ... WHERE` 同时匹配 Task 与 Attempt 是关键：所有权不匹配时不更新任何行，而前一步已经拦下这种情况；即使判断有遗漏，这里也不会静默抢走别人的锁。
- 释放锁与续期必须带 `AND owner_task_id = ? AND owner_attempt_id = ?`，影响行数为 0 视为所有权丢失，按冲突处理。
- 不要在 `SELECT` 之后依赖 `busy_timeout` 兜住写锁升级；`IMMEDIATE` 才是正确做法。

### 9.4 租约续期

- 任务执行期间定期续期。
- 续期必须验证 Attempt 仍存在、属于当前 Task 且未结束；否则返回 `AttemptNotActive`。
- 续期必须验证 Attempt 对完整预期资源集合的所有权；部分丢失、被其他 Attempt 接管或缺失任一键都使整个续期失败，不得只续期剩余子集。
- 续期只在原租约仍有效时允许。租约已过期但尚未被接管时返回 `LeaseExpired`；已被接管或所有权缺失时返回 `NotOwner`。过期后不得由旧 Attempt 续期复活，只能由后续符合条件的执行重新获取。
- 所有权检查与完整集合续期必须在同一个 `BEGIN IMMEDIATE` 事务内完成。
- 续期失败后，Task 不得继续发起新的副作用操作。
- 必须取消或停止当前可安全停止的执行流程。
- 不得仅依靠 TTL 过期后自动恢复任务。

## 10. ApprovalControl：审批、释锁与恢复

### 10.1 AskHuman 流程

触发 `AskHuman` 时，必须通过一个原子状态转换完成审批挂起：

1. 在同一个 `BEGIN IMMEDIATE` 数据库事务中：
   - 校验 Task 当前状态为 `Running`。
   - 更新 Task 为 `WaitingApproval`。
   - 插入 Approval 记录。
   - 撤销该 Task 的所有 Active Scoped Token，并持久化撤销状态。
   - 释放该 Attempt 已获取的全部资源锁。
   - 插入对应 `task_events`。
   - 插入 Outbox 事件。
2. 提交事务。
3. 事务提交后使相关进程内 Token 缓存失效。
4. 唤醒 Scheduler。
5. 通知用户等待审批。

Task 状态、Approval、Token 撤销、资源锁释放、Task Event 和 Outbox 必须处于同一事务，不能拆成多个独立提交。

若事务失败，以上变更必须整体回滚。不得出现 Task 已进入 `WaitingApproval`，但旧 Token 仍有效或资源锁仍被占用的中间状态。

### 10.2 审批时的工作区快照

创建 Approval 时记录：

- `base_head`：Worktree 当前 Git HEAD。
- `workdir`。
- 与本次操作相关的工作区状态摘要。
- 工具名称。
- 参数摘要或 `args_hash`。
- `allow_network`。
- Approval 创建时间。

仅比较 Git HEAD 不足以发现所有工作区变化。

还必须考虑：

- 已跟踪文件的未提交修改。
- 未跟踪文件。
- 与本次操作相关的文件内容变化。
- 显式声明的脚本、配置和直接依赖文件。
- 符号链接及其目标。

快照范围必须定义为本次操作的显式输入依赖闭包。不得尝试静态推断任意脚本所有动态文件访问。

动态依赖无法验证时必须进入人工确认，不得假定快照完整。

快照必须限制文件数量、单文件大小和总字节数。超过限制时应明确失败或进入人工确认，不得静默截断。

### 10.3 Approved 后的恢复流程

审批通过后，严格按以下顺序执行：

1. 校验 Task 当前状态仍为 `WaitingApproval`。
2. 校验 Approval 属于该 Task，且尚未失效或处理。
3. 校验 Worktree 当前 HEAD 与 `base_head` 一致。
4. 校验审批时记录的相关工作区状态摘要未发生冲突。
5. 将 Task 从 `WaitingApproval` 转换为 `Queued`，持久化审批结果。
6. 唤醒 Scheduler。
7. Scheduler 重新调度 Task，并重新竞争该 Task 所需的全部资源锁。
8. Scheduler 成功获取全部资源锁后，再次确认锁仍属于当前 Attempt。
9. Scheduler 校验 Worktree 快照、权限、Approval 有效性和 Operation 参数。
10. Scheduler 原子更新 Task 状态为 `Running`，写入 `task_events` 和 Outbox。
11. 恢复执行，并为该 Task 签发新的 Scoped MCP Token。
12. 在即将发起原敏感工具调用之前，再次校验 Task 仍为 `Running`、资源锁仍属于当前 Attempt、Approval 仍有效，且工具名、参数摘要、工作目录和网络权限均与审批内容一致。
13. 在同一个数据库事务中签发并消费 45 秒一次性执行票据。
14. 只有上述校验和票据消费成功后，才允许立即调用外部工具。

Scheduler 是唯一允许将 `Queued` 转为 `Running` 的组件。Approval Handler 不得直接启动 Task，也不得绕过 Scheduler 获取锁或签发执行许可。

失败动作必须遵守：

- HEAD 漂移：拒绝恢复，Task 进入 `NeedsHumanCheck`。
- 相关工作区状态摘要不一致：拒绝恢复，Task 进入 `NeedsHumanCheck`。
- 发现未预期的未提交修改或未跟踪文件：拒绝恢复，Task 进入 `NeedsHumanCheck`。
- 不能确认工作区是否安全：拒绝恢复，Task 进入 `NeedsHumanCheck`。
- 进入 `NeedsHumanCheck` 时记录具体原因，撤销 Token，释放资源锁，并写入 Task Event 和 Outbox。
- 不得自动覆盖他人的修改，不得静默重新执行。

### 10.4 批准后重新抢锁失败、超时与取消

批准后重新抢锁是可取消的等待过程。

配置项：

```toml
[task.approval]
lock_wait_timeout_seconds = 60
```

规则：

- 默认等待超时为 60 秒。
- 采用有上限的退避重试。
- 必须支持 CancellationToken。
- 等待期间不持有任何部分资源锁。
- 只有全部资源锁一次性获取成功，才允许进入恢复阶段。

若锁竞争超时：

1. 不消费执行票据。
2. 不执行原工具调用。
3. Task 保持或回退到 `Queued`。
4. Approval 保留为已批准状态，记录授权上下文和有效性。
5. Scheduler 后续重新调度时，必须重新校验 Worktree 快照、锁所有权和 Approval 有效性。
6. 只有满足全部条件后才能签发新的短期执行票据。

若等待期间 Task 已进入 `Cancelled` 或 `Failed`：

1. 立即停止锁竞争。
2. 终止恢复流程。
3. 释放该 Attempt 已获取的全部资源锁。
4. 撤销 Task Token。
5. 不得消费执行票据。
6. 不得调用原工具。
7. 记录恢复终止事件。

用户主动取消时，Task 状态为 `Cancelled`。若其他流程已经将 Task 标记为 `Failed`，则保留 `Failed`，不得回退到 `Queued` 或 `Running`。

### 10.5 一次性执行票据

票据绑定：

```text
task_id
approval_id
operation_id
session_id
tool_name
args_hash
workdir
snapshot_hash
allow_network
expires_at
consumed_at
```

要求：

- 有效期默认 45 秒。
- 一次性使用。
- 票据不预先签发：票据在同一 `BEGIN IMMEDIATE` 事务中签发并消费（§10.3 第 13 步）。“`consumed_at IS NULL` 才可消费”与“`expires_at > now` 才可消费”这两项条件作用于该事务内的签发即消费更新：已存在同 id 票据行（重放或历史行）必须拒绝，不得覆盖；45 秒有效期是所签发行记录的有效窗口。
- 工具名、参数摘要、工作目录、Session 和快照摘要必须与实际调用一致。
- 票据签发与消费必须原子化。
- 票据应在敏感工具调用即将发生、所有前置校验完成后才签发并消费；不得在 Task 恢复为 `Running` 时提前启动 45 秒有效期。
- 票据消费成功后应立即调用对应工具；若调用前仍需执行可能耗时的准备步骤，应将这些步骤前移到签发票据之前。
- 票据必须绑定单次具体工具调用；调用失败或进程中断后不得复用已消费票据。
- 票据消费与 Operation 从 `Pending` 转为 `Executing` 必须在同一个数据库事务内完成。

`args_hash` 必须基于 Canonical JSON 的 SHA-256，不得直接对任意 JSON 序列化结果计算摘要。Canonical JSON 必须明确对象键排序、数值和字符串编码规则。

## 11. SQLite、Event Ledger 与 Outbox

### 11.1 数据库

采用 SQLite WAL + `sqlx`（异步、纯 Rust 查询层，静态链接 bundled SQLite）。

依赖声明（Phase 4 引入，Phase 0 不得提前）：

```toml
sqlx = { version = "0.9", default-features = false, features = [
    "runtime-tokio",
    "sqlite-bundled",
    "macros",
    "migrate",
] }
```

- 必须写 `default-features = false`：默认启用的 `any` 多数据库抽象对本项目无用。
- 必须用 `sqlite-bundled`，不要用 `sqlite`。后者会连带开启 `sqlite-deserialize`、`sqlite-unlock-notify` 与 `sqlite-load-extension`；而 0.9 起扩展加载是 `unsafe` API，既扩大攻击面又引入不必要的编译产物体积。
- `sqlite-bundled` 静态链接 SQLite，不依赖系统版本，避免宿主环境差异。

连接配置必须在代码中显式设置，不得依赖默认值：

```rust
use std::path::Path;
use std::time::Duration;

use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::SqlitePool;

pub async fn open(path: &Path) -> Result<SqlitePool, StorageError> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .busy_timeout(Duration::from_secs(5))
        .foreign_keys(true);

    SqlitePoolOptions::new()
        .max_connections(4)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(options)
        .await
        .map_err(StorageError::from)
}
```

事务规则：

- **写事务必须 `pool.begin_with("BEGIN IMMEDIATE")`，禁止 `pool.begin()`。** `Pool::begin()` 发出的是 `BEGIN`（DEFERRED）：事务以读者身份开始，首次写入时才申请写锁；若期间其他连接提交过，SQLite 无法升级并立即返回 `SQLITE_BUSY`，`busy_timeout` 不会等待，因为等待可能死锁。
- 只读查询可直接用 `&pool` 或 `&mut *conn` 执行，不需要事务。
- SQLite 只有一个写者，提高 `max_connections` 不会提高写吞吐；写路径靠 `BEGIN IMMEDIATE` 串行化，连接数保持在 2～4 即可。
- `sqlx::query*` 的 SQL 参数需要 `&'static str`（`SqlSafeStr`）。动态拼接必须显式 `AssertSqlSafe`，且仅限表名/列名等无法参数化的位置；业务值一律 `bind`。
- 表结构必须通过 `migrations/` 下的编号迁移脚本管理，启动时执行 `sqlx::migrate!("./migrations").run(&pool)`。禁止在运行时用 `PRAGMA table_info` 探测后就地加列。
- 使用 `sqlx::query!` 编译期校验时，CI 必须设置 `SQLX_OFFLINE=true` 并提交 `cargo sqlx prepare` 生成的 `.sqlx/` 目录，否则离线环境与 Phase 4 验收会因缺少数据库连接而失败。

数据库至少包含：

```text
sessions
tasks
task_events
attempts
outbox
resource_locks
approvals
sandbox_tickets
operations
idempotency_keys
engine_configs
```

`sandbox_tickets` 是审批一次性执行票据表，与 Docker Sandbox 无关。

所有数据库访问必须通过 `adapters/storage/`。

### 11.2 Task 状态事务不变量

所有重要 Task 状态变化必须在一个数据库事务中完成，且该事务必须是 `BEGIN IMMEDIATE`：

```sql
BEGIN IMMEDIATE;
  UPDATE tasks SET status = ?, updated_at = ? WHERE id = ? AND status = ?;
  INSERT INTO task_events (task_id, seq, kind, payload, created_at) VALUES (?, ?, ?, ?, ?);
  INSERT INTO outbox (event_id, topic, payload, created_at) VALUES (?, ?, ?, ?);
COMMIT;
```

要求：

- Task 状态更新与事件记录不能分开提交。
- Outbox 记录必须与对应状态变更处于同一事务。
- 事务失败时三者全部回滚。
- 不允许先更新 Task，再异步补写事件或 Outbox。
- 状态迁移必须使用带前置状态的条件更新并校验影响行数，不得先 `SELECT` 校验再无条件 `UPDATE`。
- `task_events.seq` 在单个 Task 内单调递增，由事务内 `MAX(seq)+1` 或专用计数列产生，并配合唯一索引 `(task_id, seq)` 防重。
- `seq` 必须在写入事件的同一事务内取号：不得在事务外预取，也不得在事务内写入多个事件时复用同一个号。
- 唯一索引冲突时必须回滚整个事务并重试，不得忽略冲突或改写既有事件。

示例：

```rust
let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

let moved = sqlx::query(
    "UPDATE tasks SET status = ?, updated_at = ? WHERE id = ? AND status = ?",
)
.bind(next.as_str())
.bind(now)
.bind(task_id.as_str())
.bind(current.as_str())
.execute(&mut *tx)
.await?
.rows_affected();

if moved != 1 {
    tx.rollback().await?;
    return Err(StorageError::ConcurrentStateChange {
        task_id: task_id.to_owned(),
    });
}

// 在同一事务内取号：单调递增 + 唯一索引 (task_id, seq) 防重。
let seq: i64 = sqlx::query_scalar(
    "SELECT COALESCE(MAX(seq), 0) + 1 FROM task_events WHERE task_id = ?",
)
.bind(task_id.as_str())
.fetch_one(&mut *tx)
.await?;

// 在同一事务中写入 Task Event 和 Outbox。
sqlx::query(
    "INSERT INTO task_events (task_id, seq, kind, payload, created_at)
     VALUES (?, ?, ?, ?, ?)",
)
.bind(task_id.as_str())
.bind(seq)
.bind(kind.as_str())
.bind(&payload_json)
.bind(now)
.execute(&mut *tx)
.await?;

sqlx::query(
    "INSERT INTO outbox (event_id, topic, payload, created_at)
     VALUES (?, ?, ?, ?)",
)
.bind(event_id.as_str())
.bind(topic)
.bind(&event_json)
.bind(now)
.execute(&mut *tx)
.await?;

tx.commit().await?;
```

### 11.3 Outbox 语义

Outbox 采用至少一次投递语义：

- Outbox Publisher 负责发布未处理事件。
- 发布成功后标记为已处理。
- 崩溃后允许重复发布。
- Consumer 必须根据 `event_id` 实现幂等。
- 不得宣称 Exactly Once。

### 11.4 Operations 副作用账本

`operations` 是外部副作用执行的权威账本。

建议字段：

```text
operation_id
task_id
tool_name
args_hash
idempotency_key
status
started_at
finished_at
result_summary
error_summary
created_at
updated_at
```

状态：

```text
Pending
Executing
Succeeded
Failed
Unknown
```

Phase 20 的 Notice 投递同样复用本节的状态机、`Executing -> Unknown` 恢复语义与人工核验词汇，
但记录在独立的 `notice_operations` 表中（通知没有 Task，`operations.task_id` 保持 `NOT NULL`）。

本节以下的人工核验状态、审计表和 Task 收口护栏是 Phase 8 契约（RFC 0093）。实施时必须与
阶段验收记录同步；Phase 7 及之前只按本节其余规则记录 Operation 执行事实。

Phase 8 中 `Unknown` 附带人工核验状态：

```text
Unreviewed
ConfirmedSuccess
ConfirmedFailure
ManuallyClosed
```

未核验状态固定为 `Unreviewed`。人工核验必须落库到独立审计表，至少记录 `operation_id`、
`reviewer`、`reviewed_at`、`review_outcome`、`evidence_type` 和不可猜测的证据摘要或引用；
不把凭据或完整外部响应写入账本。可接受依据只包括：

1. 只读外部状态查询。
2. 幂等结果查询。
3. 与 `task_id`、`attempt_id`、`tool_name` 和 `args_hash` 绑定的人工凭证。

人工确认成功后 Operation 保持 `Unknown`，核验结论为 `ConfirmedSuccess`；人工确认失败后核验
结论为 `ConfirmedFailure`；人工放弃续跑时结论为 `ManuallyClosed`。核验结论不得自动改写
Operation 的执行事实，只作为人工决策依据。

由 [RFC 0095](rfcs/0095-operation-review-and-reconciliation.md) 引入的 §12.4 是本节人工核验要求的限定例外。
符合条件的系统核验同样受下述 Task 收口护栏约束。只有已提交的核验记录才解除该笔 `Unreviewed` 阻断。
`operations.status` 仍为 `Unknown`，不改写 `completed_at`。系统只能提交 `ConfirmedSuccess` 或
`ConfirmedFailure`，不得代为 `ManuallyClosed`，也不得重放原副作用。

表结构：

```sql
CREATE TABLE operations (
    operation_id    TEXT PRIMARY KEY,
    task_id         TEXT NOT NULL,
    tool_name       TEXT NOT NULL,
    args_hash       TEXT NOT NULL,
    idempotency_key TEXT,
    status              TEXT NOT NULL CHECK (status IN
                          ('Pending','Executing','Succeeded','Failed','Unknown')),
    review_status       TEXT NOT NULL DEFAULT 'Unreviewed' CHECK (review_status IN
                          ('Unreviewed','ConfirmedSuccess','ConfirmedFailure','ManuallyClosed')),
    started_at      INTEGER,
    finished_at     INTEGER,
    result_summary  TEXT,
    error_summary   TEXT,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
);

CREATE INDEX idx_operations_task ON operations(task_id, status);

CREATE UNIQUE INDEX idx_operations_idempotency
    ON operations(task_id, tool_name, idempotency_key)
    WHERE idempotency_key IS NOT NULL;

CREATE TABLE operation_reviews (
    review_id       TEXT PRIMARY KEY,
    operation_id    TEXT NOT NULL REFERENCES operations(operation_id),
    reviewer        TEXT NOT NULL,
    reviewed_at     INTEGER NOT NULL,
    review_outcome  TEXT NOT NULL CHECK (review_outcome IN
                      ('ConfirmedSuccess','ConfirmedFailure','ManuallyClosed')),
    evidence_type   TEXT NOT NULL CHECK (evidence_type IN
                      ('ReadOnlyExternalQuery','IdempotentResultQuery','HumanVoucher')),
    evidence_ref    TEXT NOT NULL
);
```

`Executing` 是恢复时的判据：启动对账发现任何仍处于 `Executing` 的行，说明进程在调用外部工具期间退出，结果不可知，必须转 `Unknown`（§12.1）。

Phase 8 Task 收口规则：

1. Task 存在 `Executing` Operation 时，不得进入 `Completed`、`Failed` 或 `Cancelled`。
2. Task 存在未人工核验的 `Unknown` Operation 时，只能进入 `NeedsHumanCheck`，不得直接进入终态。
3. Operation 只有在取得可审计的外部结果，或人工显式核验后，才允许收口为终局状态。
4. `Unknown` 禁止自动转换为成功；人工核验前不得触发重放。
5. 该护栏在持久化 `commit_transition` 边界统一执行，优先于合法 FSM 边；`TaskStateMachine::transition` 只判断状态边，账本护栏必须在同一数据库事务内检查未收口 Operation。存在未收口 Operation 时，唯一允许的新状态是 `NeedsHumanCheck`，或保持当前非终态。
6. 人工核验必须持久化核验结论、核验时间和依据，并记录审计事件；依据可以是只读外部状态查询、幂等结果查询或人工提交的凭证，不得凭推测改写结果。
7. 人工取消 Task 前必须先持久化人工关闭决定；相关 `Unknown` Operation 不得自动改写为成功，仍保持 `Unknown` 并标记为人工关闭。

#### 11.4.1 可信宿主的人工核验 HTTP 入口（由 [RFC 0095](rfcs/0095-operation-review-and-reconciliation.md) 引入）

`POST /api/operations/{operation_id}/review` 只处理有 Task 归属的单笔 Operation。
可信宿主逐请求认证、授权并注入与目标绑定的脱敏身份。缺少有效授权时，在解析正文和访问存储前
统一返回 `401`。独立服务默认不提供认证器。客户端不得指定审查者、Task、核验 ID 或时间。

正文仅含 `outcome`、`evidence_type` 和 `evidence_ref`。宿主通过内部只读查询取得目标归属，
已授权请求查无目标时返回 `404`。宿主核实证据摘要或受控引用与目标及结论的绑定，拒绝证据正文、
凭据和敏感路径。只将核实过的引用原样交给 `OperationReviewHostService::submit`。

`OperationReviewRepository::submit` 是唯一写入口。仅当目标仍为 `Unknown` 且 `Unreviewed`、
所属 Task 仍为 `NeedsHumanCheck` 且同一 Task 没有其他 `Executing` 或未核验的 `Unknown` 时，
才允许在同一 `BEGIN IMMEDIATE` 事务内写入核验、更新 `review_status`、迁移 Task、写入审计与
Outbox 并清理资源。三种结论均保留原始 `Unknown`。重新入队要求该 Task 所有 `Unknown` 的核验
结论均为 `ConfirmedSuccess`。满足条件的确认成功进入 `Queued`，确认失败或人工关闭
进入 `Cancelled`，不得自动重放。提交成功返回 `204`，状态冲突返回 `409` 且不产生部分写入。

### 11.5 外部工具调用的持久化顺序

每次可能产生外部副作用的工具调用必须遵循以下顺序。

**步骤 A：执行前准备**

在单个数据库事务内完成：

1. 校验 Task 状态为 `Running`。
2. 校验资源锁仍属于当前 Attempt。
3. 校验 Permission Decision。
4. 校验 Approval 和一次性执行票据的绑定关系。
5. 校验票据未过期、未消费，且工具名、参数摘要、工作目录、Session 和快照摘要均匹配。若票据尚不存在（§10.5 的不预签发路径），则同一事务按 §10.3 第 13 步签发票据，这些条件在签发即消费的更新上校验。
6. 插入 `operations`，状态为 `Pending`。
7. 消费一次性执行票据，将其标记为已消费；票据尚不存在时，在同一事务内签发并标记为已消费。
8. 将 Operation 状态从 `Pending` 条件更新为 `Executing`。
9. 写入 Operation 对应的 Task Event。
10. 需要对外发布时，在同一事务写入 Outbox。
11. 提交事务。

**票据消费、Operation 的 `Pending -> Executing`、相关事件和 Outbox 必须处于同一个 `BEGIN IMMEDIATE` 事务。** 任何一步失败，整个事务回滚；不得出现票据已消费但 Operation 尚未进入 `Executing`，或 Operation 已进入 `Executing` 但票据仍可重复消费的情况。

实现骨架：

```rust
let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;

// 1. 在事务内校验并消费一次性执行票据。
// UPDATE 必须带上未消费、未过期及绑定字段条件。
let consumed = sqlx::query(
    "UPDATE sandbox_tickets
     SET consumed_at = ?
     WHERE ticket_id = ?
       AND consumed_at IS NULL
       AND expires_at > ?
       AND task_id = ?
       AND approval_id = ?
       AND operation_id = ?
       AND session_id = ?
       AND tool_name = ?
       AND args_hash = ?
       AND workdir = ?
       AND snapshot_hash = ?",
)
.bind(now)
.bind(ticket_id)
.bind(now)
.bind(task_id.as_str())
.bind(approval_id.as_str())
.bind(operation_id.as_str())
.bind(session_id.as_str())
.bind(tool_name)
.bind(args_hash.as_str())
.bind(workdir)
.bind(snapshot_hash)
.execute(&mut *tx)
.await?
.rows_affected();

if consumed != 1 {
    tx.rollback().await?;
    return Err(OperationError::TicketInvalidOrConsumed);
}

// 2. 创建 Operation。
sqlx::query(
    "INSERT INTO operations (operation_id, task_id, tool_name, args_hash,
                             idempotency_key, status, created_at, updated_at)
     VALUES (?, ?, ?, ?, ?, 'Pending', ?, ?)",
)
.bind(operation_id.as_str())
.bind(task_id.as_str())
.bind(tool_name)
.bind(args_hash.as_str())
.bind(idempotency_key)
.bind(now)
.bind(now)
.execute(&mut *tx)
.await?;

// 3. 原子认领 Operation。
let claimed = sqlx::query(
    "UPDATE operations
     SET status = 'Executing', started_at = ?, updated_at = ?
     WHERE operation_id = ? AND status = 'Pending'",
)
.bind(now)
.bind(now)
.bind(operation_id.as_str())
.execute(&mut *tx)
.await?
.rows_affected();

if claimed != 1 {
    tx.rollback().await?;
    return Err(OperationError::NotClaimable {
        operation_id: operation_id.to_owned(),
    });
}

// 4. 在同一事务内生成 seq 并写入 Operation Event。
// seq 必须在事务内按 task_id 取当前最大值加一（见 §11.2），配合唯一索引 (task_id, seq) 防重；
// 同一事务内后续写入的事件必须重新取号，不得复用本值。
let seq = sqlx::query_scalar::<_, i64>(
    "SELECT COALESCE(MAX(seq), 0) + 1 FROM task_events WHERE task_id = ?",
)
.bind(task_id.as_str())
.fetch_one(&mut *tx)
.await?;

sqlx::query(
    "INSERT INTO task_events (task_id, seq, kind, payload, created_at)
     VALUES (?, ?, ?, ?, ?)",
)
.bind(task_id.as_str())
.bind(seq)
.bind("OperationExecuting")
.bind(&event_payload)
.bind(now)
.execute(&mut *tx)
.await?;

// 如需发布事件，在这里写入 Outbox。

tx.commit().await?;

// 只有事务成功提交后，才允许调用外部工具。
```

**步骤 B：执行外部工具**

事务成功提交后，才允许调用实际工具。

不得在事务提交前发起外部调用。Adapter 不得绕过 Operation Ledger 或票据消费流程直接执行高风险工具。

**步骤 C：记录结果**

工具返回后，在事务内：

1. 更新 Operation 为 `Succeeded` 或 `Failed`；结果无法确认时记录为 `Unknown`（与 §17.5 第 9 条同一口径）。
2. 写入 Operation 对应事件。
3. 如需发布事件，在同一事务写入 Outbox。
4. 提交事务。

工具返回失败不必然意味着没有产生副作用。对于无法确定外部操作是否已生效的情况，必须记录为 `Unknown`，不能简单归类为 `Failed` 后自动重放。

步骤 C 第 2 条写入的事件与步骤 A 一样需要在同一事务内重新生成 `seq`，不得复用步骤 A 中已用过的序号。

### 11.6 幂等性

- 每次 Operation 有独立 `operation_id`。
- 外部工具支持幂等键时，传递 `idempotency_key`。
- 相同逻辑操作不能因重启被重复派发。
- 对不支持幂等的外部工具，Runtime 不能伪造 Exactly Once 保证。
- 无法确认执行结果时进入 `Unknown`，由恢复流程决定是否需要人工检查。

## 12. 崩溃恢复与启动对账

启动时执行 `startup_reconciliation`。

### 12.1 Operation 优先对账

首先扫描所有未决 Operation：

- `Pending`：只有能证明外部工具尚未被调用时，才允许按安全策略重新调度。
- `Executing`：统一标记为 `Unknown`。
- `Succeeded`：保持原状态。
- `Failed`：保持原状态。
- `Unknown`：不得自动重放。

`Executing` 表示 Runtime 已持久化执行意图，但不能证明外部工具是否实际执行。

因此，禁止将 `Executing` 自动改回 `Pending`。

`Executing -> Unknown` 必须持久化，并记录恢复事件。

Pending 能够证明外部调用尚未派发，依赖以下实现不变量：

- 外部调用只能发生在 `Pending -> Executing` 成功提交之后。
- `Pending -> Executing` 和执行事件在同一事务内提交。
- Adapter 不得绕过 Operation Ledger 直接调用外部工具。
- 不得在事务提交之前启动外部调用。

在满足以上不变量时，重启后仍为 `Pending` 才能证明外部工具尚未派发。若实现无法证明这些条件，必须进入 `NeedsHumanCheck`，不得自动重放。

### 12.2 Task 恢复规则

| Task 情况 | 恢复策略 |
|---|---|
| Running，且没有不确定副作用 | Queued |
| Running，存在 Executing / Unknown Operation | NeedsHumanCheck |
| Running，存在已成功副作用且后续状态不确定 | NeedsHumanCheck |
| WaitingApproval | NeedsHumanCheck |
| Completed | 保持 |
| Failed | 保持 |
| Cancelled | 保持 |
| NeedsHumanCheck | 保持 |

只要 Task 存在 `Executing` Operation 在重启对账时被标记为 `Unknown`，所属 Task 必须进入 `NeedsHumanCheck`。

不能仅通过 `side_effect: bool` 判断恢复安全性，必须以 Operation 级别账本为准。

### 12.3 清理

启动对账还必须：

- 清理过期资源锁。
- 清理所属 Task 已非 Running 的孤儿资源锁。
- 关闭或标记孤儿 Approval。
- 撤销所有无法确认归属或生命周期的旧 Task Token。
- 对未完成 Outbox 继续至少一次投递。
- 对账过程必须幂等，多次启动执行结果应一致。

### 12.4 启动后的只读核验（由 [RFC 0095](rfcs/0095-operation-review-and-reconciliation.md) 引入）

§12.1～§12.3 的持久化对账先独立提交。服务每次启动最多运行一轮只读核验。候选必须是 Task 唯一的
未决操作，状态为 `Unknown + Unreviewed`，Task 仅因此处于 `NeedsHumanCheck`。允许其他已确定
完成的操作。提交事务内重验原始外部关联、归属和唯一挂起原因，排除其他 `Executing`、`Unknown`
或未决操作、妨碍安全重新入队的历史核验及其他挂起原因。工具须通过 `ToolGovernance` 显式绑定
可信只读核验器，且原操作具备可证明的外部关联。默认无绑定。

首次恢复时，只有因单笔操作从运行态挂起、无未决审批且不涉及子任务编排或派发的 Task，才可在
清理审批前把 `sole_operation_digest` 记入 `reconciled` 事件。摘要绑定操作、Task、Attempt、工具、
参数摘要、原始关联键和创建时间，不向事件写入原始键。历史记录缺少证明时不补造。
核验时要求最新事件仍为该次迁移。持锁期间只复核预载的外部关联凭证，不发起外部查询。

每轮最多选取 32 笔、并发最多 4 笔，每笔至多查一次且限时 2 秒，整轮限时 10 秒。外查不持有数据库事务。
仅当健康、完整且具备最终性的查询能唯一证明原操作成功，或能权威证明该操作从未生效时，才允许通过
`OperationReviewRepository::submit` 提交 `ReadOnlyExternalQuery` 证据、受控引用和脱敏系统身份。
核验、审计、Outbox、Task 转移和资源清理必须由同一事务保护。成功回到 `Queued` 等待正常调度校验，
确认未生效转入 `Cancelled`。无法保证事务护栏、空列表、查询失败、覆盖不全或证据存疑时不提交，
保留人工路径。已提交的核验不得重复，也不得据此自动恢复后续进度不明的 Task。

## 13. Context 与 Memory（Phase 5）

Phase 5 才实现，不阻塞 MVP。

初期采用：

- Markdown 文件。
- Git 版本审计。
- SQLite FTS5 检索。
- 不急于引入 Vector DB。

Memory 分类：

```text
workspace/
  memory/
    core.md
    projects/
    insights/
    archive/
```

设计要求：

- 记忆记录来源、更新时间和确认状态。
- 不将 Agent 推测直接当作用户长期事实。
- Memory 与程序源码、Task 账本物理隔离。
- 程序版本回滚不影响用户记忆。
- ContextManager 负责固定槽位预算、历史压缩、Artifact Offloading 和 Session Rotation。
- 支持 DLP 检查、Forget 操作和归档。
- Markdown 是 Memory 的 source of truth；SQLite FTS5 是派生检索索引，不是权威存储。

参考 Token 预算：

| Context Slot | 参考预算 |
|---|---:|
| Identity | 500 tokens |
| Core Memory | 1500 tokens |
| Dynamic Scope | 2000 tokens |
| Working History | 2000 tokens |
| Retrieval | 1000 tokens |

采用 5-slot Context Budget 管理上下文预算。Session Rotation 的轮数和字符数不能作为唯一阈值，最终应基于 Token 预算和模型上下文窗口决定。

长内容应通过 Artifact Offloading 保存为外部 Artifact，并在 Context 中保留引用和摘要，避免将大段内容持续堆入 Prompt。

## 14. Worktree 与受限子进程（Phase 5～6）

### 14.0 进程生命周期边界

- ACP 子进程必须由同一个 Adapter 拥有启动、协议管道、stderr 捕获、取消和进程树回收职责；这些职责不得分散到 Engine、Session 和调用方之间。
- Unix 启动时必须建立独立进程组，终止时向进程组发送 `TERM` / `KILL`；Windows 不得只杀直接子进程，当前实现使用 §5.2 的强制树回收等价机制。
- stderr 捕获必须防止不可信子进程耗尽内存：Adapter 只保留 stderr 的字节计数（饱和计数），不保留任何文本，因此不设文本上限，也没有截断标记；stderr 文本不得进入内存缓冲、领域错误、日志或事件。
- 关闭顺序必须是 stdin EOF → 有界等待 → 分级强制回收 → 有界 reap；任何阶段不得无限阻塞 `close()`。
- 调用方只能看到领域错误与有界诊断摘要（退出状态、stderr 字节数），不得拿到 stderr 文本、原始无限流或继承子进程环境。

### 14.1 分层隔离

**Skill：Git Worktree**

- 每个 Task 一个独立 Worktree。
- 隔离文件修改。
- 便于 Diff、Review、回滚和 HEAD 校验。

Skill 是版本与工作区隔离，不是安全沙箱。

**Tool：受限子进程**

- 最小环境变量。
- 工作目录限制。
- 命令白名单或策略检查。
- 超时和 Cancellation。

Tool 是误操作防护边界，不是对抗恶意代码的安全沙箱。

Docker Sandbox 不属于默认运行时能力，不得默认装配或隐式启用。启用前必须先提交 RFC，明确威胁模型、
生命周期归属、文件系统与网络隔离、CPU / 内存 / 进程数限制、挂载边界、崩溃遗留处理、清理与
失败语义，并重新评估与 Skill / Tool 的关系。唯一的例外是 Phase 21 的 Tool 工具验证：RFC 0268 修订 v2
完成了上述修订，因此当且仅当 `[evolution]` 已配置时，Composition 可以为 Tool 验证管道装配现有
Docker Sandbox Adapter；其他任何路径都不得装配或自动选择它。

### 14.2 Worktree 生命周期

- Task 创建或准备执行时创建/分配 Worktree。
- Task 之间默认不共享可写 Worktree。
- Approval 创建时记录 Worktree 状态快照。
- Approval 恢复前校验 HEAD 和工作区变化。
- Task 完成后保留必要 Artifact 和 Diff。
- Worktree 清理不得删除用户源仓库中的未提交修改。
- 禁止无条件执行 `git reset --hard`。
- 清理操作必须限定在 Runtime 自己创建和管理的 Worktree 范围内。

## 15. 技术栈与依赖分阶段引入

### 15.1 基础技术栈

| 用途 | 技术 | 引入阶段 |
|---|---|---|
| Async Runtime | Tokio | Phase 0 |
| Cancellation | tokio-util | Phase 1 |
| Async Traits | async-trait | Phase 0 |
| Serialization | Serde / serde_json | Phase 0 |
| Error | thiserror + anyhow | Phase 0 |
| Logging | tracing | Phase 0 |
| ID | UUID（确有需要时） | Phase 0 |
| Hash | SHA-256 / sha2 | Phase 4 |
| Test Isolation | tempfile | Phase 0（测试依赖） |

### 15.2 后续阶段依赖

| 用途 | 技术 | 引入阶段 |
|---|---|---|
| ACP | agent-client-protocol | Phase 1 |
| MCP | rmcp | Phase 2 |
| CSPRNG | getrandom | Phase 2（Scoped Token） |
| HTTP Client | Reqwest | Phase 1（需要时） |
| 进程组信号 | rustix（仅 Unix；Windows 无进程组） | Phase 1（ACP 子进程树回收） |
| Database | sqlx 0.9 + SQLite | Phase 4 |
| HTTP Server | Axum | Phase 6 |
| Test Router | tower | Phase 6（仅测试） |
| Test Body Reader | http-body-util | Phase 6（仅测试） |
| SSE Stream | futures-util + tokio-stream | Phase 6 |
| Test Runner | cargo-nextest（待实施时核实） | Phase 7 |
| Storage Driver | SQLite | Phase 8（仅 Operation Ledger 人工核验扩展；不引入新驱动） |
| Trusted Host Integration | Runtime domain contracts | Phase 9（不新增身份存储、认证协议、权限模型、存储驱动或外部集成依赖） |
| Review Retention Boundary | Runtime domain contracts | Phase 10（不新增依赖、存储 schema、后台清理、HTTP API、CLI、SDK、外部副作用或部署能力） |
| Retention Execution Outcome Boundary | Runtime domain contracts | Phase 11（不新增依赖、存储 schema、执行器、调度器、HTTP API、CLI、SDK、外部副作用或部署能力） |
| Host Integration Boundary | Runtime domain contracts | Phase 12（不新增依赖、存储 schema、执行器、调度器、HTTP API、CLI、SDK、外部副作用或部署能力） |
| Durable Host Repository Persistence | 现有 SQLite / sqlx | Phase 13（不新增依赖或存储驱动；仅实现 Phase 12 契约的持久化 Adapter） |
| Trusted Host API Boundary | 现有 runtime / storage 契约 | Phase 14（不新增依赖、认证协议、权限模型、Runtime 执行器或外部副作用） |
| Trusted Host HTTP Transport | 现有 Axum | Phase 15（仅暴露 Phase 14 status / outcome API；不新增 Runtime 执行权或外部副作用） |
| Trusted Host Audit Projection | 现有 runtime / storage 契约 | Phase 16（只读、脱敏、分页；不新增依赖、认证协议、权限模型、Runtime 执行器或外部副作用） |
| Trusted Host Audit HTTP Transport | 现有 Axum | Phase 17（仅暴露 Phase 16 审计投影；不新增依赖、认证协议、权限模型、Runtime 执行器或外部副作用） |
| Runtime Closure | 现有 Tokio / Axum / SQLite | Phase 18（优先复用现有依赖；补齐 Outbox、审批恢复、SSE、监控与 trusted-host 路由的生产装配） |
| Zero-Cost Signal Ingestion | 现有 Tokio / Reqwest / SQLite；`cap-primitives 4.0.3`（仅 Windows） | Phase 19（目录与 Feed 信号源；显式启用已有依赖的 feature：`tokio` 的 `net`（Feed 校验 DNS 解析器）与 `rustix` 的 `fs` 与 `std`（Unix 目录源，`std` 提供目录迭代、标准库路径与 I/O 错误适配，见 RFC 0229 §6）；按 RFC 0229 A3 唯一新增 Windows 直接依赖 `cap-primitives = "=4.0.3"`，用于句柄相对打开、重解析点拒绝与文件身份读取，`Cargo.lock` 仅随之更新） |
| Quiet Proactivity and Notice Delivery | 现有 Tokio / SQLite / Axum | Phase 20（确定性门控、Inbox、Notice Outbox；具体外部通道需单独 RFC） |
| Controlled Evolution | 现有 Worktree / Docker Sandbox / approval contracts | Phase 21（Skill/Tool/Core；不新增依赖；Tool 经既有 Docker `Sandbox` Port 验证；默认不允许 Core 自动合并，不新增隐式代码修改权；契约见 RFC 0268） |
| Process Supervisor | 优先 Rust 标准库与现有 HTTP 能力 | Phase 22（boot identity、假活检测、单次受控回退；新增依赖前必须 RFC） |
| Declarative Agent Orchestration | `yaml_serde 0.10.7`（YAML 组织维护的 `serde_yaml` 维护分支） | Phase 23（统一配置解析器：用于 Adapter 解析 Agent 声明目录、操作者设置文件与 Supervisor `--config`；重复键报错、未知 tag 保留，满足 fail-closed 校验；契约见 RFC 0006 与 RFC 0269 §4b） |
| Evaluation Harness | 现有 Tokio / serde / serde_json / sha2 能力 | Phase 24（仅 `tools/octog-eval` dev-only 工具 crate；不新增产品依赖、生产接口或运行模式；契约见 RFC 0015） |

依赖必须按阶段引入，不得在 Phase 0 提前添加尚未使用的重型 SDK。

### 15.3 SDK 使用规则

- 使用官方 Rust SDK，不自行实现 ACP/MCP 协议。
- 开始对应阶段前，检查所选 SDK 当前版本、Rust 版本要求、API 和示例。
- 依赖版本写入 Cargo.toml 和 Cargo.lock。
- 对尚未确认的 API，先做最小 Spike，再进入正式 Adapter 实现。
- 不得根据文档印象猜测 SDK API。
- 不得为了提前占位而引入尚未使用的依赖。

## 16. 分阶段交付计划

必须严格按阶段实施。当前阶段测试和架构检查未通过，不得进入下一阶段。

本节描述阶段目标、交付内容和验收边界，不维护具体 PR 编号、PR 状态或 Review 记录。

阶段验收证据（精确 SHA、PASS / FAIL / BLOCKED / NOT_RUN）记录在对应 Issue 的关闭评论中；
仓库不保留 `PHASE<N>_REPORT.md` 阶段报告文件，也不另设实施计划文档。

### Phase 0：项目骨架与核心契约

交付：

- Cargo Workspace。
- `AGENTS.md`。
- `docs/PROJECT_SPEC.md`。
- Contracts 类型和 Traits。
- 强类型 `AgentEvent`。
- `TaskStatus` 和 `task_fsm.rs`。
- `EffortRouter`。
- `tools/archcheck`（`octog-archcheck` 二进制）：对根产品包与 `crates/` 下每个产品 crate 逐个检查：
  - 全量代码路径扫描下的分层依赖方向（含内联路径、raw identifier 与 `super` 链）。
  - `bootstrap/` 装配点文件级限制。
  - `contracts/` 纯度。
  - 存储驱动位置。
  - Phase 0 依赖范围与 workspace `exclude` 检查。
  - 录制语料与负控测试。
- 基础单元测试。

Phase 0 允许的产品 crate 直接依赖：

- `tokio`
- `async-trait`
- `serde`
- `serde_json`
- `thiserror`
- `anyhow`
- `tracing`
- `uuid`：仅当 Phase 0 的领域 ID 类型、接口签名或测试确实需要生成/表示 UUID 时引入。如果 Phase 0 使用字符串 ID 或尚不需要生成 ID，则不得为了预先占位而引入。

测试依赖：

- `tempfile`

**Phase 0 不得引入 `tokio-util`，也不实现 `CancellationToken` 机制。** Phase 0 尚无需要支持统一协作式取消的长时间运行 Agent 执行流程；相关能力在 Phase 1 随 Engine 实现一并引入。

Phase 0 不得引入 `sha2`。Canonical JSON 摘要及其 SHA-256 计算属于 Phase 4 的审批票据/副作用安全实现；届时再引入 `sha2`，并与 Canonical JSON 规范及测试一起实现。

除上述明确列出的依赖外，只有在 Phase 0 的实际代码确实需要时才增加其他依赖，并必须在阶段验收记录中说明原因。不得提前引入 Phase 1～6 才使用的 Crate，也不得为了“基础技术栈完整”而提前添加尚未使用的依赖。

上述清单管辖根产品包与 `crates/` 下的产品 crate。`tools/` 下的工具 crate（当前为 `tools/archcheck`）不参与产品运行，其依赖只服务构建与门禁，不受产品依赖清单限制；但依赖名称、锁定版本、用途与许可证必须在 PR 中列明，且不得被产品 crate 引用。

Phase 0 禁止引入：

- `tokio-util`
- `agent-client-protocol`
- `rmcp`
- `sqlx`
- `axum`
- `tower`（仅测试路由分发）
- `http-body-util`（仅测试读取响应体）
- `futures-util`（SSE 流转换）
- `tokio-stream`（通道到 SSE 流的适配）
- `reqwest`
- `sha2`

不实现：

- ACP Adapter。
- MCP Server。
- SQLite Repository。
- Scheduler。
- ResourceArbiter。
- ApprovalControl。
- 统一 CancellationToken 机制。

### Phase 1：双引擎与取消传播

交付：

- EngineCatalog。
- EngineSelector。
- AcpEngine。
- ModelProviderEngine。
- ACP 环境隔离。
- ACP 握手超时和秒退处理。
- ACP Tool Name 归一化。
- Engine Event 转换。
- Effort 不支持时的降级行为。
- 统一 CancellationToken 机制。
- ACP 子进程、ModelProvider 请求、Tool Loop 和 Session 生命周期的 Cancellation 传播。

引入 `tokio-util` 和 ACP SDK；仅在 ModelProviderEngine 实际需要时引入 Reqwest。

### Phase 2：MCP 与权限

交付：

- InternalToolSpec Registry。
- RMCP Server。
- Scoped Token。
- Task Token 生命周期管理。
- Track Scope 校验。
- Permission Interceptor。
- AutoAllow / HardDeny / AskHuman。
- Token 撤销与持久化状态检查接口。

引入 RMCP SDK。

### Phase 3：双 Track 与调度

交付：

- InteractiveTrack。
- ChatSessionPool。
- BackgroundTrack。
- Express / Standard / Batch 队列。
- FIFO + 冲突感知调度。
- Cancellation 传播。
- 同 Session 并发 Prompt 拒绝机制。
- SessionBusy 错误及其测试。

### Phase 4：持久化与安全恢复

交付：

- SQLite WAL。
- Task Repository。
- Task Events。
- Attempt 生命周期与 `attempts` 表。
- Outbox。
- Operations Ledger。
- Idempotency。
- ResourceArbiter。
- ApprovalControl。
- 45 秒一次性执行票据。
- Worktree 状态校验接口。
- `startup_reconciliation`。
- 100 Task 锁竞争压力测试。
- 崩溃注入测试。

引入 `sqlx` 0.9（`sqlite-bundled`，见 §11.1）+ SQLite，以及用于 Canonical JSON 摘要计算的 `sha2`。`sha2` 仅在 Phase 4 的摘要实现实际开始时加入依赖，不得提前放入 Phase 0。

**Phase 4 完成后，octog 达到第一个 MVP。**

### Phase 5：Context、Memory 与 Worktree

交付：

- ContextManager。
- 5-slot Context Budget。
- Session Rotation。
- Artifact Offloading。
- Markdown Memory。
- Git 审计。
- DLP / Forget / Archive。
- SQLite FTS5。
- Git Worktree Adapter。

### Phase 6：服务化

交付：

- Axum HTTP/SSE。
- Watchdog。
- 任务管理 API。
- 运行状态监控。

### Phase 7：部署、观测与端到端发布

交付：

- 服务启动生命周期：配置加载、信号处理、优雅停机与就绪/健康检查。
- HTTP Server 装配：将 Axum Router、SSE、Watchdog、监控与任务 API 组装为可运行服务。
- 观测基础：结构化日志、指标导出、事件审计与安全日志脱敏。
- 端到端冒烟：本地配置启动服务，验证任务创建、查询、取消、监控快照与 SSE。
- 发布工件：平台二进制、配置样例、部署说明与回滚步骤。
- 阶段验收记录：对应 Issue 的关闭评论。

Phase 7 只做运行编排与可观测性，不新增 Agent Engine、权限模型、存储 schema 或安全语义。

### Phase 8：Operation Ledger 人工核验与收口

交付：

- `operations.review_status` 与 `operation_reviews` 表的迁移。
- Operation Review Repository：在同一 `BEGIN IMMEDIATE` 事务内完成核验写入、Operation 收口与
  Task 迁移。
- `Executing` 与未人工核验 `Unknown` Operation 的 Task 收口护栏。
- 确认成功、确认失败与人工关闭三类核验路径，及其对应的审计事件与安全事件。
- 清理 `NeedsHumanCheck` Task 的资源锁、票据与审批，并保证清理动作可审计。
- 阶段验收记录：对应 Issue 的关闭评论。

Phase 8 不新增外部副作用、Agent Engine、权限模型、HTTP API 或部署能力。`Unknown` 结果仍禁止
自动重放或自动判定成败；人工核验必须给出 §11.4 允许的证据类型，并在持久化核验与收口后才能
释放资源。

### Phase 9：Operation Review 可信宿主边界

交付：

- 可信宿主接入契约：宿主先认证并授权操作者，再构造并校验 Phase 8 的
  `OperationReviewRequest`。
- 审查者身份边界：宿主把稳定用户标识、角色或有限显示名归约为非空、非空白且不泄露凭据、联系
  信息、组织结构或敏感路径的脱敏身份；该映射不等于认证。
- Port 前输入校验：核验 id、Operation id、Task id、核验结论、证据类型、证据引用、审查者身份
  与 epoch 毫秒时间必须完整、类型正确、非空白，且证据引用不含证据正文、凭据、模型输出或敏感
  路径。
- 幂等与拒绝语义：`review_id` 是宿主生成的幂等键；失败事务不得留下持久化结果，提交后重复
  `review_id` 和对已核验 Operation 的新核验都必须拒绝，写 Port 不返回首次结果。
- 阶段验收记录：对应 Issue 的关闭评论。

Phase 9 不新增 HTTP API、CLI、SDK、身份存储、认证协议、权限模型、外部副作用、Agent Engine、
存储驱动或部署能力。它不改变 Phase 8 状态机、事务原子性、`Unknown` 禁止重放语义，也不允许宿主
绕过 `OperationReviewRepository`、Task FSM 或事务护栏执行状态迁移或清理。

### Phase 10：Operation Review 保留与清除边界

交付：

- 可信宿主的保留策略输入契约：策略只描述已核验 Operation 的保留期、保留窗起点选择与清除
  动作，不携带凭据、完整证据正文、未脱敏路径或授权上下文。
- Port 前策略校验：保留期必须是正且可表示的毫秒时长；保留窗起点必须是可表示的 epoch 毫秒
  时间戳，且必须来自注入时钟或
  已持久化的不可变核验时间；保留窗终点必须是可表示的 epoch 毫秒；策略必须明确清除动作，禁止
  空操作或负值、溢出、零长度与非确定的时间推导。
- 宿主清除边界：宿主负责授权、策略版本控制、选择目标、记录计划、执行清除并核验结果；Runtime
  不在本阶段实现调度器、扫描器、后台任务或默认保留策略。
- 幂等计划与失败语义：相同策略输入和起点映射到相同的清除计划；校验失败不产生计划、审计事件
  或副作用；清除失败不得重放任何 `Unknown` Operation，也不得推断或改写核验结论。
- 最小保留记录契约：清除引用载荷后仍必须保留脱敏审查者、脱敏证据类型与摘要引用、核验结论和
  核验时间，足以审计“谁在何时依据何种证据类别给出结论”，不要求保留证据正文或可反查身份。
- 阶段验收记录：对应 Issue 的关闭评论。

Phase 10 只定义契约与验收边界，不在契约 PR 中实现产品代码。它复用 Phase 8/9 的事务、核验和
脱敏边界，不新增依赖、存储 schema、迁移、外部副作用、Agent Engine、权限模型、HTTP API、CLI、
SDK、后台任务、调度器、部署能力或默认保留策略。

### Phase 11：Retention Execution Outcome Boundary

交付：

- 可信宿主清除执行契约：宿主先认证并授权操作者，再基于 Phase 10 的 sanitized 清除计划执行
  目标选择和不可逆删除；具体目标、目标索引、凭据与证据正文必须留在宿主内。
- 宿主持有的执行尝试记录契约：稳定 attempt id、关联的 sanitized plan、注入时钟时间、
  sanitized target-selection digest 和执行结果共同构成最小可审计执行事实；该记录不替代或
  改写 `operation_reviews` 的权威核验事实。
- Port 前执行结果校验：attempt id 和 sanitized target-selection digest 必须非空且有明确长度
  上限；时间必须来自注入时钟并可表示为 epoch 毫秒；结果必须是 `Succeeded`、`Failed` 或
  `Unknown`，缺失结果不得解释为成功。
- 确定性与失败语义：同一 attempt id 绑定同一 sanitized plan 和 target-selection digest；重复
  提交同一 attempt 不得产生第二次外部删除；崩溃、取消、超时、部分失败或结果不确定必须归类为
  `Unknown`，禁止自动重试、推断成败、改写核验结论或回放 `Unknown` Operation。
- 宿主必须在任何不可逆删除之前原子创建 attempt reservation；同一 attempt id 的并发首次提交
  只能有一个请求获得执行权，失败者只能读取既有状态或进入人工检查。
- 阶段验收记录：对应 Issue 的关闭评论。

Phase 11 只定义契约与验收边界，不在契约 PR 中实现产品代码。它复用 Phase 10 的 validated
policy 与 sanitized plan，不新增依赖、存储 schema、迁移、Runtime 执行器、调度器、后台任务、
默认保留策略、HTTP API、CLI、SDK、Agent Engine、权限模型或部署能力。

### Phase 12：Host Integration Boundary

目标：定义可信宿主组合 Phase 9～11 边界的只编排契约。宿主负责认证、授权、目标选择、
不可逆删除和失败证据；Runtime 只接受已信任请求，校验 plan 与 attempt binding，把 durable
reservation 与 outcome 记录委托给宿主 Repository Port，并提供只读状态投影。

交付：

- Trusted-host orchestration request / status contract。
- Durable reservation repository Port（仅契约，不落库）。
- Outcome persistence Port（仅契约，不落库）。
- 不改写 review facts、不改 Task 状态、不自动重试 `Unknown` 的编排服务。
- 阶段验收记录：对应 Issue 的关闭评论。

Phase 12 不新增依赖、存储 schema、迁移、Runtime 执行器、调度器、后台任务、默认保留策略、
HTTP API、CLI、SDK、外部副作用、Agent Engine、权限模型或部署能力。

### Phase 13：Durable Host Repository Persistence

目标：为 Phase 12 的 durable reservation 与 outcome persistence Port 提供 SQLite Adapter，
使 reservation、绑定与首个 explicit outcome 在重启后可恢复。宿主继续拥有认证、授权、
目标选择、不可逆删除与失败证据；Runtime 不新增执行权、调度、重试或副作用。

交付：

- `RetentionOrchestrationRepository` 的 SQLite Adapter。
- `RetentionOrchestrationOutcomeRepository` 的 SQLite Adapter。
- 使用 `BEGIN IMMEDIATE` 的原子 reservation、binding 校验与 first-outcome 写入。
- 只读 status 查询与重启后恢复测试。
- 离线构建验证（当前使用运行时查询 API，无编译期 `query!` 宏时 `.sqlx/` 允许为空）。
- 阶段验收记录：对应 Issue 的关闭评论。

Phase 13 不新增依赖或存储驱动，不实现认证授权、目标选择、不可逆删除、失败证据正文、
Runtime 执行器、调度器、后台任务、默认保留策略、HTTP API、CLI、SDK、部署能力或
`Unknown` 自动重试。

### Phase 14：Trusted Host API Boundary

目标：在 Phase 13 持久化已恢复的 reservation 与 outcome 之上，定义可信宿主可调用的
最小 API 边界。API 只提供认证与授权后的只读状态查询和显式 outcome 提交；认证、
授权、目标选择、不可逆删除与失败证据继续由可信宿主实现。

交付：

- Trusted-host API request / response contract。
- 授权检查前置的 orchestration status 查询。
- 授权检查前置的 explicit outcome 提交。
- 复用 Phase 13 repository 原子性、binding、幂等与 `Unknown` 语义的 API 测试。
- 阶段验收记录：对应 Issue 的关闭评论。

Phase 14 不新增依赖、认证协议、权限模型、Runtime 执行器、调度器、目标选择、
不可逆删除、失败证据正文、外部副作用、公共未认证 API 或 `Unknown` 自动重试。

### Phase 15：Trusted Host HTTP Transport

目标：把 Phase 14 的可信宿主 API 暴露为最小 Axum HTTP 边界。宿主先完成认证与授权，
再构造 `TrustedHostAuthorization`；HTTP 层只提供 orchestration status 查询与显式
outcome 提交，不新增执行权、调度、重试、目标选择、删除或外部副作用。

交付：

- HTTP route / request / response contract。
- 授权前置于 Phase 14 API 访问的 middleware / extractor 边界。
- status 与 explicit outcome 两个端点。
- 未授权、非法请求、只读 status、first-outcome、`Unknown` 行为测试。
- 阶段验收记录：对应 Issue 的关闭评论。

Phase 15 不实现 Runtime 执行器、调度器、目标选择、不可逆删除、失败证据正文、
`Unknown` 自动重试、公共未认证 API 或生产部署能力。

### Phase 16：Trusted Host Audit Projection

目标：在 Phase 13 持久化的 reservation 与 first outcome 之上，为已认证授权的
可信宿主定义只读、脱敏、可分页的审计投影契约。投影只反映已提交的持久化事实
与 Phase 15 schema 版本，不携带原始目标、凭据、失败证据正文或宿主授权详情。

交付：

- 授权前置的 audit projection 查询契约。
- attempt id、绑定摘要、reservation 决策、首个 explicit outcome、时间戳与
  schema 版本的脱敏投影字段。
- 稳定排序与显式分页边界（含不透明 `next_page` 语义）。
- 授权失败、非法分页、只读性、脱敏与重启后一致性测试。
- 阶段验收记录：对应 Issue 的关闭评论。

Phase 16 不新增依赖、存储 schema、迁移、认证协议、权限模型、Runtime 执行器、
调度器、目标选择、不可逆删除、失败证据正文、外部副作用、`Unknown` 自动重试、
公共未认证 API、CLI、SDK 或生产部署能力。投影不得提供任何写入口，也不得修改
reservation、outcome、review facts 或 Task 状态。

### Phase 17：Trusted Host Audit HTTP Transport

目标：把 Phase 16 的只读、脱敏、分页审计投影暴露为最小可信宿主 HTTP 传输边界。
宿主先完成认证与授权，再构造既有 `TrustedHostAuthorization`；HTTP 层只提供 audit
page 查询，不新增执行权、调度、重试、目标选择、删除或外部副作用。

交付：

- audit page 的 HTTP route / query / response contract。
- 复用 Phase 15 授权前置的 extractor 边界。
- 只读 audit page 一个端点。
- 未授权、非法 page size、非法或未知 cursor 的显式错误行为测试。
- 授权分页、脱敏、只读性与 schema 版本行为测试。
- 阶段验收记录：对应 Issue 的关闭评论。

Phase 17 不新增依赖、存储 schema、迁移、认证协议、权限模型、Runtime 执行器、调度器、
目标选择、不可逆删除、失败证据正文、外部副作用、`Unknown` 自动重试、公共未认证
API、CLI、SDK、签名游标、观测接入或生产部署能力。

### Phase 18：Runtime Closure and Production Wiring

目标：不改变 Phase 0～17 的历史契约，补齐已经声明为可运行能力的生产装配与安全强制链路，建立“库级实现不等于生产可达”的验收边界。

交付：

- Outbox Publisher 接入服务生命周期：启动扫描、有界轮询、失败退避、取消和优雅停机。
- 一次性执行票据完整绑定：Task、Attempt、Approval、Operation、Session、Tool、Canonical Args、Workdir、Snapshot 与网络权限在签发时持久化，并与 `Pending -> Executing` 同事务消费。
- Approval 进入等待态的条件更新必须影响恰好一行；批准后的唯一恢复编排入口依次重新抢锁、校验 Worktree、消费票据并进入执行状态。
- Phase 6 SSE、Runtime Status、Phase 15/17 trusted-host Router 按公开契约接入主服务；未装配的库级能力在文档中明确标记。
- Composition 级端到端测试，证明公开入口实际到达对应 runtime/repository，并证明绕过路径不可达。
- 修复 Phase 2 报告占位、Phase 6 失效测试引用、当前阶段元数据及入口文档漂移。
- 验收证据记录在 Issue 关闭评论，逐项区分 library、wired、real integration 与 `NOT_RUN`。

Phase 18 不新增主动信号、通知通道、自进化或进程自动回滚；不改变 Phase 0～17 的领域语义，不扩大真实宿主权限。

### Phase 19：Zero-Cost Signal Ingestion

目标：用确定性本地轮询器感知目录与 Feed 变化，不消耗模型 Token，也不直接触发通知或工具副作用。

交付：

- `SignalSourcePort`、`SignalMonitor` 与强类型 `ExternalSignal`。
- 目录信号源：受控根目录、稳定游标、文件数与单文件大小上限、符号链接逃逸拒绝；Windows
  使用句柄相对打开、显式重解析点拒绝与卷序列号 + 文件索引身份比对；固定依赖的目录列表
  实现不支持 UNC，因此 UNC 与 verbatim UNC 根在启动时以 `InvalidConfig` 拒绝。
- Feed 信号源：条件请求、ETag/Last-Modified、8 秒默认超时、响应大小上限、重定向与 SSRF 防护。
- 轮询周期默认 5 分钟、最小 10 秒；同一 watcher 禁止重入，取消后定时器不得阻塞退出。
- SQLite signal cursor 与严格去重；重启后不重复生成已确认信号。
- Zero-Cost 用量分类，证明 watcher 路径不创建 Engine Session、不调用模型或工具。
- 验收证据记录在 Issue 关闭评论。

Phase 19 只产生持久化信号，不发送通知、不自动创建 Task、不修改代码；用户可控 URL 必须经过协议、地址和重定向限制。

### Phase 20：Quiet Proactivity and Crash-Safe Notice Delivery

目标：在默认静默前提下，把持久化信号转换为可审计的 Inbox 或通知意图；任何外部投递都必须可去重、可延迟、可人工关闭且崩溃后不盲重发。

交付：

- 确定性显著度累计与主题级负反馈；默认普通增量 35、紧急增量 100、每次忽略惩罚 15、有效增量下限 5。
- 四重门控：严格去重、默认 12 小时主题冷却、默认显著度阈值 75、默认 22:30～07:30 静默与每日最多 5 条非紧急通知。
- 所有默认值可显式配置；非法时区、非法区间写法（含格式错误的跨午夜区间）、0/负配额和溢出必须 fail-closed；合法的跨午夜区间（如默认 22:30～07:30）受支持。
- 静默、冷却、配额或阈值未通过时写 Inbox/deferred 事实，不丢信号，也不调用外部通道。
- Notice Outbox 与按通道持久化状态；调用前记录 `Executing`，重启发现发送中状态转 `Unknown`，禁止自动判定成功或自动重发。
- Notice 投递没有 Task：复用 §12 的状态机、`Executing -> Unknown` 恢复语义与人工核验词汇，
  但使用独立的 `notice_operations` 表，不放宽 `operations.task_id`，也不创建合成 Task（RFC 246）。
  时区以固定 UTC 偏移配置，IANA 名称与 DST 语义在 Phase 20 显式拒绝。
- 日志、事件和通知摘要执行 DLP，不包含 Prompt、模型输出、凭据或敏感路径。
- 验收证据记录在 Issue 关闭评论。

Phase 20 默认不配置任何外部通知通道；具体通道 Adapter 必须分别通过 RFC 定义认证、限流、幂等和失败语义。

### Phase 21：Controlled Evolution Skill / Tool / Core

目标：把能力变更按风险分级，优先在数据目录内完成可审计的 Skill/Tool 变更；只有必须修改 Runtime 核心时才进入 Core Worktree 与人工审批流程。

交付：

- Skill Tier：限定数据目录、slug/path 校验、拒绝符号链接、临时文件 + 原子 rename、Git 审计与回滚；不得写产品 `src/`。
- Tool Tier：文件类型与入口白名单、经既有 Docker `Sandbox` Port 的受限容器验证、默认断网（Docker 不可用即 `Failed`，无宿主回退）、资源/时间上限、验证前后内容摘要一致性、显式注册与撤销。
- Core Tier：独立 Worktree、固定 stable commit、变更路径策略、fmt/clippy/test/archcheck 多重门禁、人工审批；Runtime 无权自动合并默认分支。
- 不可变监督边界：Core 不得修改 Phase 22 Supervisor 的策略、稳定锚点或回退记录；策略由 archcheck 语料强制。
- 所有进化请求、验证结果、人工决定和最终状态进入审计；失败或不确定结果不得静默升级等级。
- 验收证据记录在 Issue 关闭评论。

Phase 21 不允许模型自行扩大权限、修改任务契约、关闭安全检查、降低测试断言或自动合并；Core 的 Git 操作只作用于 Runtime 创建的 Worktree，不触碰用户未提交工作。

### Phase 22：Immutable Process Supervisor and Single Bounded Rollback

目标：用独立于业务 Runtime 的最小监督器识别新旧进程假活，并在满足全部可证明条件时执行至多一次受控版本回退；无法证明安全时停止并要求人工处理。

交付：

- 每次启动生成唯一 boot identity；健康响应必须同时证明进程存活、版本/commit 和当前 boot identity。
- 有界启动探活、显式禁止重定向、旧进程端口占用与工作区租约冲突的独立退出分类；这些冲突不得触发代码回退。
- 稳定锚点、当前提交、第一父提交、工作区洁净度和 Runtime 管理范围全部匹配时，才允许一次回退。
- 回退不得删除用户未提交或未跟踪内容；不得对非 Runtime 管理仓库执行 `git reset --hard`。
- 回退后重新构建/启动只允许一次；稳定版本仍不健康时停止并输出脱敏诊断，禁止重启或回退死循环。
- Supervisor 源码与依赖边界由 archcheck 强制：不依赖业务 runtime、storage、engine、MCP 或模型 SDK。
- 验收证据记录在 Issue 关闭评论。

Phase 22 与 Task Watchdog 分离；Supervisor 不修改 Task/Operation 事实，不自动重放任何外部副作用，也不替代部署平台的进程管理器。

### Phase 23：Declarative Agents and Sub-session Orchestration

目标：以目录级 YAML（`spec_version: 1`）声明 Agent，由 octog 作为编排者把工作派发给运行在 ACP harness 上的子 agent；
每个子 agent 是带父子谱系的持久化子 Task，复用既有审批、锁、票据、账本与启动对账，崩溃后不自动重放。契约见 RFC 0006。

交付：

- F1 声明与策略编译：YAML → 不可变 `AgentSpec`，fail-closed 校验（未知字段、未知枚举、`yolo`、`permission_mode: auto`、`sandbox`、`os_env.type`、`terminals`、`spawn.config_path` 一律拒绝）；策略只使用 octog 命名（`spawn_bounds`、`blast_radius`、`purpose_guard`），不引入上游模块路径作为策略 ID。
- F2 子会话编排：子 Task 带 `parent_task_id`、`root_task_id` 与 `(parent_task_id, title)` 唯一槽；新增 `WaitingChildren` 状态与合并唤醒；`spawn_bounds` 按父 Attempt 计数并与子 Task 创建同事务；取消只级联到后代；父 Task 进入 `Completed` 前全部后代必须终态。
- F3 Skill 读侧：`SkillCatalog` 只读发现并加载 `skills/<slug>/SKILL.md`，与 Evolution L1 写侧 `SkillFilePort` 分离。
- Harness 接入机制：不新增 `EngineKind` 变体；外部 harness 名由 Adapter 别名映射；harness plugin 只是 ACP launcher 的数据来源，默认仅启用用户级 plugin，工作区级 plugin 默认禁用，启动强制 `env_clear` 并审计脱敏。
- 治理增强：operator 常设授权只作为一次性票据的策略来源，不得绕过 `PermissionHandler`；`ask_timeout` 使用持久化 wall-clock 截止时间，超时转 `NeedsHumanCheck`；Attempt 互斥与 fencing token 由 octog 自建，不依赖桥拒绝。
- 工具边界：外部副作用类 MCP 工具与 `sys_*` 工具必须经 octog 控制的工具边界（授权 → `Executing` → 上游调用 → 终态回写）；桥内 `session/request_permission` 不是放行权威。
- octog 是唯一放行/合入权威：reviewer 只审查不可变快照，orchestrator 不暴露 merge 工具。
- 验收以 `examples/polly` 只改白名单键为口径，证据记录在 Issue 关闭评论。

Phase 23 不得为无上游 ACP bridge 的 harness 手写协议，不得自动重放任何派发或工具副作用，也不得以 Agent 声明放宽任何既有权限、审批或账本不变量。

### Phase 24：Evaluation Harness and Acceptance Evidence

目标：以 dev-only 工具 `tools/octog-eval` 运行版本化回归数据集和确定性 grader，产出绑定精确溯源的不可变证据报告；
评估只测量与报告，不授予发布批准，不修改 Agent 行为，不绕过权限、审批或副作用账本。契约见 RFC 0015。

交付：

- `tools/octog-eval` 工具 crate，位于产品依赖 allowlist 之外；无生产 Runtime 接口、生产评估状态、生产 migration、
  HTTP 入口、service/daemon/scheduler 或新运行模式。
- Regression Dataset manifest：只允许 `regression` kind；每个数据集是单一 `dataset.json`，case 必须内嵌，独立 case
  文件或路径引用非法；`schema_version` 白名单校验；manifest 只保存数据集语义内容和排除自身计算的 `content_digest`，
  不得包含 `dataset_revision`；每个 case 有唯一 `case_id` 和可验证 `origin`。digest payload 是移除 `content_digest`
  后完整解析的 manifest 对象，内嵌 `cases` array 保持编码顺序，源 JSON 格式和文件元数据不参与摘要。
  `dataset_revision` 由 Harness 在运行时从 Git checkout 或显式参数解析；校验时确认其 commit 存在，且其跟踪的
  `dataset.json` 逐字节等于实际执行 manifest，最终解析值写入 Evidence Report。
- 确定性 grader：只允许 `l0_invariant`（权限拒绝、禁止副作用、状态机合法性、账本完整性、重启不确定性、replay 拒绝）
  与 `l1_contract`（HTTP、FSM、存储、Adapter 公共契约）两个层级；Golden、Held-out、LLM-as-a-judge 和自动优化不在本阶段。
- Evidence Report：`repo`、`commit_sha`、`evaluator_version`、`dataset_revision`、`dataset_content_digest`、
  `grader_versions`、`grader_results`、`runtime_config_digest`、`execution_environment`、`case_results`、
  `aggregate_scores`、`evaluation_outcome`、`verification_level`、`report_id`、`execution_id`、`content_digest`；
  报告成功持久化后不可变，重复运行不合并身份；`content_digest` 使用 RFC 8785 canonical JSON 字节并在计算输入中排除自身；
  非有限数字必须在摘要计算前拒绝。
- fail-closed 结果语义：`pass` 表示全部 required grader 满足要求；`fail` 表示至少一个 required grader 确认违例；
  `inconclusive` 表示执行中断、必要证据缺失、环境不满足或 required grader 不完整/不可信，Release Gate 必须视为未通过。
  required grader 集合由版本化 evaluator manifest 固定；空 required 集合属于 manifest 校验失败，不生成报告；
  报告记录完整 grader 清单与 required 状态。混合结果优先级：任一 required grader 缺失、重复、无法加载、不可信、
  `not_run` 或 `inconclusive` 时结果为 `inconclusive`；否则任一可信 required grader 为 `fail` 时结果为 `fail`；
  否则全部 required grader 为 `pass` 才得到 `pass`。
- 唯一验证层级标签：`contract`、`library`、`production wiring`、`real integration`；报告文本与验收摘要不得升级该标签。
- 敏感数据规则对数据集与报告同等生效：raw prompt、raw model output、凭据、token 和敏感路径必须在持久化前拒绝或移除；
  无法证明安全时 fail-closed。
- 报告默认写入调用方指定目录或 `target/octog-eval/reports/`，不纳入 Git；本阶段不隐式删除，不触碰生产存储。

Phase 24 不得在 Phase 23 验收前验收；不得创建第二个外部副作用入口；不得让评估结果自动修改 prompt、skill、tool 或 core；
也不得把确定性 harness 结果描述为真实 Agent 端到端生产能力。

## 17. 测试矩阵与验收标准

### 17.1 Phase 0

- Task FSM 合法状态转换测试。
- Task FSM 非法状态转换测试。
- EffortRouter 路由测试。
- `set_effort` 降级语义测试，通过 Mock Engine 验证。
- 强类型 AgentEvent 编译和序列化测试。
- 架构依赖检查。
- Phase 0 依赖范围检查。
- Phase 0 不引入 `tokio-util` 的依赖检查。
- Phase 0 不引入 `sha2` 的依赖检查。

### 17.2 Phase 1～2

- ACP 子进程秒退测试。
- ACP 握手超时测试。
- ACP stderr 捕获测试：`acp_process::an_agent_that_exits_immediately_reports_its_status_and_stderr_size`（秒退时错误不含 stderr 文本，但保留退出状态与字节数）与 `sensitive_output_boundary::child_process::acp_agent_stderr_with_a_credential_reaches_no_output`（秒退与握手超时两条路径的 stderr 文本都不进入错误的任何渲染形式与 `tracing` 字段）。
- ACP Tool Name 归一化测试。
- 非法 ServerName / ToolName HardDeny 测试。
- ModelProvider Tool Loop 测试。
- SSE 跨 Chunk UTF-8 解码测试。
- Cancellation 从上层传播到网络请求、流式响应和工具执行的测试。
- 失败 Turn 不污染会话历史的测试。
- `finish_reason=length` / `content_filter` 不得误判为正常完成。
- 不支持 reasoning_effort 的模型降级测试。
- MCP Token 过期测试。
- MCP Token 撤销后调用必须拒绝。
- Task A Token 调用 Task B 工具必须拒绝。
- Chat Token 调用 Task 专属工具必须拒绝。
- Task 进入 `WaitingApproval` 或挂起/终止执行状态后 Token 立即撤销。
- 工具暴露和执行阶段双重权限测试。

### 17.3 Phase 3

- Interactive Track 写操作拒绝测试。
- Chat 到 Task 派单测试。
- 同一 Session 首个 Prompt 正常执行测试。
- 同一 Session 活动 Prompt 期间再次调用必须立即返回 `SessionBusy`。
- `SessionBusy` 请求不得进入内部队列。
- 前一个 Prompt 结束后，新的 Prompt 可以正常执行。
- 不同 Session 之间允许并发 Prompt。
- Cancellation 传播测试。
- 三类队列并发上限测试。
- 冲突任务跳过测试。
- 防饥饿测试。

### 17.4 Phase 4

- 两个 Task 竞争同一资源锁。
- AB / BA 多资源锁竞争。
- 原子批量锁：冲突时不得留下部分锁。
- 锁续期失败后停止新副作用操作。
- 锁 TTL 过期清理。
- Approval 进入 `WaitingApproval` 后，在同一事务中撤销 Token 并释放锁。
- 审批事务失败时 Task、Approval、Token、资源锁、Event 和 Outbox 整体回滚。
- 批准后 Task 先进入 `Queued`，不得由 Approval Handler 直接转为 `Running`。
- Scheduler 重新获取锁成功后才能进入 `Running`。
- 批准后锁竞争超时保持/回退 `Queued`。
- 锁等待期间 Cancellation。
- 锁等待期间 Task 已 `Cancelled` 或 `Failed` 时终止恢复。
- HEAD 漂移进入 `NeedsHumanCheck`。
- 未提交修改或未跟踪文件变化进入 `NeedsHumanCheck`。
- 快照文件数、单文件大小和总字节数限制测试。
- 动态依赖无法验证时不得自动通过审批恢复。
- 45 秒票据过期测试。
- 票据一次性消费测试。
- 票据重复消费必须拒绝。
- 票据与 Operation 状态转换原子性测试。
- 票据消费成功但 Operation 更新失败时事务整体回滚。
- Operation 状态转换成功但票据消费失败时事务整体回滚。
- `args_hash` 不匹配拒绝测试。
- `workdir` 不匹配拒绝测试。
- Session / Task / Approval / Snapshot 绑定不匹配拒绝测试。
- Operation 幂等测试。
- Outbox 重复发布与 Consumer 幂等测试。
- Executing Operation 崩溃后标记 Unknown。
- Unknown Operation 对应 Task 进入 NeedsHumanCheck。
- Running 且没有不确定副作用的 Task 恢复为 Queued。
- WaitingApproval 重启后进入 NeedsHumanCheck。
- 100 Task 锁竞争压力测试。
- 迁移脚本在空库与已有库上均可重复执行，重复启动不报错。
- 并发冲突方收到 `Conflict` 而不是透出的 `SQLITE_BUSY`（写事务走 `BEGIN IMMEDIATE`）。
- 在无数据库连接的离线环境执行 `SQLX_OFFLINE=true cargo test --locked --workspace`，验证 `.sqlx/` 已完整提交。
- Phase 8: Task 存在 `Executing` Operation 时不得迁移到终态。
- Phase 8: Task 存在未人工核验 `Unknown` Operation 时只能迁移到 `NeedsHumanCheck`。
- Phase 8: 人工核验 `Unknown` 后，审计记录、终局结果与重放禁止语义一致。
- Phase 8: 人工取消带 `Unknown` Operation 的 Task 时，先记录人工关闭决定，再释放资源。

### 17.5 Failure Injection

本节覆盖外部副作用与启动恢复的确定性故障注入。不使用 sleep 竞争，必须通过事务边界或测试
专用注入点触发失败，并断言恢复后的持久化事实。

必须覆盖以下崩溃点：

1. Task 状态事务提交前。
2. Task 状态事务提交后、Outbox 发布前。
3. Operation 从 Pending 更新为 Executing 后、调用外部工具前。
4. 外部工具执行成功后、Operation 结果落库前。
5. Approval 批准后、Scheduler 重新调度前。
6. Scheduler 获取资源锁后、签发执行票据前。
7. 票据消费和 Operation 状态转换事务提交前。
8. 票据消费和 Operation 状态转换事务提交后、外部工具执行前。
9. 外部工具返回后、结果状态（`Succeeded` / `Failed` / `Unknown`）落库前。
10. Phase 8: 人工取消带 `Unknown` Operation 的 Task 前。

验收原则：

- 不丢失已经提交的 Task 状态和事件。
- 不因 Outbox 重试产生不可控重复副作用。
- 不确定的外部操作不得自动重放。
- 资源锁最终能够清理。
- Token 不会在 Task 进入挂起或终止执行状态后继续有效。
- 一次性执行票据不能重复消费。
- 票据消费与 Operation 执行状态不能出现事务不一致。
- 无法证明安全恢复时进入 NeedsHumanCheck。
- Phase 8: 人工核验 `Unknown` 的审计记录、结论和关闭决定先于资源释放提交。

### 17.6 Phase 6

- Axum HTTP 入口只做协议转换，业务逻辑仍留在 runtime；不得在 HTTP 层直接访问存储或调度内部实现。
- SSE 事件流建立、正常结束、客户端断开和错误传播均有测试。
- SSE 事件顺序与强类型 `AgentEvent` 语义一致，不得重排或丢失事件类型。
- Watchdog 周期检查运行状态，超时任务按状态机规则迁移，不得直接伪造成功或失败。
- Watchdog 自身异常或关闭时不得阻塞进程正常退出。
- 运行状态监控暴露 Task 状态、队列、Engine、资源与最近错误，不泄露 Prompt、模型输出、凭据或敏感路径。
- 任务管理 API 支持创建、查询、取消和列表操作，输入校验失败返回明确错误。
- 任务管理 API 的状态转换必须复用 Task 状态机，不得绕过 FSM 直接写字段。
- Skill Worktree 与 Tool 受限容器不得被描述或验收为对抗恶意代码的安全沙箱。
- 不得默认或隐式启用 Docker Sandbox；如未来引入，必须先通过 RFC 修订本规格并进入对应阶段验收。Phase 21 的 Tool 工具验证是唯一已批准的例外（RFC 0268 修订 v2，见 §14.1）。
- Composition、配置加载和服务启动路径不得把现有 Docker Sandbox Adapter 提供给 Tool 工具验证之外的任何路径，且只有在 `[evolution]` 已配置时才为 Tool 装配；必须有隔离测试说明其他生产入口未引用它。

### 17.7 Phase 7（验收补充）

- HTTP 请求 / 响应与 SSE 载荷必须来自单一强类型协议契约；DTO 定义不得散落在 Handler 文件里由各路由自行演化。
- 协议契约必须与实现同版本发布，并提供机器可读 Schema；破坏性变更必须先升版本再移除旧字段，不得靠文档或字段注释约束客户端。
- 启动路径不得向 stdout 直接输出业务状态；进程日志必须走 `tracing`，用户可读输出属于 HTTP/协议边界。
- 服务版本、API 协议版本和 Git 提交号必须能同时从健康检查或发布元数据核对。

- 服务入口从配置加载到监听地址、路由装配、依赖注入与关闭信号全链路有测试。
- 健康检查区分进程存活、存储可用与运行时就绪；存储不可用时不得伪装就绪。
- 优雅停机按顺序停止 HTTP 接入、Watchdog、运行任务和资源释放，并验证超时边界。
- 指标与日志不包含凭据、Token、Prompt、模型输出或敏感路径。
- 端到端冒烟测试覆盖任务创建、查询、取消、监控快照与 SSE 事件读取。
- 发布工件的版本、提交号、平台与配置样例一致，并记录回滚方式。
- 本地环境不能验证的外部部署目标必须标记为 `NOT_RUN`，不得宣称生产可用。

### 17.8 Phase 8

- `operations.review_status` 与 `operation_reviews` 迁移必须在空库和既有 Phase 7 数据库上重复执行成功。
- `Executing` Operation 与未核验 `Unknown` Operation 阻止 Task 终态收口。
- `Unknown` Operation 只允许一次核验；重复核验、非法证据类型、Task 状态不匹配或结果不匹配必须拒绝并回滚。
- 核验写入、Operation 收口、Task FSM 迁移、审计/可选 Outbox Event 与资源清理必须同一 `BEGIN IMMEDIATE` 事务提交。
- `ConfirmedSuccess` 只能经 `NeedsHumanCheck -> Queued`，随后复用 Scheduler 重新校验；`ConfirmedFailure` 与 `ManuallyClosed` 只能经 `NeedsHumanCheck -> Cancelled`。
- `ManuallyClosed` 后 Operation 保持 `Unknown`，禁止自动重放。
- 核验事件只暴露脱敏审查者身份、证据类型和摘要/引用标识，不暴露证据正文、Prompt、模型输出、凭据或敏感路径。
- Phase 8 不新增 HTTP API、Agent Engine、权限模型、部署能力或 Phase 7 之外的依赖。

### 17.9 Phase 9

- 可信宿主未认证、未授权或未生成脱敏审查者身份时，请求不得进入 Operation Review Repository。
- 宿主校验拒绝空域标识、空白审查者身份、空白证据引用、非法核验结论、非法证据类型或不可表示
  的 epoch 毫秒时间，且这些失败不得进入存储事务。
- 合法请求复用 Phase 8 `BEGIN IMMEDIATE` 原子语义：核验写入、Operation 收口、Task FSM 迁移、
  审计/可选 Outbox Event 与锁、票据、Approval 清理要么全部提交，要么全部回滚。
- `ConfirmedSuccess` 仍只能进入 `Queued`；`ConfirmedFailure` 与 `ManuallyClosed` 仍只能进入
  `Cancelled`；`ManuallyClosed` 后 Operation 保持 `Unknown`，禁止自动重放。
- 同一 `review_id` 在事务失败后可安全重试，不得产生第二条持久化核验；提交后重复该 id 必须拒绝。
- 对已核验 Operation 提交新 `review_id` 必须拒绝，且返回结果不得回放首次核验内容。
- 宿主传给 Port 的载荷与核验事件不包含凭据、Token、Session 记录、完整 Prompt、模型输出、证据
  正文或敏感路径。
- Phase 9 不新增 HTTP API、CLI、SDK、身份存储、认证协议、权限模型、外部副作用、Agent Engine、
  存储驱动或部署能力。

### 17.10 Phase 10

- 保留策略在进入 Runtime Port 前必须校验，未认证或未授权宿主不得构造、提交或执行清除计划。
- 保留期、起点、终点和动作校验必须在任何计划生成、审计事件或清除副作用之前完成；负值、零长度、
  非法时钟值、epoch 毫秒溢出、缺失动作或非确定起点必须明确拒绝。
- 相同策略输入与起点必须产生相同清除计划；校验失败不得产生计划、审计事件、Outbox Event、
  状态变更或外部副作用。
- 清除只能作用于已核验 Operation 的宿主持有引用载荷，不得回放 `Unknown` Operation，不得改写
  `operation_reviews` 的脱敏审查者、证据类型、摘要引用、核验结论或核验时间。
- 清除计划不得包含凭据、证据正文、完整 Prompt、模型输出、Session 记录、未脱敏路径或未脱敏
  审查者身份。
- 清除失败必须保持已核验事实不变，不得推断成败、重试不确定外部副作用或自动重放 `Unknown`
  Operation；宿主保留失败证据以便人工处理。
- Phase 10 不新增依赖、存储 schema、迁移、后台任务、调度器、HTTP API、CLI、SDK、外部副作用、
  Agent Engine、权限模型、部署能力或默认保留策略。

### 17.11 Phase 11

- 清除执行只能在认证、授权宿主基于 validated policy 和 sanitized plan 后发生；未认证、未授权
  或缺少 Phase 10 计划的请求不得进入执行结果边界。
- 具体清除目标、目标索引、凭据、证据正文、完整 Prompt、模型输出、Session 记录、未脱敏路径和
  未脱敏审查者身份必须留在宿主；执行契约与事件只能携带 sanitized plan、attempt id、
  sanitized target-selection digest、注入时钟时间和有界 aggregate 结果。
- attempt id、target-selection digest、结果和时间校验必须在记录结果或作出重试决策前完成；空
  值、超界长度、非注入时钟时间、不可表示 epoch 毫秒或缺失结果必须明确拒绝。
- 同一 attempt id 必须只绑定同一 sanitized plan 和 target-selection digest；重复提交不得触发
  第二次外部删除，冲突绑定必须明确拒绝。
- 宿主必须通过原子 reservation 获取执行权，且 reservation 必须先于任何不可逆删除持久化；
  并发首次提交的失败者不得执行删除。崩溃后无法证明删除未发生时必须保持 `Unknown`，禁止重新
  获取执行权。
- 崩溃、取消、超时、部分失败或结果不确定必须保持 `Unknown`；运行时不得自动重试、推断成败、
  改写脱敏核验事实、修改 Task 状态、发出清除副作用或回放 `Unknown` Operation。
- `Succeeded` 与 `Failed` 只表示宿主已实际核验的结果，宿主必须保留足够的失败证据供人工处理；
  最小审查记录不得被清除执行结果覆盖或删除。
- Phase 11 不新增依赖、存储 schema、迁移、Runtime 执行器、调度器、后台任务、默认保留策略、
  HTTP API、CLI、SDK、外部副作用、Agent Engine、权限模型或部署能力。

### 17.12 Phase 12

- 未认证或未授权的宿主请求不得进入 orchestration service。
- Orchestration service 在获取执行权前必须完成 plan 与 attempt binding 校验。
- Durable reservation 必须由宿主 Repository Port 持久化；Repository 失败不得授予执行权。
- 同一 attempt id 的重复请求必须返回既有 reservation 决策，不得创建第二条记录或触发第二次外部删除。
- 绑定冲突必须拒绝，且不得调用 Repository 写入。
- `Unknown` outcome 永久阻止重新获取执行权；`Succeeded` / `Failed` 只能由宿主显式提交且仅记录一次。
- 状态查询为只读，不得修改 reservation、outcome、review facts 或 Task 状态。
- 真实宿主认证授权、目标选择、不可逆删除、失败证据正文、持久化 Adapter 和部署路径均为 `NOT_RUN`。
- Phase 12 不新增依赖、存储 schema、迁移、Runtime 执行器、调度器、后台任务、默认保留策略、
  HTTP API、CLI、SDK、外部副作用、Agent Engine、权限模型或部署能力。

### 17.13 Phase 13

- Repository 写失败不得授予执行权，不得记录假 reservation 或假 outcome。
- reserve 与 submit 必须在 `BEGIN IMMEDIATE` 事务内完成查询、校验与写入。
- 同一 attempt id 与相同 binding 重复 reserve 必须返回既有状态，不得插入第二条记录。
- 同一 attempt id 与不同 plan 或 target digest 必须 `RetentionBindingConflict`。
- 首个 explicit outcome 只能写入一次；后续提交返回既有 outcome，不得覆盖。
- `Unknown` outcome 持久化后永久阻止重新获取执行权。
- status 查询必须只读，且重启后仍返回持久化状态。
- 数据库故障、事务回滚、重启恢复与绑定冲突都有测试。
- 认证授权、目标选择、不可逆删除、失败证据正文、部署路径与真实宿主流程为 `NOT_RUN`。
- Phase 13 不新增依赖或存储驱动，不实现 Runtime 执行器、调度器、后台任务、HTTP API、CLI、
  SDK 或 `Unknown` 自动重试。

### 17.14 Phase 14

- 未认证或未授权的 API 请求必须在进入 orchestration service 或 Repository 前拒绝。
- 授权失败不得产生 reservation、outcome、review facts 或 Task 状态变化。
- 授权后的 status 查询必须只读，且不改变 Phase 13 持久化事实。
- 授权后的 outcome 提交必须复用 Phase 13 binding 校验与 first-outcome 幂等语义。
- `Unknown` outcome 提交后，API 不得提供重新授权、自动重试或状态改写入口。
- API 层不得存储认证凭据、完整失败证据、模型输出或未选择的目标路径。
- 真实认证协议、授权系统、部署入口、目标选择与不可逆删除为 `NOT_RUN`。

### 17.15 Phase 15

- 未认证或未授权 HTTP 请求必须返回统一拒绝响应，且不得泄露 attempt 是否存在。
- 授权失败不得调用 Phase 14 API、Repository 或 orchestration service。
- 授权后的 status 端点必须只读，不改变 Phase 13 持久化事实。
- 授权后的 outcome 端点必须复用 Phase 14 binding 校验与 first-outcome 幂等语义。
- `Unknown` outcome 提交后，HTTP 层不得提供重试、重新授权或状态改写入口。
- 非法请求必须被拒绝，不得部分写入持久化状态。
- HTTP 日志与错误响应不得包含凭据、完整失败证据、模型输出或未选择目标路径。
- 真实认证协议、授权系统、TLS、部署入口、目标选择与不可逆删除为 `NOT_RUN`。

### 17.16 Phase 16

- 未认证或未授权请求必须统一拒绝，且不泄露 attempt 是否存在。
- 授权失败不得调用投影查询、orchestration service 或 Repository。
- 授权后的投影查询必须只读，不修改 reservation、outcome、review facts 或 Task 状态。
- 非法分页游标或 page size 必须明确拒绝，不得回退到第一页或返回未校验数据。
- 分页必须使用稳定排序和不透明 `next_page`；游标不得编码可读的目标路径、凭据或证据正文。
- 投影只包含脱敏事实：attempt id、绑定摘要、reservation 决策、首个 explicit outcome、
  时间戳与 schema 版本；不得包含原始目标、凭据、宿主授权详情或失败证据正文。
- 重启后投影结果必须与 Phase 13 持久化事实一致。
- `Unknown` outcome 在投影中只呈现为持久化状态，不得生成重试、重新授权或状态改写入口。
- 真实认证协议、授权系统、TLS、部署入口、目标选择与不可逆删除为 `NOT_RUN`。

### 17.17 Phase 17

- 未认证或未授权请求必须统一拒绝，且不泄露 attempt 是否存在。
- 授权失败不得调用 Phase 16 audit projection 或 Repository。
- 授权后的 audit page 请求必须只读，不修改 reservation、outcome、review facts 或 Task 状态。
- 非法 page size、非法 cursor 格式与未知 cursor 必须映射为显式 HTTP 错误，不得回退到第一页。
- 分页响应必须保留稳定排序、不透明 `next_page` 与脱敏字段语义。
- 响应和日志不得包含凭据、原始目标路径、原始 plan、宿主授权详情、完整失败证据、
  Prompt、模型输出或 Session 记录。
- 真实认证协议、授权系统、TLS、部署入口、生产审计消费与不可逆删除为 `NOT_RUN`。

### 17.18 Phase 18

- Outbox 写入后由真实服务生命周期发布；重复轮询不产生重复外部效果，取消与关闭有界完成。
- 非 Running Task 进入审批等待必须整体回滚，不写 Approval、撤销、Event、Outbox 或锁释放事实。
- 每个票据绑定字段发生漂移都必须拒绝；签发、消费与 Operation `Executing` 使用同一持久化事实。
- 批准恢复必须从生产入口强制执行锁、Worktree、票据和 Operation 检查；任一失败不调用外部工具。
- SSE、监控、trusted-host HTTP 的真实主 Router 可达性与未授权拒绝均有 Composition 级测试。
- 文档对 contract/library/wired/real integration 四种状态的声明与源码一致。

### 17.19 Phase 19

- 轮询默认值、10 秒最小值、慢请求防重入、取消和重启恢复测试。
- 目录逃逸、符号链接、超限文件、删除/重建与相同 mtime 不同内容测试。
- Windows 句柄相对打开、stat 后重解析点替换、stat 后文件替换、身份一致接受与身份变化拒绝、
  枚举后父目录重解析点替换、外部普通文件目标身份拒绝、junction 跳过与 UNC 根拒绝测试；
  证据必须来自真实 Windows 运行。
- Feed 304、ETag 更新、超时、响应过大、重定向、内网/元数据地址和非法协议拒绝测试。
- 同一 source/cursor 重复输入只产生一条持久化信号。
- watcher 路径注入拒绝 Engine/Tool 调用的探针，证明 Zero-Cost 边界。

### 17.20 Phase 20

- 显著度 74/75/76、忽略 0/1/多次、有效增量下限 5 的边界测试。
- 显著度达到 `priority_cap` 时记录 `Inbox{TooLarge}` 并消费显著度，后续信号从 0 重新累计的恢复测试。
- 22:29/22:30/07:29/07:30、跨午夜和显式时区测试。
- 每日非紧急配额 4/5/6、紧急事件、12 小时冷却边界与重启后一致性测试。
- 未通过门控时只写 Inbox/deferred，不调用 Notice Adapter。
- 每通道 `Executing` 崩溃恢复为 `Unknown`，不自动重发；人工处置后才允许新 attempt。
- DLP 测试证明通知、事件、日志不包含敏感正文。

### 17.21 Phase 21

- Skill 路径穿越、符号链接、原子替换失败、Git 审计与回滚测试。
- Tool 默认断网、超时、资源上限、非法文件类型、验证后篡改和注册失败回滚测试。
- Composition 仅在 `[evolution]` 已配置时为 Tool 验证装配 Docker Sandbox Adapter，未配置时不装配；其他生产入口不可达（隔离测试）。
- Core stable commit、Worktree 隔离、禁止路径、门禁失败、人工拒绝和未经批准合并拒绝测试。
- Skill/Tool 请求不得升级到 Core；等级变化必须产生显式审计并重新请求人工授权。
- 任何进化路径都不得修改用户源仓库未提交内容或 Phase 22 不可变监督边界。

### 17.22 Phase 22

- 旧进程返回 200 但 boot identity 不匹配时不得判健康。
- 端口占用、租约冲突与配置错误不得触发回退。
- stable marker 缺失/非法、工作区非洁净、当前提交已等于 stable、第一父提交不匹配时拒绝回退。
- 满足全部条件时最多回退一次；回退后仍不健康必须停止，不能形成循环。
- Supervisor 取消、子进程退出、超时与诊断输出有界且不泄露敏感环境。
- archcheck 负控证明 Supervisor 不能依赖业务层或被 Core 修改。

### 17.23 Phase 23

- Agent 声明校验：白名单之外的任何上游键差异使 diff 测试失败；`yolo`、`permission_mode: auto`、任意深度 `sandbox` / `os_env.type`、`terminals`、`spawn.config_path`、未知策略名、缺失的 `tools.agents` 引用均被拒绝并报告精确路径。
- `WaitingChildren` 合并唤醒：同批次多个子 Task 终态只产生一次父 Task 唤醒；子 Task 进入 `NeedsHumanCheck` 不唤醒父 Task；父取消向全部非终态后代传播，确认 worker 停止后才回收 worktree 与锁。
- 并发 `spawn_bounds`：按父 Attempt 计数，重启后仍生效；并发派发不得突破上限。
- 崩溃恢复：`Executing` 后、句柄写回前 kill，重启后 Operation 为 `Unknown`、不自动重放、无二次写入；`Queued` 子 Task 转 `NeedsHumanCheck`。
- Attempt 互斥与 fencing：前一 Attempt 未确认停止时新派发返回 `Busy`；旧 fencing token 与 Scoped Token 的写入被拒绝。
- 常设授权与审批超时：bundle 只能收紧，强制审批优先；`ask_timeout` 跨重启继续计时。
- 工具边界：授权拒绝时上游零调用；放行时 `Executing` 与终态账本成对；工作区级 plugin 未显式启用不加载，坏 manifest 不影响其他 harness。
- reviewer 只能访问 diff 快照；同模型 vendor 复核产生告警并要求 operator 显式放行。

### 17.24 Phase 24

- 数据集出现未知 kind、未知字段、重复 `case_id`、缺失 `origin` 或脱敏失败时按精确路径拒绝。
- 本阶段拒绝 `golden` 与 `held-out` dataset kind。
- L0 grader 能发现权限拒绝、非法状态转换、缺失账本记录和 replay 尝试，并产生 `fail`。
- L1 grader 能发现公共 HTTP、FSM、存储或 Adapter 契约违例，并产生 `fail`。
- 执行中断、必要证据缺失或环境不满足产生 `inconclusive`；把 `inconclusive` 当作通过的 Release Gate 测试必须失败。
- 相同 commit 与 dataset revision 的两次运行产生不同 `report_id` / `execution_id`；`content_digest` 覆盖按 RFC 8785
  canonicalization 的 payload 并能发现篡改；非整数数字、负零和指数形式遵循 RFC 8785 唯一表示，`NaN` 与 `Infinity` 被拒绝。
- 已持久化报告不被后续运行修改；修正产生引用旧 `report_id` 的新报告。
- 包含 raw prompt、raw model output、凭据、token 或敏感路径的报告持久化失败；数据集校验执行同一规则。
- 每份报告只有一个合法验证层级标签；摘要不得升级 `contract`、`library`、`production wiring` 或 `real integration`。
- Harness 无法证明 artifact 安全时持久化失败；产品 Runtime 的 Task、账本与审批事实不被写入。
- 空 required grader 集合在 manifest 校验时失败且不生成报告；校验后 required grader 缺失、重复、无法加载或不可信产生
  `inconclusive`；显式取消不生成报告或 `execution_id`，启动后失败生成 `inconclusive`；`case_results[]` 包含唯一
  `case_result_id`、`case_id`、执行结果、grader 结果和脱敏证据引用。

## 18. Phase 0 历史执行任务

本节保留 Phase 0 当时的执行任务，作为历史验收记录；它不再描述当前阶段，也不限制已完成的 Phase 1～17 或新增的 Phase 18～23。

本文件（`docs/PROJECT_SPEC.md`）是贯穿全部阶段的总规格，本节只是 **Phase 0 当时的任务约束**，
不改变其他章节定义的长期要求。Phase 0 完成后本节的任务约束已经失效，后续阶段按 §16 的交付物与 §17 的
验收标准推进；规格本身不随阶段推进而作废。

### 18.1 执行前检查

1. 检查当前工作目录及仓库状态，确认目标项目根目录。
2. 若当前工作目录已经是目标项目根目录（例如其中已有 `.git`，或它是用户指定的空项目目录），直接在当前目录初始化 Cargo Workspace；不得再创建一层 `octog/` 子目录，避免形成 `octog/octog/` 等多余嵌套。
3. 只有当用户明确指定的父目录确实用于容纳项目子目录，且当前目录并非项目根目录时，才在该父目录下创建 `octog/`。
4. 检查是否存在已有用户文件和未提交修改。
5. 不得覆盖已有用户文件。
6. 不得擅自重构无关代码。
7. 如仓库结构与本规格冲突，先说明冲突并给出处理方案，不得直接删除或覆盖。

### 18.2 实施任务

1. 在确认后的目标项目根目录创建 Cargo Workspace 和根包 `octog`（`[package]` 与 `[workspace]` 同在根 `Cargo.toml`，见 RFC 0291）；不得盲目嵌套项目目录。
2. 创建根目录 `rust-toolchain.toml`，固定使用明确的 Rust Stable 工具链版本，并显式包含 `clippy`、`rustfmt` 两个组件。工具链版本应选择实施时已发布且团队可用的稳定版本，不使用 `nightly` 或浮动的 `stable` 作为不可复现的固定版本。
3. 创建 `AGENTS.md`。
4. 保留本文件 `docs/PROJECT_SPEC.md` 作为项目规格，不得改写其安全不变量。
5. 创建 `contracts/` 模块。
6. 实现强类型 `AgentEvent`。
7. 实现基础模型和 Ports。
8. 实现 `domain/task_fsm.rs` 和完整状态转换单元测试。
9. 实现 `kernel/effort_router.rs` 和单元测试。
10. 定义 `set_effort` 的降级行为，并用 Mock Engine 测试。
11. 实现 `tools/archcheck`：Rust 架构门禁二进制 + 录制语料，替代早期脚本实现。
12. 正确配置 `.gitignore`，确保运行期数据目录不入库。
13. 测试不得访问用户默认数据目录。
14. 严格遵守 Phase 0 依赖范围；`uuid` 仅在本阶段实际需要时引入，禁止引入 `tokio-util` 和 `sha2`。
15. 确认 `rust-toolchain.toml` 位于项目根目录，固定 Rust Stable 版本并包含 `clippy`、`rustfmt` 组件。

### 18.3 验收命令

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo run --locked --quiet -p octog-archcheck
```

全部命令必须真实执行并通过。

### 18.4 交付报告

完成后输出（记录在对应 Issue 的关闭评论中）：

- 本阶段新增和修改的文件列表（包含根目录 `rust-toolchain.toml`）。
- 实际初始化的项目根目录及 Workspace 落位说明，确认没有产生多余的嵌套目录。
- 固定的 Rust Stable 工具链版本及安装组件（`clippy`、`rustfmt`）。
- 核心接口说明。
- Task FSM 状态转换表。
- EffortRouter 规则。
- `set_effort` 降级行为及测试结果。
- Phase 0 实际引入的依赖及原因。
- 架构检查覆盖的依赖边界。
- 测试执行结果。
- 尚未实现的内容及原因。

### 18.5 禁止事项

- 不要提前实现 ACP/MCP。
- 不要提前实现 SQLite Repository。
- 不要提前实现 Scheduler。
- 不要提前实现 ResourceArbiter。
- 不要提前实现 ApprovalControl。
- 不要提前实现统一 CancellationToken 机制。
- 不要提前引入 Phase 1～6 的重型 SDK。
- 不要为了通过测试而删除或弱化架构约束。
- 不要伪造测试通过结果。
- 不要擅自修改本规格中定义的核心状态和安全不变量。
- 不得放宽同 Session 并发 Prompt 的 `SessionBusy` 拒绝策略。
- 不得绕过 Scheduler 直接将 `Queued` 转为 `Running`。
- 不得拆分票据消费与 Operation `Pending -> Executing` 的数据库事务。

历史停止点：Phase 0 完成并通过 Review 后，当时等待下一阶段指令。
