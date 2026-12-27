# octog 数据目录布局

简体中文 | [English](DATA_LAYOUT.md)

本文描述当前主服务和 Supervisor 在 `OCTOG_DATA_DIR` 下实际读写的运行数据。规格中的目标结构不是
全部都已装配；这里只记录当前可观察路径，并把可清理与禁止清理分开。数据目录默认是平台 home 下的
`~/.octog/workspace`。

## 顶层路径

| 路径 | 创建者 | 内容 | 清理规则 |
| --- | --- | --- | --- |
| `octog.db` | 主服务 | SQLite 主数据库。WAL 模式，`synchronous=FULL`，外键开启 | **禁止清理**。回滚、重建和排障都必须保留 |
| `octog.db-wal` / `octog.db-shm` | SQLite | WAL companion files | 禁止单独删除。只在停机后按数据库整体备份或迁移 |
| `octog.lock` | 主服务 | 数据目录 lease：`pid`、`boot_id`、`acquired_at_millis` | 只有确认记录的 pid 不属于 octog 后才可删除 |
| `supervisor/` | Supervisor | 包含 `stable.json` 稳定锚点 | 只有确认要放弃回退能力时才人工处理；不要手工伪造内容 |
| `skills/` | Evolution Skill，可配置 | Skill Tier 文件 | 只能通过 Skill Port 写入；不要当作普通目录清理 |
| `evolution-audit/` | Evolution Skill，可配置 | 独立 Git 审计仓库 | append-only 审计事实，禁止清理 |
| `tools/registry.json` | Evolution Tool，可配置 | 通过验证的工具目录摘要注册表 | 禁止手工改写摘要或绕过验证结果 |
| `worktrees/` | Evolution Core，可配置 | Core Worktree 根 | 保留期清理只处理安全终态；人工挂起和异常内容必须先检查 |

`skills/` 等相对路径可通过 `[evolution]` 配置调整，但必须仍在 `OCTOG_DATA_DIR` 内；本表使用默认
约定名。没有配置 `[evolution]` 时，这些路径不会被创建。

## SQLite 表组

数据库由 `migrations/0001_initial.sql` 到 `0022_task_monitoring_indexes.sql` 追加式创建。
0021 将每个资源租约绑定到 Attempt，并清除无法验证 Attempt 归属的旧租约。恢复后的执行必须重新获取。
0022 为监控和看门狗扫描增加两个任务索引，详见[升级步骤](DEPLOYMENT.zh-CN.md#大型任务数据库升级)。

| 表组 | 表 | 作用 |
| --- | --- | --- |
| Task 生命周期 | `sessions`, `tasks`, `task_events`, `attempts` | Task、事件账本、attempt 与 session 绑定 |
| 资源与审批 | `resource_locks`, `approvals`, `sandbox_tickets` | 资源锁、审批状态、Worktree 快照与一次性票据 |
| 副作用账本 | `operations`, `idempotency_keys`, `operation_reviews` | 外部副作用执行记录、幂等键与人工核验 |
| Outbox | `outbox` | 至少一次事件投递与消费侧幂等 |
| Memory | `memory_fts`, `memory_fts_state` | Markdown Memory 的派生搜索索引；Markdown 仍是权威数据 |
| Trusted host | `retention_orchestration_attempts`, `retention_orchestration_outcomes` | 保留编排 attempt、结果与审计游标 |
| Signal | `external_signals`, `signal_source_state`, `signal_source_files` | 0-token 信号去重、source 状态与目录快照 |
| Notice | `notice_topics`, `notice_intents`, `notice_operations`, `notice_decisions`, `notice_operation_reviews`, `notice_events` | Notification Policy、Inbox、通知投递、审查与事件账本 |
| Evolution | `evolution_requests`, `evolution_audit` | Skill/Tool/Core 请求与 append-only 审计 |
| 内部 | `engine_configs`, `_sqlx_migrations`, `sqlite_sequence` | Engine 身份元数据、迁移版本和 SQLite 内部状态 |

Task 状态、`task_events` 和 `outbox` 在同一个 `BEGIN IMMEDIATE` 事务内提交。不要通过外部脚本直接
UPDATE 这些表；那会绕过状态机、锁、审批票据和副作用账本。

## Evolution Worktree 边界

Core Worktree 位于 `<data_dir>/<worktree_root>/<request_id>`，分支名为 `evolution/<request_id>`。Git
还会在源仓库 `.git` 内写 `refs/heads/evolution/<request_id>` 和 Git 分配的
`.git/worktrees/<allocated>`。这是刻意隔离：Runtime 不写用户源仓库的 index、工作区或 `HEAD`。

自动保留期清理只在安全终态执行。以下内容永远不能自动删除：

- Worktree 中有未提交内容。
- `target/` 之外存在被忽略文件。
- 请求最终为 `NeedsHumanCheck`。

遇到这些情况，先人工检查内容，再按需 `git worktree remove` 并删除对应 `evolution/*` 分支。

## Supervisor 锚点

`supervisor/stable.json` 只由 `octog-supervisor anchor` 在候选已检出且稳定版仍在运行时写入。内容是
规范化 JSON：`commit`、`first_parent`、`recorded_at_millis`。Supervisor 回退前还会要求当时 `HEAD`
等于 `anchor.first_parent`、`HEAD^` 等于 `anchor.commit`、工作区洁净且受管根关系成立。任何一项不成立
都会拒绝回退；不要把锚点当作可编辑的配置开关。

## 备份与迁移

- 备份前停止进程，保证 SQLite 主库与 WAL companion files 一致。
- 保留 `_sqlx_migrations`。旧二进制遇到更高版本迁移会 `VersionMissing` 拒绝启动；迁移内容变化会
  `VersionMismatch` 拒绝启动。这是 fail-closed，不要删除迁移记录来绕过。
- Evolution 审计和副作用账本是持久事实；恢复时不能重放 `Executing` 或伪造 `Unknown`。
- `worktrees/` 可能引用源仓库 `.git` 中的元数据。不要只删半个 Worktree；按 Git 的 Worktree 元数据
  一起处理。
