---
title: "RFC 0012: 双引擎适配器（EngineCatalog、EngineSelector、AcpEngine、ModelProviderEngine）"
description: "RFC 双引擎适配器：Engine 注册与路由绑定语义、ACP SDK 选型与进程隔离、工具名归一化、模型供应商能力降级。"
---

简体中文 | [English](0012-dual-engine.en.md)

- Proposal Name: `dual_engine_adapters`
- Start Date: 2026-12-14
- RFC PR: [octog/octog#12](https://github.com/octog/octog/pull/12)

# Summary

本提案定义 Phase 1「双引擎」的落地设计：`EngineCatalog` 负责按 id 注册与查找 Engine，
`EngineSelector` 在 **Session 创建时**按 Track 选定 Engine 并把绑定固定下来，`AcpEngine` 通过官方
`agent-client-protocol` SDK 驱动外部 Agent CLI（首批 Claude Code 与 Codex），`ModelProviderEngine`
通过 OpenAI-compatible API 直接调模型并跑工具调用循环。

规格 §2.2、§5、§15、§16 已定义职责边界与安全要求，本 RFC 只补充规格**尚未定义**的部分：
Engine id 命名、注册表结构、绑定与 fallback 的强制方式、ACP 子进程的启动与终止顺序（含 SDK
不支持 `env_clear()` 时的替代方案）、`call_mcp_tool` 归一化的键名与冲突规则、`reasoning_effort`
的能力协商表，以及为此新增的两个扩展点（`ToolExecutor` Port 与 `DomainEvent::EngineFallback`）。

# Motivation

Phase 0 已交付契约、Task 状态机、EffortRouter 与架构门禁，但没有任何 Engine：`ExecutionEnginePort`
只有 trait，没有实现，`bootstrap/composition_root.rs` 还是空壳。Phase 1 要把它变成「会话真的能跑」，
而 `docs/rfcs/README.md` 明确要求「新增或替换技术选型（存储驱动、Engine SDK、IPC 机制）」与
「规格尚未定义的公共接口、Port 或扩展点」必须先有 RFC。

三个问题必须在动手前定清楚，否则 Phase 1 会返工：

1. **绑定语义怎么强制。** 规格写「已创建的 Session 不允许静默切换 Engine」，这是安全属性，不能靠
   代码评审记住。设计上要让「切换」在类型层面无法表达，而不是靠运行时 if。
2. **ACP 子进程怎么隔离。** 规格 §5 要求 `env_clear()` + 显式白名单 + 隔离 HOME/profile。但官方
   SDK 的子进程封装（`AcpAgent`）只**追加**环境变量，不提供清空与 `current_dir`；照抄示例就会把
   API Key、代理变量、宿主 profile 原样泄漏给 Agent 进程，等于绕过规格 §5 第 2～4 条。
3. **供应商能力怎么降级。** `reasoning_effort` 不是 OpenAI-compatible 的通用字段，乱传会被 400
   拒绝或静默忽略。规格 §2.3 要求「不支持的模型参数不得盲目传递」，需要一张可核查的能力表。

期望结果：Phase 1 结束时，同一组 Ports 下既有可用的 ACP 会话，也有可用的模型会话，两者行为差异
只体现在能力协商与事件映射上，不体现在安全属性上。

# Guide-level explanation

## 新概念

**Engine id**：ACP 形如 `<kind>:<name>`，LLM 形如 `<kind>:<dialect>:<name>`。Phase 1 内建
`acp:claude-code` 与 `acp:codex`；配置模型供应商后按名称注册（例如
`llm:openai:chat`、`llm:openai-compatible:task`）。id 由实现方给出
（`ExecutionEnginePort::id()` 返回 `&str`），配置里只能引用已注册的 id。

**绑定（binding）**：一次 Session 创建的结果，包含实际使用的 Engine id。绑定一旦产生就不再变化；
Session 上没有「切到别的 Engine」的方法。

**fallback**：Engine 不可用时的替代路径。默认关闭；只有显式配置开启，且只在**创建 Session 时**
发生。已建立的 Session 不参与 fallback。

## 用户看到的行为

目标配置形态（TOML 写入配置文件的阶段落地，见「未决问题」）：

```toml
[engine.routing]
chat = "llm:openai:chat"
task = "acp:claude-code"

[engine.fallback]
enabled = false
chat = ""
task = ""

[engine.acp.claude-code]
command = "npx"
args = ["-y", "@zed-industries/claude-code-acp"]
env = { ANTHROPIC_API_KEY = "ANTHROPIC_API_KEY" }   # 值是宿主环境变量名，不是密钥本身

[engine.acp.codex]
command = "npx"
args = ["-y", "@agentclientprotocol/codex-acp"]

[engine.llm.openai]
base_url = "https://api.openai.com/v1"
model = "gpt-5"
api_key_env = "OPENAI_API_KEY"
```

Phase 1 尚未引入配置文件解析，同一组字段通过环境变量构造
（`OCTOG_ENGINE_CHAT`、`OCTOG_ENGINE_TASK`、`OCTOG_ENGINE_FALLBACK`），默认值与上例一致。

三种失败给用户的反馈（错误文案为英文，写进 `AgentError`）：

- 路由到未注册的 id：`engine acp:claude-code is not registered`，直接失败，不回退（fallback 关闭）。
- ACP 子进程启动即退出：
  `engine acp:codex failed to start: agent exited during the handshake (exit status: 1); agent stderr: [withheld: 256 bytes] (agent output can carry credentials)`。
  stderr 的文本从不保留、从不返回，因为它来自不可信进程，可能带凭据。错误只报告退出状态与 stderr 的字节数；
  完整 stdout 或 prompt 内容同样**不会**写进错误。
- 模型不支持推理档位：`set_effort` 返回 `Ok(())`，会话继续，只在 `debug` 日志里记录
  `engine/session/tier` 被忽略。

## 与 Phase 0 行为差异

Phase 0 的 `octog` 启动只打印骨架信息；Phase 1 启动后装配注册表与路由器，健康检查结果写进日志，
但仍不提供交互入口（Interactive Track 在 Phase 3）。`--help` 之外的 CLI 行为不变。

# Reference-level explanation

## 1. 文件与分层

```
src/
  contracts/
    ports.rs          # + ToolExecutor（本 RFC 新增）
    events.rs         # + DomainEvent::EngineFallback（本 RFC 新增）
    errors.rs         # + EngineError::DuplicateId / AgentError::ToolLoopExceeded
    models.rs         # + EngineKind、EngineBinding
  kernel/
    tool_name.rs      # call_mcp_tool → mcp__<server>__<tool> 的纯函数规则
  adapters/
    engines/
      mod.rs
      registry.rs     # EngineCatalog
      engine_selector.rs # EngineSelector
      acp/{mod.rs, config.rs, transport.rs, session.rs}
      llm/{mod.rs, config.rs, client.rs, session.rs}
  bootstrap/
    composition_root.rs # 唯一装配点
```

依赖方向不变：`adapters/` 依赖 `contracts/`、`kernel/`、`domain/`；`kernel/` 只做纯规则，不碰 IO；
只有 `bootstrap/composition_root.rs` 引用 `adapters/`；`main.rs` 只引用 `contracts/` 与 `bootstrap/`。
`octog-archcheck` 的判定 1、2、3、4 已覆盖这些约束，无需修改门禁规则。

## 2. EngineCatalog

```rust
pub struct EngineCatalog { /* BTreeMap<&'static str, Arc<dyn ExecutionEnginePort>> */ }

impl EngineCatalog {
    pub fn new() -> Self;
    pub fn register(&mut self, engine: Arc<dyn ExecutionEnginePort>) -> Result<(), EngineError>;
    pub fn get(&self, id: &str) -> Result<Arc<dyn ExecutionEnginePort>, EngineError>;
    pub fn ids(&self) -> Vec<&'static str>;
}
```

- **重复注册是错误**（`EngineError::DuplicateId`），不是「后注册的覆盖前面的」：静默覆盖会让
  两个适配器抢同一个 id，而用户在配置里看不出来。
- 查找失败返回 `EngineError::NotFound`，错误里带完整 id。
- 注册表只由 composition root 构造并注入，`adapters/` 内部不允许自己 new 一个注册表。
- 注册表本身不做健康检查；健康检查发生在 `EngineSelector::create_session`。

## 3. EngineSelector 与「禁止静默切换」

```rust
pub struct EngineSelector { registry: Arc<EngineCatalog>, routing: Routing, fallback: FallbackPolicy,
                          events: Option<mpsc::Sender<DomainEvent>> }

pub struct Routing { pub chat: String, pub task: String }
pub struct FallbackPolicy { pub enabled: bool, pub chat: String, pub task: String }
```

创建 Session 的决策表（`track` 决定首选 id）：

| 步骤 | 条件 | 结果 |
| --- | --- | --- |
| 1 | `routing[track]` 未注册 | fallback 关闭 → `EngineError::NotFound`；开启 → 第 3 步 |
| 2 | 首选 Engine `health_check()` 失败 | fallback 关闭 → `EngineError::Unhealthy`；开启 → 第 3 步 |
| 3 | `fallback[track]` 未注册或健康检查失败 | 返回**首选**的原始错误（不掩盖根因） |
| 4 | 使用 fallback Engine | 返回绑定 + 发一条 `DomainEvent::EngineFallback` + `tracing::warn!` |

**「不包装 Session」是本设计的关键。** `EngineSelector::create_session` 返回 Engine 自己的
`Box<dyn AgentSession>`，不返回一个「持有 registry 的 RouterSession 包装层」。这样「会话中途换
Engine」在类型层面就无法表达——没有持有注册表、能重新 `create_session` 的对象存在。若将来确实
需要会话迁移，那是新 RFC 的事，不在 Phase 1 留后门。

绑定以 `EngineBinding` 返回给调用方（`EngineBinding { engine_id: String, requested: String,
fallback: Option<FallbackInfo> }`），调用方（Phase 3 的 ChatSessionPool / BackgroundTrack）负责把它记到
会话元数据里。Phase 1 没有事件总线，`events` 通道是 `Option`；测试注入通道断言 fallback 事件，
Phase 3 换成真正的 DomainEvent 总线时接口不变。

`DomainEvent::EngineFallback` 是**增量**契约变更：

```rust
DomainEvent::EngineFallback { session_id: SessionId, track: Track, requested: String, used: String, reason: String }
```

不带 `Value`、不带凭据、不带 prompt，符合 §4.1。Phase 4 的 `task_events` 需要为它留位置。

## 4. AcpEngine

### 4.1 SDK 选型与核实记录

| 项 | 值 | 核实方式 |
| --- | --- | --- |
| crate | `agent-client-protocol` | crates.io API |
| 版本 | `5.9.0`（2026-12-11 发布；同版本线 5.8.0 / 5.7.0 均为本月） | crates.io API |
| 许可证 | Apache-2.0 | crate 元数据 |
| MSRV | `1.88.0` | crate 元数据（本项目固定 1.95.0，兼容） |
| edition | 2024 | crate 元数据 |
| features | **默认全关**；本项目需要的不多：`process` 用不到（理由见 4.2），`stdio` 用不到（我们自管管道），`schemars` 用不到 | crate 源码 `Cargo.toml` 与 `src/lib.rs` 文档 |
| 依赖形态 | 固定依赖 `agent-client-protocol-schema =1.25.0`；不使用 `unstable_*` 任何 feature | crate 源码 |

协议版本用 **stable v1**（`Client.v1()`），不使用 `unstable_protocol_v2`：v2 仍在 unstable feature 之后，
按 semver 可在 minor 版本破坏性变更。

### 4.2 为什么不用 SDK 的 `AcpAgent`（`process` feature）

`AcpAgent::spawn_process`（`src/acp_agent.rs`）的实际行为：

```rust
let mut std_cmd = std::process::Command::new(&self.config.command);
std_cmd.args(&self.config.args);
std_cmd.envs(&self.config.env);      // 只追加，没有 env_clear()
```

`AcpAgentConfig` 的字段只有 `command` / `args` / `env`，没有 `env_clear`，也没有 `current_dir`。
直接用它意味着子进程继承宿主全部环境变量（含各家 API Key、代理、`SSH_AUTH_SOCK` 等），并且无法
把 HOME 换到隔离目录——这正好违反规格 §5 第 2、3、4 条。SDK 自己也把 `ByteStreams` 定位为
「自定义传输的标准做法」，其文档示例就是 `tokio_util::compat` + `tokio::io::std*`。

因此本设计：**自己 spawn 子进程，用 `ByteStreams` 接管 JSON-RPC**。

```rust
// 概念示意，不含错误处理细节
let mut cmd = tokio::process::Command::new(&cfg.command);
cmd.args(&cfg.args)
   .env_clear()                                  // 规格 §5 第 2 条
   .envs(whitelist)                              // 第 3 条
   .current_dir(&cfg.workdir)
   .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
#[cfg(unix)]
{ use std::os::unix::process::CommandExt as _; cmd.as_std_mut().process_group(0); }

let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
Client.v1().name("octog")
    .on_receive_notification(...)
    .on_receive_request(...)
    .connect_with(transport, move |cx: ConnectionTo<Agent>| async move { /* 握手、建会话 ... */ })
    .await
```

`process_group(0)` 让子进程成为自己进程组的组长，回收时才能对整棵树发信号（`npx → node` 这类
wrapper 只 kill 直接子进程会留下孤儿）。Windows 上没有进程组，按 SDK 的说明直接 kill。

### 4.3 环境变量白名单

清空后**只**注入以下变量，且仅在宿主存在时注入（不留空字符串）：

| 变量 | 来源 | 作用 |
| --- | --- | --- |
| `PATH` | 宿主 | 让 `npx` / `claude-code-acp` 能被找到 |
| `HOME` | 隔离目录（见下） | profile 隔离，覆盖宿主的 `HOME` |
| `TMPDIR` | 隔离目录下的 `tmp/` | 避免与宿主临时文件互相影响 |
| `LANG` / `LC_ALL` | 宿主（存在才注入） | 保持 UTF-8 输出 |
| 配置 `env` 里的键 | 宿主同名变量的值 | 显式放行的凭据，例如 `ANTHROPIC_API_KEY` |

隔离目录：`${data_dir}/agents/<engine-name>/home`（权限 `0700`），并且 `XDG_CONFIG_HOME`、
`XDG_CACHE_HOME`、`XDG_DATA_HOME` 一并指向该目录下的子目录，避免 CLI 把状态写回宿主 profile。

推论（必须写进文档，否则用户会以为是 bug）：默认隔离 profile 里**没有** Agent 的登录态，
`claude-code-acp` / `codex-acp` 首次运行会在隔离 HOME 里要求登录。用户要么在配置里显式放行
凭据环境变量，要么把 `profile_dir` 指向一个预先登录好的目录。不提供「默认继承宿主 HOME」的开关：
那等于关掉隔离。

### 4.4 握手、秒退与 stderr

1. spawn 之后立即把 stderr 交给一个独立的读取任务，它只统计读到的字节数并丢弃这些字节。不保留任何
   文本，因此没有大小上限，也没有截断标记：agent 向 stderr 刷屏时，内存开销只有一个计数器。
2. 握手 = `initialize`（`InitializeRequest`，`clientCapabilities` 全不声明）+ `session/new`。
   全程包在 `HANDSHAKE_TIMEOUT`（默认 10 s，可配置）里。
3. 握手期间用 `select!` 同时等子进程 `wait()`：进程先退出 → 立刻失败，错误里带退出状态与 stderr
   字节数；超时先到 → 记录该字节数，先走 4.5 的终止流程，再返回 `AgentError::Timeout`。
4. 进程正常退出但 stdin 已关闭（stdout EOF）→ 同样按秒退处理，错误里带 stderr 字节数。

错误统一映射为 `AgentError::EngineUnavailable { reason }`（含退出码与 stderr 字节数，不含任何文本）或
`AgentError::Protocol`（协议层错误）。这样「秒退」「不输出 stderr 文本」是可测的，而不是靠读日志判断。

### 4.5 终止顺序（两级，回收整棵树）

`close()` / `cancel()` 之后统一走：

1. 关闭子进程 stdin（EOF），让守规矩的 Agent 自己退出；
2. 等 `SHUTDOWN_GRACE`（默认 2 s）；
3. 未退出 → 对进程组发 `SIGTERM`；
4. 再等 2 s；
5. 仍未退出 → 对进程组发 `SIGKILL`；
6. `wait()` 回收，关闭 stderr 读取任务，drop 传输层。

Session 关闭后再 `prompt()` 返回 `AgentError::SessionClosed`。`cancel()` 幂等：重复调用不报错，
但不会重复发信号。

### 4.6 事件映射

ACP 的 `SessionUpdate` 是开放枚举（`#[non_exhaustive]`），必须穷尽匹配 + 兜底分支：

| ACP `SessionUpdate` | `AgentEvent` | 说明 |
| --- | --- | --- |
| `AgentMessageChunk`（`ContentBlock::Text`） | `TextDelta` | 非文本内容丢弃并 `debug` 记录 |
| `AgentThoughtChunk`（`ContentBlock::Text`） | `ThoughtDelta` | 不支持思考的 Agent 不发送 |
| `ToolCall` | `ToolStarted { call_id, normalized_name }` | 归一化见 4.7 |
| `ToolCallUpdate`（status 变为 `Completed` / `Failed`） | `ToolCompleted { call_id, ok }` | 只在终态发一次 |
| 其他（`Plan`、`AvailableCommandsUpdate`、`CurrentModeUpdate`、`UsageUpdate`、…） | 不映射 | `debug` 计数，不进入事件流 |
| `PromptResponse.stop_reason == EndTurn` | `Completed` | 由 `prompt()` 返回时发出 |
| 其他 `stop_reason`（`Cancelled` / `Refusal` / `MaxTokens` / `MaxTurnRequests`） | `Failed { message }` | 文案只写 stop reason，不写 prompt 内容 |

事件顺序保证：同一个 `call_id` 的 `ToolStarted` 一定先于 `ToolCompleted`；`Completed` / `Failed`
是本轮最后一个事件。`event_tx` 被关闭时停止推送（用 `try_send` 的失败判定，不阻塞 Agent 的读取循环）。

### 4.7 `call_mcp_tool` 归一化

权限判定只认 `mcp__<server>__<tool>`。识别与解析规则（`kernel/tool_name.rs`，纯函数）：

1. **识别包装工具**：`ToolCall.name` 存在且小写等于 `call_mcp_tool`。`name` 缺失时**不猜**——
   按普通工具名处理（原样作为 `normalized_name`，由权限层决定拒绝），不尝试从 `title` 推断。
2. **解析结构化参数**：解析 `ToolCall.raw_input` 为 JSON 对象，取 `server` 与 `tool` 两个键；
   两者都不存在时再取别名的 `serverName` / `toolName`。同时出现两种拼写且取值不一致 → 视为非法
   （不做「优先哪个」的猜测）。
3. **校验每一段**：匹配 `^[a-zA-Z0-9._-]+$`（规格 §5.1）、长度 1～64、且**不得包含 `__`**。
   最后一条是规格正则之外的补充：`server = "a__b"` 时 `mcp__a__b__tool` 与
   `server = "a"`、`tool = "b__tool"` 归一化结果相同，两个不同工具会撞成同一个权限对象，必须拒绝。
4. **拼接**：`format!("mcp__{server}__{tool}")`。
5. **失败即 HardDeny**：不执行、不回退到原始工具名、写安全审计日志
   （`tracing::warn!` + `session_id` / `call_id` / 原始名，**不写** `raw_input` 内容），
   返回 `PermissionError::InvalidToolName`。权限处理器在这种情况下**根本不会被调用**——
   避免「问一次人类就放行」成为绕过路径。

权限请求映射（`session/request_permission` → `PermissionHandler::decide`）：

- `AllowOnce` → 选 `PermissionOptionKind::AllowOnce` 的 option；
- `Deny` → 优先 `RejectOnce`，没有则 `RejectAlways`，都没有则回 `Cancelled`；
- 一律**按 option kind 选**，不按位置、不按标题文本选——标题由 Agent 提供，不可信；
- 取消期间收到权限请求 → 直接回 `Cancelled`（协议要求）。

**信任边界（必须写清楚）**：ACP 下工具是 Agent 自己执行的，客户端的强制点只有
`session/request_permission` 的应答。拒绝后仍强行执行的 Agent 已经越过了协议假设，本 Runtime
不做（也无法做）进程内拦截；这条限制在 Phase 2 MCP Scoped Token 落地后由服务端二次校验兜住。

### 4.8 Effort

ACP Agent 没有统一的推理档位接口：`supports_dynamic_effort()` 返回 `false`，`set_effort()` 返回
`Ok(())` 并 `tracing::debug!` 记录被忽略的 tier（规格 §2.3）。任何「把 tier 塞进 prompt 前缀」的
做法都不做——那会污染用户输入且不可审计。

## 5. ModelProviderEngine

### 5.1 HTTP 与流式

- `reqwest`（`default-features = false`，`rustls-tls`、`json`、`stream`）：不用 OpenSSL，减少交叉
  编译与系统依赖问题。仅 `llm` 适配器使用 `reqwest`；`contracts/` 与 `kernel/` 不出现它（门禁已强制）。
- 端点：`POST {base_url}/chat/completions`，`stream: true`，`stream_options.include_usage`（支持时）。
- SSE 解析：按行读，`data: ` 前缀，`[DONE]` 结束；`delta.content` → `TextDelta`；
  `delta.reasoning_content`（部分兼容实现使用）→ `ThoughtDelta`，该字段名来自配置
  （`reasoning_field`），未配置时不解析。
- 超时：连接 / 单次请求总超时都由配置给出（默认 120 s），超时映射 `AgentError::Timeout`。

### 5.2 工具调用循环

```
loop step in 0..max_steps:
    request(messages, tools, effort?) → 流式事件
    if 响应含 tool_calls:
        对每个 tool_call:
            normalized = 归一化后的名字（llm 侧直接就是 mcp__<server>__<tool> 或内建名）
            ToolExecutor::execute(...)  ← 唯一执行入口（Phase 2 换成 MCP + 权限拦截）
            把 tool 结果作为 role=tool 消息追加
        continue
    else: break
```

- `max_steps` 默认 8，可配置；超限返回 `AgentError::ToolLoopExceeded { steps }`（新增变体）。
  超限是**失败**，不是静默返回半成品结果。
- 每次循环都先检查取消令牌，`cancel()` 之后不再发新的 HTTP 请求。
- `set_effort` 在支持的供应商上改变后续请求的 `reasoning_effort`；**当前进行中的请求不改**。

### 5.3 `ToolExecutor`（本 RFC 新增的 Port）

```rust
pub struct ToolCallRequest { pub call_id: String, pub normalized_name: String,
                             pub arguments_json: String }          // 原始 JSON 文本，不用 Value
pub struct ToolCallOutcome { pub ok: bool, pub output_json: String }

#[async_trait]
pub trait ToolExecutor: Send + Sync {
    async fn execute(&self, request: &ToolCallRequest) -> Result<ToolCallOutcome, ToolError>;
}
```

参数用 `String` 承载 JSON 而不是 `serde_json::Value`：§4.6 明确「不使用无约束的 `Value` 作为核心
契约」，Port 签名上出现 `Value` 等于把「无约束载荷」制度化。边界适配器自己 parse。

Phase 1 的 `ToolExecutor` 实现在测试里（脚本化工具集），生产装配留到 Phase 2 与 MCP 一起接。
这是有意为之：Phase 1 的验收是「循环结构与降级语义正确」，不是「真实工具链已通」。

### 5.4 `reasoning_effort` 能力协商

按 `(provider_kind, model family)` 查表，查不到就是**不支持**：

| 供应商 kind | 模型族 | `reasoning_effort` | 取值映射 |
| --- | --- | --- | --- |
| `openai` | `o*`、`gpt-5*` | 支持 | `low`/`medium`/`high` |
| `openai` | 其他 | 不支持 | — |
| `openai-compatible` | 配置显式声明 `supports_reasoning_effort = true` | 支持 | 同上 |
| `openai-compatible` | 未声明 | 不支持 | — |

不支持时：**请求里完全不出现该字段**，`set_effort` 返回 `Ok(())`，`debug` 日志记录被忽略的 tier。
表是白名单而不是黑名单：新供应商默认不支持，要支持必须改这张表，避免「猜着传参」。

## 6. 安全边界汇总

| 边界 | 强制点 | 绕过路径的处理 |
| --- | --- | --- |
| 环境隔离 | 子进程 `env_clear` + 白名单 | 不提供「继承宿主环境」开关 |
| profile 隔离 | `HOME` / `XDG_*` 指向 `${data_dir}/agents/<name>/home` | 只能显式 `profile_dir`，且日志记录实际路径 |
| 工具权限 | `session/request_permission` 应答 + 归一化名 | 非法名不咨询权限层，直接 HardDeny |
| 凭据 | 配置里只写环境变量**名**，值在 spawn 时注入 | 日志与事件只记录变量名 |
| 取消 | `CancellationToken` 贯穿 prompt / 流读取 / 工具循环 | 每次循环与每次读都检查 |
| 进程回收 | stdin EOF → TERM → KILL，进程组 | 无「只 kill 直接子进程」的实现路径 |

日志红线：不写 prompt、不写模型输出、不写 `raw_input` 原文、不写密钥值。

## 7. 依赖与门禁影响

| crate | 阶段 | 用途 | 备注 |
| --- | --- | --- | --- |
| `agent-client-protocol` | Phase 1 | ACP | `default-features = false`，不启用任何 feature |
| `reqwest` | Phase 1 | LLM | `default-features = false` + `rustls-tls` / `json` / `stream` |
| `tokio-util` | Phase 1 起用 | `compat`（`ByteStreams` 需要 futures IO traits）、`CancellationToken` | Phase 0 已在基础清单 |
| `serde_json` | Phase 1 | 从 dev-dependency 提升为正式依赖 | Phase 0 允许清单已含 |
| `toml` | **不引入** | 配置文件解析 | 见「未决问题」 |

`agent-client-protocol` 与 `reqwest` 落在 Phase 1，符合规格 §15.2。Phase 1 开工前必须先完成门禁
允许清单的**相位化**：否则「Phase 0 允许清单是硬编码常量」会让任何新增依赖直接判红，而放宽常量
又会把「Phase 1 依赖」变成「Phase 0 也允许」，门禁失去意义。

## 8. 测试计划（对应规格 §17.2）

| 用例 | 层次 | 做法 |
| --- | --- | --- |
| ACP 子进程秒退 | 集成 | 假 Agent（`tests/acp_process.rs::an_agent_that_exits_immediately_reports_its_status_and_stderr_size`）：写 stderr 后退出；断言 Engine 启动错误含退出状态与 stderr 字节数，且不含 stderr 文本 |
| ACP 握手超时 | 集成 | 假 Agent：读 stdin 但永不回包；`HANDSHAKE_TIMEOUT` 调到 100 ms |
| ACP stderr 文本不输出 | 集成 | 夹具 Agent（`sensitive_output_boundary::child_process::acp_agent_stderr_with_a_credential_reaches_no_output`）：向 stderr 写入凭据后退出，或保持沉默；断言启动错误的任何渲染形式与任何 `tracing` 字段都不含该文本，且字节数仍被报告。单元测试（`adapters::engines::acp::process::tests::stderr_tally_reports_only_the_size`）：计数只报告字节数，刷屏时饱和不回绕 |
| 工具名归一化 | 单元 | `call_mcp_tool` + 合法/别名/冲突/含 `__`/非法字符/超长 各一例 |
| 非法名 HardDeny | 单元 | 断言权限处理器**未被调用**、返回 `InvalidToolName` |
| 环境隔离 | 集成 | 假 Agent 打印自己的环境；断言宿主独有变量不存在、HOME 指向隔离目录 |
| 终止顺序 | 集成 | 假 Agent 忽略 EOF 与 SIGTERM；断言升级到 SIGKILL 且 `close()` 在预算内返回 |
| 工具循环 | 单元 | 脚本化 `ToolExecutor`：两轮工具后收敛；断言消息序列 |
| `max_steps` 超限 | 单元 | 永远返回工具调用的执行器；断言 `ToolLoopExceeded` |
| `reasoning_effort` 降级 | 单元 | 假 HTTP 端点断言请求体**不含**该字段；支持时含且取值正确 |
| 路由与 fallback | 单元 | 注册表 + 两个假 Engine：正常路由、未注册、健康检查失败、fallback 事件各一例 |
| 无静默切换 | 编译期 | Router 不返回包装 Session；`AgentSession` trait 无「换 Engine」方法（代码即证明） |

所有假 Agent / 假 HTTP 端点用 `tempfile::TempDir` 与本地回环，不依赖开发机已装的 CLI 或真实 API
Key；真实 Claude Code / Codex 的联调结果另行报告，不写进自动化验收。

# Drawbacks

- **自管传输 = 自己维护协议生命周期。** 放弃 `AcpAgent` 就放弃了它已经做好的：进程组回收、stderr
  tail 错误、stdin EOF 优雅退出、pending 输出 drain。这些都要在 Phase 1 重新实现并测试，是明确
  的额外成本。换来的是规格 §5 的隔离要求不被打折。
- **不包装 Session 让「会话迁移」很难加。** 将来若真需要跨 Engine 迁移（例如 ACP 崩了转 LLM 续跑），
  要重新设计并开新 RFC；这是刻意的，静默切换的风险比迁移能力更贵。
- **`DomainEvent` 多一个变体。** Phase 4 的 `task_events` 与恢复逻辑要认识它，属于长期契约负担。
- **能力表是人工维护的。** 供应商新增 `reasoning_effort` 支持时不会自动生效，需要改表 + PR。
- **Phase 1 的 `ToolExecutor` 生产端是空的。** 只有测试实现；「工具调用循环真的能干活」要等 Phase 2。

# Rationale and alternatives

**备选 1：直接用 `AcpAgent`（`process` feature）。** 代码量最少，SDK 已处理进程组与 stderr。否决
理由：`AcpAgentConfig` 没有 `env_clear` 与 `current_dir`，宿主环境与 profile 会原样泄漏给子进程，
违反规格 §5 第 2～4 条。除非上游提供这两个能力（可以在 upstream 开 issue 跟进），否则不接受。

**备选 2：`env -i` 包一层启动。** 跨平台不可靠（Windows 没有 `env`），且把「隔离」寄托在另一个
可执行文件的实现上，审计时看不清。否决。

**备选 3：EngineSelector 返回包装 Session，运行期可切换。** 灵活。否决：规格明确禁止静默切换，
而「有能力切换」的实现会随时间被用上（尤其在 fallback 需求出现时）。让能力不存在比让人自律便宜。

**备选 4：用 `Lines` 传输代替 `ByteStreams`。** 两者都能接 stdio；`ByteStreams` 已内建 UTF-8 容错
与优雅 finish 钩子，少写一段代码。选 `ByteStreams`。

**备选 5：Phase 1 就接 MCP（直接上 `rmcp`）。** 否决：规格 §16 明确 Phase 2 才引入 `rmcp`，
Phase 1 的验收不含真实工具链；提前引入会让两个阶段的验收混在一起。

**不做这件事的影响：** Phase 1 无法交付，后续所有阶段（MCP、Track、持久化）都缺少可执行的会话层，
且 `agent-client-protocol` 的隔离问题会以「先跑起来再说」的方式留在代码里。

# Prior art

- ACP 官方 Rust SDK 的 `yolo_one_shot_client` 示例展示了 `Client.v1()` + `AcpAgent` 的最小客户端；
  本设计沿用其协议时序（initialize → session/new → prompt），只替换传输层。
- 多个 IDE / 桌面端把 Codex、Claude Code 当子进程驱动，做法一致：**一条 stdio 命令就是接入一个
  Agent**，per-agent 代码为零。启动命令：Claude Code 用 `npx -y @zed-industries/claude-code-acp`，
  Codex 用 `npx -y @agentclientprotocol/codex-acp`（前身 `@zed-industries/codex-acp`），Gemini CLI
  用 `gemini --acp`。Windows 上直接 spawn `npx` 会失败，需要 `.cmd` shim 或 `cmd /c`——这条写进
  配置文档，不在代码里猜。
- 项目内 Phase 0 的 `EffortRouter` 已经确立「能力不支持就 `Ok(())` + debug 记录」的模式，本 RFC 的
  `reasoning_effort` 降级沿用同一套语义，不新增第二种降级风格。

# Unresolved questions

1. **配置文件形态何时落地。** 本 RFC 用 TOML 描述目标配置，但 Phase 1 只从环境变量构造
   （避免在 Phase 1 引入 `toml` 依赖）。配置文件的解析与 `[storage]` 一节合并到持久化阶段更自然；
   若评审认为必须先有配置文件，则 Phase 1 需增加 `toml` 依赖与允许清单项。
2. **首批 ACP Agent 的默认命令是否写死。** 本 RFC 给 `acp:claude-code` 与 `acp:codex` 两个内建预设，
   命令可配置覆盖。若评审希望默认值为空（必须用户显式配置），实现更保守但首次体验更差。
3. **`profile_dir` 的默认策略。** 默认隔离 HOME 会让 CLI 首跑要求登录。是否提供一个显式
   `profile_dir = "<宿主 HOME>/.claude"` 的**推荐**配置片段（而不是默认值），需要在文档里给指引。
4. **`DomainEvent::EngineFallback` 是否该进 Task 事件账本。** 本 RFC 假设进（Phase 4 需要可追溯
   的路由事实）；若评审认为它只是运维日志，则应改为纯 `tracing`，不进账本。
5. **LLM 侧的供应商首发范围。** 本 RFC 只承诺 OpenAI 官方 + 显式声明能力的 compatible 端点；
   具体验证哪几家（例如 vLLM / 自建网关）留待实现 PR 说明，不写进 RFC 的验收范围。

# Future possibilities

- **会话迁移**：ACP 崩溃后把上下文交回 LLM 继续。需要新 RFC：本质是「跨 Engine 的上下文序列化与
  责任转移」，与本 RFC 的「绑定不可变」直接冲突，必须显式设计。
- **ACP over 网络传输**（TCP / Unix socket）：`ByteStreams` 已支持任意 `AsyncRead/AsyncWrite`，
  只需换掉 spawn 部分。
- **推理档位的真实协商**：若 ACP 上游引入 session mode / effort 语义，`AcpEngine` 可以转为
  `supports_dynamic_effort() == true`，接口不变。
- **`ToolExecutor` 的权限内嵌**：Phase 2 把它替换为「MCP + Scoped Token + 权限拦截」的复合实现，
  Port 形状不变，只是实现变厚。

# 修订记录

- 2026-12-14：初始版本（#12）。
- 2026-12-26（octog/octog#74）：ACP agent 的 stderr 文本不再保留、不再返回。「用户看到的行为」、4.4 节与
  测试计划现在描述当前行为：启动错误与日志字段只报告退出状态与 stderr 字节数（`[withheld: N bytes]`），
  不含任何文本。该文本来自不可信进程，可能带凭据。原先 8 KiB 上限的意图以更强的形式保留：只保留一个
  计数器，刷屏不耗内存。
