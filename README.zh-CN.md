<div align="center">

# octog

### YAML is all your agents need.

> 用 YAML 声明 Agent。配置优于代码，技能优于硬编码，Agent 优于框架。

### Rust 原生的 Personal Agent Runtime

octog 是一个用 Rust 写的 **Agent Runtime**：它接管 Agent 执行过程中的生命周期、权限、资源锁、人工审批、状态持久化与崩溃恢复，Agent 能力由可插拔的 Engine 提供——ACP Engine（Claude Code、Codex CLI 这类外部 Agent 进程）或直接调用模型的 ModelProviderEngine。它不是模型 SDK，也不是某个 Coding Agent 的包装器。

[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.95.0-CE422B.svg?logo=rust&logoColor=white)](rust-toolchain.toml)
[![CI](https://github.com/octog/octog/actions/workflows/ci.yml/badge.svg)](https://github.com/octog/octog/actions/workflows/ci.yml)
![Status: unreleased](https://img.shields.io/badge/status-unreleased-orange.svg)

[规格](docs/PROJECT_SPEC.md) · [HTTP API](docs/API.zh-CN.md) · [配置](docs/CONFIGURATION.zh-CN.md) · [部署](docs/DEPLOYMENT.zh-CN.md) · [English](README.md)

</div>

---

## octog 如何运行你的 Agent

```mermaid
flowchart TB
    %% 1. Human Governance
    subgraph Humans ["Humans — 设定方向与优先级 • 授予常设授权与预算 • 审批交付"]
        H["Operator<br/>CLI / API • agent_defaults • Release Gate"]
    end

    %% 2. Declarative Agent Definition
    subgraph Definitions ["Declarative Agent Definition — configuration over code • skills over hardcoding"]
        direction LR
        AS["AgentSpec<br/>YAML • agent identity • engine • model<br/>capabilities • orchestration policy"]
        SC["SkillCatalog<br/>SKILL.md • reusable instructions<br/>expertise • workflows"]
    end

    %% 3. Octog Orchestrator
    subgraph Orchestrator ["Octog Orchestrator — Root Task 协调工作 • 选择 engines • 管理 child Tasks"]
        O["Root Task / Brain<br/>sys_session_send • sys_session_create<br/>sys_read_inbox • child Task lifecycle<br/>WaitingChildren • fencing"]
    end

    H <-->|"CLI / API 与 Notice Inbox<br/>跟踪 • 审批 • 引导"| O
    Definitions --> O

    %% 4. Intake and Execution
    subgraph Middle [" "]
        direction LR

        subgraph Intake ["Intake — 触发器与信号"]
            direction TB
            I1["CLI<br/>octog run"]
            I2["GitHub<br/>Issues / PRs"]
            I3["SignalWatcher<br/>Outbox"]
            I4["Timers<br/>sys_timer_set"]
        end

        subgraph Workflow ["Execution Workflow — 每次运行都是相同受控步骤"]
            direction LR

            subgraph DoWork ["Child Tasks do the work"]
                direction TB
                W1["Claude Code (ACP)<br/>isolated worktree"]
                W2["Codex (ACP)<br/>isolated worktree"]
                W3["Other Harnesses<br/>manifest • ACP / MCP launcher"]
                W4["ModelProviderEngine<br/>OpenAI-compatible APIs<br/>streaming • tool calling"]
            end

            subgraph Verify ["Verify and review"]
                direction TB
                V1["构建、测试与架构检查<br/>cargo test • clippy • archcheck<br/>octog-eval L0 / L1 gates"]
                V2["Reviewer Child Task<br/>immutable diff snapshot<br/>cross-vendor review"]
            end

            subgraph MergeGate ["Merge gate"]
                direction TB
                M1["Pull Request<br/>created by an agent<br/>no merge tool in orchestrator"]
                M2["Human approval<br/>Drift Check • Operation Ledger audit"]
            end

            DoWork --> Verify --> MergeGate
        end
    end

    I1 -->|"创建 / 唤醒 Task"| O
    I2 -->|"创建 / 唤醒 Task"| O
    I3 -->|"信号 / 唤醒"| O
    I4 -->|"定时唤醒"| O

    O -->|"Dispatch • BEGIN IMMEDIATE<br/>spawn_bounds • resource checks"| DoWork
    O -->|"快照与厂商校验"| Verify
    O -->|"审计与审批门"| MergeGate

    MergeGate -.->|"反馈 / 后续信号"| I3

    %% 5. Context and Persistence
    subgraph ContextLayer ["Context & Persistence Layer — 每个 Attempt 前读取 • 完成后写回"]
        direction LR

        subgraph RepoCtx ["Repository & Agent Context"]
            R1["AGENTS.md • Repository documentation<br/>AgentSpec (YAML) • SkillCatalog (Markdown)<br/>Architecture & project conventions"]
        end

        subgraph SharedCtx ["Shared Execution Context"]
            C1["Worktree<br/>isolated task workspace"]
            C2["MCP Tools<br/>internal & external capabilities"]
        end

        subgraph DurableState ["Durable State & Evidence"]
            S1["Task State & Events<br/>Parent-Addressed Inbox<br/>Outbox"]
            S2["Operation Ledger<br/>Side-effect tracking • Audit"]
            S3["SQLite<br/>Atomic state transitions<br/>event & outbox persistence"]
            S4["Recovery<br/>Crash recovery • reconciliation<br/>unknown side effects"]
        end
    end

    Workflow --- ContextLayer

    R1 -.-> DoWork
    C1 <--> DoWork
    C2 <--> DoWork
    DoWork <--> S1
    Verify <--> S2
    S1 <--> S3
    S2 <--> S3
    S3 --> S4
    S4 -->|"恢复 / 对账"| O

    %% Styling
    classDef humanStyle fill:#0b1f2a,stroke:#0b1f2a,color:#ffffff,font-weight:bold
    classDef orchStyle fill:#4f737d,stroke:#3d5a62,color:#ffffff,font-weight:bold
    classDef definitionStyle fill:#fff0d1,stroke:#e7ae32,color:#263238
    classDef wfStyle fill:#fff8e7,stroke:#f0c674,stroke-dasharray:5 5,color:#333333
    classDef boxStyle fill:#ffffff,stroke:#d9d9d9,color:#222222
    classDef pillStyle fill:#f4f4f4,stroke:#cccccc,color:#222222
    classDef ctxStyle fill:#eef3f4,stroke:#b8c7cc,color:#222222

    class Humans,H humanStyle
    class Orchestrator,O orchStyle
    class Definitions,AS,SC definitionStyle
    class Workflow wfStyle
    class Intake,DoWork,Verify,MergeGate boxStyle
    class I1,I2,I3,I4,W1,W2,W3,W4,V1,V2,M1,M2 pillStyle
    class ContextLayer,RepoCtx,SharedCtx,DurableState,R1,C1,C2,S1,S2,S3,S4 ctxStyle

    style Middle fill:none,stroke:none
```

## 为什么选 octog？

## 为什么选 octog？

octog 让你：

- **🔁 换 Engine，不改上层。** ACP Engine 与 ModelProviderEngine 对上层暴露同一组 Ports。
  Interactive Track 与 Background Track 各有首选与 fallback Engine，全部由环境变量选择。

- **🔒 把「安全与恢复」做成可检查的事实，而不是文档里的承诺。** 资源键排序后在一个
  `BEGIN IMMEDIATE` 事务里批量获取，冲突整体回滚；进入 `WaitingApproval` 释放锁，批准后
  重新抢锁、校验 Worktree `HEAD`、原子消费 45 秒一次性票据，`HEAD` 漂移转 `NeedsHumanCheck`。

- **📒 副作用不重放。** 外部调用前先提交 `Executing` 记录；崩溃重启后一律转 `Unknown`
  并交给人，禁止自动重试。

- **🗄️ 状态在 SQLite 里，不在内存里。** Task 状态、`task_events` 与 `outbox` 同事务提交，
  至少一次投递，消费侧按 `event_id` 幂等。

- **🌐 HTTP API 可以直接调用。** Task 生命周期 API、版本化 JSON Schema、脱敏状态快照、
  Watchdog SSE 与 Inbox。

- **🛡️ 升级失败能回退。** 独立的 `octog-supervisor` 做一次有界运行：证明端口后面是本次
  启动、预期提交的进程，不匹配时至多执行一次受控回退。

- **🔌 可选的外部信号与进化能力。** 目录 / Feed 信号源、Notification Policy、Notice 账本，以及
  Skill/Tool/Core 受控能力进化——都只在显式配置后装配。

---

## 快速开始

### 1. 安装

octog 尚未发布预编译二进制，从源码构建。需要 `git`、Rust 工具链和 C 编译器
（`sqlite-bundled`）。`rust-toolchain.toml` 固定 **Rust 1.95.0** 并带 `rustfmt` / `clippy`，
`rustup` 会在首次构建时自动安装。

```sh
git clone https://github.com/octog/octog.git
cd octog
cargo build --locked --release
```

产物是 `target/release/octog`。Supervisor 是 workspace 里的独立 crate，需要单独构建：

```sh
cargo build --locked --release -p octog-supervisor
```

> [!NOTE]
> `/healthz` 报告的 `commit` 来自**编译期**的 `OCTOG_COMMIT`，不是运行期环境变量。
> 日常本地运行不用设置；要让 Supervisor 的「预期提交」检查通过，构建时必须带上完整的
> 40 位提交哈希。

<details>
<summary>Windows</summary>

在 PowerShell 里构建与启动，产物路径不同：

```powershell
cargo build --locked --release
.\target\release\octog.exe
```

- 关闭 Session 时用 `taskkill /T /F` 回收整棵进程树，不使用 `unsafe` 的 Job Object。
- Supervisor 的 `child_env` 在 Windows 上默认额外注入 `SystemRoot`。
- Supervisor 配置里的可执行文件路径不能含空格，`.cmd` / `.bat` 不会被解析，要写完整的
  `.exe` 路径。

</details>

### 2. 启动服务并创建第一个 Task

配置只走 `OCTOG_*` 环境变量；模板见
[config/octog.example.env](config/octog.example.env)。

```sh
export OCTOG_DATA_DIR=/var/lib/octog
export OCTOG_SERVICE_BIND=127.0.0.1:8080
./target/release/octog
```

另开一个终端：

```sh
curl -s http://127.0.0.1:8080/healthz
# {"status":"ok","version":"0.1.0","commit":"unknown","boot_id":"..."}
curl -s http://127.0.0.1:8080/readyz
# {"ready":true}；存储不可用时返回 503

curl -s -X POST http://127.0.0.1:8080/api/tasks \
  -H 'Content-Type: application/json' \
  -d '{"task_id":"task-1","created_at_millis":1766000000000}'

curl -s http://127.0.0.1:8080/api/tasks
curl -s http://127.0.0.1:8080/api/tasks/task-1
curl -s http://127.0.0.1:8080/api/status
# 同一快照的 Prometheus 文本导出（无 authenticator；仅限可信网络）：
curl -s http://127.0.0.1:8080/metrics
curl -s http://127.0.0.1:8080/api/schema/tasks
```

取消走 Task 状态机，非法迁移会被拒绝：

```sh
curl -s -X POST http://127.0.0.1:8080/api/tasks/task-1/cancel \
  -H 'Content-Type: application/json' \
  -d '{"cancelled_at_millis":1766000005000}'
```

> [!NOTE]
> Task API 是**持久生命周期 API**，不是对话入口。`POST /api/tasks` 只写入一条 `created`
> 记录：它不接收 Prompt，不注册工作，也不启动任何 Engine。

> [!IMPORTANT]
> 默认只绑定 loopback。当前代码不拒绝非 loopback 地址，也没有认证、TLS 或反向代理约定，
> 不要把服务暴露到公网。

<details>
<summary>配置 Engine 与模型提供方</summary>

Engine ID 的格式是 `<acp|llm>:<name>`。未设置时使用内置默认值。

| 变量 | 作用 |
| --- | --- |
| `OCTOG_ENGINE_CHAT` / `OCTOG_ENGINE_TASK` | Interactive Track / Background Track 的首选 Engine |
| `OCTOG_ENGINE_FALLBACK_CHAT` / `OCTOG_ENGINE_FALLBACK_TASK` | 对应的 fallback |
| `OCTOG_LLM_BASE_URL` / `OCTOG_LLM_MODEL` | Interactive Track 的模型提供方，两者必须一起设置 |
| `OCTOG_LLM_TASK_BASE_URL` / `OCTOG_LLM_TASK_MODEL` | Background Track 的模型提供方，两者必须一起设置 |
| `OCTOG_LLM_PROVIDER` / `OCTOG_LLM_TASK_PROVIDER` | 只允许 `openai` 或 `openai-compatible` |
| `OCTOG_LLM_API_KEY_ENV` / `OCTOG_LLM_TASK_API_KEY_ENV` | **存放 key 的变量名**；配置里永远不出现 key 本身 |

```sh
export OPENAI_API_KEY=sk-...
export OCTOG_LLM_BASE_URL=https://api.openai.com/v1
export OCTOG_LLM_MODEL=gpt-4o
export OCTOG_LLM_PROVIDER=openai
export OCTOG_LLM_API_KEY_ENV=OPENAI_API_KEY
```

被 `*_API_KEY_ENV` 命名的变量必须真实存在于进程环境里；只给 endpoint 或只给 model 都会在
启动前被拒绝。

</details>

<details>
<summary>订阅 Watchdog 事件与读取 Inbox</summary>

`GET /api/watchdog/events` 以 Server-Sent Events 广播 `task_timeout`，载荷只含 Task id。
每个订阅者有有界缓冲，慢消费者会跳过错过的事件；事件不重排、不回放，需要精确状态时回到
Task API 重新同步。

```sh
curl -N http://127.0.0.1:8080/api/watchdog/events
```

Inbox 列出用户可见的通知意图，可以幂等地关闭或忽略：

```sh
curl -s 'http://127.0.0.1:8080/api/inbox?limit=20'
curl -s -X POST http://127.0.0.1:8080/api/inbox/<intent_id>/close
curl -s -X POST http://127.0.0.1:8080/api/inbox/<intent_id>/ignore
```

默认没有外部通知通道，本地 Inbox 是当前唯一用户可见面。

</details>

### 3. 用 Supervisor 做一次有界升级

`octog-supervisor` 是一次有界的运行，不是守护进程。`anchor` 在候选版本已检出、稳定版本
仍在运行时写入稳定锚点；`run` 以 `env_clear()` + 白名单启动新版本，用有界探活证明端口
后面是本次启动、预期提交的进程。

```sh
# 1. 稳定版运行期间，在受管检出里写锚点
./target/release/octog-supervisor anchor --config /etc/octog/supervisor.conf

# 2. 构建候选版本（带完整提交哈希），然后启动一次有界运行
OCTOG_COMMIT=$(git rev-parse HEAD) cargo build --locked --release
./target/release/octog-supervisor run --config /etc/octog/supervisor.conf
```

只有新版本身份不匹配、且 E0–E6 全部可证明时，才会执行至多一次回退
（`git reset --hard <anchor.commit>` → 一次重建 → 一次重启）；否则停止并输出脱敏诊断。
配置表的必填项是 `managed_root`、`checkout`、`child_command`、`bind`，`run` 还需要
`rebuild_command`；`bind` 必须等于转发给子进程的 `OCTOG_SERVICE_BIND`。

主服务启动失败的退出码：`2` 配置错误，`3` 数据目录被其他实例占用，`4` 监听地址被占用。
完整配置表、退出码与 Windows 重建输出目录的做法见
[docs/DEPLOYMENT.zh-CN.md](docs/DEPLOYMENT.zh-CN.md)「进程 Supervisor」。

### 4. 接入外部信号（可选）

设置 `OCTOG_SIGNAL_SOURCES_FILE` 后，octog 从一个 UTF-8 TOML 文件读取信号源、Notification Policy
与 Evolution 配置。文件按严格逐行解析：未知键、缺失键或类型错误都在启动前拒绝。

```toml
[[signal_sources]]
id = "inbox-dir"
kind = "directory"
root = "/var/lib/octog/inbox"

[[signal_sources]]
id = "upstream-feed"
kind = "feed"
feed_url = "https://example.com/updates.xml"
urgency = "urgent"

[notification_policy]
threshold = 60
cooldown_secs = 300
```

> [!NOTE]
> SignalMonitor、Notification Policy、Notice 账本与 Evolution Skill/Tool/Core 都**没有 HTTP 入口**，只能在
> 进程内通过 Composition 的专用访问器使用。字段、默认值与失败语义见
> [docs/CONFIGURATION.zh-CN.md](docs/CONFIGURATION.zh-CN.md)。

### 5. 安全与隐私

- octog **不收集任何遥测**，仓库里没有上报代码。
- 日志、事件与 Trace 不包含凭据、Token、完整 Prompt、模型输出或敏感路径；错误信息只输出
  键名与脱敏原因。
- 子进程以 `env_clear()` 启动，只获得显式白名单里的变量；Scoped Token 绑定 task / session
  并带 TTL。
- 安全漏洞请按 [SECURITY.md](SECURITY.md) 私下报告，不要开公开 issue。

---

## 扩展 octog

octog 把能力边界与安全边界分开：`contracts/` 定义 Port，`runtime/` 执行状态机、锁、审批与
账本，`adapters/` 隔离 Engine、模型、存储与外部信号。

```
bootstrap/      配置加载、composition root（唯一装配点）
  ├─ adapters/  engines(acp, llm) · mcp · storage · memory · signals · skills · worktree · gates · http · sandbox
  ├─ runtime/   interactive_track · background_track · resource_lock · approval_control · recovery
  ├─ kernel/    effort_router · tool_registry · event_bus
  ├─ domain/    task_fsm · policy
  └─ contracts/ ports · models · events · permissions · errors
```

- **添加 Engine 或 Adapter**：实现 `src/contracts/` 里的 Port，放进 `src/adapters/` 对应目录。
  依赖方向单向内聚——`contracts/` 不依赖任何基础设施 crate，`kernel/`、`domain/` 不依赖
  `runtime/`、`adapters/`，SQLite 只出现在 `adapters/storage/`。这些规则由 `octog-archcheck`
  强制，违规直接让 CI 失败。
- **受控能力进化（RFC 0268）**：`[evolution]` 配置存在时才装配 Skill Tier 写入、Tool Docker
  工具离线验证与 Core 核心变更（Runtime 自己的 Worktree + 四道 cargo 门禁 + 人工审批）。
  Runtime 不含任何 `git merge` / `git push` 路径，合并由人在审批后手工完成。

---

## 贡献

欢迎贡献。先读 [CONTRIBUTING.md](CONTRIBUTING.md) 与 [AGENTS.md](AGENTS.md)（AI 宿主与人类
贡献者共用的协作规则），再按 [.github/pull_request_template.md](.github/pull_request_template.md)
开 PR。代码贡献请先开 issue 对齐目标与验收项。

提交前在根目录执行，全部必须通过：

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo run --locked --quiet -p octog-archcheck
cargo run --locked --quiet -p octog-archcheck --bin octog-test-isolation
```

语言规则：代码与注释一律英文；PR 标题、正文、commit message、Issue 与 Discussion 使用英文；
README 英文版为 `README.md`、中文版为 `README.zh-CN.md`，改一份必须同步另一份；运维文档英文为主并保留
`*.zh-CN.md` 中文版；RFC 中英各一份。

### 文档

| 文档 | 内容 |
| --- | --- |
| [docs/PROJECT_SPEC.md](docs/PROJECT_SPEC.md) | 规格：状态机、锁、审批、账本、恢复的权威定义 |
| [docs/API.zh-CN.md](docs/API.zh-CN.md) | 当前生产 HTTP API 与装配边界 |
| [docs/CONFIGURATION.zh-CN.md](docs/CONFIGURATION.zh-CN.md) | 配置入口与失败边界 |
| [docs/DEPLOYMENT.zh-CN.md](docs/DEPLOYMENT.zh-CN.md) | 启动、验证、回滚与 Supervisor |
| [docs/TROUBLESHOOTING.zh-CN.md](docs/TROUBLESHOOTING.zh-CN.md) | 启动、Supervisor 与回滚排查 |
| [docs/DATA_LAYOUT.zh-CN.md](docs/DATA_LAYOUT.zh-CN.md) | 数据目录、审计事实与禁止清理项 |
| [docs/EVALUATION.zh-CN.md](docs/EVALUATION.zh-CN.md) | dev-only 评估 harness、回归数据集与不可变证据报告 |
| [docs/rfcs/](docs/rfcs/README.md) | 重大设计提案 |

运维文档同时提供 `*.zh-CN.md` 中文版；规格目前仍为中文，英文翻译另行提交。

## 许可

[Apache License 2.0](LICENSE)。
