---
title: "RFC 0071：Attempt 级资源锁所有权"
description: "RFC 定义资源锁按 Attempt 隔离的所有权、续期、释放、迁移与升级契约。"
---

简体中文 | [English](0071-attempt-scoped-resource-locks.en.md)

- Proposal Name: `attempt_scoped_resource_locks`
- Start Date: 2026-12-25
- RFC PR: [octog/octog#71](https://github.com/octog/octog/pull/71)
- Tracking Issue: [octog/octog#70](https://github.com/octog/octog/issues/70)

# RFC 0071：Attempt 级资源锁所有权

## 问题

`resource_locks` 与 `ResourceLockRepository` 过去只通过 Task 标识所有者，因此同一 Task 的两个
Attempt 无法区分。续期可以复活过期行，旧 Attempt 也可以续期或释放替代者的锁。续期接口还缺少
预期资源集合和当前时间，无法检查完整集合所有权及过期状态。

## 契约

`AttemptId` 就是所有权代次，不引入独立计数器。获取、续期、释放、带状态栅栏的释放和持有键查询
都携带 Task 与 Attempt 身份。只有同一 Attempt 的重复获取是幂等操作；只要前一个租约仍有效，
不同 Attempt 就会冲突，即使它们属于同一 Task。

获取与续期必须在同一个写事务中确认 Attempt 存在、属于请求中的 Task 且 `ended_at IS NULL`。
已结束、跨 Task 或不存在的 Attempt 以 `AttemptNotActive` 拒绝，且不得清理或替换现有租约。

`ResourceLeaseRequest` 显式携带 `now_millis`。同一个请求为 `renew_all` 提供完整的预期键集合。
续期在一个 `BEGIN IMMEDIATE` 事务中执行：

1. 存在其他有效所有者时返回 `NotOwner`；
2. 缺少任一预期键时返回 `NotOwner`；
3. 自有租约已经过期时返回 `LeaseExpired`；
4. 仅在 Task、Attempt 和未过期所有权仍匹配时更新全部预期键；
5. 只要完整集合不能全部续期，就回滚所有更新。

过期租约即使尚未被接管也不能续期。旧 Attempt 必须停止；后续符合条件的执行可以通过正常调度
路径重新获取。释放保持幂等并返回删除行数，因此旧 Attempt 的释放删除零行，不会修改替代者的租约。

现有 Task 生命周期融合事务保持不变，但只删除其绑定 Attempt 的行。全局过期和孤儿清理由维护路径
执行，不需要 Attempt 输入。本 RFC 不新增生产续期循环。

## 存储与升级

迁移 0021 重建 `resource_locks`，以 `key` 为唯一主键，并保存 `owner_task_id`、`owner_attempt_id`
和 `expires_at`。单资源单行使单所有者约束成为数据库结构约束，而不仅依赖冲突查询。

旧结构没有 Attempt 身份，而且同一资源可能存在含义不明的多行。升级因此丢弃旧租约，而不是选择
无法验证的所有者。锁是临时状态；Task、Attempt、Operation、审批和 Outbox 记录全部保留。启动恢复
和正常调度必须重新获取所需锁。`DataDirLease`、`boot_id`、Dispatch fencing 和启动 `Unknown` 行为不变。

## 验证

回归覆盖已结束、跨 Task 和不存在 Attempt 的获取拒绝、已结束 Attempt 的续期拒绝、过期但未接管的续期、
同 Task 接管、旧 Attempt 续期与释放、部分所有权丢失且不发生部分续期、完整集合续期，以及续期与获取
竞争后只有一个最终所有者。迁移测试构造含义不明的旧所有者，验证其被清除以及新的单资源约束。现有
审批、Operation-review、父任务等待、监控和恢复套件保护生命周期行为。
