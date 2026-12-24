---
title: "RFC 0006: Phase 23 — 声明式 Agent、Harness Plugin、MCP/Skill 与子会话编排"
description: "Phase 23 提案：以目录级 YAML 声明 Agent，把每个子 agent 建模为带父子谱系的持久化子 Task，经 octog 治理链路（权限、账本、票据、Worktree、崩溃对账）派发，并以「只改授权键」的 examples/polly 作为验收目标。"
---

简体中文 | [English](0006-phase23-declarative-agent-orchestration.en.md)

- Proposal Name: `phase23_declarative_agent_orchestration`
- Start Date: 2026-12-22
- RFC PR: [octog/octog#6](https://github.com/octog/octog/pull/6)
- Design Discussion: [octog/octog/discussions/2](https://github.com/octog/octog/discussions/2)

# Summary

本 RFC 定义 Phase 23：让 octog 成为 **meta-harness**——用一个目录（`config.yaml` + `agents/*/config.yaml` +
`skills/<slug>/SKILL.md`）声明一个 Agent，由 octog 负责派发、治理、恢复与审计。brain 不自己写代码，而是把工作
委派给运行在不同 harness 上的子 agent；每个子 agent 是一个带父子谱系的**持久化子 Task**，复用现有 Task 级的
审批、资源锁、Scoped Token、Operation Ledger 与启动对账。

交付目标：把上游 `examples/polly`（一个多智能体编码编排器）**除白名单键外零改动**地跑在 octog 上。

本 RFC 分三部分，均无开放选项：

1. **Decision**：已拍板的架构选择（D0–D9）与安全/依赖决策。
2. **Contract**：状态转换、事务边界、恢复规则、安全约束与验收测试（T1–T8）。
3. **Prerequisite**：Gate 0 实测结论、进入编码前必须同步的仓库工程项、交付切片顺序。

本 RFC 同时携带规格修订（规格 §16 新增 Phase 23、§17 新增测试矩阵、§8 状态机与 Session 复用边界的修订），
见「规格修订」一节。合入本 RFC 不表示 Phase 23 已排期、已实现或已验收。

# Context

## 动机

polly 把「编排」写在 prompt 与 skills 里：跨厂商复核、永不 merge、每任务一个 Worktree、每 turn 派发上限，
都依赖模型自觉。octog 的增量价值是把其中可判定的部分变成运行时不变量——事务、权限强制点、账本与崩溃恢复。
反过来，octog 目前缺三样东西，导致「一份 YAML 描述的 Agent」无法运行。

## 现状证据

以下事实在 `main@c7813ba` 核实（Discussion 撰写时的基线为 `main@dd939b1`）：

| 现状 | 证据 |
| --- | --- |
| 生产装配的 `PermissionHandler` 是 `DenyAllTools`，任何工具调用 fail-closed | `src/bootstrap/composition_root.rs:847` |
| MCP `execute_tool` 直接返回「tool execution is not configured in this phase」 | `src/adapters/mcp/server.rs:368` |
| ACP preset 只有 `claude-code` 与 `codex`，是编译期切片，没有自定义 harness 入口 | `src/adapters/engines/acp/preset.rs:71` |
| `SessionOptions` 只有 `track` / `workdir` / `effort` / `model`，没有 Agent 身份、prompt、工具面与策略 | `src/contracts/ports.rs:41` |
| 现有 ACP adapter 未使用 SDK 已提供的 `NewSessionRequest.system_prompt` / `mcp_servers` | `src/adapters/engines/acp/mod.rs`（无引用） |
| `SkillFilePort` 只服务 Evolution L1 写侧；Phase 20 Inbox 是外部信号通知账本，不是子 agent 结果收件箱 | 规格 §14.1、RFC 0246 |

结论：没有执行链路（brain 无法被 prompt，工具被拒绝或缺少账本绑定）、没有编排层（子会话无处安放）、
并发模型不同（polly 是「派发后结束 turn、完成时唤醒」，现有引擎是同步跑完一个 turn）。

# Goals / Non-goals

## Goals

- 目录级 YAML（`spec_version: 1`）编译为不可变 `AgentSpec`，fail-closed 校验。
- `sys_session_*` 后端：子 Task 派发、命名续聊、收件箱、取消、历史、roster 就绪报告。
- 把 polly 的硬规则机制化：Worktree 隔离、reviewer 不可变快照、跨厂商复核、无 merge 路径、派发配额。
- 崩溃后不自动重放、不二次写入；人工核验路径可审计。
- 验收：`examples/polly` 只改白名单键，两个 harness（claude-code、codex）就绪即可编排。

## Non-goals

- Web UI、Kanban、上游 `extensions`、跨 harness memory、云端 sandbox、原生 TUI 接管。
- 上游 `tools` 的 `function` 类型（`tools/python/` 本地代码）。
- 为没有上游 ACP bridge 的 harness 手写适配协议。
- 7 个 harness 的全量安装担保；P0 只要求两个 worker 就绪。
- 合并（merge）：octog 是唯一放行权威，但 orchestrator 不暴露 merge 工具，人负责 merge。

# 1. Decision

## 1.1 整体分层

本阶段引入 **3 个功能层 + 1 组机制 + 治理增强集**：

| 项 | 职责 | 新增契约 / 端口（提案名） | 落点 |
| --- | --- | --- | --- |
| **F1 声明与策略编译层** | 读 Agent 目录 → 校验 → 不可变 `AgentSpec`；引用完整性；octog 命名策略编译；`SessionOptions` 受控扩展 | `AgentSpec`、`AgentSpecSource`、`AgentRegistry` | `contracts`（值类型 / 端口）、`kernel` / `domain`（纯校验）、`adapters`（文件 + YAML）、`bootstrap` |
| **F2 子会话编排层** | 持久化子 Task + 父子谱系；`sys_session_*` 后端；派发映射；崩溃对账；收件箱读模型；配额；取消级联 | `SubTaskLineage`、`SubTaskRepository`、`AgentInbox`、`DispatchQuota` | `contracts`、`domain`、`runtime`、`adapters`（SQLite 迁移、worktree）、`bootstrap` |
| **F3 Skill 读侧** | 发现并加载 `skills/<slug>/SKILL.md` | `SkillCatalog` | `contracts`、`runtime`（prompt 装配）、`adapters/skills` |
| **M Harness 接入机制（非独立层）** | `spec → AcpEngineConfig` 装配；别名映射；harness plugin（manifest + launcher）；就绪探测 | `HarnessDescriptor`、`HarnessPluginSource`、就绪类型 | `contracts`（descriptor 值类型）、`adapters/engines/*`、`bootstrap` |
| **G 治理增强集（横切）** | 复用 Task 级审批 / 锁 / 票据 / token / 账本 / 启动对账；补齐 operator 常设授权、审批超时、崩溃归属清理、取消级联、inbox 幂等 | `[agent_defaults]` 常设授权类型；`ask_timeout` 入 ApprovalGate | `contracts`、`kernel`、`domain`、`runtime`、`adapters/storage/sqlite` 迁移 |

F1 的要点：

- 输入是目录：`<agent>/config.yaml` + `<agent>/agents/<peer>/config.yaml` + `<agent>/skills/<slug>/SKILL.md`。
- 字段全集：`spec_version`、`name`、`description`、`spawn`、`executor`、`prompt`、`async`、`cancellable`、
  `timers`、`tools`、`guardrails`；`os_env` 只保留 `cwd`。未知字段、未知枚举 → 校验错误（记录精确路径）。
- `spec_version` 只接受 `1`；`tools.agents` 每项必须存在对应的 `agents/<name>/config.yaml`；
  `spawn: true` 才注册 `sys_session_create`；`harness` 必须能经 M 机制解析；`tools` 只支持 `mcp` 与 `agent`。
- 被拒绝的语义（`sandbox: none`、`yolo`、函数策略、`config_path` 自定义子 agent、`terminals`）**不进入 schema、
  不给类型表示**，只能以未知键拒绝。
- YAML 解析只出现在 `adapters`；`contracts` / `kernel` 只处理纯值（Ports 纯度不变）。

F3 与 Evolution L1 写侧（`SkillFilePort`）是两条路径，不混用；`SkillCatalog` 只读，复用现有目录与路径校验。

## 1.2 核心决策记录（D0–D9，已拍板）

| 编号 | 决策 |
| --- | --- |
| **D0 Plugin 与 EngineKind** | 不新增 `EngineKind` 变体。harness plugin 仅作为 ACP launcher 的数据来源，传输只有 `acp-stdio`；plugin id ≠ engine id；不得自创执行协议。发现 ≠ 信任 ≠ 启用。 |
| **D1 命名与别名兼容白名单** | 内核与配置字段一律使用 octog 命名，不引入上游 Python 模块路径作为兼容策略 ID；外部 harness 名由 adapter 做别名映射。**别名兼容白名单**精确放行 `executor.type`、`executor.config.harness`、`executor.config.smart_routing_harness` 三个路径，不得扩大至整个 `executor.config`。它与 §2.7 的**验收 diff 白名单**是两个独立集合：前者规定 adapter 能映射哪些上游键，后者规定 `examples/polly` 相对上游允许在哪些键上不同。 |
| **D2 子会话状态机** | 新增 `WaitingChildren` 状态：`Running → WaitingChildren → Queued → Running(新 Attempt) → Completed/Failed`。子完成 ≠ 父完成；子失败不必然父失败，必须唤醒父 brain 决策；父进 `Completed` 前全部后代必须终态。 |
| **D3 重启与恢复** | 重启后处于 `Queued` 的子 Task 一律转 `NeedsHumanCheck`，不自动重放。人工确认 → `Queued` 必须审计且幂等，不覆盖原 Operation 记录，并保留恢复原因。 |
| **D4 续聊、互斥与 Fencing** | 续聊优先走 ACP session resume；不支持则经 checkpoint → 摘要 → 选定事件 → 新 session。运行中 `send` 直接返回 `Busy`。每个 Attempt 持递增 fencing token 约束 worker 数据面；控制面写操作由 orchestrator epoch 校验。 |
| **D5 派发配额** | `spawn_bounds` 按**父 Attempt** 计数（新 Attempt 重置，同 Attempt 重入不重置），同时覆盖 `sys_session_send` 与 `sys_session_create`。 |
| **D6 Worktree 隔离** | 由派发层创建并注入 worker 上下文，同 Task/Attempt 幂等复用；不在 shell 层硬禁 `git worktree`。主工作区隔离依赖执行目录、文件权限与运行时资源隔离。 |
| **D7 跨厂商复核** | vendor 由 engine 注册声明（harness 厂商与模型厂商分开记录，跨厂商复核以模型厂商为准）。同 vendor 默认告警并要求 operator 显式放行；无可用异厂商时仅允许经 operator 授权的降级，并全量审计。 |
| **D8 收件箱口径（方案 B）** | 复用现有 outbox/Notice 存储，增加 `parent_task_id` 寻址列与幂等键作为读模型，不新建存储。唤醒调度器只负责 coalescing 触发父 Task 唤醒，不以通知条数驱动重复入队。 |
| **D9 产品入口** | P0 仅提供 `octog run <dir> <goal>` CLI，直接调用与未来 HTTP 相同的 Application/Orchestrator 接口；CLI 内不实现编排。 |

D2 的子会话语义：

- 每个子 agent 是一个持久化子 Task，带 `parent_task_id`、`root_task_id` 与 `(parent_task_id, title)` 唯一槽；
  治理键沿用 Task 级，不引入 holder 维度。
- 命名续聊 = 同一子 Task 的新 Attempt：`sys_session_send(agent, title, …)` 首次创建子 Task，之后同一
  `(agent, title)` 续聊；或以 `session_id` 寻址（限 caller 的后代）。
- 向**运行中**的子会话追加消息不做（与规格 §8.4 Session 绑定 Attempt 冲突），返回 `Busy`。
- 取消只允许作用于后代；聚合根 = `root_task_id`。
- `purpose` 取 `implement` / `review` / `explore` / `search`；`review` 与 `explore` 只读。

D8 的备选「scheduler 消费 outbox 后按 roster 重新入队」（方案 A）已否决：它把「触发一次 brain turn」误写成
「按通知条数重入队」。

## 1.3 安全与依赖决策

- **拒绝 `yolo: true` / `permission_mode: auto`**：不给类型表示，校验期拒绝。无人值守 fanout 靠 operator 在
  `[agent_defaults]` 中按 `(目的类别, 工具范围, TTL)` 声明的常设授权 + 执行时签发并消费 45 秒一次性票据实现
  （规格 §10.3 第 13 步；以规格的 45 秒为准，Discussion 草稿中的 30 秒不采用）。
- **YAML 解析 crate**：选定 `yaml_serde`（0.10.7，YAML 组织维护，声明 MSRV 1.82，MIT OR Apache-2.0），语义与
  `serde_yaml` 一致（重复键报错、tag 保留、merge key 需显式 `apply_merge()`）；`noyalib-serde-yaml` 仅作备选。
  `noyalib` 原生 API 重复键静默 last-wins、`serde-saphyr` 默认静默丢弃未知 tag，均不满足 fail-closed 要求。
- **MCP 与 harness 是两条边界**：harness plugin 只接入 ACP 执行器；MCP server 是工具集成，不是 harness。
  `SessionOptions.mcp_servers` 只表达 ACP session 需要挂载的工具服务器。
- **P23-A 交付内部接口**：Application/Orchestrator 内部调用接口与可由集成测试调用的执行入口在 P23-A 落地；
  `octog run` 是调用同一接口的 CLI 外壳（D9），不在 CLI 内实现编排。

## 1.4 Harness 接入机制细节

- `HarnessDescriptor`：稳定 harness id + 别名、传输（仅 `acp-stdio`）、`command` / `args`、环境变量白名单、
  能力（是否支持 system prompt 及其模式、MCP 注入）、就绪探测。
- 内置 harness：ACP preset（`acp:claude-code`、`acp:codex`）与 LLM provider engine（`llm:*`）。
- 兼容别名（polly 的 7 个 worker 名必须可解析）：`claude-sdk`、`claude-native`、`codex-native`、`opencode-native`、
  `cursor-native`、`hermes-native`、`antigravity-native`、`pi`。
- 首版映射：`claude-native` → `acp:claude-code`；`codex-native` → `acp:codex`；`claude-sdk`（brain）→ `acp:claude-code`
  （Gate 0 已验证）；其余 5 个为**条件项**，只有上游存在可用 ACP bridge 时才经 harness plugin 接入，否则 out of scope。
- 就绪报告：`sys_session_get_info.configured_harnesses` 返回 7 个约定键
  （`claude-native`、`codex-native`、`opencode-native`、`cursor-native`、`hermes-native`、`antigravity-native`、`pi`）。
  布尔值只是兼容表层；octog 侧返回结构化状态与机器可读原因，`false` 必须能映射到具体失败类别
  （`"binary-missing"` / `"needs-auth"` / `"version-too-low"`，RFC 0057 扩展 `"mode-unsupported"` /
  `"isolation-unsupported"` / `"attestation-failed"`）。就绪探测失败只使对应 harness 不可选，
  不使 `AgentSpec` 静态校验失败。brain 自身的 harness 不在这 7 个键里；brain 不就绪时 `octog run` 直接失败。
- 单个坏 plugin 被隔离拒绝（记录 load error、跳过），不影响其他 harness。
- 引擎能力按引擎声明：`systemPrompt` 的 `override`（claude）与 `append`（codex）分别进能力声明，不假定公共模式。

## 1.5 必需工具面

| 工具 | 首版 |
| --- | --- |
| `sys_session_send`、`sys_session_create`、`sys_read_inbox`、`sys_session_get_history`、`sys_session_get_info`、`sys_cancel_task`、`sys_os_shell` | P0 |
| `sys_list_models`、`sys_advise_models`、`sys_timer_set`、`sys_terminal_launch` | P1（polly prompt 写明 "if available"；`terminals` 在 P0 校验拒绝） |

`sys_session_create` 只能按 id 启动 operator 已准入的 agent；`config_path` 自定义子 agent 被拒绝（agent 自我扩权）。
两桥的 `sys_*` 均为延迟发现（ToolSearch / lazy load），验收不能只看启动期工具列表。

# 2. Contract

## 2.1 `WaitingChildren` 状态转换与 Coalescing

| 当前状态 | 条件 | 后续状态 |
| --- | --- | --- |
| `Running` | brain 本 turn 结束，仍有非终态后代 | `WaitingChildren` |
| `WaitingChildren` | 某子 Task 失败 | `Queued`（唤醒 brain，新 Attempt，由 brain 决定后续） |
| `WaitingChildren` | 某子 Task 完成，且全部后代已终态 | `Queued`（唤醒 brain，新 Attempt） |
| `WaitingChildren` | 某子 Task 完成，仍有其他后代未终态 | 保持 `WaitingChildren`（本次事件仍入收件箱） |
| `WaitingChildren` | 父 Task 被明确取消 | `Cancelled`（向非终态后代传播取消） |
| `WaitingChildren` | 等待超时或后代状态对账异常 | `NeedsHumanCheck` |

- **没有人工恢复入口**：`WaitingChildren → Queued` 只由上表两种子 Task 终态事件触发。人工介入经等待超时或对账异常转入
  `NeedsHumanCheck`，再按规格既有规则（人工决定恢复并重新校验）进入 `Queued`。
- **唤醒合并（Coalescing）**：同批次多个子 Task 进入终态时，以 `(parent_task_id, parent_attempt_id)` 为幂等键
  只产生**一次**唤醒事件，父 Task 从 `WaitingChildren → Queued` 只迁移一次；后到通知留在收件箱供新 Attempt 读取。
- **子 Task 进入 `NeedsHumanCheck` 不是终态**，不自动唤醒父 brain；父 Task 保持 `WaitingChildren` 继续等待其他后代。
  只有子 Task 终态事件、父 Task 显式取消或父级等待超时才触发父状态转换，避免兄弟失败把父 Task 错误唤醒。
- **锁与 token**：`WaitingChildren` 是父 Attempt 已结束的挂起态。进入时释放父 Task 的全部资源锁；
  唤醒后仍走 `Queued → Running` 的既有规则，由 Scheduler 重新获取锁并启动新 Attempt；已结束 Attempt 的
  Scoped Token 与 fencing token 失效，不继承到新 Attempt。
- **没有 `WaitingChildren → Completed` 直接边**：挂起态没有执行权限，无法运行 brain turn。父 Task 完成（要求全部后代终态）只能发生在被唤醒的新 Attempt 内，走既有 `Running → Completed`；若仍有非终态后代，brain turn 结束后回到 `WaitingChildren`。
- **边界语义**：超时 ≠ worker 已停止，取消请求 ≠ 取消完成。进入 `NeedsHumanCheck` 后保留后代状态、Attempt 与
  Operation 记录，确认停止后再释放资源。

## 2.2 事务边界与 Fencing

- **派发配额与创建**：子 Task 创建与 `spawn_bounds` 计数扣减必须在同一 `BEGIN IMMEDIATE` 事务内完成，
  并发 spawn 不得突破上限，也不能被新进程或重启绕过。
- **外部副作用先行入账**：所有写操作、远端调用与派发（`sys_session_send` / `sys_session_create`）必须先将
  `OperationRecord` 写入 `Executing` 并持久化 `dispatch → (task_id, session_id, engine_id)` 映射，再启动子会话/进程。
- **启动对账**：派发映射并入 StartupReconciliation。重启后发现子 Task 处于 `Queued`、或 Operation 仍为 `Executing`，
  一律转 `Unknown` / `NeedsHumanCheck`，不自动重放，父收件箱收到「需人工核验」。
- **Attempt 互斥**：同一 Task 同一时刻最多一个有执行权限的 Attempt；新 Attempt 派发前，前一 Attempt 必须已终态或
  已可靠终止并完成 fencing，否则立即返回 `Busy`（明确的安全失败，不阻塞等待）。租约过期不证明旧 worker 已停。
  Gate 0 证实 claude 桥允许双进程并发驱动同一 session，互斥与 fencing 必须由 octog 自建。
- **双面隔离**：worker 数据面（状态写入、工具授权、副作用）强制校验递增 `fencing_token`；控制面写操作
  （`NeedsHumanCheck` 转换、取消传播、`ask_timeout`、启动对账清理）强制校验 `orchestrator_epoch`。
- **Acp ↔ Llm 切换必须重建执行绑定**：新 Attempt 获得新的 engine binding、session/checkpoint 上下文与 fencing token；
  旧 Attempt 的工具 token、权限上下文与派发凭证不得继承。checkpoint/摘要只作为新 Attempt 的输入数据迁移，不迁移授权。
- **账本序**：Operation Ledger 不要求所有 Task 的副作用全局串行化。同一父 Task 内的派发、子 Task 创建、完成通知与
  inbox 读取必须存在可比较的因果序；跨 Task 只保留数据库单调序用于审计展示，不作为副作用执行顺序约束。

## 2.3 Operator 常设授权

常设授权不能绕过 `PermissionHandler`；它是可重复签发一次性票据的策略来源，不是执行凭证。

1. **签发作用域**：每次授权绑定授权主体、agent 或 harness id、purpose 类别、精确工具/动作集合，并记录签发时的
   Task/Attempt 上下文；不同 Task/Attempt 不共享有效授权实例。
2. **bundle 只能收紧**：工具集合是子集、purpose 类别相同或更窄、TTL 相同或更短、审批/隔离约束相同或更严；
   禁止增加工具、扩大 purpose、延长 TTL、关闭强制审批。校验器 fail-closed。
3. **撤销/过期**：授权撤销或到期后，已签发但未消费的一次性票据在下一个授权检查点立即失效；已消费并进入
   `Executing` 的外部副作用不自动回滚，按账本与 Drift Check 对账，异常结果转 `NeedsHumanCheck`。
4. **强制审批无条件优先**：`blast_radius` 灾难集（force-push、`rm -rf /`、reset 到远端 ref）等强制审批策略
   覆盖常设授权；常设授权不得放宽、覆盖或绕过该类策略。
5. **purpose 类别**：首版使用平坦集合做机械校验；若引入层级或「更窄」偏序，必须显式定义包含关系与校验算法。

## 2.4 审批超时、取消与崩溃恢复

- **`ask_timeout` 使用持久化 wall-clock 截止时间**，服务重启或停机继续计时；重启时已到期的审批直接转
  `NeedsHumanCheck`，不重置等待时间。`guardrails.ask_timeout` 的单位换算必须与上游语义对齐。
- **父 Task 取消的完成条件**：所有非终态后代的 Attempt 已终态且旧 worker 进程树已确认停止；未全部确认前
  不删除 worktree、不回收锁/票据。确认失败或超时的后代转 `NeedsHumanCheck`，父 Task 也转入需人工核验状态。
  取消级联只作用于后代；子失败不自动取消兄弟。
- **worker 崩溃后若进程仍存活或停止状态不可确认**：保留锁、票据、worktree 与派发记录，Operation 保持 `Unknown`，
  不重新派发；只有旧 Attempt 终态、进程停止确认与 fencing 完成后，才允许人工确认后的新派发路径。
- **重启恢复**：保留取消传播与回收进度；重启后处于 `Queued` 的子 Task 转入 `NeedsHumanCheck`（D3）。
  人工确认 → `Queued` 必须审计且幂等。
- **inbox 幂等**：已消费但 orchestrator 未处理的消息以 `(parent_task_id, 幂等键)` 去重。
- 父超时先停后代 worker 再回收资源。

## 2.5 MCP 工具治理边界

**禁止把可产生外部副作用的 MCP Server 原样挂给 ACP harness 直连执行。** Gate 0 的 MCP stdio 桩只证明协议可达性，
不证明 harness 直连调用经过了 `PermissionHandler`、Operation Ledger、一次性票据或恢复对账。

1. **治理型工具的唯一执行面**：所有外部副作用、写操作、远端调用或需要审批/配额/账本的 MCP 工具，必须由 harness
   调用 octog 控制的 MCP proxy / tool boundary；顺序为：授权判断 → `operations(Executing)` → 上游调用 → 终态回写。
   启动前已存在的 `Executing` 继续转 `Unknown`，不重放。
2. **直连例外**：`SessionOptions.mcp_servers` 只可挂载仅暴露只读、本地发现或上下文查询工具的 server；这类 server
   不得调用远端服务、写文件、执行进程或访问 scoped credentials。无法静态证明只读时按副作用工具处理。
3. **不依赖桥内审批**：ACP `session/request_permission` 只是协议信号，不是放行权威。MCP proxy 是外部副作用工具的
   强制拦截点；`PermissionHandler` 拒绝时不得调用上游，且不得产生可消费的有效票据。
4. **身份**：proxy 接受的每个调用携带绑定 Task/Attempt/Session 的 scoped token；Operation Record 记录 harness id、
   session/attempt、tool/server id、规范化参数摘要与结果状态。不得用 harness 自行构造的身份绕过 octog 签发的 token。
5. **内部 `sys_*` 工具**走同一条边界：scoped token、`PermissionHandler`、Operation Ledger。
6. **未来变更**：若后续要允许 harness 直连外部副作用 MCP Server，必须另立 RFC。

## 2.6 四条跨决策硬约束

1. **父子取消、失败与资源回收闭环**（D2/D3/D6）：父取消向所有非终态后代传播；子失败不自动取消兄弟；
   父超时先停后代 worker 再回收；worktree 必须在确认 worker 已停止后删除；重启恢复须保留取消传播与回收进度。
2. **Reviewer 审查不可变快照**：`implementer → 创建不可变快照 → reviewer（独立 worktree）→ 结果绑定
   (snapshot_id, commit_sha, diff_digest, reviewer_engine_id, vendor) → 校验身份 → 接受/拒绝`。审查期间发生新改动，
   旧结果不得用于新版本；orchestrator 不暴露 merge 工具。
3. **Plugin 信任边界**：
   - **信任来源**：默认只发现并启用用户级 plugin；工作区级 `.octog/plugins/` 默认禁用，仅 CLI 显式参数或 operator
     allowlist 可启用。发现 ≠ 信任 ≠ 执行授权——否则任何带 `.octog/plugins/` 的仓库被 clone 下来就能运行任意 launcher。
   - **启动环境**：强制 `env_clear`，仅注入 manifest 声明且经 operator 策略允许的变量；manifest 声明不等于自动获得访问权。
   - **审计**：记录启动、退出、退出码及脱敏后的 stderr 摘要；审计日志本身不得泄露凭据。
   - plugin 不得绕过 orchestrator 自建 Task。签名与分发体系后补。
4. **审批、隔离与长上下文准入**（基于 Gate 0 实测）：
   - **octog 是唯一放行/合入权威**：桥内 `auto` 模式不会转发 `session/request_permission`，不产生有效票据。
     启动时禁止 `auto` / `yolo` / `bypassPermissions` / `agent` / `agent-full-access`；claude 桥显式 `set_mode(default)`，
     codex 桥显式 `set_mode(read-only | workspace-write)`。两桥默认模式均自动放行，必须显式 `set_mode`；
     若某桥无法关闭内部自动审批，禁止该桥进入无人值守自动合入路径并在启动期告警。brain 额外禁用写类工具与裸 shell：
     按 RFC 0057，这实现为 octog 权限执行点对 brain 会话的拒绝，并以真实桥探针验证，因为 ACP 没有移除工具的请求。
   - **配置隔离**：`env_clear` 不覆盖用户级配置文件与 hooks。claude 桥必须设置
     `_meta.claudeCode.options.settingSources: []` 并禁用 hooks；codex 桥必须使用独立 `CODEX_HOME` 与最小 config
     （权限模式只能经 ACP `set_mode` 设置，不能靠 config）。隔离后 `base_url` 与凭据均须由 octog 显式白名单注入。
     关不掉的视为不可信环境，禁止静默放行。
   - **事后对账（Drift Check）**：子会话结束或回收前比对 worktree 变更与账本，发现未入账变更直接转
     `NeedsHumanCheck` 并阻断流转。
   - **引擎能力与准入**：`systemPrompt` 的 `override`（claude）与 `append`（codex）分别声明；brain 准入须通过
     「指令遵循探针 + 最小上下文」测试，不能只看模型名。准入阈值分计量控制：claude 看 token 硬限
     （实测按约 2.3 字符/token 估算，预留 system prompt/工具 schema），codex 同时卡单条消息 1,048,576 字符上限，
     并记录 `used` 回落作为自动压缩事件；`usage_update.size` 仅作遥测。关键编排状态必须落账本并可经 `sys_*` 回查。

## 2.7 `examples/polly` 验收 diff 白名单

文件级：`examples/polly/config.yaml`、`agents/{agy,claude_code,codex,cursor,hermes,opencode,pi}/config.yaml`、
`skills/{investigate,fanout,cross-review}/SKILL.md` 除下列键外按上游原样读取。

| 键（精确路径） | octog 处理 |
| --- | --- |
| `yolo` / `permission_mode` | 删除；校验期拒绝 |
| 任意深度的 `sandbox`、`os_env.type` | 删除；校验期拒绝（octog 无法兑现「不沙箱」） |
| `terminals` 整块 | 删除；P0 校验拒绝 |
| `spawn` 下的 `config_path` | 删除；校验期拒绝 |
| `guardrails.policies` 的 `type` / `function.path` | 改写为 octog 命名策略：`spawn_bounds`、`blast_radius`、`purpose_guard`，参数同名（`gate_pushes`、`max_dispatches_per_turn`、`dispatch_tools`、`allowed_purposes`） |
| `executor.type` | adapter 别名映射到 octog 运行时（D1） |
| `executor.config.harness` | adapter 把外部 harness 名映射到 octog 规范名（D1） |
| `executor.config.smart_routing_harness` | 上游语义 octog 无对应，P0 忽略（D1） |

本白名单（验收 diff 白名单）与 D1 的别名兼容白名单相互独立：后者是它的真子集，只约束 adapter 的键映射。验收白名单含少量非授权键（`sandbox` / `os_env.type`），因为 octog 无法兑现它们。白名单之外的任何差异都使 T1 失败。

## 2.8 验收测试（T1–T8）

- **T1 验收 diff 白名单**：`git diff --no-index <upstream>/examples/polly <octog>/examples/polly` 仅落在 §2.7 的键内；
  `octog agents validate examples/polly` 通过（8 个 YAML + 3 个 `SKILL.md`）。
- **T2 启动与就绪**：`sys_session_get_info.configured_harnesses` 返回 7 个约定键，已装 claude-code/codex 只有在
  `set_mode` 与配置隔离成功（RFC 0057 D-T2a/b）后、且作为 brain 使用时约束探针通过（RFC 0057 D-T2c）后为 `true`；
  其余报 `false` / `"binary-missing"` / `"needs-auth"` / `"version-too-low"` / `"mode-unsupported"` /
  `"isolation-unsupported"` / `"attestation-failed"`；brain 不就绪时 `octog run` 直接失败。
- **T3 派发与收件箱**：`sys_session_send` 创建子 Task 与独立 worktree；返回句柄后父 turn 可结束；完成后父经
  `sys_read_inbox` 收到结构化结果；`review` / `explore` 只读约束生效。
- **T4 并发治理与配额**：同一父 Task 下两个子 Task，一个进 ASK 不冻结兄弟、不吊销兄弟 token；`spawn_bounds`
  按父 Attempt 计数在重启后仍生效（同 Attempt 重入不重置，新 Attempt 重置）。
- **T5 崩溃恢复**：`Executing` 后、句柄写回前 kill；重启后子 Task Operation 为 `Unknown`、不自动重放，
  父收件箱收到需人工核验通知，无二次写入。
- **T6 机制化复核**：无 merge 工具；reviewer 仅获 diff 快照路径；同 vendor 触发告警并要求 operator 显式放行，
  降级须授权并全量审计（记录原始 review 要求、实际引擎及 vendor、授权主体与原因）；不得静默绕过 review。
- **T7 Harness Plugin**：mock ACP stdio plugin 正常出现在就绪表并完成派发；坏 manifest 被隔离拒绝且不影响其他 harness；
  工作区级 plugin 未经显式启用不被加载。
- **T8 工具面**：声明的外部 MCP 工具与内部 `sys_*` 工具均走通 scoped token、权限判定与 Operation Ledger；
  必须实测 harness → octog MCP boundary → 上游 server 的完整调用，核对授权拒绝时上游零调用、放行时
  `Executing` / 终态账本成对存在、重启后 `Unknown` 不重放；直连只读例外须有负向测试，证明声明副作用能力时 fail-closed。
  MCP 工具为延迟发现，不能只检查启动期工具列表。

# 3. Prerequisite

## 3.1 已完成门槛（Gate 0，2026-12-22 关闸）

Gate 0 在仓库外以真实两桥执行（`claude-agent-acp@0.117.1`、`codex-acp@2.14.1`，与 `preset.rs` 同版本），
以下为带日期的实测结论，作为本 RFC 契约的依据；POC 产物不随仓库交付。

- **ACP 双桥**：initialize 握手、stdio MCP 挂载、270 行 system prompt 三处行为探针（claude `override` / codex `append`）、
  `sys_session_send` 桩端逐字节一致、跨进程 `session/load` resume 全部 PASS。
- **多模型准入**：claude 5 模型 + codex 5 模型通过；`qwen3.8-27b`（上下文不足）与 `group/flash[low]`
  （指令遵循不达标）验证了准入探针的必要性。
- **审批 A/B 与配置隔离**：两桥默认模式均自动放行，显式 `set_mode` 后均成功转发 `session/request_permission`；
  claude `settingSources: []` 与 codex 独立 `CODEX_HOME` 隔离均已验证。
- **D4 并发竞争**：claude 桥允许双进程并发驱动同一 session，codex 桥拒绝（`-32600` / `thread_active_writer`）。
- **真实长上下文**：`claude-haiku-5-5[1m]` 单轮 875,478 token 通过、约 1,051,276 token 显式报错 `Prompt is too long`；
  codex `gpt[medium]` 单轮 230,083 token 通过、单条消息存在 1,048,576 字符上限、多轮触发自动压缩
  （`used` 从 488,111 回落至 270,964）。
- **YAML crate**：四家候选 × polly 8 个 YAML + 语义夹具实测，1.95.0-msvc 全部构建通过，选定 `yaml_serde 0.10.7`
  （POC 未改根 `Cargo.toml`、`PHASE_SCOPES` 与 `Cargo.lock`）。

## 3.2 进入编码前仍需同步的仓库工程项

- **阶段与架构检查**：正式引入 `yaml_serde` 的 PR 必须同步更新根 `Cargo.toml` 的 `phase`（`22 → 23`）、
  `tools/archcheck` 的 `PHASE_SCOPES` 累计集合、允许的阶段范围，以及「未授权阶段失败 / 授权后通过」语料；
  规格 §15.2 的对应行随本 RFC 落盘。
- **依赖锁**：对应 PR 提交 `Cargo.lock` 变更。
- **ACP 装配**：`mcpServers[].env` 使用 `{name, value}` 数组格式（对象被拒，`env: []` 整体替换环境）；
  改造 `src/adapters/engines/acp/mod.rs` 使用 SDK 的 `NewSessionRequest.system_prompt` / `mcp_servers`。
  `npx -y` 冷装本机超过 4 分钟且与握手失败不可区分，关键路径必须预热或预装。
- **T1 白名单与 `PHASE_SCOPES` 是两套机制**，分别更新。

## 3.3 尚未验证、须在对应切片编码前定义的事项

以下事项写入契约方向，但**不是已验证事实**；实现 PR 必须先给出可测试定义并通过评审：

- **进程停止证据**（§2.4）：本地进程 PID / 启动时间 / 进程树快照、远程 worker 的终止凭证，以及 PID 复用时的判定规则。
- **purpose 偏序**（§2.3 第 5 条）。
- **同父 Task 因果序的事务映射**（§2.2）：派发、子 Task 创建、完成通知与 inbox 消费对应的具体事务边界与读序。
- **plugin 定名**（§2.6 第 3 条）：用户级与工作区级目录常量、启用配置键、CLI 参数名、审计字段与负向测试。
  本 RFC 使用 `.octog/plugins/` 作为工作区级路径，其余名称在 P23-B 实现前定名。
- **MCP proxy 三路径实测**（§2.5、T8）：拒绝 / 放行 / 重启。
- **父 Task 等待超时与某个子 Task `NeedsHumanCheck` 并存时**的状态转换、通知合并与人工核验路径。

## 3.4 交付切片顺序

1. **P23-A（执行链路前置）**：账本绑定 `ToolExecutor`、命名策略 `PermissionHandler` 替换 `DenyAllTools`、
   MCP 工具执行路径、Application/Orchestrator 内部执行入口与 Chat/Task Lane 装配。没有它，后续任何语义都不可观察。
2. **P23-B（F1 + M + F3）**：`yaml_serde` 正式引入、`AgentSpec` / `AgentRegistry`、harness 别名与 plugin
   （manifest + launcher）、`SkillCatalog`、`SessionOptions` 扩展、`octog agents validate`。
3. **P23-C（F2 + G）**：子 Task 父子谱系迁移、D2 `WaitingChildren` 与 D8 收件箱读模型、D3/D4/D5 fencing 与配额、
   `sys_*` 后端、operator 常设授权与审批超时、worktree / 快照 / Drift Check。
4. **P23-D（验收与 roster）**：`octog run` CLI 外壳、跑通 `examples/polly`（2 harness）、剩余 harness 条件项接入、
   `sys_list_models` / `sys_advise_models`。

按规格 §16 的顺序规则，P23-A 在 Phase 22 验收通过（已满足）后进入；每个切片验收证据记录在对应 Issue 的关闭评论。

# 规格修订

本 RFC PR 同时修改 `docs/PROJECT_SPEC.md`：

- §1：阶段范围扩到 Phase 0～23；核心能力列表补充声明式多 Agent 编排。
- §2：Phase 23 在既有受控链路之外增加编排链路。
- §8.1 / §8.2：新增 `WaitingChildren` 及其合法边。
- §8.4：子 Task 命名续聊允许跨 Attempt 的 session resume（D4），其余 Task 维持「Session 不跨 Attempt 复用」。
- §15.2：新增 Phase 23 的依赖行（`yaml_serde`）。
- §16 / §17：新增 Phase 23 交付目标与测试矩阵。

# Drawbacks

- 新增一个 Task 状态、父子谱系列与迁移，状态机与恢复路径变复杂；每条新边都要有失败注入测试。
- 把 prompt 里的规则机制化意味着更多不可配置的硬约束，上游 Agent 目录需要按白名单修改才能运行。
- 新增 YAML 依赖与解析面，扩大供应链与输入校验面。
- 双桥默认自动放行意味着 octog 必须对每个桥维护显式 `set_mode` 与配置隔离，桥升级可能改变行为。

# Rationale and alternatives

| 备选 | 不采用的原因 |
| --- | --- |
| 把上游 Python 模块路径当作兼容策略 ID | Rust 项目不在源码里引入上游 Python 标识；策略一律用 octog 命名 |
| 为非 ACP harness 新增 `EngineKind` 变体 | 违反「ACP/MCP 只用官方 SDK，不自实现协议」；必要时变更 polly |
| 同一 Task 内多 holder 承载 fanout | Task 状态是单值：任一子会话 ASK 会让整批进 `WaitingApproval`，重启后整批转 `NeedsHumanCheck`；且需改审批/锁/票据/token/账本/对账六处作用域 |
| 把 `yolo` / `auto` 治理化收编 | 上游字面即 `--dangerously-bypass-approvals-and-sandbox`；无人值守靠 operator 常设授权 |
| 收件箱方案 A（scheduler 消费 outbox 后重新入队） | 以通知条数驱动重复入队，与 D2 的合并唤醒冲突 |
| 手写 YAML 子集解析 | polly 用到块标量、列表、嵌套 map |
| `serde_yaml` | 已弃用（crates.io `0.9.34+deprecated`） |
| `noyalib` / `serde-saphyr` | 重复键 last-wins、未知 tag 静默丢弃，不满足 fail-closed |
| harness plugin 走进程内动态加载 | Rust 无稳定 ABI 且本仓库禁 `unsafe` |
| 外部宿主驱动 octog API | 事务、强制点与 brain 的引擎 turn 都需要内核可见；护栏、账本与恢复正是 octog 的增量价值 |

# Prior art

- 上游 [`omnigent/examples/polly`](https://github.com/omnigent-ai/omnigent/tree/main/examples/polly)：本 RFC 的验收对象与
  `sys_*` 工具语义来源；其编排规则写在 prompt/skills 里，本 RFC 把可判定部分机制化。
- 本仓库 Phase 20 的 Notice Outbox / Inbox（RFC 0246）：D8 在其上增加寻址读模型，不新建存储。
- 本仓库 Evolution L1 的 `SkillFilePort`（RFC 0268）：写侧；F3 是独立的读侧路径。

# Unresolved questions

§3.3 列出的事项须在对应切片编码前定义；其中 plugin 目录与配置键定名可在本 RFC 评审中一并确定。
以下有意排除在范围外，实施前需单独 RFC：

- 允许 harness 直连外部副作用 MCP Server（§2.5 第 6 条）。
- 会话事件持久化、token 用量核算、显式终止原因等可观测性演进（与
  [octog/octog#1](https://github.com/octog/octog/issues/1) 的并行任务互不阻塞）。
- plugin 签名与分发体系。

# Future possibilities

- 经 HTTP 暴露与 `octog run` 相同的 Application/Orchestrator 接口。
- 在上游存在可用 ACP bridge 时，把 `opencode` / `cursor` / `hermes` / `agy` / `pi` 经 harness plugin 接入。
- `sys_terminal_launch` 与 `terminals` 声明的映射。

# Amendments

暂无。
