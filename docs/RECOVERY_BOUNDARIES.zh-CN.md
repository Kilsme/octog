<!-- Copyright (c) 2026 octog Authors. -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# 故障检测、恢复、进程监督与重新调度

[English](RECOVERY_BOUNDARIES.md) | 简体中文

octog 把四种容易被混为一谈的职责分开：

**故障发现 ≠ 进程回收 ≠ 任务恢复 ≠ 任务重新调度。**

[PROJECT_SPEC.md](PROJECT_SPEC.md) 是状态转换、事务边界、锁、副作用账本与恢复规则的规范来源。
本文只梳理这些规则在当前组件间如何划分职责，不新增任何行为。

## 职责划分

| 职责 | 组件 | 负责 | 不得负责 |
| --- | --- | --- | --- |
| 故障发现 | `TaskWatchdog`（`src/runtime/watchdog.rs`） | 扫描持久化的 Task 行；按状态机把超时的 `Running` Task 迁到 `Failed` | 杀进程、创建 Attempt、启动 worker |
| 恢复决策 | 启动对账（`StartupReconciliation` / `SqliteStartupReconciliation`）与账本规则 | 处理未决 Operation（`Executing` → `Unknown`）、套用 Task 恢复规则表、在副作用不确定时停下 | 回放 `Unknown` Operation、推断成功或失败 |
| 进程监督 | `crates/octog-supervisor`（octog 服务进程）与 ACP Engine 适配器（worker 进程树） | 服务进程的 boot identity、健康探测、有界回滚；worker 进程树的启动、停止与回收 | 决定 Task 是否重试；写 Task/Operation 事实（Supervisor crate 不依赖运行时） |
| 重新调度 | Orchestrator（`SubTaskOrchestrator`，`src/runtime/orchestration.rs`）与派发路径 | 创建新 Attempt、重建执行绑定、选择 harness、执行互斥与 fencing、启动 worker | 直接管理 OS 进程、把租约过期当作旧 worker 已停止的证据 |

这种分离不只靠约定，还由结构强制：`crates/octog-supervisor` 不能依赖根包 `octog`、`sqlx` 或协议
SDK，也不允许任何产品 crate 依赖它（RFC 0269 §11，archcheck 规则 R1–R4），因此 Supervisor 在类型层面
就无法读写 Task/Operation 事实。

## octog 中的恢复链路

```text
TaskWatchdog（后台循环，已生产装配）
   |  分页读取超时的 Running 任务，逐个复核状态和更新时间后再迁到 Failed
   |  在同一个 BEGIN IMMEDIATE 事务内：status + task_events + outbox
   v
Failed / task.timeout 事件 + outbox 行 + SSE task_timeout

启动对账（在 build_persistent 中启动时执行一次）
   |  Pending Operation -> 只有能证明尚未派发时才允许重新调度
   |  Executing Operation -> Unknown（永不回放）
   |  Running 且存在 Executing/Unknown Operation -> NeedsHumanCheck
   |  Running 且没有不确定副作用 -> Queued
   |  清理：过期锁、孤儿审批、旧 Token、Outbox 至少一次投递
   v
持久化的恢复结果；重启后不依赖任何内存通知

Orchestrator（新 Attempt 路径）
   |  互斥：旧 Attempt 必须已终态，或已确认停止并完成 fencing，
   |  否则立即返回 Busy（非阻塞）
   |  新 Attempt：新的执行绑定、新的 fencing_token、新的 Scoped Token
   |  启动 worker 之前先提交 OperationRecord = Executing
   v
新的 worker
```

存活 worker 的进程回收归 ACP Engine 适配器（进程组 / `taskkill /T /F`、`env_clear()` 加白名单
环境变量 —— AGENTS.md 不变量 8）；Phase 23 子 Task 则通过取消级联处理：在旧 Attempt 进入终态且确认
其 worker 已停止之前保留资源，无法确认停止则进入 `NeedsHumanCheck`（RFC 0006 §2.4）。

## 交接处的安全不变量

- **先停止或 fencing，再接管。** 只有当前一个 Attempt 已终态，或已被可靠停止并完成 fencing，才允许
  派发新 Attempt；否则立即返回 `Busy`。租约过期不能证明旧 worker 已停止（RFC 0006 §2.2）。
- **数据面 fencing。** worker 数据面写入（状态写入、工具授权、副作用）校验单调递增的
  `fencing_token`，因此即使旧 worker 尚未退出，也无法提交结果。RFC 0006 §2.2 另为
  `NeedsHumanCheck` 转换、取消传播、`ask_timeout` 与启动对账清理定义了控制面的
  `orchestrator_epoch`；该机制目前仅存在于契约文本，截至 Phase 23 在 `src/` 与 `migrations/`
  中尚无实现，本文不将其描述为已强制执行的不变量。
- **不继承权限。** 新 Attempt 获得新的引擎绑定、会话/检查点上下文、`fencing_token` 与 Scoped
  Token；上一个 Attempt 的 Token、权限上下文与派发凭据不随之迁移（spec §8.4，RFC 0006 §2.2）。
- **先写账本再产生副作用，永不自动重放。** 每次外部副作用在调用前先提交 `Executing` 的
  `OperationRecord`；重启后 `Executing` 行转为 `Unknown`，所属 Task 进入 `NeedsHumanCheck`。
  `Unknown` 永不自动重放（spec §11.4、§12）。
- **依据持久化状态，而非内存事件。** 恢复读取持久化的 Task、Attempt、Operation 与派发行；内存中的
  超时通知（SSE feed）只是观察者，不是恢复触发器。对账在多次启动之间保持幂等（spec §12.3）。

## octog 刻意不做的事

- 没有自动重试失败任务的 Recovery Manager。重启后发现处于 `Queued` 的子 Task 会转入
  `NeedsHumanCheck`，不会自动重放（RFC 0006 D3）。恢复是显式、有审计的人工决定
  （`NeedsHumanCheck → Queued`，spec §8.2）。
- `TaskWatchdog` 不杀进程，也不创建新 Attempt；它只执行超时状态迁移并发出事件。
- `octog-supervisor` 监督的是 octog 服务进程（boot identity、健康、回滚），不是 worker 进程。
  worker 进程树回收位于 ACP Engine 适配器，而不在 Supervisor crate。
- Phase 23 的编排组件（`SubTaskOrchestrator::spawn_worker`、`enforce_drift` 与 review
  coordinator）处于库级且已装配，尚未接入 brain turn。真实 ACP harness 行为为 `NOT_RUN`。

## 契约位置

| 主题 | 来源 |
| --- | --- |
| Process Supervisor 与 TaskWatchdog 的分离 | `PROJECT_SPEC.md` §2.1；RFC 0269 §10–§11 |
| Task / Attempt / Session / Operation 生命周期分离；重试新建 Attempt | `PROJECT_SPEC.md` §8.4 |
| 状态机与合法边 | `PROJECT_SPEC.md` §8.2；`src/domain/task_fsm.rs` |
| 副作用账本与 `Executing` 顺序 | `PROJECT_SPEC.md` §11.4–§11.5 |
| 崩溃恢复与启动对账 | `PROJECT_SPEC.md` §12 |
| Attempt 互斥、fencing、双平面隔离、重启恢复 | RFC 0006 §2.2、§2.4 |
| Supervisor 回滚、退出分类、隔离规则 | RFC 0269 §4–§11 |
| Watchdog SSE 端点 | [API.zh-CN.md](API.zh-CN.md) |

## 验证边界

本文描述的是契约与当前源码已实现的装配，不宣称端到端实测：Phase 23 编排切片处于库级，真实 ACP
harness 行为为 `NOT_RUN`；精确 SHA 与 PASS / PARTIAL / NOT_RUN 记录见对应 Issue 的关闭评论。
