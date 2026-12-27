---
title: "RFC 0269: Phase 22 — Immutable Process Supervisor and Single Bounded Rollback"
description: "Phase 22 提案：定义独立于业务 Runtime 的进程监督器——每次启动的 boot identity、有界启动探活、禁止重定向、退出分类、显式稳定锚点、可证明安全时至多一次的受控版本回退，以及由 archcheck 强制的隔离规则。"
---

简体中文 | [English](0269-phase22-immutable-process-supervisor.en.md)

- Proposal Name: `phase22_immutable_process_supervisor`
- Start Date: 2026-12-20
- RFC PR: [octog/octog#281](https://github.com/octog/octog/pull/281)
- Tracking Issue: [octog/octog#222](https://github.com/octog/octog/issues/222)

# Summary

Phase 22 新增独立产品 crate `crates/octog-supervisor`（库 + 二进制 `octog-supervisor`），
它只做一件事：启动 octog 服务进程，用**有界**的启动探活证明"这个端口后面是本次启动的、
预期提交的进程"，并在新版本不健康、而所有安全条件**全部可证明**时执行**至多一次**
受控回退（`git reset --hard <anchor.commit>` → 一次重建 → 一次重启）。任何条件无法证明时，
它停止并输出脱敏诊断，要求人工处理。

三个固定边界：

- **身份事实**由 octog 提供：每次进程启动生成 128 位随机 boot identity，`/healthz`
  返回 `{status, version, commit, boot_id}`，`commit` 来自构建期环境变量 `OCTOG_COMMIT`。
- **决策**是纯函数：探活预算、退出分类、回退资格、单次计数与诊断脱敏都在 `decision.rs`
  里可表驱动测试；进程、Git 与 HTTP 留在 Adapter。
- **隔离**由 archcheck 强制：Supervisor 不依赖 octog、storage、引擎、MCP 或模型 SDK，
  没有任何产品 crate 依赖 Supervisor，Core 永远不能修改 Supervisor 路径。

本 RFC 不引入新依赖，不改根 `Cargo.toml` 的依赖集合。实现拆为 P22-B（crate 骨架、隔离
门禁与身份事实，#278）、P22-C（决策核心，#279）与 P22-D（二进制、回退执行与收尾，#280）。

# Context

规格 §2.1 规定 Process Supervisor 与 Task Watchdog 是两个组件；§14 规定 Core 不得修改 Supervisor
的策略、稳定锚点或回退记录；§16 Phase 22 与 §17.22 固定了交付物与最低测试矩阵。本文把这些
条目固定为可实现、可测试的契约。

本 RFC 撰写时的代码事实（`main@2b4be09`，Phase 21 已验收）。其中被 P22-B 改变的条目已标注；
它们保留下来的目的是作为下文三个风险的“改动前”状态。

- `src/adapters/http/health_api.rs`：`/healthz` 返回纯文本 `ok`，
  `/readyz` 返回 `{ready: true|false}`。两者都不能证明端口后面是哪一个进程、哪一个提交。
- `src/main.rs`：启动时写一行 `octog starting (Phase 7 service lifecycle)`
  日志，携带 `version` 与 `bind`，没有进程身份。
- `src/contracts/evolution_core.rs`：`FORBIDDEN_CORE_PATHS` 已把
  `crates/octog-supervisor` 与 archcheck 语料 `v57_` / `v58_` / `v59_` / `v6` 保留为
  永久禁止修改的路径。
- `src/runtime/watchdog.rs`：`TaskWatchdog` 只按超时把 Task 迁到 `Failed`。
- octog 没有专用的数据目录租约退出码，也没有 `build.rs`；任何启动错误都以退出码 1 结束。
  （P22-B 已改变：退出码 2/3/4 见 §4a；`build.rs` 声明 `cargo:rerun-if-env-changed=OCTOG_COMMIT` 见 §1。）
- 根 `Cargo.toml` 的 `phase = 21`；`tools/archcheck` 的 `PHASE_SCOPES` 实现到 Phase 21。
  （此后已上调，以根 `Cargo.toml` 的 `phase` 为准。）

没有这份契约时的三个开放风险：

1. **旧进程假活**：spawn 之后端口被旧版本进程抢占应答，或子进程不是预期的构建时，
   `/healthz` 仍然返回 200，部署脚本把"端口有人应答"当成"新版本健康"；纯文本 `ok` 无法
   区分这两者与真正的新进程。
2. **回退循环**：不健康 → 回退 → 重建 → 仍不健康 → 再回退，直到耗尽磁盘或把用户未提交
   工作一起抹掉。
3. **监督器自我扩权**：Supervisor 若能依赖业务 Runtime，就可以被 Core 路径或 Runtime 的配置
   改写自己的策略。

# Goals / Non-goals

## Goals

- 每次进程启动有唯一 boot identity；健康响应同时证明进程存活、版本、提交与 boot identity。
- 有界启动探活：固定截止时间、固定间隔、单请求超时；显式禁止重定向；任何 3xx 视为拒绝。
- 退出分类表：每一类都说明是否可能触发回退；端口占用、租约冲突、配置错误、spawn 失败与
  子进程退出码**永远**不触发回退。
- 稳定锚点是数据目录内的显式文件，只由运维动作在服务被证明健康后写入；Supervisor 不自动生成。
- 回退资格：锚点合法、`HEAD == anchor.first_parent`、`anchor.commit == HEAD^`、工作区洁净、
  检出位于配置声明的受管根之下；任一不满足即 `Stop` 并给出原因，不做任何 reset。
- 回退执行：只在受管检出内 `git reset --hard <anchor.commit>`，绝不 `clean`，绝不触碰其他
  仓库；随后恰好一次重建（注入 `OCTOG_COMMIT`）与一次重启。
- 预算：每次 Supervisor 运行至多一次回退、一次重建、一次重启；不做第二次决策；没有重启循环。
- 诊断只含分类、计数、提交 id 与时长；不含环境变量值、Token、Prompt、模型输出或绝对用户路径。
- 与 TaskWatchdog 明确分离；archcheck 隔离规则与负控语料固定到可在 P22-B 实现。

## Non-goals

- 不替代部署平台的进程管理器（systemd、容器编排等）；Supervisor 是一次有界的运行，不是守护进程。
- 不修改 Task/Operation 事实，不重放任何副作用，不写 Runtime 数据库。
- 不自动合并、不自动写锚点、不做多步回退（回退到"上一个稳定"而不是"任意历史"）。
- 不引入新依赖；不实现 Phase 22 之后的任何能力。

# Detailed design

## 1. Boot identity 与健康响应

- **Boot identity**：octog 每次进程启动用 `getrandom` 生成 128 位随机数，以 32 个小写
  十六进制字符表示，进程生命周期内不变，称为 `BOOT_ID`。它不持久化、不写日志以外的任何存储。
- **构建提交**：`commit` 来自编译期环境变量 `OCTOG_COMMIT`（`option_env!`），缺失时为
  字面量 `unknown`；值存在但不是 40 位小写十六进制（短 SHA、带后缀的 `git describe`
  输出、带空白）同样视为 `unknown`（P22-B 实现校验）。Supervisor 把 `unknown` 视为
  **不可证明**：不写锚点、不判健康、不回退（见 §6 的 E0）。
  - 实现约束（P22-B）：`option_env!` 不会因环境变量变化触发重编译，octog 必须增加
    `build.rs` 并声明 `cargo:rerun-if-env-changed=OCTOG_COMMIT`，否则回退后重建的二进制
    可能仍嵌入旧提交。
- **`/healthz`**：`200` + JSON `{"status":"ok","version":"<VERSION>","commit":"<40-hex|unknown>","boot_id":"<32-hex>"}`。
  它只证明进程能执行一个路由并报告身份，不证明存储可用。
- **`/readyz`**：不变（`{ready: true|false}`，存储故障时 `503`）。Supervisor 不使用 `/readyz`
  作为回退依据；就绪是 Runtime 自己的事。
- **启动日志**：`main.rs` 现有的 `octog starting` 行新增 `boot_id` 字段；日志里仍不含凭据或
  Prompt。
- **传给子进程**：Supervisor 通过**唯一一个**白名单环境变量 `OCTOG_BOOT_ID` 把它期望的
  boot identity 传给子进程。octog 的规则：若启动时 `OCTOG_BOOT_ID` 存在且是 32 位
  十六进制，则以它为 `BOOT_ID`（不再生成）；否则生成。这样 Supervisor 知道"本次启动应该
  报告哪个 id"，而旧进程报告的是它自己的 id。
  - 子进程环境仍然 `env_clear()` + 显式白名单（AGENTS.md 不变量 8）；Supervisor 只额外放行
    `OCTOG_BOOT_ID`，以及重建时注入的 `OCTOG_COMMIT`。

## 2. 有界启动探活

| 参数 | 键 | 默认 | 含义 |
|---|---|---|---|
| 截止时间 | `probe.deadline_millis` | 60000 | 从 spawn 起到放弃的总预算 |
| 间隔 | `probe.interval_millis` | 500 | 两次探活之间的等待 |
| 单请求超时 | `probe.request_timeout_millis` | 2000 | 每次 HTTP 请求的上限 |

探活地址是 `http://<bind host:port>/healthz`，`bind` 来自 Supervisor 自己的配置，必须与
子进程配置的 `service.bind` 一致（Supervisor 校验两者相等，不等 → `ConfigError`）。

**健康**当且仅当一次请求同时满足：

1. HTTP 状态 `200`（不是 3xx，不是 2xx 的其他码）；
2. 响应体是合法 JSON，且 `status`、`version`、`commit`、`boot_id` 四个字段都存在；
3. `commit` 等于本次启动期望的提交（首次启动 = Supervisor 以 `git rev-parse HEAD` 读出的
   受管检出 `HEAD`；回退后的重启 = `anchor.commit`）；
4. `boot_id` 等于 Supervisor 传给子进程的 `OCTOG_BOOT_ID`。

截止时间到达仍无健康响应 → `UnhealthyTimeout`。子进程在截止时间前退出 → 按第 4 节分类。
取消（Ctrl-C / `CancellationToken`）→ 终止子进程整棵进程树（Windows `taskkill /T /F`），
诊断记录 `Cancelled`，不做任何回退决策。

**`run` 与 `anchor` 的健康定义不同**：本节的四条只用于 `run`（它知道期望的 `boot_id` 与
`commit`）。`anchor` 子命令没有期望的 boot identity，它的健康定义是 §5 的弱版本：HTTP 200 +
合法 JSON + `commit` 为 40 位十六进制 + `boot_id` 为 32 位十六进制，不比较 `boot_id`。

**`run` 的前提**：被 spawn 的二进制是从受管检出当前 `HEAD` 构建的。若检出已前进但二进制
没有重建，子进程报告的是旧提交，结果为 `BootMismatch` 并（资格成立时）一次回退——这是
预期的保守结果，不是缺陷。

## 3. 禁止重定向

探活客户端显式构造 `reqwest::Client` 并设置 `redirect::Policy::none()`。任何 `3xx` 响应——
无论 `Location` 指向哪里——都归为 `RedirectRejected`，不跟随、不重试、不视为健康。
原因：一个把 `/healthz` 重定向到别处的进程不能证明自己是本次启动的进程；跟随重定向会把
Supervisor 的身份校验变成对任意地址的请求。

## 4. 退出分类

分类是纯函数 `classify(probe_outcome, child_exit, expected) -> Verdict`。

| 分类 | 触发条件 | 是否可能触发回退 |
|---|---|---|
| `Healthy` | 第 2 节四条全部满足 | 否（运行成功，Supervisor 退出 0） |
| `UnhealthyBootMismatch` | **spawn 之后**收到 HTTP `200` 且 JSON 合法，但 `boot_id` ≠ 期望，或 `commit` ≠ 期望：预检之后旧进程抢占端口，或子进程不是预期的构建。观测到的 `commit` 为 `unknown` 时，分类仍是 `BootMismatch`，但资格评估在 E0 以 `CommitUnknown` **立即 `Stop`**，永不回退（§6） | **是**，但观测 `commit == unknown` 的情形除外（唯一进入回退资格评估的分类） |
| `UnhealthyTimeout` | 截止时间到达仍无健康响应，子进程仍在运行 | **否**——先终止子进程树再 `Stop`（见下文说明） |
| `RedirectRejected` | 任何 `3xx` | 否 |
| `PortOccupied` | (a) 子进程以绑定失败退出码 4 退出（§4a）；或 (b) 在 spawn **之前**的端口预检中，端口已被某个进程应答且其 `boot_id` ≠ 本次 `OCTOG_BOOT_ID`（含应答不是合法健康 JSON 的情况） | 否 |
| `LeaseConflict` | 子进程以租约冲突退出码退出（第 4a 节） | 否 |
| `ConfigError` | Supervisor 自身配置非法，或子进程以配置错误退出码退出 | 否 |
| `SpawnFailure` | 子进程无法启动（可执行文件不存在、权限不足等） | 否 |
| `Exited(code)` | 子进程以其他退出码退出 | 否 |

**不触发回退的集合固定为**：`PortOccupied`、`LeaseConflict`、`ConfigError`、`SpawnFailure`、
`Exited(_)`、`RedirectRejected`、`UnhealthyTimeout`、`Cancelled`。规格 §17.22 与 #222 v2
明确点名的前五类在表驱动测试里逐条断言"回退计数保持 0"。

关于 `UnhealthyTimeout`：超时说明新进程**没有**给出身份，可能是启动慢、存储迁移中或卡死，
证据不足以证明"新版本坏了"；因此它不触发回退，而是终止子进程树后 `Stop`，把决定留给人。
这与 §16 "无法证明安全时停止"一致，是对 #222 v2 的**收紧**而非偏离（#222 v2 未把超时列入
可回退分类）。

### 4a. 子进程退出码契约（P22-B 在 octog 实现）

当前 octog 对所有启动错误返回 1，Supervisor 无法区分租约冲突与其他失败。本 RFC 固定：

| 退出码 | 含义 |
|---|---|
| 0 | 正常退出 |
| 1 | 其他错误（未分类） |
| 2 | `ConfigError`：配置加载或校验失败 |
| 3 | `LeaseConflict`：数据目录租约已被另一个 Runtime 实例持有 |
| 4 | `PortOccupied`：监听地址绑定失败（地址已被占用） |

Supervisor 以退出码为唯一依据分类子进程的退出，不解析 stderr（spawn 前的端口预检是
`PortOccupied` 的第二个、与退出码无关的触发源）。租约的**获取机制**不在本 RFC 范围内；
它由 P22-B 与 octog 的启动预检一起交付。

### 4b. `supervisor` 配置

配置是一份严格 YAML 文档（与操作者配置文件同一格式、同一策略）：未知键、缺失必填键或类型
不符 → Supervisor 启动即 `ConfigError`，不 spawn 子进程。

> **实施期修订（2026-12-24，YAML 统一）**：本节原为手写的 `key = value` 文本解析器。octog 的
> 配置文件统一为 YAML 后，Supervisor 的 `--config` 也改为严格 YAML：`supervisor:` 映射下的
> 键是标量，`probe:` 子映射的键读作 `probe.<key>`。§11 R1 白名单相应增加 `yaml_serde`
> （与根包同一精确版本 `=0.10.7`），语料 `v72_supervisor_yaml_serde_allowed` /
> `v73_supervisor_unlisted_dep_denied` 钉住白名单只增加了这一个 crate。解析器是纯文本工作，
> 位于 `src/domain/config.rs`（`contracts/` 不引用外部 crate）。诊断语义不变：只出现键名或
> 段落名，永不出现配置值；YAML 解析器自身的消息不外露（它可能回显文档内容）。Non-goals 的
> “不引入新依赖”由此修订为“不引入除 `yaml_serde` 之外的新依赖”。不提供 TOML 兼容层。

| 键 | 必填 | 默认 | 含义 |
|---|---|---|---|
| `managed_root` | 是 | — | 受管根目录；E5 要求检出位于其下。不得是文件系统根目录或当前用户的 home 目录，且必须包含 `checkout`，否则 `ConfigError` |
| `checkout` | 是 | — | 受管检出路径（octog 的 Git 工作区），reset 与重建只在这里执行 |
| `child_command` | 是 | — | 启动 octog 服务的命令行（程序 + 参数） |
| `child_env` | 否 | 见下 | 传给子进程的环境变量名**白名单**（只有名字，没有值）；默认值就是 octog 实际读取的变量集合，子进程经 `env_clear()` 后靠它完成配置 |
| `bind` | 是 | — | 健康探活地址的基址，如 `127.0.0.1:8080`；必须等于子进程配置的 `service.bind` |
| `rebuild_command` | 否 | `cargo build --locked --release -p octog` | 回退后在受管检出内执行的重建命令 |
| `rebuild_timeout_millis` | 否 | `1800000` | 重建超时 |
| `probe.deadline_millis` / `interval_millis` / `request_timeout_millis` | 否 | `60000` / `500` / `2000` | §2 的探活预算 |

```yaml
supervisor:
  managed_root: 'D:\octog'
  checkout: 'D:\octog\src'
  child_command: 'D:\octog\target\release\octog.exe'
  bind: '127.0.0.1:8080'
  rebuild_timeout_millis: 1800000
  probe:
    deadline_millis: 60000
```

Windows 路径请用单引号：双引号字符串会解释反斜杠转义。

`child_env` 的默认白名单就是 octog `Config::from_env()`
（`src/bootstrap/config.rs`）实际读取的变量集合，逐一列出：

| 来源 | 变量名 |
---|---|
| `ENV_DATA_DIR` | `OCTOG_DATA_DIR` |
| `ENV_ENGINE_*` | `OCTOG_ENGINE_CHAT`、`OCTOG_ENGINE_TASK`、`OCTOG_ENGINE_FALLBACK_CHAT`、`OCTOG_ENGINE_FALLBACK_TASK` |
| `ENV_LLM_*` | `OCTOG_LLM_BASE_URL`、`OCTOG_LLM_MODEL`、`OCTOG_LLM_API_KEY_ENV`、`OCTOG_LLM_PROVIDER` |
| `ENV_LLM_TASK_*` | `OCTOG_LLM_TASK_BASE_URL`、`OCTOG_LLM_TASK_MODEL`、`OCTOG_LLM_TASK_API_KEY_ENV`、`OCTOG_LLM_TASK_PROVIDER` |
| `ENV_SERVICE_*` | `OCTOG_SERVICE_BIND`、`OCTOG_SERVICE_SHUTDOWN_TIMEOUT_MS` |
| `ENV_SIGNAL_SOURCES_FILE` | `OCTOG_SIGNAL_SOURCES_FILE` |
| Supervisor | `OCTOG_BOOT_ID`、`PATH`；Unix 另加 `HOME`（octog 的 `default_data_dir` 在 `OCTOG_DATA_DIR` 未设置时回退到 `HOME`）；Windows 另加 `USERPROFILE`、`APPDATA`、`LOCALAPPDATA`、`TEMP`、`TMP`（AGENTS.md 不变量 8）与 `SystemRoot`（Winsock 初始化需要，缺少时子进程无法绑定监听地址） |

- **API key 变量**：octog 不直接读固定的 key 变量，而是读 `OCTOG_LLM_API_KEY_ENV` /
  `OCTOG_LLM_TASK_API_KEY_ENV` 的值（一个变量**名**，如 `OPENAI_API_KEY`）再去读那个变量。
  Supervisor 在启动子进程前解析这两个名字，把被命名的变量**按名字**加入转发集合；被命名
  的变量名与其值都不进入诊断与日志（§9）。被命名的变量不在显式列表中时，`ConfigError`。
- **规则**：`child_env` 只能是显式的名字列表（没有值，值由 Supervisor 从自己的环境读取并
  转发，配置文件里**不写值**）；相对默认集合只能**删减**或追加被 `OCTOG_LLM_*API_KEY_ENV`
  命名的变量；以 `OCTOG_SUPERVISOR_` 开头的名字是 Supervisor 内部名字，**拒绝列表**，
  出现即 `ConfigError`。没有"`OCTOG_*` 前缀即可放行"的规则。
- **列表与源码同步**：Supervisor 不能依赖 octog，所以这份列表在 Supervisor 里是一份
  副本。P22-B 在 octog 增加一个测试：枚举 `bootstrap/config.rs` 的全部 `ENV_*` 常量
  与本表的变量名集合比较，新增常量而未更新 RFC 列表时失败；P22-C 在 Supervisor 侧用同一
  集合断言默认 `child_env` 等于它（测试 id `C-14 default_child_env_equals_config_env_constants`）。
  两份测试钉住同一个字面列表，任何一侧变化都会被另一侧的评审看到。

## 5. 稳定锚点

路径：`<data_dir>/supervisor/stable.json`，内容为规范化 JSON：

```json
{"commit":"<40-hex>","first_parent":"<40-hex>","recorded_at_millis":<integer>}
```

- **两个字段的含义**：`commit` 是被证明健康的稳定提交 S；`first_parent` 是"S 作为其第一父
  提交"的那个提交，即写锚点时受管检出的 `HEAD`。字段名沿用规格与 #222 v2 的叫法，它的检查
  方式是 `HEAD == anchor.first_parent`，而 `anchor.commit` 必须等于 `HEAD^`。
- **健康检查**：`anchor` 对运行中服务的探活只要求 HTTP 200 + 合法 JSON + `commit` 为 40 位
  十六进制 + `boot_id` 为 32 位十六进制（没有期望的 boot id 可比，见 §2）。
- **写入流程**（运维在切换到候选版本之前执行）：受管检出的 `HEAD` 已前进到候选提交 C
  （`C^ == S`），而正在运行的服务仍是健康的 S。`octog-supervisor anchor` 依次：
  1. 对正在运行的服务做一次第 2 节的弱健康探活（HTTP 200 + 合法 JSON + 40 位十六进制
     `commit` + 32 位十六进制 `boot_id`，不比较 `boot_id`），观测到的 `commit` 记为 S；
  2. 读受管检出的 `HEAD`，记为 C；要求 `C != S`（否则没有可回退的候选，拒绝写入）；
  3. 以 `git rev-parse HEAD^` 确认 `C^ == S`，不等 → 拒绝写入；
  4. 写入 `{commit: S, first_parent: C, recorded_at_millis}` 到临时文件，`sync_all` 后原子 rename。
  任何一步失败 → 不写文件，非零退出，诊断只含原因码与提交 id。
- Supervisor 的 `run` 永远不写锚点，也不"修复"非法锚点。
- 这样 E2（`HEAD == first_parent`）与 E3（`commit == HEAD^`）在同一份记录里互为印证：只有
  "受管检出停在当初记录的候选 C 上，而 C 的父提交正是被证明健康的 S"时才允许回退到 S。

## 6. 回退资格

进入评估的前提：分类为 `UnhealthyBootMismatch`，且本次运行尚未回退过。以下条件**全部**成立
才允许回退；任一不满足 → `Stop`，附原因码，不做任何 reset、clean 或 checkout：

| # | 条件 | 检查方式 | 失败原因码 |
|---|---|---|---|
| E0 | 观测到的 `commit` 不是 `unknown`（是 40 位十六进制）。期望提交总是 `git rev-parse HEAD` 或 `anchor.commit` 读出的 40 位十六进制值，不可能是 `unknown`；`unknown` 只能来自子进程的报告 | 内存中的 `observed` | `CommitUnknown` |
| E1 | 锚点文件存在且可解析，`commit` 与 `first_parent` 都是 40 位十六进制，`recorded_at_millis` 为整数 | 读取并解析 JSON | `AnchorMissing` / `AnchorMalformed` |
| E2 | 受管检出的 `HEAD` 等于 `anchor.first_parent`（当初记录的候选提交 C） | `git rev-parse HEAD` | `HeadNotAnchorParent`（含 `HEAD == anchor.commit` 的情况：已是稳定提交，无可回退） |
| E3 | `anchor.commit` 是 `HEAD` 的第一父提交 | `git rev-parse HEAD^` | `FirstParentMismatch` |
| E4 | 工作区洁净，且没有会被 reset 覆写的忽略文件 | `git status --porcelain --ignored --untracked-files=all` 的输出中，除路径为 `target/` 或位于其下的 `!!` 行外必须为空；其他任何 `!!` 行（忽略文件）→ `Stop`，不 reset。`reset --hard` 会覆写与目标提交同路径的忽略文件，所以忽略文件也受保护 | `WorktreeDirty` / `IgnoredFilesPresent` |
| E5 | 检出的规范化路径位于配置声明的受管根 `managed_root` 之下（逐段比较，先解析符号链接），**并且** `git rev-parse --show-toplevel` 的规范化结果等于配置的 `checkout`——Git 实际发现的仓库根就是检出本身，而不是 `managed_root` 之外的某个父仓库；`managed_root` 本身不是文件系统根或 home 目录在启动时已校验（§4b）。启动时校验失败 → `ConfigError`；reset 前复核失败 → `Stop` | `std::fs::canonicalize` 两边 + `git rev-parse --show-toplevel` | `OutsideManagedRoot` / `RepositoryRootOutsideManagedRoot` |
| E6 | 本次运行回退计数为 0 | 内存计数器 | `RollbackBudgetExhausted` |

E2 与 E3 共同保证回退只跨一个提交：当前运行的是稳定提交的直接子提交，回退目标就是它的
父提交。锚点 `commit` 不可达、检出不是仓库、Git 命令失败 → `Stop`（`GitFailure`），同样不 reset。

## 7. 回退执行

资格全部成立后，按固定顺序执行，每一步失败即 `Stop`：

1. 终止子进程整棵进程树（Windows `taskkill /T /F`；Unix 进程组）。有界时间内无法确认整棵树已终止
   → `Stop`（`RollbackFailed` / `ChildNotStopped`，退出码 21），不 reset、不重建、不重启；被回收的
   直接子进程不等于整棵树已终止（Unix 上忽略 `TERM` 的后代仍存活），必须对整组补 `KILL`。
2. **只在受管检出内**执行 `git reset --hard <anchor.commit>`（工作目录 = 受管检出，先再次
   通过 E5 校验路径与仓库根）。子进程停止后、reset 之前**立即**按 E4 重跑
   `git status --porcelain --ignored --untracked-files=all`（含忽略文件规则）；输出不满足
   E4 → `Stop`（`WorktreeDirty` / `IgnoredFilesPresent`），不 reset——E4 与这一次复核之间
   子进程可能写了文件。这次复核收窄但不能关闭窗口：**Supervisor 运行期间不支持并发编辑
   受管检出**，运维不得在 `run` 进行中修改它。**绝不**执行 `git clean`，**绝不**对受管
   检出以外的任何仓库执行 Git 写操作。
3. 恰好一次重建：在受管检出内以环境 `OCTOG_COMMIT=<anchor.commit>` 运行构建命令
   （`supervisor.rebuild_command`，默认 `cargo build --locked --release -p octog`），
   有超时（`rebuild_timeout_millis`，默认 1800000）。失败 → `Stop`。重建进程同样
   `env_clear()`，只放行与子进程相同的平台白名单（Windows `USERPROFILE` / `APPDATA` /
   `LOCALAPPDATA` / `TEMP` / `TMP`、`SystemRoot`；Unix `HOME`）加 `PATH`、`CARGO_HOME`、
   `RUSTUP_HOME` 与 `OCTOG_COMMIT`；**从不**转发 LLM key 变量或任何 `OCTOG_LLM_*`。
4. 恰好一次重启：以新的 `OCTOG_BOOT_ID` spawn，`expected commit = anchor.commit`，再走第 2 节
   探活。
5. 重启后 `Healthy` → 退出 0（诊断记录 `RolledBack`）；否则 → `Stop`，退出非零，**不再决策**。

**reset 会删掉什么**：`git reset --hard` 只还原受管检出里**已跟踪**文件的未提交修改；
E4 已保证工作区洁净（含未跟踪文件为空），因此正常情况下 reset 不删除任何东西。受管检出内
的未提交工作是 reset 唯一会抹掉的内容——这正是 E4 作为前置条件的原因。受管检出之外的
用户工作（其他仓库、其他 worktree、数据目录）Supervisor 不读也不写。

## 8. 预算与停止条件

| 计数 | 上限 | 超过时 |
|---|---|---|
| 回退（reset） | 1 / 每次运行 | 永不发生：第二次不决策 |
| 重建 | 1 / 每次运行 | 同上 |
| 重启 | 1 / 每次运行 | 同上 |
| 探活请求 | `ceil(deadline / interval)` | `UnhealthyTimeout` |

`Stop` 是终态：输出脱敏诊断、终止子进程树、以非零退出码结束。没有"再试一次"，没有后台
循环。需要再试时由人再次运行 Supervisor。

## 9. 诊断

诊断是一行 JSON（stdout）与同内容的 `tracing` 事件：

```json
{"verdict":"UnhealthyBootMismatch","rollback":"Stop","reason":"WorktreeDirty",
 "probe":{"requests":7,"duration_millis":30400},
 "expected":{"commit":"<40-hex>","boot_id":"<32-hex>"},
 "observed":{"commit":"<40-hex|unknown>","boot_id":"<32-hex|none>","http_status":200},
 "child":{"exit_code":null,"ran_millis":31000},"counters":{"rollback":0,"rebuild":0,"restart":0}}
```

允许出现的内容：分类、原因码、计数、时长、提交 id、boot identity、HTTP 状态码、退出码。
**禁止**出现：环境变量值、Token、Prompt、模型输出、绝对用户路径（受管根与数据目录以
`managed_root` / `data_dir` 这类键名引用，不输出值）、Git 的 stderr 原文、HTTP 响应体原文。
`ConfigError` 的诊断只含**键名**与原因码，从不含配置值。
脱敏是 `decision.rs` 里的纯函数 `sanitize(Diagnostics) -> Diagnostics`，有表驱动测试。

## 10. 与 TaskWatchdog 的分离

| | Process Supervisor（本 RFC） | TaskWatchdog（`runtime/watchdog.rs`） |
|---|---|---|
| 监督对象 | octog 服务进程 | 已持久化的 Task 行 |
| 触发 | 子进程退出 / 探活超时 / 取消 | 固定扫描间隔 + Task 超时 |
| 动作 | 分类、至多一次回退、`Stop` | 把 Task 从运行态迁到 `Failed` |
| 写数据库 | **从不** | 是（`task_events`、`outbox`，同一事务） |
| 重放副作用 | **从不** | 从不（`Unknown` 不重放） |
| 进程管理 | 启动/终止一个子进程树 | 无 |
| 替代部署平台 | **否** | 否 |

Supervisor 不依赖 octog，因此它在类型层面就无法接触 Task/Operation 事实。TaskWatchdog
继续只处理 Task 超时迁移；两者没有共享状态。

## 11. archcheck 隔离规则（P22-B 实现）

| 规则 | 检查内容 | 语料（放行 / 拒绝） |
|---|---|---|
| R1 依赖白名单 | `crates/octog-supervisor` 的 `[dependencies]` 只能是：`tokio`、`tokio-util`、`serde`、`serde_json`、`yaml_serde`、`thiserror`、`anyhow`、`tracing`、`reqwest`、`getrandom`（`std` 不计） | `v57_phase22_allowlist`（exit 0）、`v72_supervisor_yaml_serde_allowed`（exit 0） |
| R2 禁止业务依赖 | `crates/octog-supervisor` 不得依赖 `octog`、`sqlx`、`rmcp`、`agent-client-protocol`、`axum`、任何引擎/模型 SDK | `v58_supervisor_depends_on_core_denied`（exit 1） |
| R3 禁止反向依赖 | 除 `crates/octog-supervisor` 自身外，任何 `crates/` 产品 crate 不得依赖 `octog-supervisor` | `v59_core_depends_on_supervisor_denied`（exit 1） |
| R4 存储与 SDK | `crates/octog-supervisor` 不得依赖存储驱动或协议 SDK（与 R2 的 storage/SDK 子集对应） | `v60_supervisor_storage_dep_denied`（exit 1） |
| R5 相位 | 根 `Cargo.toml` 的 `phase = 22`；`PHASE_SCOPES` 新增 Phase 22 行，**累计清单与 Phase 21 完全相同** | `v55_phase21_allowlist` 继续钉住 Phase 21 行不被删除 |

- R1 的 `[dev-dependencies]` 允许：`serde_json`、`tempfile`、`tokio`（需要 `net` feature 起
  假子进程 HTTP 服务）。不需要 `axum`、`tower`、`http-body-util`：集成测试用
  `tokio::net::TcpListener` 手写最小 HTTP/1.1 响应即可。
- R2～R4 在 `tools/archcheck/src/lib.rs` 中按 crate 名匹配（新增产品 crate 不自动获得豁免）。
- 已知边界：「crate 名」指 `package.name` 与 manifest 中写下的依赖键（`package =` 重命名按它指向的包判定）。
  门禁不解析 `[workspace.dependencies]` 别名或 `path` crate，因此在 workspace 中重命名 Supervisor crate 本身的
  manifest 不在 R1～R4 的覆盖范围内；语料 `v59` 只钉住 `octog-supervisor` 这一拼写。
- `FIXTURES.md` 同步新增四行用例与四行负控；`EXPECTED_CASES` 更新为实际用例数。
- Core 的 `FORBIDDEN_CORE_PATHS` 已覆盖 `crates/octog-supervisor` 与 `v57_`～`v6` 语料前缀，无需改动。

**crate 内布局**：`tools/archcheck/src/lib.rs` 要求产品 crate 的每个 `src/<dir>/*.rs` 都是已
注册的层，二进制必须是 `src/main.rs`。因此：

```text
crates/octog-supervisor/
  src/main.rs              # 二进制 octog-supervisor：参数解析、装配、退出码
  src/lib.rs               # pub mod contracts; pub mod domain; pub mod adapters;
  src/domain/decision.rs   # 纯决策核心：探活预算、分类、资格 E0–E6、计数、脱敏
  src/domain/config.rs     # 配置文档解析（严格 YAML，§4b 实施期修订）
  src/adapters/process.rs  # spawn / env_clear / 进程树回收
  src/adapters/probe.rs    # reqwest 客户端，redirect::Policy::none()
  src/adapters/git.rs      # rev-parse / status / reset --hard，只以受管检出为工作目录
  src/contracts/mod.rs     # Port trait（ProcessRunner / Prober / GitCheckout）与配置类型
```

`domain` 是 archcheck 已注册的层，`decision.rs` 不做 I/O；不新增 `src/bin/`，不新增全局层。

## 12. 可追溯性（规格 §17.22）

测试 id 前缀：`C-` = `decision.rs` 单元测试（P22-C），`D-` = 用假子进程的集成测试（P22-D），
`E-` = `#[ignore]` 端到端（P22-D）。

| §17.22 条目 | RFC 章节 | 测试 id | 负控语料 |
|---|---|---|---|
| 旧进程返回 200 但 boot identity 不匹配时不得判健康 | §1、§2、§4、§6 | `C-01 classify_rejects_200_with_foreign_boot_id`、`C-02 classify_rejects_200_with_commit_mismatch`（三例：期望提交为 `unknown`、观测提交为 `unknown`、短 SHA → `unknown`；并断言 E0 `CommitUnknown` 不回退）、`D-01 old_process_answering_after_spawn_is_boot_mismatch_not_healthy` | — |
| 端口占用、租约冲突与配置错误不得触发回退 | §4、§4a、§4b、§8 | `C-03 port_occupied_lease_conflict_config_error_never_rollback`（含退出码 4；同时断言 `SpawnFailure`、`Exited(_)`、`RedirectRejected`、`UnhealthyTimeout`、`Cancelled`）、`C-13 config_rejects_unknown_key_and_unsafe_managed_root`（含 `OCTOG_SUPERVISOR_*` 拒绝列表与被命名 key 变量不在列表）、`C-14 default_child_env_equals_config_env_constants`（octog 侧的对应测试由 P22-B 添加）、`D-02 occupied_port_stops_without_reset`（spawn 前预检发现外来 `boot_id`）、`D-03 child_exit_code_4_is_port_occupied_without_reset`、`D-09 rebuild_env_forwards_toolchain_but_never_llm_keys` | — |
| stable marker 缺失/非法、工作区非洁净、当前提交已等于 stable、第一父提交不匹配时拒绝回退 | §5、§6 | `C-04 rollback_refused_on_missing_or_malformed_anchor`、`C-05 rollback_refused_on_dirty_worktree`、`C-15 rollback_refused_on_ignored_files_other_than_target`、`C-06 rollback_refused_when_head_equals_stable`、`C-07 rollback_refused_on_first_parent_mismatch`、`C-08 rollback_refused_outside_managed_root`、`C-16 rollback_refused_when_repository_root_is_not_the_checkout`（每条同时断言：无 reset 调用、计数为 0）、`D-10 ignored_files_other_than_target_stop_without_reset`、`D-11 repository_root_outside_managed_root_is_refused_without_reset` | — |
| 满足全部条件时最多回退一次；回退后仍不健康必须停止，不能形成循环 | §7、§8 | `C-09 second_rollback_is_never_decided`、`C-10 second_rebuild_or_restart_is_never_decided`、`D-04 eligible_run_resets_rebuilds_restarts_once_then_stops`（含 reset 前的洁净度复核）、`D-05 healthy_after_rollback_exits_zero`、`D-07 anchor_requires_valid_identity_but_no_expected_boot_id`、`E-01 real_checkout_end_to_end` | — |
| Supervisor 取消、子进程退出、超时与诊断输出有界且不泄露敏感环境 | §2、§8、§9 | `C-11 diagnostics_carry_no_env_values_tokens_or_absolute_paths`（含 `ConfigError` 只有键名）、`C-12 probe_request_budget_is_bounded`、`D-06 cancel_kills_child_tree_within_bound`、`D-08 child_exit_before_deadline_is_classified_within_bound` | — |
| archcheck 负控证明 Supervisor 不能依赖业务层或被 Core 修改 | §11 | `cargo test -p octog-archcheck`（语料逐字节比较）；Core 侧沿用 Phase 21 的 `core_rejects_supervisor_paths_even_if_configured` | `v57_phase22_allowlist`、`v58_supervisor_depends_on_core_denied`、`v59_core_depends_on_supervisor_denied`、`v60_supervisor_storage_dep_denied` |

隔离规则到语料的逐条对应：

| 规则 | 放行语料 | 拒绝语料 |
|---|---|---|
| R1 依赖白名单 | `v57_phase22_allowlist`、`v72_supervisor_yaml_serde_allowed` | `v60_supervisor_storage_dep_denied`（白名单外的 `sqlx`）、`v73_supervisor_unlisted_dep_denied`（白名单外的 `toml`） |
| R2 禁止依赖业务包 `octog` | `v57_phase22_allowlist` | `v58_supervisor_depends_on_core_denied` |
| R3 禁止反向依赖 | `v57_phase22_allowlist` | `v59_core_depends_on_supervisor_denied` |
| R4 禁止存储/SDK | `v57_phase22_allowlist` | `v60_supervisor_storage_dep_denied` |
| R5 Phase 22 行 = Phase 21 累计清单 | `v57_phase22_allowlist` | `v55_phase21_allowlist` / `v56_phase21_denied` 不变 |

# Drawbacks

- `UnhealthyBootMismatch` 是唯一可回退分类，意味着"新版本根本起不来"（`Exited`、超时）不会
  自动回退。这是刻意的：没有身份就无法证明端口后面是谁，自动回退可能回退一个与故障无关
  的提交。
- `git reset --hard` 本质上会丢弃受管检出内的未提交工作；E4 把它变成前置条件而不是事后补救，
  代价是脏工作区永远要求人工介入。
- 锚点必须由人显式写入；忘记写锚点的部署不会自动回退，只会在 `AnchorMissing` 处停止。
- `run` 假定被 spawn 的二进制来自受管检出的 `HEAD`；检出前进而没有重建会落成一次回退，
  这是保守的预期结果（§2）。
- 退出码 2/3/4 是 octog 新的对外契约，调用方若依赖"非 0 即失败"不受影响，但若有人把
  退出码 2/3/4 当作其他含义，需要迁移。

# Rationale and alternatives

- **boot identity 放在 `/healthz` vs 单独端口/Unix socket**：复用 `/healthz` 不新增监听面，
  且 Supervisor 只需一个 HTTP 客户端；单独 socket 在 Windows 上需要不安全的命名管道或
  额外配置。
- **Supervisor 生成 `OCTOG_BOOT_ID` 并传给子进程 vs 子进程自报 id**：若子进程自报，Supervisor
  无法区分"新进程的 id"与"旧进程的 id"；由 Supervisor 分配后期望值在 spawn 前就已知。
- **退出码 vs 解析 stderr**：stderr 含日志与绝对路径，解析它既脆弱又违反 §9 的脱敏要求。
- **回退到锚点 `commit` vs 回退到 `HEAD^`**：锚点记录的是经人证明健康的提交；`HEAD^` 只是
  拓扑关系。E2/E3 同时检查两者，锚点提供语义，`HEAD^` 提供可验证性。
- **Supervisor 作为守护进程 vs 一次有界运行**：守护进程会与部署平台的进程管理器竞争，且
  天然带重启循环；一次有界运行把循环的可能性从结构上去掉。
- **允许超时触发回退**：被否决，见 Drawbacks 第一条。

# Prior art

- 规格 §2.1（组件分离）、§14（不可变监督边界）、§16 Phase 22、§17.22。
- RFC 0268 §4 的 Core 路径策略：`FORBIDDEN_CORE_PATHS` 已把 Supervisor 路径列为永久禁止。
- AGENTS.md 不变量 8（`env_clear()` + 白名单环境变量、整棵进程树回收）与 §10（`CancellationToken`）。

# Security considerations

- **环境隔离**：子进程 `env_clear()`，只转发 §4b 的默认 `child_env` 名单（octog 实际读取的
  变量、平台必需变量、`OCTOG_BOOT_ID`）；重建进程只加工具链变量与 `OCTOG_COMMIT`（§7）。
  Supervisor 自己的配置（含受管根、数据目录）不传给子进程，`OCTOG_SUPERVISOR_*` 永不转发。
- **重定向**：`redirect::Policy::none()`；3xx 即拒绝，防止探活被引向任意地址。
- **路径边界**：E5 对受管根与检出都做 `canonicalize` 后逐段比较；符号链接指向受管根之外 →
  `OutsideManagedRoot`。Git 写操作只以受管检出为工作目录。
- **不可变监督**：Core 不能修改 `crates/octog-supervisor` 或 `v57_`～`v60` 语料；Supervisor 不依赖
  octog，因此 Runtime 配置无法改写它的策略。
- **日志与诊断**：§9 的禁止列表；Git stderr、HTTP 响应体、环境变量值不进入诊断。
- **锚点写入**：只在服务被证明健康后、由运维显式执行；写入用临时文件 + 原子 rename。

# Migration

无。`crates/octog-supervisor` 是新组件；`/healthz` 从纯文本 `ok` 变为 JSON 是对现有探针的
破坏性变化，由 P22-B 在 `docs/DEPLOYMENT.md` 与 `README*.md` 中说明。退出码 2/3 同理。

# Deviations from #222 v2

预期为无。核对结果：

- #222 v2 固定的十条设计边界全部出现在 §1～§11，语义一致。
- 两处**补充说明**（非偏离）：`UnhealthyTimeout` 不触发回退（#222 v2 未把它列入可回退分类，
  本 RFC 明确为"否"）；退出码 2/3 契约（#222 v2 要求区分租约冲突与配置错误，但未指定机制）。
- 未发现无法实现的边界。

# Unresolved questions

- （已关闭）`reqwest 0.12` 的 `redirect::Policy` 在 `default-features = false` 下可用：
  `pub mod redirect` 没有 feature 门控（核对 `reqwest-0.12.28/src/lib.rs`，2026-12-20）。
- 写锚点意味着在同一受管检出里重建候选 C，而此时 S 仍在运行；Windows 上运行中的
  `octog.exe` 被锁定，重建必须输出到不同的目录，或先停止 S。由 #280 在
  `docs/DEPLOYMENT.md` 中固定其中一种做法。
- 数据目录租约的获取机制（文件锁、SQLite 锁或操作系统原语）由 P22-B 决定；本 RFC 只固定
  退出码 3。
- 重建命令默认值在 Windows 上的可执行文件解析（`cargo.exe` vs `cargo.cmd`）由 P22-D 处理。
- 回退后的旧二进制是否保留（以便人工前滚）留给 `docs/DEPLOYMENT.md`。

# Future possibilities

- 多个历史锚点（回退到更早的稳定提交）需要新的资格规则与锚点格式，不在 Phase 22。
- 把探活结果暴露给部署平台的健康检查端点。

# Amendments

- 2026-12-20：初版（P22-A，#277）。
- 2026-12-20：评审修订（PR #281）：退出码 4、`BootMismatch` 限定为 spawn 之后、`[supervisor]`
  配置表、`unknown` 提交的 E0、`anchor` 健康定义、`src/domain` / `src/adapters` 布局、reset 前
  洁净度复核、`ConfigError` 诊断与若干说明。
- 2026-12-20：评审修订二（PR #281）：默认 `child_env` 改为 octog `ENV_*` 常量的精确
  集合、按名字转发被 `OCTOG_LLM_*API_KEY_ENV` 命名的 key 变量、`OCTOG_SUPERVISOR_*` 拒绝
  列表、列表与源码同步的两个测试；`anchor` 步骤 1 改用弱健康定义；重建进程环境；E0 只针对
  观测提交。
- 2026-12-20：评审修订三（PR #281，CodeRabbit 与独立评审）：E4 覆盖忽略文件（`target/`
  之外一律 `IgnoredFilesPresent`）、E5 校验 `git rev-parse --show-toplevel` 等于检出、reset 前
  复核 E4 并声明运行期间不支持并发编辑、`unknown` 提交在 §4 行内明示 `CommitUnknown` 停止、
  Unix 平台白名单补 `HOME`。
- 2026-12-20：P22-D 修订（#280）：Windows 默认 `child_env` 补 `SystemRoot`。实现时核实：
  `env_clear()` 之后没有 `SystemRoot`，Winsock 无法初始化，子进程绑定监听地址失败并以 4 退出，
  真实子进程永远到不了探活。重建进程的 Windows 白名单原本已含 `SystemRoot`。
- 2026-12-20：P22-D 评审修订（#284）：§7 第 1 步补原因码 `ChildNotStopped`：子进程树在有界时间内
  无法终止时 `Stop`（退出码 21），不得继续 reset。实现时同时修正：取消（Ctrl-C）在终止子进程之后、
  reset 之前再次检查，重建等待可取消并终止构建进程树，`UnhealthyAfterRollback` 一律退出码 23。
- 2026-12-26（#75）：crate 与路径名统一为根包 `octog`（RFC 0291）；Motivation 中的“代码事实”列表
  改为标注 `main@2b4be09` 当时的状态，并对 P22-B 已取代的两条就地标注。
