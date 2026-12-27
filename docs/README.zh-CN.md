# octog 文档

简体中文 | [English](README.md)

本目录是 octog 项目文档的默认存放位置。仓库根目录只保留项目级元数据（README、许可证、
协作规则等）；「改代码前必读」的一层由根目录 `AGENTS.md` 与本目录的 `PROJECT_SPEC.md` 构成。

## 目录结构

```text
docs/
├── README.md        # 英文索引
├── README.zh-CN.md  # 本索引（中文）
├── PROJECT_SPEC.md  # 项目规格：唯一需求事实源（中文）
├── API.md           # 当前生产 HTTP API 与装配边界（英文版）
├── CONFIGURATION.md # 当前配置入口、默认值与失败边界（英文版）
├── TROUBLESHOOTING.md # 启动、Supervisor、数据与回滚的排查路径（英文版）
├── DATA_LAYOUT.md   # 数据目录、SQLite 表组与 Supervisor 锚点（英文版）
├── DEPLOYMENT.md    # 部署、验证与回滚（英文版）
├── EVALUATION.md    # dev-only 评估 harness 与证据报告（英文版）
├── RECOVERY_BOUNDARIES.md # 故障检测、恢复、进程监督与重新调度边界（英文版）
├── *.zh-CN.md       # 上述运维文档的中文版
└── rfcs/            # 重大设计提案（Request for Comments）
    ├── README.md        # RFC 流程与规则
    ├── README.en.md     # 同上，英文版
    ├── 0000_example.md  # RFC 模板（中文）
    ├── 0000_example.en.md  # RFC 模板（英文）
    ├── 0012-dual-engine.md     # Phase 1 双引擎适配器（中文）
    └── 0012-dual-engine.en.md  # 同上，英文版
```

RFC 编号与提交它的 PR 编号一致（[`0012`](https://github.com/octog/octog/pull/12) 为 Phase 1
双引擎设计的提案）。

仓库根目录另有 `README.md`（英文，默认）与 `README.zh-CN.md`（中文），两份同步维护；以及仓库协作规则
`AGENTS.md`——它刻意放在根目录，本索引只做链接与职责说明，不再复制其内容。

## 阅读顺序

**Operator path**

1. [快速开始](../README.zh-CN.md#快速开始) —— 构建、启动主服务并调用最小 API。
2. [部署与回滚](DEPLOYMENT.zh-CN.md) —— 启动、健康检查、Supervisor、验证与回滚。
3. [配置参考](CONFIGURATION.zh-CN.md) —— 主服务环境变量、信号文件和 Supervisor 配置。
4. [故障排查](TROUBLESHOOTING.zh-CN.md) —— 退出码、健康检查、进程树、数据与回滚失败。
5. [数据目录布局](DATA_LAYOUT.zh-CN.md) —— 当前持久化路径、表组、审计与禁止清理项。
6. [当前 HTTP API](API.zh-CN.md) —— 主服务可达路由、请求形态与 fail-closed 边界。
7. [评估 harness](EVALUATION.zh-CN.md) —— 回归数据集、确定性 grader 与不可变证据报告。

**Developer path**

1. [项目规格](PROJECT_SPEC.md) —— 目标、架构、状态机、锁、审批、账本、恢复语义、阶段计划。**改代码前必读，也是唯一需求事实源。**
2. [故障检测、恢复、进程监督与重新调度](RECOVERY_BOUNDARIES.zh-CN.md) —— Watchdog、启动对账、Supervisor 与 Orchestrator 如何划分失败处理职责。
3. [仓库协作规则](../AGENTS.md) —— 依赖方向、阶段门禁、验收命令、提交与评审要求。
4. [当前 HTTP API](API.zh-CN.md) —— 已装配契约；新增入口必须同步源码与文档边界。
5. [RFC 流程](rfcs/README.md) —— 什么时候需要写 RFC、怎么写、怎么评审。
6. [评估 harness](EVALUATION.zh-CN.md) —— 如何新增回归 case、grader 如何判定、如何读报告。

各阶段的验收证据（精确 SHA、PASS / FAIL / BLOCKED / NOT_RUN）记录在对应 GitHub Issue 的关闭评论中，
本目录不再保留阶段报告文件。

### Phase 0～17 历史验收快照索引

| Phase | 证据 Issue |
| --- | --- |
| 0 | [#243](https://github.com/octog/octog/issues/243) |
| 1 | [#23](https://github.com/octog/octog/issues/23) |
| 2 | [#30](https://github.com/octog/octog/issues/30) |
| 3 | [#35](https://github.com/octog/octog/issues/35) |
| 4 | [#50](https://github.com/octog/octog/issues/50) |
| 5 | [#58](https://github.com/octog/octog/issues/58) |
| 6 | [#74](https://github.com/octog/octog/issues/74) |
| 7 | [#84](https://github.com/octog/octog/issues/84) |
| 8 | [#108](https://github.com/octog/octog/issues/108) |
| 9 | [#116](https://github.com/octog/octog/issues/116) |
| 10 | [#128](https://github.com/octog/octog/issues/128) |
| 11 | [#137](https://github.com/octog/octog/issues/137) |
| 12 | [#155](https://github.com/octog/octog/issues/155) |
| 13 | [#169](https://github.com/octog/octog/issues/169) |
| 14 | [#175](https://github.com/octog/octog/issues/175) |
| 15 | [#188](https://github.com/octog/octog/issues/188) |
| 16 | [#200](https://github.com/octog/octog/issues/200) |
| 17 | [#204](https://github.com/octog/octog/issues/204) |

这些评论保存的是删除前报告的逐字快照；其中的仓库相对链接可能已失效，后续更正与当前状态仍以对应
Issue、PR 和 exact-Head CI 证据为准。

## 文档规则

- 权威顺序：规格是**需求**的权威来源；RFC 是**设计意图**的记录；源码是**已实现行为**的权威来源。三者不一致时按这个顺序判断。
- API 文档只描述生产装配可达的行为。库级能力、真实外部集成状态和 HTTP 不可达的演进管道必须保留
  明确边界，不得写成公开入口。
- 规格里的安全不变量（状态机、锁、审批票据、副作用账本、恢复规则）不得被文档或 RFC 静默改写；确需变更时，规格修订随 RFC 放在同一个 PR 内，不得先改规格或事后另开 PR。
- 本仓库是公开仓库，文档必须对外部读者可读：不写客户或合作方名称，不链需内网鉴权的文档，引用一律用公开 issue / PR / RFC / 上游文档。
- 代码示例必须与规格一致；规格改了要同步相关文档。
- 提交文档改动时同步更新本索引。
- 语言规则见 [AGENTS.md](../AGENTS.md) “Language rules” 节：代码注释、Issue、PR 标题与正文、Discussion 与文档默认英文；README 与运维文档保留中英两份（`*.zh-CN.md`）；RFC 中英各一份。
