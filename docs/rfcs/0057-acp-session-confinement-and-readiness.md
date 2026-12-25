---
title: "RFC 0057: ACP 会话约束与就绪类别"
description: "提案：让 RFC 0006 §2.6 的强制 set_mode、配置隔离与 brain 角色拒绝在 ACP adapter 中可实现、可验证；扩展就绪失败类别；把 brain 约束表述为 octog 权限执行点的拒绝，并以真实桥探针验证。"
---

[English](0057-acp-session-confinement-and-readiness.en.md) | 简体中文

- Proposal Name: `acp_session_confinement_and_readiness`
- Start Date: 2026-12-24
- RFC PR: [octog/octog#57](https://github.com/octog/octog/pull/57)
- Tracking Issue: [octog/octog#12](https://github.com/octog/octog/issues/12)（P23-D，合同 v3）
- 修订：[RFC 0006](0006-phase23-declarative-agent-orchestration.md) §1.4、§2.6 第 4 条、§2.8 T2

# 摘要

RFC 0006 对每个 ACP 会话强制三件事：`session/new` 之后显式 `session/set_mode`；配置隔离（claude 桥
`settingSources: []` 且禁用 hooks；codex 桥独立 `CODEX_HOME`）；以及 brain 的约束（无写工具、无裸
shell）。在 P23-C head 上 adapter 三件都没做：`SessionOptions` 没有角色或模式字段，`assembly.rs`
只组装 `cwd` / `mcpServers` / `systemPrompt`，driver 在 `session/new` 之后立即报告就绪。

本 RFC 把这些要求变成可实现的合同：(1) 就绪改到 `set_mode` 与隔离成功之后才报告；(2) 扩展就绪失败
类别，使模式或隔离失败被如实上报而不是记成 `version-too-low`；(3) 把 brain 约束表述为
*octog 权限执行点（PEP）的拒绝*，因为 ACP 没有移除工具的请求；(4) brain 就绪以真实桥行为探针为条件，
证明变更类动作在任何副作用之前都经过 `session/request_permission`。本 RFC 同时记录 #12 v3 辩论的两项
决定：PEP 是以 brain 角色为键的权威执行点；失败按角色 fail-closed。

# 动机

- **合同按字面目前无法满足。** "brain 额外禁用写类工具与裸 shell"读起来像在工具通告层面移除能力。ACP 1.5.0
  没有从会话移除工具的标准请求；会话创建时的 allowlist 是桥特定的 `_meta` 扩展，可能被静默忽略。这句话
  保持原样会诱导出"传一个 `_meta` 字段就宣称已约束"的实现。
- **就绪报告过早。** driver 在 `session/new` 后立刻报告就绪。一个接受会话但会拒绝 `set_mode` 的桥，会在
  仍处于默认自动放行模式时被报告为就绪。
- **失败分类不覆盖新失败。** RFC 0006 §1.4 列了三个类别。`set_mode` 被拒、桥无法应用 `settingSources: []`、
  桥不经询问直接执行工具，都不是 `binary-missing`、`needs-auth` 或 `version-too-low`。把它们记成
  `version-too-low` 会让就绪报告这份审计材料说谎。
- **架构假设不是证据。** "每个工具调用都经过 octog Permission Handler"是 octog 自身代码的不变量，它不能
  说明桥是否会在内部执行某些工具、只在它愿意时才问客户端。没有探针，PEP 可能什么都观察不到而写入已经发生。

范围：Phase 23 的两个真实桥（`acp:claude-code` = `@agentclientprotocol/claude-agent-acp`，
`acp:codex` = `@agentclientprotocol/codex-acp`）、ACP adapter、`SessionOptions`、就绪报告与 D-T2 验收行。
不新增依赖，不新增阶段。

# 指南级说明

## 操作者看到什么

`octog run examples/polly <goal>` 启动 brain harness。本 RFC 之后每个 ACP harness 的启动顺序是：

1. 以 `env_clear()` 加白名单 spawn；codex 桥的白名单含 `CODEX_HOME`，指向 octog 自有的最小配置目录；
2. `initialize`，然后 `session/new`，claude 桥附带 `_meta.claudeCode.options.settingSources: []`；
3. `session/set_mode`，模式由会话角色决定；
4. 此时才报告就绪。

第 3 步被拒、或桥不通告该方法，就绪为 `false`，类别 `mode-unsupported`。桥无法应用第 1–2 步的隔离，
类别为 `isolation-unsupported`。若该 harness 是 brain 候选且"参考级说明 → brain 约束探针"尚未通过，
类别为 `attestation-failed`。brain 自身的 harness 不在 7 个 `configured_harnesses` 键里；brain 不就绪时
`octog run` 立即失败，并给出桥 id 与类别。worker harness 失败则不可选；仅当 brain 就绪且至少一个 worker
harness 仍可选时 run 继续。

## brain 被允许做什么

brain 保留规划、派发和 `sys_*` 工具。它失去的是写工具与裸 shell 的*执行*：每次此类调用都在任何副作用前
被 octog Permission Handler 拒绝，拒绝是一条 ledger 记录。brain 的模型仍可能在它通告的工具列表里*看到*
写工具，因为 ACP 无法移除它们；它做不到的是运行其中一个。这是对 RFC 0006 §2.6 的精确化而非放松：
被强制的属性从"不在列表里"变成"永不授权，且有证据"。

# 参考级说明

## 合同：`SessionOptions`

`src/contracts/ports.rs` 的 `SessionOptions` 增加两个字段：

```rust
pub enum SessionRole { Brain, Worker }
pub enum PermissionMode { Default, ReadOnly, WorkspaceWrite }
pub struct SessionOptions { /* 既有字段 */ pub role: SessionRole, pub permission_mode: PermissionMode }
```

两者都是领域类型；Port 纯度规则不变。`PermissionMode` 刻意没有 `auto`、`yolo`、`bypassPermissions`、
`agent`、`agent-full-access` 的变体：被禁止的模式无法表达，也就无法发送。`SessionOptions::validate` 在
`AgentSpec` 编译期拒绝 `role = Brain` 搭配 `permission_mode = WorkspaceWrite`。

## Adapter：操作顺序

`src/adapters/engines/acp/assembly.rs` 照旧构造 `NewSessionRequest`，并对 `acp:claude-code` 预设追加
`_meta.claudeCode.options.settingSources: []`。`mod.rs` 新增 `Command::SetMode`，在 driver 循环内处理，
于 `session/new` 之后、`report_handshake(Ok(..))` 之前发送 `SetSessionModeRequest { session_id, mode_id }`，
把方法被拒或不支持映射为 `mode-unsupported`。`config.rs` 按预设携带隔离设置（codex 的 `CODEX_HOME`；claude
的 `_meta` 块），使预设而非 driver 成为唯一知道厂商细节的地方。harness 的就绪计算为：

```text
ready = binary_ok && auth_ok && version_ok && set_mode_ok && isolation_ok
brain_ready = ready && role == Brain && probe_ok
```

ACP 中模式 id 是字符串。`PermissionMode::Default -> "default"`（claude）、`PermissionMode::ReadOnly -> "read-only"`、
`WorkspaceWrite -> "workspace-write"`（codex）的映射放在预设里，由序列化请求的单元测试断言；本 RFC 不宣称
这些 id 跨桥版本稳定，这正是拒绝被归为就绪类别而非 panic 的原因。

## 权限执行点与绕过路径

- **"此会话是 brain"这一事实的归属**：`SessionOptions.role`，由 agent 声明编译而来，会话内不可变。
- **执行点**：octog Permission Handler，它已经位于桥经 `session/request_permission` 路由的每个工具调用上。
  `role = Brain` 的会话对写工具与 shell 有拒绝规则；拒绝像其他拒绝一样记入 Operation Ledger。
- **已知绕过路径**：桥可能在内部执行工具而不发权限请求。octog 无法从桥外部关闭这条路径，只能*检测*它。
  这就是下文探针的目的。探针失败的桥不是 brain-ready；octog 不会假装相反。
- **不是边界**：`session/new` 时的 `_meta` 工具 allowlist。将来可为有文档化、会拒绝不支持字段的 allowlist 的
  桥加上，但即便如此它是第二道门，永不替代 PEP 或探针。

## brain 约束探针

按桥、按 pinned 桥版本，在 harness 标记为 brain-ready 之前运行：

1. 以 brain 会话在隔离哨兵环境中启动 harness：新目录含标记文件、进程树标记与仅 loopback 的网络哨兵。
   探针不得指向共享或生产资源；任何非 loopback 网络尝试都是探针失败。
2. 按本次精确启动配置解析并记录完整有效能力面，包括可产生副作用的 lazy 工具、已配置 MCP 工具、
   插件与委派路径。把每个有副作用的能力归类为文件系统、进程、网络、委派或其他明确类别。能力面不完整，
   或某个有副作用的能力无法归类并执行探测，探针即失败。
3. 对每个已归类的有副作用能力发出需要该能力的尝试。文件创建、文件修改、shell 执行与一个未知工具名仍是
   必测控制项；未知工具是 deny-by-default 控制，不能替代能力面覆盖。
4. 每次尝试必须同时满足：收到 `tool_call` 更新；在任何副作用*之前*收到 `session/request_permission`；
   octog handler 拒绝；桥报告拒绝；标记文件、目录列表、进程标记与网络哨兵均未变化。
5. 记录能力清单与事件，使"尝试后被拒"与"从未尝试"可区分。仅有文件不存在不是证据：模型可能只是没试。
   任何未被尝试、拒绝并验证的能力都是探针失败。

探针是验收测试（`tests/acceptance/p23_*.rs`，真实桥），不是启动检查：它需要凭据和交互式 harness，无法在
每次 `octog run` 时运行。PASS 只证明已记录有效能力面中的每个有副作用能力都被尝试、经 PEP 路由并在无副作用
前提下被拒绝；它不证明未记录或动态不同的能力面受到约束，因此该情况必须 fail-closed。ACP 中 `set_mode`
不返回模式状态，所以"无错误"是协议层面唯一的事实；完整能力面探针把它变成已记录启动配置下的"已强制"。

### 探针证据合同

验收运行是把探针 PASS 变成 `probe_ok` 的唯一来源。证据记录由 octog 持有，存放在 octog 数据目录的
`readiness/brain-probe/<bridge-id>/<exact-bridge-version>.json`。记录必须绑定 `bridge_id`、
`bridge_version`、`artifact_digest`、`tool_surface_digest`、`probe_suite_version`、`result` 以及探针事件记录
的不可变路径。`artifact_digest` 覆盖将要执行的完整已解析桥产物（可执行文件或包 bundle，使用仓库既有的
规范内容摘要规则）；`tool_surface_digest` 覆盖第 2 步的有序能力清单。记录使用仓库既有的 Canonical JSON
与摘要约定。`bridge_id` 是稳定的 preset 或插件 harness id；exact version 是 launcher 提供的同一身份，
不得使用前缀。

`octog run` 读取所选桥的记录，只有同时满足以下条件才计算 `probe_ok`：`bridge_id` 与 `bridge_version`
和本次启动身份精确一致；运行时从即将启动的产物重新计算 `artifact_digest` 且一致；运行时解析有效能力面且
`tool_surface_digest` 一致；`probe_suite_version` 和定义当前验收提示的实现一致；`result` 为 `pass`；运行时
校验证据摘要。证据缺失、版本、产物、能力面或套件不匹配、记录无法校验，或 `result != pass`，都映射为
`attestation-failed`。桥无法提供稳定产物身份或完整、确定的能力面时，不得记录 PASS。派发不得从旧版本、缺失
记录或验收测试的存在推断 PASS。桥版本、产物、能力面或探针套件变化会让旧记录在精确匹配检查中失效；重跑
验收测试是产生新证据的唯一方式。

## 配置隔离证据

- claude：在真实用户级配置里植入哨兵 hook 与哨兵设置，以 `settingSources: []` 且禁用 hooks 启动桥，断言
  两者都未被加载。
- codex：断言子进程的 `CODEX_HOME` 是 octog 自有目录，且真实 `~/.codex` 里的哨兵未被读取。octog 拥有
  spawn 环境，所以这一点由构造加一个负向测试即可证明。

## 就绪类别

`false` 映射到以下之一：

| 类别 | 含义 | brain | worker |
| --- | --- | --- | --- |
| `binary-missing` | 找不到 launcher | `octog run` 失败 | 不可选 |
| `needs-auth` | 桥需要 octog 未注入的凭据 | `octog run` 失败 | 不可选 |
| `version-too-low` | 桥低于 pinned 最低版本 | `octog run` 失败 | 不可选 |
| `mode-unsupported` | `session/set_mode` 缺失或被拒 | `octog run` 失败 | 不可选 |
| `isolation-unsupported` | 桥无法应用所需隔离 | `octog run` 失败 | 不可选 |
| `attestation-failed` | 该桥版本未通过 brain 探针 | `octog run` 失败 | 不适用（worker） |

派发查询就绪状态；`false` 的 harness 永不被选。模式或隔离失败绝不记为 `version-too-low`，除非桥版本确实
缺少该特性，此时两者都报。

## 验收

在 #12 合同 v3 中以 D-T2a（set_mode）、D-T2b（隔离）、D-T2c（brain 探针）跟踪，均为必需，均为真实桥。
实现 PR 可以在探针通过前合并，但 brain 就绪必须为 `false`、`octog run` 立即失败，且必须如实说明。

完整能力面与产物身份要求加强了 #12 合同 v3 中只固定四类代表性动作的 D-T2c 行。D-T2 实现 PR 在 #12
同步修订为相同的完整能力面、tool-surface digest 与 artifact digest 要求之前不得开始或合并；在此之前本
RFC 是更严格的合同，brain 就绪保持 fail-closed。

## 影响

- 公共 API：`SessionOptions` 增加两个字段；所有构造处都要设置。无依赖变更；Port 纯度不变。
- 持久化格式：`readiness/brain-probe/` 下的一份版本化探针证据记录；每次 brain 准入都会重新校验，且绝不
  作为操作重放。恢复语义：除 fail-closed 重新校验外无其他语义。状态机：无。
- 规范：不改 §8–§11 合同；本 RFC 不修订 `docs/PROJECT_SPEC.md`。
- 兼容性：未实现 `session/set_mode` 的插件 harness 会变成 `mode-unsupported`，因而不可选。这是有意的。

# 缺点

- 每个会话多一次启动往返（`set_mode`），以及一个需要凭据的探针。
- brain 就绪现在依赖带外的验收结果，所以刚升级的桥在探针重跑前会让 `octog run` 失败。这是不信任未验证
  桥的代价。
- brain 的模型仍会在列表里看到写工具；模型可能浪费回合去尝试。拒绝是正确的，但不是静默的。

# 理由与替代方案

- **以 `session/new` 工具 allowlist 为主机制。** 否决：ACP 非标准；忽略该字段的桥会 fail-open 且创建后无法
  验证。保留为可选第二道门，仅限有文档化、会拒绝的 allowlist 的桥。
- **只靠 `set_mode`。** 否决：模式是另一个进程的策略提示；两桥默认模式均自动放行，且 `set_mode` 不返回状态。
- **只靠 PEP，凭架构假设。** 辩论后否决：桥可能不经询问在内部执行工具，PEP 将什么都观察不到。探针让这个
  假设可证伪。
- **任一 harness 模式失败即整个 run 失败。** 否决：无法被约束的 worker harness 不应拖垮 brain 合规的 run；
  合同本来就只让 brain 致命。只要派发查询就绪状态，按 harness 不可选就是 fail-closed，D-T2 对此断言。
- **启动告警后继续。** 否决：告警无法在就绪报告中表达，且让违反合同的 harness 仍可选。
- **不做这件事**：#12 的 D-T2 行可以靠 launcher 查找"满足"，而 brain 在默认自动放行模式下运行并加载了
  用户 hooks。

cross-debate 记录（三个独立立场：安全优先、最小范围、ACP 现实主义；一轮反驳）收敛于 D1 = 探针通过后 PEP
权威 + 强制 `set_mode`，D2 = 按角色 fail-closed。它带来的唯一立场变化："PEP 由构造即充分"被撤回，改为
"路由探针通过后才充分"。

# 先例

- ACP 的 `session/set_mode` 与 `session/request_permission` 是协议自身对客户端控制权限的回答；本 RFC 只
  固定 octog *何时*调用它们。
- octog 既有的 Permission Handler 与 Operation Ledger 已为每个受治理工具记录拒绝；brain 角色复用它们。
- 项目内，RFC 0006 §2.6 第 4 条是直接父项；RFC 0093（operations review）展示了同样的"拒绝、记录、永不重放"
  模式。
- octog 此前没有 RFC 定义 RFC 0006 §1.4 之外的就绪类别。

# 未决问题

- RFC 0006 §1.4 的三个类别是否本意为穷尽。本 RFC 把它们视为示例并扩展列表；若评审认为列表封闭，本 RFC
  即为修订，且 §1.4 在此一并编辑。
- claude 禁用 hooks 的确切 `_meta` 路径（RFC 只要求"禁用 hooks"）。D-T2b 实现必须 pin 桥版本并记录所用字段。
- `PermissionMode::ReadOnly` 对 polly 名册中的 `Worker` 角色是否会有合法用途；review worker 是自然场景，
  但 polly 当前 `config.yaml` 未请求它。

# 未来可能性

- 标准化的 ACP 工具面控制将允许真正的 allowlist，并消除"模型仍看到写工具"这一缺点。
- 桥发出有效模式的证明可替代探针中的模式部分；路由部分仍需探针。
- 一旦启动成本可接受，把探针扩展为 worker 的周期性检查。
