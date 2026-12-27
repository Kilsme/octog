# octog 部署与回滚

简体中文 | [English](DEPLOYMENT.md)

本文描述 Phase 7 的本地部署准备与 Phase 18～20 的主服务路由装配状态。它不是云厂商生产部署手册；
未在本机验证的目标一律记为 `NOT_RUN`，不得宣称生产可用。

## 发布工件

1. 固定提交与平台：

   ```powershell
   git rev-parse HEAD
   rustc --version
   ```

2. 在仓库根目录构建发行版二进制：

   ```powershell
   cargo build --locked --release
   ```

3. 记录输出：
   - `target/release/octog.exe`（Windows）
   - `target/release/octog-archcheck.exe`（Windows）
   - `target/release/octog-supervisor.exe`（Windows，Phase 22；见下文「进程 Supervisor」）
   - Linux/macOS 对应文件没有 `.exe` 后缀。
4. 工件必须与以下三处一致：
   - `Cargo.toml` 的 `version`；
   - `git rev-parse HEAD` 输出的提交号；
   - `config/octog.example.env` 声明的配置入口。

## 启动

```powershell
$env:OCTOG_DATA_DIR = "D:\octog\data"
$env:OCTOG_SERVICE_BIND = "127.0.0.1:8080"
$env:OCTOG_SERVICE_SHUTDOWN_TIMEOUT_MS = "10000"
.\target\release\octog.exe
```

默认只绑定 `127.0.0.1`。不要把服务暴露到公网；仓库尚未交付 TLS、认证或反向代理配置。
`GET /metrics` 已按同一边界交付：部署默认应将其限制在可信监控网络，或通过反向代理实施访问控制；
不得将未受保护的指标端点直接暴露于公网。即使指标快照经过 DLP 脱敏，指标名称、标签与运行状态仍可能泄露系统信息。

## 主服务路由（Phase 18～20 装配）

主服务只有 `bootstrap::build_persistent` 一个装配入口；下表的状态以该入口实际合并的路由为准，
不以库级测试为准。四种状态的含义：**contract** 规格已定义；**library** 代码已实现并有库级测试；
**wired** 已从 `build_persistent` 构建的主 Router 可达；**real integration** 已用真实外部系统验证。

| 能力 | 路由 | contract | library | wired | real integration |
| --- | --- | --- | --- | --- | --- |
| 存活 / 就绪 | `GET /healthz`、`GET /readyz` | 是 | 是 | 是 | 本地进程 `NOT_RUN` |
| Task API 与 Schema | `/api/tasks`、`/api/schema/tasks` | 是 | 是 | 是 | 本地进程 `NOT_RUN` |
| 运行状态快照 | `GET /api/status` | 是 | 是 | 是 | 本地进程 `NOT_RUN` |
| Prometheus 指标 | `GET /metrics`（与 `/api/status` 同一快照；无 authenticator） | 是（Phase 7 库级导出） | 是 | 是 | 本地进程 `NOT_RUN` |
| Task Watchdog SSE | `GET /api/watchdog/events` | 是 | 是 | 是 | 本地进程 `NOT_RUN` |
| Phase 20 Inbox | `GET /api/inbox`、`POST /api/inbox/{intent_id}/close`、`POST /api/inbox/{intent_id}/ignore` | 是 | 是 | 是 | 本地进程 / 真实通知通道 `NOT_RUN` |
| 操作核验 | `POST /api/operations/{operation_id}/review` | 是 | 是 | 是（默认 401） | 外部认证 `NOT_RUN` |
| trusted-host status / outcome | `/api/trusted-host/retention-orchestration/...` | 是 | 是 | 是（fail-closed） | `NOT_RUN` |
| trusted-host 审计 | `GET /api/trusted-host/retention-orchestration/audit` | 是 | 是 | 是（fail-closed） | `NOT_RUN` |
| trusted-host Schema | `GET /api/schema/trusted-host/retention-orchestration` | 是 | 是 | 是 | 本地进程 `NOT_RUN` |
| 真实认证 / 授权提供方 | — | 否 | 否 | 否 | `NOT_RUN` |
| TLS 终止、反向代理、公网暴露 | — | 否 | 否 | 否 | `NOT_RUN` |
| Docker Sandbox | — | 是（RFC 0268） | 是 | 否（仅装配：`evolution` 已配置时 Composition 为 `ToolValidator` 装配，经 `Composition::evolution_tool()` 访问；无 HTTP 入口、无调用方） | 真实 Docker 集成 `NOT_RUN` |
| 受控能力进化 Skill / Core | — | 是（RFC 0268） | 是 | 否（仅装配：`evolution` 已配置时 Composition 为 `SkillPipeline` 与 `CorePipeline` 装配，经 `Composition::evolution_skill()` / `evolution_core()` 访问，计数器经 `Composition::evolution_metrics()`；无 HTTP 入口、无调用方。Core 的源码检出取自编译本二进制的 workspace：启用 `evolution` 时，运行环境必须能访问构建时 workspace 上存在 `.git` 目录、且 Git 自身识别为仓库根（`git rev-parse` 的 toplevel 与 `.git` 一致）的主检出；链接工作树与空 `.git` 目录被拒绝，仅移动二进制不会导致启动失败；预检不通过时返回不含绝对路径的配置错误；该预检在打开账本与启动对账之前执行，配置错误不会清理任何审批；可配置的源码检出键需要修订 RFC 0268。Core 的 cargo 门禁以服务账号自身的权限运行，不是受限身份；`evolution.core` allowed_paths 只约束提交内容；Windows 上门禁正常退出后残留的孙进程无法检测（RFC 0268 未决问题）。以 `NeedsHumanCheck` 结束的请求以及含 `target/` 之外被忽略文件的 Worktree 永不由保留期清理，须由运维检查后手动 `git worktree remove`） | 真实 cargo 门禁 `NOT_RUN`（测试使用假 `GateRunner`；`core_real_cargo_gates_pass_on_the_repository` 默认 `#[ignore]`）；真实 Docker 同上 `NOT_RUN` |

需要如实说明的边界：

- **操作核验**要求通过 `build_persistent_with_review_host` 注入可信宿主策略。上线前验证默认拒绝。
  独立二进制不提供登录、会话或 CSRF 保护。回退时撤销策略即可停止新的 HTTP 核验，保留已提交的审计记录。
- **自动核验**默认停用。可信宿主须通过 `ToolGovernance::with_verifier` 注册只读核验器，并通过
  `with_verifier_binding` 绑定精确工具名。仅有本地幂等键不允许外查。运行 `ServiceLifecycle::serve`
  启动这一轮核验。每轮最多 32 笔、最多 4 个并发，每笔限时 2 秒，整轮限时 10 秒。移除绑定即可阻止
  后续启动时外查，单独撤销 HTTP 授权不会移除绑定。当前只验证了脚本核验器。
- **保留编排路由默认拒绝**，主服务没有认证器，装配时授权状态固定为 `Unauthorized`。
  这些路由可达（不是 404），但每个受保护请求都返回统一的 `401 {"error":"unauthorized"}`，并且在
  解析请求体、查询参数或访问仓库之前拒绝。要让宿主真正使用这些路由，必须先交付一个把认证结果映射为
  `TrustedHostAuthorizationExtractor::Authorized` 的装配，那是后续任务，不是现状。
- **SSE**：Watchdog 每次按状态机把 Task 迁移为 `Failed` 后，向所有已连接的订阅者广播
  `task_timeout` 事件，载荷只有 Task id。优雅停机时流会被服务主动结束，不会被空闲连接拖住。
  事件流对慢消费者是尽力而为：每个订阅者有有界缓冲，落后的订阅者会跳过错过的事件（不重排、不回放），
  需要精确状态的客户端应通过 Task API 重新同步。
- **运行状态快照**：只包含 Task 状态计数、队列、Engine 标识、脱敏后的资源键与最近错误；不含 Prompt、
  模型输出、凭据或路径。快照失败返回不带原因的 503。
  其中 Background Track 的队列状态尚未接入生产装配，`queue` 块里的容量是配置常量、计数恒为 0，属于占位；
  Task 状态计数、资源与最近错误来自真实持久化状态。
- **Phase 20 Inbox**：主 Router 已装配查询、关闭与忽略路由；默认没有外部通知通道，真实通道投递
  不属于 Phase 20 验收范围。服务仍没有认证或 TLS，只能按本文的 loopback 边界运行。
- 表中的“本地进程 `NOT_RUN`”指：路由可达性、SSE 真实回环监听与优雅停机由 Composition 级测试
  （`phase18_service_router_composition`，Linux 回环）证明，但本文没有以发行版二进制做过人工启动验证。
  该测试在回环 TCP 不可用的宿主上（例如被本机网络驱动拦截的 Windows 环境）会在 A-05 用例超时失败，
  这是环境限制，不是路由行为差异。

## 健康检查

```powershell
Invoke-RestMethod http://127.0.0.1:8080/healthz
Invoke-RestMethod http://127.0.0.1:8080/readyz
```

`/healthz` 只证明进程仍能执行路由，并报告进程身份：自 Phase 22-B（RFC 0269 §1）起返回
`200` JSON `{"status":"ok","version":"<VERSION>","commit":"<40 位十六进制|unknown>","boot_id":"<32 位十六进制>"}`，
不再是纯文本 `ok`——只按文本 `ok` 判断的旧探针需要迁移。`commit` 来自编译期 `OCTOG_COMMIT`，
未提供或不是 40 位小写十六进制时为 `unknown`；`boot_id` 每次启动随机生成（Supervisor 通过
`OCTOG_BOOT_ID` 指定时采用该值），用于区分「本次启动的进程」与「同端口上的旧进程」。
`/readyz` 通过最多读取一条任务来检查存储可用性。返回 503 时不要转发流量。

启动失败时的退出码是 Supervisor 的契约（RFC 0269 §4a），脚本应按退出码而不是 stderr 判断：

| 退出码 | 含义 | 处理 |
| --- | --- | --- |
| 0 | 正常退出（含优雅停机） | — |
| 1 | 其他未分类错误 | 看 stderr 的 `Error:` 行 |
| 2 | 配置加载或校验失败 | 修正环境变量 |
| 3 | 数据目录被另一个运行中的 octog 实例持有（`<data_dir>/octog.lock` 记录的 pid 仍存活） | 停止另一个实例，或确认它不是 octog 后删除 lease 文件 |
| 4 | 监听地址已被占用 | 释放端口 |

lease 文件 `<data_dir>/octog.lock` 在成功启动时写入（`pid` / `boot_id` / `acquired_at_millis`），
正常退出时删除（删除前会重新读取，只删除仍记录本进程 pid 的文件）；进程被强杀后会残留，
下一次启动发现其中的 pid 已不存在时，先把该文件原子地改名接管（并发的两个启动只有一个能接管成功），
再用临时文件 + 硬链接原子发布新记录，不会误判为冲突。无法解析的新记录、以及 liveness 查询失败
（Windows 上 `tasklist` 无法运行或非零退出）都按冲突处理；只有无法解析且已超过陈旧窗口、又证明不了
存活 pid 的记录才会被接管。数据目录所在文件系统必须支持硬链接（FAT/exFAT 不支持），否则启动以退出码 1 拒绝发布。
它是尽力而为的互斥，不是锁：pid 被复用时会保守地拒绝启动。

## 进程 Supervisor（Phase 22，RFC 0269）

`octog-supervisor` 是一次**有界**的运行，不是守护进程：它启动 octog 服务进程，用有界探活证明
「端口后面是本次启动、预期提交的进程」，只在新版本身份不匹配且全部安全条件可证明时执行
**至多一次**回退，然后退出。进程的长期托管仍由部署平台（systemd、容器编排等）负责；
子进程在 Supervisor 判定健康后继续运行，Supervisor 以 0 退出。

### 运行

```powershell
# Supervisor 与子进程共用数据目录；锚点在 <data_dir>\supervisor\stable.json
$env:OCTOG_DATA_DIR = "D:\octog\data"
# 1. 先构建 Supervisor。
cargo build --locked --release -p octog-supervisor
# 2. 在受管检出里、带 OCTOG_COMMIT 构建子进程：子进程以 env_clear() 启动，Supervisor 只注入
#    OCTOG_BOOT_ID，不会转发 OCTOG_COMMIT；没有它子进程的 commit 是 unknown，永远过不了预期提交检查。
git -C D:\octog\src rev-parse HEAD                   # 候选 C（完整 40 位）
$env:OCTOG_COMMIT = "<C>"
#    候选版构建到独立 target 目录：稳定版若正从 D:\octog\src\target\release\octog.exe 运行，
#    同一目录的构建会因 exe 被锁定而失败（见下文 Windows 说明）。目录按候选提交命名：上一次成功
#    的 run 之后稳定版就运行在它自己的候选目录里，复用同一目录会再次撞上被锁定的 exe。
$candidate = "D:\octog\target-" + $env:OCTOG_COMMIT.Substring(0, 12)
cargo build --locked --release --manifest-path D:\octog\src\Cargo.toml --target-dir $candidate -p octog
$env:OCTOG_SERVICE_BIND = "127.0.0.1:8080"           # 必须等于 supervisor.conf 的 bind
# 3. 启动一次有界运行；child_command 指向上一步产出的二进制。
.\target\release\octog-supervisor.exe run --config .\supervisor.conf
```

`supervisor.conf` 是一份严格 YAML 文档（RFC 0269 §4b），未知键、缺失必填键、重复键、类型不符都在
spawn 之前以退出码 2 结束，诊断只含键名或段落名。支持 YAML `#` 注释，不提供 TOML 兼容层。
Windows 路径与命令行请用单引号：双引号 YAML 字符串会解释反斜杠转义。

```yaml
supervisor:
  # 受管根；不得是文件系统根或 home 目录
  managed_root: 'D:\octog'
  # 受管 Git 检出，必须正好是仓库根
  checkout: 'D:\octog\src'
  # 程序 + 参数，按空白切分（路径不得含空格）；指向带 OCTOG_COMMIT 构建的二进制
  child_command: 'D:\octog\target-<C 前 12 位>\release\octog.exe'
  # 必须等于转发给子进程的 OCTOG_SERVICE_BIND（若转发）；不等则退出码 2
  bind: '127.0.0.1:8080'
  # 默认值；在受管检出内以 OCTOG_COMMIT=<anchor.commit> 运行一次
  rebuild_command: 'cargo build --locked --release --target-dir D:\octog\target-<C 前 12 位> -p octog'
  rebuild_timeout_millis: 1800000
  # 默认 = RFC §4b 全表（含 OCTOG_DATA_DIR、OCTOG_SERVICE_BIND、OCTOG_BOOT_ID、PATH 等）。
  # 只有在 Supervisor 环境里设置了这些变量时才列出它们：选择器与它命名的 key 变量必须成对转发，
  # 模型提供方设置（OCTOG_LLM_BASE_URL / OCTOG_LLM_MODEL）同样只有列出来才会到达子进程——
  # 漏掉它们子进程不会注册任何模型引擎。
  child_env: 'OCTOG_DATA_DIR OCTOG_SERVICE_BIND OCTOG_BOOT_ID PATH OCTOG_LLM_API_KEY_ENV OPENAI_API_KEY OCTOG_LLM_BASE_URL OCTOG_LLM_MODEL'
  probe:
    deadline_millis: 60000
    interval_millis: 500
    request_timeout_millis: 2000
```

- 子进程以 `env_clear()` 启动，只收到 `child_env` 列出的变量（值取自 Supervisor 自己的环境）与
  `OCTOG_BOOT_ID`；被 `OCTOG_LLM_API_KEY_ENV` / `OCTOG_LLM_TASK_API_KEY_ENV` 命名的变量必须显式列入
  `child_env`。`OCTOG_SUPERVISOR_*` 永不转发。Windows 默认表额外含 `SystemRoot`（Winsock 需要，见 RFC 修订）。
- 在 Windows 上，请为 Supervisor 保留 `SystemRoot`。它启动的 `taskkill /T /F` 只从 Supervisor
  继承 `PATH` 和 `SystemRoot`，与 `child_env` 的配置无关。缺少 `SystemRoot` 时，辅助进程可能无法
  加载系统模块，导致子进程继续运行。若无法确认进程已终止，回退会在 reset 之前停止，
  原因为 `ChildNotStopped`（退出码 21）。
- 启动预检：检出必须位于受管根之下且 `git rev-parse --show-toplevel` 等于检出，否则退出码 2；
  `bind` 不等于转发给子进程的 `OCTOG_SERVICE_BIND` 时同样退出码 2（RFC 0269 §4b）。
  `run` 进行中**不支持并发编辑受管检出**。
- 子进程只在本进程的 stdout / stderr 是终端时继承它们；被重定向（管道、文件、systemd socket）时子进程的
  stdout / stderr 被丢弃。原因：健康的子进程会在 Supervisor 退出后继续运行，继承的管道会让调用方
  （`cargo test`、CI）一直等不到 EOF。需要子进程日志时请在终端里运行，或由进程管理器直接托管 octog。
- Windows 上 `child_command` / `rebuild_command` 的程序按可执行文件解析（`cargo` → `cargo.exe`），
  `.cmd` / `.bat` 包装器不会被解析；需要时写完整路径。
- Ctrl+C 取消：Supervisor 在有界时间内终止子进程整棵进程树（Windows `taskkill /T /F`，Unix 进程组），
  不做任何回退决策，以 10 退出。取消在终止子进程期间、重建期间同样生效：reset 之前再次检查，重建进程树
  被终止，不再重启。终止是**有界、尽力**的：若 `kill_tree` 超时，Supervisor 记录错误后仍以 10 退出，
  但不能保证整棵树已消失——重试前请先确认没有残留的 octog / cargo 进程。

### 写稳定锚点

锚点只由运维在**候选版本已检出、稳定版本仍在运行**时写入，Supervisor 永远不写也不修复它：

```powershell
git -C D:\octog\src rev-parse HEAD          # 候选 C
octog-supervisor.exe anchor --config .\supervisor.conf
```

`anchor` 对运行中的服务做一次弱健康探活（`200` + 合法 JSON + 40 位十六进制 `commit` + 32 位十六进制
`boot_id`，不比较 `boot_id`），观测到的提交记为 S；要求 `HEAD`（C）≠ S 且 `C^ == S`，然后把
`{"commit": S, "first_parent": C, "recorded_at_millis"}` 以临时文件 + `sync_all` + 原子 rename 写入
`<data_dir>/supervisor/stable.json`。任何一步失败都不写文件并以非零退出：

| 退出码 | 含义 |
| --- | --- |
| 30 | 服务未报告有效身份（非 200、非法 JSON、`commit` 为 `unknown`、重定向、无应答） |
| 31 | `HEAD` 已经是服务报告的提交：没有可回退的候选 |
| 32 | `HEAD^` 不是服务报告的提交（或 `HEAD` 没有父提交） |
| 33 | Git 命令失败 |
| 34 | 锚点文件写入失败 |

### 回退执行与停止原因

只有分类为 `UnhealthyBootMismatch`（spawn 之后收到 `200` 合法 JSON，但 `boot_id` 或 `commit` 不是本次期望）
才会评估回退资格 E0–E6：观测提交不是 `unknown`、锚点存在且合法、`HEAD == anchor.first_parent`、
`HEAD^ == anchor.commit`、工作区洁净（忽略文件只允许 `target/` 之下）、检出在受管根下且是仓库根、本次运行
尚未回退。全部成立才执行：终止子进程树 → 立即复核 E4/E5 → `git reset --hard <anchor.commit>`（唯一的写操作，
绝不 `clean`、绝不触碰其他仓库）→ 恰好一次重建（环境只含 `PATH` / `CARGO_HOME` / `RUSTUP_HOME` / 平台变量 /
`OCTOG_COMMIT=<anchor.commit>`，从不转发 LLM key）→ 以新的 `OCTOG_BOOT_ID` 重启一次 → 再探活。
重启后健康则退出 0；否则停止，不再决策。每次运行至多一次回退、一次重建、一次重启。

诊断是 stdout 上的一行 JSON（RFC 0269 §9），只含分类、原因码、计数、时长、提交 id、boot identity、HTTP 状态码、
退出码与配置键名；不含环境变量值、Token、Prompt、模型输出、绝对路径、Git stderr 或响应体原文。

| 退出码 | 分类 / 原因 | 处理 |
| --- | --- | --- |
| 0 | `Healthy`（首次启动或回退后重启健康） | — |
| 1 | Supervisor 自身基础设施失败（无法构建 runtime / HTTP 客户端） | 看 stderr |
| 2 | Supervisor 配置非法、文件不可读、预检失败、缺少 `OCTOG_DATA_DIR` | 修正配置，诊断里是键名 |
| 10 | `Cancelled` | 操作员 Ctrl+C；子进程树已终止，无回退决策 |
| 11 | `PortOccupied`：子进程退出码 4，或 spawn 前端口已被外来进程应答 | 释放端口或停止旧实例 |
| 12 | `LeaseConflict`：子进程退出码 3 | 数据目录被另一个实例持有 |
| 13 | `ConfigError`：子进程退出码 2 | 修正子进程的环境变量 |
| 14 | `SpawnFailure` | 检查 `child_command` 的程序与路径 |
| 15 | `Exited(_)`：子进程以其他退出码结束 | 看 `child.exit_code` |
| 16 | `RedirectRejected`：探活收到 `3xx` | 端口后面的进程不是 octog |
| 17 | `UnhealthyTimeout`：截止时间内没有健康应答，子进程已终止 | 启动慢、迁移中或卡死；不回退 |
| 20 | `NotEligible(<E0–E6 原因>)`：身份不匹配但回退被拒绝 | 诊断的 `reason`：`CommitUnknown` / `AnchorMissing` / `AnchorMalformed` / `HeadNotAnchorParent` / `FirstParentMismatch` / `WorktreeDirty` / `IgnoredFilesPresent` / `OutsideManagedRoot` / `RepositoryRootOutsideManagedRoot` / `GitFailure` / `RollbackBudgetExhausted`（重启后仍不匹配） |
| 21 | `RollbackFailed(<原因>)`：`ChildNotStopped`（子进程树在有界时间内无法终止）、子进程停止后复核 E4/E5 失败，或 `reset --hard` 失败 | 检出未改动；人工检查工作区与残留进程 |
| 22 | `RebuildFailed`：唯一一次重建失败或超时 | 检出已 reset 到稳定提交，二进制仍是旧的；人工重建 |
| 23 | `UnhealthyAfterRollback(<分类>)`：重启后的子进程超时 / 重定向 / 其他 | 已回退一次，不再尝试；人工介入 |
| 24 | `UnprovableExpectedIdentity`：`HEAD` 读不出 40 位提交 id | 检出不是 Git 仓库 |
| 25 | `ProtocolViolation` | 不可达的防御分支；请开 Issue |

端口占用、租约冲突、配置错误、spawn 失败、子进程退出、重定向、超时与取消**永远**不触发回退。

### Windows 锁定二进制与重建输出目录

写锚点意味着在同一受管检出里重建候选 C，而稳定版本 S 仍在运行。Windows 上运行中的 `octog.exe` 被锁定，
`cargo build` 无法覆盖它。本仓库固定的做法：**重建输出到另一个目录**，不要先停 S。
`rebuild_command` 带 `--target-dir`，`child_command` 指向该目录里的二进制。目录按候选提交命名，每次
部署一个新目录：上一次成功后稳定版就运行在它自己的目录里，复用同一目录会再次撞上被锁定的 exe。

```ini
rebuild_command = "cargo build --locked --release --target-dir D:\octog\target-<C 前 12 位> -p octog"
child_command = "D:\octog\target-<C 前 12 位>\release\octog.exe"
```

回退的 `reset --hard` 之后，重建会在 `rebuild_command` 指定的目录里从稳定提交重新构建；该目录里回退前的
候选二进制会被覆盖。**回退前的旧二进制是否保留**由运维决定：需要人工前滚时，在运行 `run` 之前把
候选目录里的 `octog.exe` 复制到受管检出之外（例如 `D:\octog\bin\octog-<commit>.exe`）。
`target/` 是 E4 唯一允许存在的忽略路径；候选目录位于受管检出之外，不参与洁净度检查。

### 验证边界

D-01…D-11 用脚本化的假子进程与临时 Git 仓库覆盖（`cargo test -p octog-supervisor`），E-01
（`e01_real_checkout_end_to_end`，真实 octog 构建）默认 `#[ignore]`。真实部署平台上的运行以
#222 关闭评论为准，未运行的记为 `NOT_RUN`。

## 验证
1. 创建、查询、取消 Task：调用 `POST/GET /api/tasks`。
2. 观察运行状态：`GET /api/status`，返回脱敏后的 `RuntimeStatusMonitor` 快照；
   `GET /metrics` 以 Prometheus 文本格式输出同一快照，供抓取任务使用。两条路由都没有 authenticator，
   请把 `/metrics` 限制在可信监控网络内，或由反向代理实施访问控制；不要暴露到公网。
3. 读取 SSE：连接 `GET /api/watchdog/events`，事件类型为 `task_timeout`。
4. 跑四条固定门禁：

   ```powershell
   cargo fmt --all -- --check
   cargo clippy --locked --workspace --all-targets -- -D warnings
   cargo test --locked --workspace
   cargo run --locked --quiet -p octog-archcheck
   ```

## 大型任务数据库升级

首次启动并应用迁移 `0022` 时，SQLite 在 `tasks` 上建立两个由迁移管理的索引
`idx_tasks_status_time` 和 `idx_tasks_running_creation`。手动建立的同名索引会导致升级失败，
升级前请在数据库副本上检查是否重名。第一个索引优先按更新时间排序，因此还需要第二个索引
按创建时间查找运行中的任务。

迁移 `0021` 用于资源锁归属。[octog/octog#55](https://github.com/octog/octog/pull/55) 的早期
测试版本曾用该编号建立监控索引。这些版本创建的数据库会因迁移校验和不一致而无法启动。
临时测试可使用新的数据目录。如需保留原有数据，请恢复测试升级前的备份。保留迁移历史和校验机制。

建索引期间迁移持有写事务，其他写入可能等待或收到 `SQLITE_BUSY`，服务就绪也可能变慢。
升级前备份数据目录，为索引和临时文件留出空间，并用规模相近的副本测量升级耗时。
升级期间暂停其他写入，把测得的时间计入启动探测预算。等 `/readyz` 成功后再恢复流量。

## 回滚

1. 停止进程并发送 Ctrl+C，等待 graceful shutdown timeout（`OCTOG_SERVICE_SHUTDOWN_TIMEOUT_MS`，默认 10 秒）。
   若后台任务或 HTTP 服务超过该期限被强制中止，等待被中止任务完成取消、以及资源释放钩子
   各自再获得一份同样长度的有界预算，整个停机最多约为 3 倍 timeout，并以非零退出码报告
   `ShutdownTimeout`；运维脚本的等待上限应按此设置。
   该上界的前提是后台任务不在 runtime 线程上做同步阻塞调用（阻塞调用应放到专用线程或
   阻塞线程池）；同步阻塞的线程无法被抢占，会按阻塞时长推迟上述预算。
2. 不要删除 `OCTOG_DATA_DIR`；SQLite 数据、Memory 和 Worktree 都在该目录下。
   迁移只追加、不改写已应用的版本：若目标旧二进制不包含数据目录里已应用的更高版本迁移，
   它会因缺少该版本（`VersionMissing`）拒绝启动（fail-closed）；若已应用版本的脚本被改写，
   则因校验和不一致（`VersionMismatch`）拒绝启动。回滚前先确认该版本的迁移清单。
3. 替换二进制为上一个已验收提交的构建产物。
4. 用旧二进制重启并检查 `/healthz`、`/readyz`。
5. 若启动对账失败，停止扩容并保留数据目录供人工检查，不得自动重放副作用。

## 已知边界

- 外部容器平台、云部署、TLS 终止、公网 DNS 与负载均衡：`NOT_RUN`。
- 真实 ACP Engine、真实模型供应商与真实长时间运行任务：以各阶段 Issue 的关闭评论为准，未运行的项目必须
  记为 `NOT_RUN`。
- 本仓库不提供容器镜像；Phase 7 契约未批准该交付物。
