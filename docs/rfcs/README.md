# octog RFCs

简体中文 | [English](README.en.md)

RFC（Request for Comments）记录重大设计提案以及围绕它达成的决定。RFC 描述的是**设计意图**，不是已发布行为或实现进度；已实现的公开能力以源码为准。

RFC 流程为重大改动提供一条一致的路径，让维护者与贡献者在动手实现之前先建立共识。简单改动（bug 修复、文档改进、小范围内部重构）走普通 PR 即可，不需要 RFC。

## 语言要求

RFC 是面向外部读者的永久设计记录，必须**同时提供中文与英文两份**：

- 文件命名成对出现：`NNNN-name.md`（中文）与 `NNNN-name.en.md`（英文），两者 RFC 编号相同；
- 两份内容必须语义一致：一份新增章节或结论时，另一份在同一 PR 内同步更新；
- 评审以中文版为准判断设计，以英文版判断能否被组织外读者理解；两份都通过才算评审通过；
- 头部 `title` / `description` 两份各自使用对应语言，`Proposal Name`、`Start Date`、`RFC PR` 字段保持一致。

## 哪些改动必须写 RFC

任何需要大量设计或实现工作的改动，通常都应有 RFC。典型例子：

- 新的公共 API、集成边界或扩展机制（例如新增 Engine、新的 `AgentEngine` 能力契约）；
- 持久化格式、恢复语义、兼容性保证的变更（例如状态 owner 调整、事件交付保证）；
- 信任边界或权限强制点的变化（例如把某类外部写操作开放为 Agent 工具、引入新的凭据传递路径）；
- 已发布功能的移除；
- 改变核心架构的大规模重构（例如拆分 crate、替换存储驱动、新增一类 Engine 或 Track）。

**本项目的额外要求**：规格（[docs/PROJECT_SPEC.md](../PROJECT_SPEC.md)）已经定义的契约按规格直接实现，不需要 RFC；但下列改动必须先有 RFC 并完成评审：

- 规格尚未定义的公共接口、Port 或扩展点；
- 改动规格中的状态机、锁、审批票据、副作用账本或恢复语义（RFC 必须同时给出规格修订，两者放在同一 PR）；
- 引入新的持久化格式或改变已有的恢复语义；
- 新增或替换技术选型（存储驱动、Engine SDK、IPC 机制）。

判断是否需要 RFC 的最终权力在维护者；若一个 PR 直接实现了上述改动却没有 RFC，维护者有权要求补齐后再继续评审。

## 与规格的关系：Discussion → RFC → 实现

[docs/PROJECT_SPEC.md](../PROJECT_SPEC.md) 是需求的唯一事实源，但不是新功能设计的直接修改入口。
尚未评审的设计不得先写进规格，否则读者无法区分「已批准的基线」与「讨论中的方案」。新增能力统一按下列顺序推进：

1. **Discussion**（可选）：在 GitHub Discussion 中收敛方向与开放问题；Discussion 不是设计记录，也不产生编号。
2. **RFC PR**：把收敛后的决策写成中英文 RFC；凡涉及规格已有契约（状态机、锁、审批票据、副作用账本、恢复语义）或新增阶段的规格修订，**必须放在同一个 RFC PR 内**，不另开事后 PR。RFC 通过即规格更新合并。
3. **实现 PR**：按规格与 RFC 实施；历史阶段记录（§18 及各阶段验收基线）不改写，只追加新阶段。

RFC 保留决策背景、取舍与详细验收契约；规格保留合并后的现行基线，并在对应章节注明「由 RFC NNNN 引入」。

## 创建 RFC 之前

- 建议先开一个 GitHub issue 讨论问题本身、收集早期反馈。这类 issue 用来对齐需求，既不是 RFC 的前置条件，也不是 RFC 的 `Tracking Issue`（后者是可选的，见「实现 RFC」）。
- 先给出备选方案和取舍，不要一开始就锁定单一实现路径。
- 保持初始范围足够小，便于评审与实现。

## RFC 流程

1. Fork 本仓库，从 `main` 创建分支。
2. 复制 [`0000_example.md`](0000_example.md) 为 `0000-my-feature.md`，并复制 [`0000_example.en.md`](0000_example.en.md) 为 `0000-my-feature.en.md`；`my-feature` 为描述性名称。
3. **开 PR 前不要分配 RFC 编号**；RFC 编号与 PR 编号一致。
4. 提交 PR，RFC 的中英文两份文档放在 `docs/rfcs/`。
5. PR 创建后，把两份文件名的 `0000-` 前缀改为该 PR 的编号。
6. 通过 PR 评审建立共识、吸收反馈；修订以增量 commit 形式提交，保留设计演进历史，每次修订同时更新中英文两份。
7. 合并后，RFC 作为长期设计记录保留；如有对应的实现 issue，可作为可选的 `Tracking Issue` 链接到 RFC。

## RFC 列表

- [0000_example.md](0000_example.md)：RFC 模板。
- [0012-dual-engine.md](0012-dual-engine.md)：双引擎适配器。
- [0093-operation-review.md](0093-operation-review.md)：Operations Ledger 人工核验与 fail-closed 收口。
- [0095-operation-review-and-reconciliation.md](0095-operation-review-and-reconciliation.md)：结果未知操作的可信宿主人工核验与只读自动核验。
- [0229-phase19-zero-cost-signal-ingestion.md](0229-phase19-zero-cost-signal-ingestion.md)：Phase 19 Zero-Cost 目录与 Feed 信号感知契约。
- [246-phase20-notice-delivery-policy.md](246-phase20-notice-delivery-policy.md)：Phase 20 静默优先显著度门控与崩溃安全 Notice 投递契约。
- [0268-phase21-controlled-evolution.md](0268-phase21-controlled-evolution.md)：Phase 21 受控能力进化 Skill/Tool/Core 契约。
- [0269-phase22-immutable-process-supervisor.md](0269-phase22-immutable-process-supervisor.md)：Phase 22 不可变进程监督器与单次有界回退契约。
- [0291-root-package-layout.md](0291-root-package-layout.md)：仓库布局——产品包位于仓库根目录，`crates/` 只保留需要隔离的产品 crate。
- [0293-product-rename-octog.md](0293-product-rename-octog.md)：产品更名——仓库、crate、二进制、环境变量、Token 与指标统一为 octog，无旧名兼容别名。
- [0057-acp-session-confinement-and-readiness.md](0057-acp-session-confinement-and-readiness.md)：ACP 会话约束——强制 `set_mode` 与配置隔离作为就绪门，新增三个就绪失败类别，brain 约束实现为 octog 权限执行点拒绝并以真实桥探针验证（修订 RFC 0006 §1.4 / §2.6 / §2.8）。
- [0006-phase23-declarative-agent-orchestration.md](0006-phase23-declarative-agent-orchestration.md)：Phase 23 提案——目录级 YAML 声明 Agent，子 agent 为持久化子 Task，经 octog 治理链路派发，以只改白名单键的 `examples/polly` 为验收目标。
- [0015-phase24-evaluation-harness.md](0015-phase24-evaluation-harness.md)：Phase 24 提案——dev-only 评估 Harness，用回归数据集与确定性 L0/L1 grader 产出绑定溯源的不可变证据报告，并采用 fail-closed 结论语义。
- [0071-attempt-scoped-resource-locks.md](0071-attempt-scoped-resource-locks.md)：资源锁的 Attempt 级所有权、续期、释放、监控与迁移契约。

Phase 9～17 的阶段边界不再单独保留 RFC：这些边界已完整落在规格 §16 的阶段交付物与源码中，
对应的薄边界提案已移除。编号保持连续语义，不复用已删除提案的编号。

## 公开内容与引用

RFC 是永久公开的设计记录，其动机和每一处引用都必须能被组织外的读者访问：

- **不写外部名称**：不得出现客户、用户、合作方或其内部项目名称，正文、头部字段、链接文字、示例、commit 信息都一样；用中性表述描述需求。
- **不链内部文档**：不得链接需要企业 SSO 的内网文档、私有文档 ID、内部聊天或工单链接。评审者打不开的来源，无法支撑基于它的设计。
- **只用公开引用**：链接公开 GitHub issue、PR、RFC 或上游公开文档。若底层需求不公开，在 Summary / Motivation 中概述相关部分，而不是指向它。
- **头部字段只用模板规定的**：`Proposal Name`、`Start Date`、`RFC PR`，以及可选的 `Tracking Issue`。不要自造需求来源或业务目录类字段；额外溯源信息放正文或公开 issue。

提交前可用下面的命令检查内部链接（若返回空即为通过）：

```bash
git grep -n -E 'https?://[^ ]*(antfin|yuque|intranet)[^ ]*' -- docs
```

## 实现 RFC

- 合并 RFC 不代表实现已被排期、分配或完成。
- 鼓励但不强制由 RFC 作者实现。
- RFC 流程不要求 tracking issue；不要仅为推进 RFC 而创建 issue（用于讨论需求的 issue 不属于此列，见「创建 RFC 之前」）。
- 若设计需要实质变更，提交后续 PR 或新 RFC，不要静默改写实现契约。

## 写好 RFC 的建议

- 写到「非作者也能据此实现」的详细程度。
- 明确写出缺点、备选方案与兼容性风险。
- 影响公开行为的实现细节要具体。
- 把未决问题当作设计的一部分，而不是留到评审后补。

