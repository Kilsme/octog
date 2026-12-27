# octog 当前生产 HTTP API

简体中文 | [English](API.md)

本文描述 `src/bootstrap/composition_root.rs` 通过 `build_persistent` 装配并在主服务 Router 上可达的
HTTP 契约。它只回答“现在从主服务能调用什么”；库级契约、演进管道和未装配能力不在此范围内。若本文与
源码不一致，以源码为准；需求语义以 [PROJECT_SPEC.md](PROJECT_SPEC.md) 为准。

## 公共边界

- 服务由 `octog` 二进制启动，通过 `OCTOG_*` 环境变量配置；模板见
  [config/octog.example.env](../config/octog.example.env)。
- 监听地址默认是 loopback；当前代码不拒绝非 loopback 地址，部署前必须自行确保只绑定
  loopback。主服务没有认证器、TLS 或反向代理约定，不要暴露到公网。
- 所有已列路由都从生产 Router 可达。“可达”不等于“真实外部集成已验证”；本地进程与真实外部系统验证
  在 [DEPLOYMENT.zh-CN.md](DEPLOYMENT.zh-CN.md) 中保持 `NOT_RUN` 记录。

## 健康

| Method | Path | Purpose | Success | Failure |
| --- | --- | --- | --- | --- |
| `GET` | `/healthz` | Process liveness and boot identity | `200` JSON：`status`、`version`、`commit`、`boot_id` | — |
| `GET` | `/readyz` | Storage-backed readiness | `200` | 存储不可用时 `503` |

`commit` 来自编译期 `OCTOG_COMMIT`；无效或缺失时为 `unknown`。`boot_id` 每次启动生成；Supervisor 可
通过 `OCTOG_BOOT_ID` 注入。旧探针不得继续检查纯文本 `ok`。启动退出码与数据目录 lease 见部署文档。

启动时，服务按组校验所有已存任务的字段并解析每种状态。校验失败会阻止启动。启动后，
`/readyz` 检查所需列，按主键顺序最多读取第一条任务，空表也可就绪。
探测不检查其余历史记录、其他表或索引。旧数据或内部记录的存储时间戳可以为零。

## Task API

Task API 是持久生命周期管理 API，不是模型对话 API。创建 Task 只写入初始 `Created` 记录，不接收
Prompt，不注册工作，不启动 Engine 调用。

| Method | Path | Purpose | Request | Success | Errors |
| --- | --- | --- | --- | --- | --- |
| `POST` | `/api/tasks` | Create a Task record | `{"task_id": "...", "created_at_millis": 1766000000000}` | `201` + Task response | `422/409/503`；错误体 `{"error": "..."}` |
| `GET` | `/api/tasks` | List Task records | — | `200` + array | `503` |
| `GET` | `/api/tasks/{task_id}` | Read one Task | — | `200` + Task response | `422/404/503` |
| `POST` | `/api/tasks/{task_id}/cancel` | Cancel through the Task FSM | `{"cancelled_at_millis": 1766000000000}` | `200` + Task response | `422/404/409/503` |
| `GET` | `/api/schema/tasks` | Versioned JSON Schema | — | `200` + `{"api_version":"1","schema":...}` | — |

创建、查询和取消任务时，`task_id` 必须匹配 `^[A-Za-z0-9][A-Za-z0-9._-]{0,254}$`，
不得包含 `__` 或任何空白字符，包括末尾的换行符。
时间戳为自 Unix 纪元起的整数毫秒数，取值范围为 `1` 到 `9223372036854775807`，含两端。
状态包括 `created`、`queued`、`running`、`waiting_approval`、`waiting_children`、
`needs_human_check`、`completed`、`failed`、`cancelled`。以 `/api/schema/tasks` 返回的
`schema` 对象为根，解析 `#/$defs/create_request` 或 `#/$defs/cancel_request`。
协议类型和错误码定义在 `src/adapters/http/protocol.rs`。

**API v1 Schema 兼容性。** 发布的 JSON Schema 收紧了约束，拒绝包含 `__` 的 ID 和超过
`9223372036854775807` 的时间戳。创建与取消请求的定义此前仅列出必填字段，现在共同引用根对象的
属性，以保持字段约束一致。刷新缓存的 Schema 或重新生成校验器后，客户端可能在本地拒绝
这些输入。HTTP 校验规则、响应状态码和 API 版本保持不变。

## Runtime status

`GET /api/status` 返回脱敏快照：Task 状态计数、资源键、Engine 标识和最近错误分类。它不包含 Prompt、
模型输出、凭据或完整路径。快照失败返回不带原因的 `503`。当前 Background Track 队列块是占位：容量是配置
常量，计数恒为 `0`。

按 `(created_at, id)` 升序排列时，`current_task_id` 取最后一个运行中的任务。
在 `updated_at` 最大的失败任务中，`recent_failed_task_id` 取同一排序下的第一个。
没有匹配任务或选中的历史 ID 超过 255 字节时，对应 ID 为 `null`。计数和最近失败时间仍包含这些任务。
存储的 ID 必须非空且只含可打印的 ASCII 字符。列表和监控可能返回新请求不接受的历史 ID，
例如 `legacy__child`。升级保留这些 ID 和引用。存储不可用或任一组校验失败时，`/api/status`
和 `/metrics` 均返回 `503`，不暴露具体记录或底层错误。

## 指标

`GET /metrics` 以 Prometheus 文本格式（`text/plain; version=0.0.4; charset=utf-8`）输出同一份脱敏快照：
`octog_tasks_total{status}`、`octog_queue_*`、`octog_resources_held` 和
`octog_engines_{registered,preferred,fallback}{engine}`。与 `/api/status` 一样，它不包含 Prompt、
模型输出、凭据或路径，并且**没有 authenticator**：请将其限制在可信监控网络内，或在前面加访问控制
（见 `docs/DEPLOYMENT.md`）。快照失败返回不带原因的 `503`（`metrics unavailable`）。

## Task Watchdog SSE

`GET /api/watchdog/events` 以 Server-Sent Events 广播 `task_timeout`。载荷只含 Task id。每个订阅者
有有界缓冲；慢消费者会跳过错过的事件，事件不重排、不回放。需要精确状态的客户端必须调用 Task API
重新同步。优雅停机会主动结束所有流。

看门狗只广播已经提交的超时。若任务自扫描后发生变化或已删除，看门狗会静默跳过。
操作仍在执行或结果未知且尚待复核时，任务也不会超时。看门狗继续处理后续任务，
并在本轮扫描结束时通过 tracing 发出一条警告，分别报告这两类操作阻止超时的次数。

## Inbox

| Method | Path | Purpose | Success | Errors |
| --- | --- | --- | --- | --- |
| `GET` | `/api/inbox` | List user-visible notice intents | `200` + page | `422`, `503` |
| `POST` | `/api/inbox/{intent_id}/close` | Idempotently close one intent | `200` | `404`, `409`, `503` |
| `POST` | `/api/inbox/{intent_id}/ignore` | Idempotently ignore one intent | `200` | `404`, `409`, `503` |

查询参数 `limit` 限制页大小，`before_created_at_millis` 与 `before_intent_id` 组成游标。条目按时间
倒序、再按 `intent_id` 倒序。默认没有外部通知通道；本地 Inbox 是当前可用的用户可见面。

## 操作核验

`POST /api/operations/{operation_id}/review` 要求可信宿主逐请求授权。独立二进制在读取正文或访问
存储前返回 `401`。使用 `build_persistent_with_review_host` 装配的宿主须认证操作者、授权核验指定
操作、生成核验 ID 和时间，并依据原始 Task、Attempt、工具和参数摘要校验证据。浏览器会话和 CSRF
保护由宿主负责。

请求使用 `application/json` 对象（最多 8192 字节），仅包含以下三个字段，不接受查询参数。

```json
{"outcome":"ConfirmedSuccess","evidence_type":"ReadOnlyExternalQuery","evidence_ref":"ev-93f61c78d4814896b7e6702a92a2bce1"}
```

证据类型为 `ReadOnlyExternalQuery`、`IdempotentResultQuery` 或 `HumanVoucher`。只能提供已登记的
引用或摘要。引用、宿主提供的审查者标识和核验 ID 由 1–512 个 ASCII 字母、数字或 `-_.:@` 组成。
`system:` 为保留身份前缀。`ConfirmedSuccess` 使 Task 重新入队，等待正常调度校验；
`ConfirmedFailure` 和 `ManuallyClosed` 取消 Task。核验保留执行事实 `Unknown`，仅更新
`review_status`，不会重放操作。

提交成功返回 `204`，无正文。错误只含 `error` 字段，取值为 `unauthorized`（401）、`not_found`（404）、
`review_conflict`（409）、`invalid_request`（422）或 `service_unavailable`（503）。并发核验只成功一次。
同一 Task 还有其他执行中或结果未知且未核验的操作时，三种结论均被拒绝。

## Trusted-host retention orchestration

`GET /api/schema/trusted-host/retention-orchestration` 返回版本化 Schema，无需授权。

受保护路由当前以 `TrustedHostAuthorizationExtractor::Unauthorized` 装配，并 fail-closed：

- `GET /api/trusted-host/retention-orchestration/audit`
- `GET /api/trusted-host/retention-orchestration/{attempt_id}/status`
- `POST /api/trusted-host/retention-orchestration/outcomes`

中间件在解析请求体或查询参数前拒绝请求，受保护路由统一返回
`401 {"error":"unauthorized"}`。这不是可开关的演示模式；必须先交付并把认证结果映射为
`Authorized`，宿主才能使用这些路由。

## 未装配为 HTTP 的能力

以下能力可以随配置装配到 Composition，但没有生产 HTTP 入口，也没有 HTTP 调用方：

- SignalMonitor 与 `[[signal_sources]]`：读取 Feed 或目录信号，进入 Notification Policy 与 Notice 账本。
- Evolution Skill（Skill 写入）、Tool（Docker 工具验证）与 Core（核心变更 Worktree + cargo 门禁）。

它们只能通过 Composition 的专用访问器在进程内使用。Tool 依赖真实 Docker；Core 的真实 cargo 门禁默认
测试是 `#[ignore]`。相关安全边界以 [PROJECT_SPEC.md](PROJECT_SPEC.md) 和
[DEPLOYMENT.zh-CN.md](DEPLOYMENT.zh-CN.md) 为准，不得从 HTTP 语义倒推成自动触发器。
