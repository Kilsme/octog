---
title: "RFC 0229: Phase 19 — Zero-Cost Signal Ingestion"
description: "Phase 19 提案：定义确定性目录与 Feed 信号感知契约，不消耗模型 Token。"
---

简体中文 | [English](0229-phase19-zero-cost-signal-ingestion.en.md)

- Proposal Name: `phase19_zero_cost_signal_ingestion`
- Start Date: 2026-12-18
- RFC PR: [octog/octog#229](https://github.com/octog/octog/pull/229)
- Tracking Issue: [octog/octog#219](https://github.com/octog/octog/issues/219)

# Summary

Phase 19 提案定义一个确定性的本地轮询器 `SignalMonitor`：它按固定周期观察受控目录
与 HTTPS Feed，把变化写成持久化的 `ExternalSignal`，然后停止。整条路径不创建 Engine
Session、不调用模型、不调用工具、不发送通知、不创建 Task，因此 Token 用量为零。

本 RFC 固定信号模型、`SignalSourcePort`、目录与 Feed 两个 Adapter 的安全边界、轮询与
取消语义、SQLite 游标与去重，以及 Zero-Cost 的证明方式。实现由后续 issue 承接。

# Motivation

用户希望 Runtime 能“注意到”外部变化（一个目录里出现新文件、一个 Feed 有了新条目），
但不希望为此持续消耗模型 Token，也不希望一个未经审视的信号直接触发动作。Phase 19
把“感知”和“理解 / 行动”拆开：感知是确定性的、可审计的、零 Token 的；显著度、静默、
通知与 Task 创建属于 Phase 20 及之后。

两个信号源都面向用户可控的输入，因此各有一个必须关死的边界：

- 目录：路径逃逸与符号链接逃逸，否则“观察一个目录”会变成“读取任意文件”。
- Feed：SSRF，否则“订阅一个 URL”会变成“让服务访问内网或云元数据端点”。

# Guide-level explanation

配置声明若干信号源。每个源有一个稳定的 `source_id`、一个类型（`directory` 或 `feed`）
和类型相关的参数。服务启动时校验全部配置，任一非法则启动失败，不带病运行。

`SignalMonitor` 为每个源独立计时：默认每 5 分钟轮询一次，最小 10 秒。一次轮询依次
是“取出该源的游标 → 源 Adapter 返回“未变化”或“新游标 + 条目列表” → 在一个写事务里
写入信号并推进游标”。轮询未结束时下一次计时不会开始，所以慢请求不会重入。

同一条目被重复看到时（重启、游标回退、多个源指向同一文件）不会产生第二条信号：
信号的唯一键由源、条目标识与内容摘要组成。

关闭时取消令牌中断休眠与进行中的 HTTP 请求；未提交的批次整体丢弃，下次启动从上一个已提交
游标继续，不产生半批状态。目录的同步文件读取无法被令牌中断，服务只保证按既有的
关闭期限停止等待，见 §4。

# Reference-level explanation

## 1. 信号模型与 Port

契约位于 `contracts/signals.rs`，只使用领域类型与基础类型（规格 §4.6）：

```rust
pub enum SignalSourceKind { Directory, Feed }

pub struct SignalSourceId(String);   // 配置中的稳定标识，`[a-z0-9_-]{1,64}`
pub struct ExternalSignal {
    pub source_id: SignalSourceId,
    pub key: String,                 // 源内稳定的条目标识
    pub content_digest: [u8; 32],    // 内容字节流的 SHA-256
    pub headline: String,            // ≤ 512 字节的人读摘要；不含正文
    pub observed_at_millis: i64,     // 首次观察到的 epoch 毫秒
}

pub struct SourceCursor {
    pub value: String,               // 源自定义的不透明游标
    pub resume_after: Option<String>, // 目录：预算耗尽时的续扫位置
    pub validators: ConditionalValidators, // Feed：ETag / Last-Modified；目录为空
}

pub enum SourcePoll {
    Unchanged { cursor: SourceCursor, files: Vec<SignalFileState> },
    Changed { cursor: SourceCursor, entries: Vec<ExternalSignal>, budget_exhausted: bool, files: Vec<SignalFileState> },
}

#[async_trait]
pub trait SignalSourcePort: Send + Sync {
    async fn poll(&self, cursor: Option<&SourceCursor>) -> Result<SourcePoll, SignalSourceError>;
}
```

`SignalSourceError` 是分类错误：`InvalidConfig`、`ForbiddenTarget`（逃逸 / SSRF）、
`TooLarge`、`Timeout`、`Transport`、`Malformed`、`Cancelled`。预算耗尽不是错误，见 §2。
控制流不依赖字符串匹配。

Phase 19 不持久化条目正文。正文如何进入上下文（是否摘要、是否再读取原文件）由
Phase 20 的 RFC 决定；本阶段只保证“哪条内容变了”可被去重地识别。

## 2. 目录信号源

- 配置：`root`（绝对路径）。启动时**以不跟随最终符号链接的方式打开** `root`，在句柄上
  确认它是目录且不是符号链接 / 重解析点，然后把该句柄作为整个生命周期的遍历锚点；
  启动失败即 `InvalidConfig`。祖先不做限制，因为部分系统的临时目录本身就位于符号
  链接之下。启动后不再按路径重新打开 `root`，所以不存在“检查与打开之间被替换”的窗口。
- **先判类型，再按句柄打开**：每个条目先相对父目录句柄取“不跟随”的元数据
  （Unix：`fstatat(AT_SYMLINK_NOFOLLOW)`；Windows：不解析重解析点的属性查询）。
  只有元数据表明是普通文件才会被打开，而且同样相对父目录句柄以“不跟随”语义打开
  （Unix：`openat` + `O_NOFOLLOW | O_NONBLOCK`；Windows：`FILE_FLAG_OPEN_REPARSE_POINT`），
  随后在**已打开的句柄**上确认两件事：它仍是普通文件，且它的文件身份
  （Unix：设备号 + inode；Windows：卷序列号 + 文件索引）与第一次元数据一致；
  任一不满足即关闭并计为 `skipped_special`。`O_NONBLOCK` 对普通文件没有影响，但保证
  即使条目在两次检查之间被换成 FIFO，`openat` 也不会阻塞。Windows 的目录命名空间里
  没有 FIFO，指向管道或设备的重解析点在属性查询阶段即被拒绝。
  被替换成指向根外的符号链接会在 `openat` 处以 `ELOOP` 失败；被换成另一个普通文件
  会因文件身份不一致被拒绝，所以“检查之后、读取之前被替换”的竞态不可利用。
- 只处理**普通文件**。因为特殊文件从不被打开、普通文件的读取有大小上限，打开与读取
  不会因文件类型而卡住，工作量有界；时间上界的边界见 §4。
- 预算：每次轮询最多 10,000 个文件、单文件最多 1 MiB、合计最多 64 MiB；三个上限均可
  配置。超过单文件大小上限的文件计为 `skipped_too_large`，不产生信号。预算耗尽时本次轮询返回
  `Changed { budget_exhausted: true, .. }`：已处理文件的信号与文件状态照常提交，
  `cursor.resume_after` 记录最后一个已处理的相对路径，下次轮询从排序在其后的第一个
  条目继续，不会每次都从清单头部重新消耗预算。
  续扫只处理其后的条目并随后清空 `resume_after`；**再下一次轮询一定是从头开始的完整扫描**。
- 枚举另有独立上限：每次轮询最多枚举 100,000 个目录项、最多向下 16 层，二者均可配置。
  超出时本次轮询以 `TooLarge` 结束且不提交任何状态；否则一个塞满空文件的目录会让
  “有界”只对读取成立、对枚举不成立。
- 游标：`value` 为当前文件清单（排序后的相对路径）的 SHA-256；SQLite 另存每个文件的
  `(rel_path, mtime_millis, len, digest)` 状态。预算约束的是**每次轮询实际读取并哈希的
  文件**；一次完整扫描会对其间读到的每个文件**重新计算摘要**，不依赖 mtime + 长度
  判断变化，所以“mtime 相同、内容不同”必然被识别。
  `value` 只用于清理：完整扫描完成后，`signal_source_files` 里不在清单中的行被删除。
  变化检测从不依赖 `value` 跳过哈希，所以续扫点之前在两次轮询之间发生的修改或新建
  不会被漏掉，只是推迟到下一次完整扫描读到该文件时才被发现，上界是一轮完整扫描
  （可能跨多个轮询）。
- 条目键为相对路径（`/` 分隔、UTF-8）。首次轮询没有游标，当前所有非空文件各产生一条
  信号作为基线。文件被删除不产生任何事实；同名重建时摘要相同则被去重，不同则产生
  一条新信号。内容为空的文件不产生信号。
- `headline` 取文件名，超过 512 字节截断。

## 3. Feed 信号源

### 3.1 协议与格式

- 只接受 `https` 且带主机名的 URL；拒绝 userinfo、fragment 与非 443 端口，除非端口
  在配置里显式给出。`http` 一律拒绝。
- 格式只支持 **JSON Feed 1.1**（`application/feed+json`，或带该媒体类型的
  `application/json`）。Atom / RSS 需要引入 XML 解析依赖并承担实体展开等 XML 特有
  攻击面，本阶段不引入新依赖，留待单独 RFC。
- 响应体上限 1 MiB。`Content-Length` 超限时直接以 `TooLarge` 拒绝；没有
  `Content-Length` 时按流读取并在超过上限时中止。

### 3.2 SSRF 边界

- 客户端构建时 `redirect(Policy::none())`、`no_proxy()`、`https_only(true)`，
  DNS 解析通过 `dns_resolver` 注入一个校验解析器：它先解析，再对**每一个**返回地址
  做拒绝判断，任一地址非法则整个解析失败（不“挑一个合法的连”），连接只会使用已通过
  校验的地址，因此不存在“校验后再解析”的竞态。
- 主机是 IP 字面量（含 IPv4 映射的 IPv6 字面量）时不会经过解析器，所以配置加载与每个
  重定向跳转都先直接对字面量做同一套拒绝判断；主机名与 IP 字面量两条路径共用一个
  `is_forbidden_address` 判定，表驱动测试同时覆盖两者。
- 地址判定是**允许清单**而不是拒绝清单，两种写法共用一个 `is_allowed_address`：
  - IPv4：只允许全局单播，拒绝未指定、回环、私有（10/8、172.16/12、192.168/16）、
    链路本地（169.254/16，含云元数据地址）、CGNAT（100.64/10）、组播、保留段与
    文档 / 基准测试段。
  - IPv6：只允许 `2000::/3` 内的全球单播，并额外拒绝内嵌 IPv4 的过渡 / 转换前缀：
    IPv4 映射 `::ffff:0:0/96`、NAT64 `64:ff9b::/96` 与 `64:ff9b:1::/48`、
    6to4 `2002::/16`、Teredo `2001::/32`，以及组播、`::1`、`fc00::/7`、`fe80::/10`、
    文档段 `2001:db8::/32`。这样 `[64:ff9b::a9fe:a9fe]` 这类把元数据地址编进 IPv6
    的写法在任何网络下都被拒绝，而不依赖部署网络是否启用 NAT64。
- 重定向：不自动跟随。3xx 最多手动跟随 3 跳，每个 `Location` 先解析为绝对 URL，再
  完整重做协议、主机与 DNS 校验；任一跳失败即 `ForbiddenTarget`。条件请求头只在与
  保存校验器的 URL 完全相同时发送，跨源跳转不携带。

### 3.3 条件请求与超时

- 每个源持久化 `ETag` 与 `Last-Modified`；请求携带 `If-None-Match` / `If-Modified-Since`，
  只有**确实带条件头发出的**请求收到 `304` 才算 `Unchanged`；没带条件头的请求收到
  `304` 违反 HTTP 语义，按 `Malformed` 处理，不推进游标。
- 校验器与其**规范化原始 URL** 一起持久化。启动时配置里的 URL 与持久化的不一致
  （运维改了地址但沿用同一个 `source_id`），就丢弃旧校验器与响应体摘要，对新地址发
  一次无条件请求；否则旧上游的 `ETag` 会被发给新上游，新上游可能错误地回 `304`。
- `200` 时保存新的校验器。没有校验器的源退化为比较响应体摘要，摘要不变即 `Unchanged`。
- 每次请求（含重定向跳转与读体）总超时 8 秒，`RequestBuilder::timeout` 与连接超时
  同时设为 8 秒；超时是 `Timeout`，不重试，下次轮询再试。

### 3.4 条目

- 条目键优先 `id`（JSON Feed 要求 `id` 全局唯一且不变），缺失时退化为 `url`，再缺失
  则以 `content_html`/`content_text` 的 SHA-256 作为键；三者皆无的条目计为
  `skipped_no_identity`。
- `content_digest` 为条目对象规范序列化后的 SHA-256；同一 `id` 内容被修改会得到新摘要，
  从而产生一条新信号。
- `headline` 取 `title`，截断到 512 字节。正文不进入信号，也不进入日志。

## 4. 轮询、重入与取消

`runtime/signal_monitor.rs`，配置结构 `WatcherTiming` 沿用 `PublisherTiming` 的构造方式：
默认 `poll_interval = 300 s`；低于 10 秒、或为 0，构造即返回 `InvalidTiming`，启动失败。

```text
loop {
    select! { _ = token.cancelled() => break, _ = sleep(interval) => {} }
    select! {
        _ = token.cancelled() => break,          // 丢弃未提交的批次
        outcome = source.poll(cursor) => persist(outcome),
    }
}
```

`select!` 使用 `biased;`，取消分支在前：两个分支同时就绪时取消获胜，批次被丢弃。
边界说清楚：取消只有在**提交开始之前**被观察到才保证丢弃批次；提交一旦开始，
这次 `BEGIN IMMEDIATE` 可能完成后才看到取消。这无害——信号与游标原子提交，下次启动
从已提交游标继续，不会重复。本 RFC 不承诺“取消之后绝不落盘”。

每个源一个任务。计时在轮询完成之后才开始，所以同一源不会重入。取消时正在进行的
HTTP 请求随 future 一起丢弃。目录的读取与哈希是同步文件 IO，放在 `spawn_blocking` 里
按文件执行，不在 Runtime 工作线程上阻塞。watcher 持有每个阻塞任务的 `JoinHandle`：
取消后不再调度新的文件，并**等待**正在执行的这一个任务结束，而不是丢弃句柄让它脱离
（Tokio 不会因为 `JoinHandle` 被丢弃而中止阻塞任务）。因为只允许普通文件且单文件
≤ 1 MiB，这一次等待的**工作量**有界。这里不承诺时间上界：目录若位于网络或 FUSE 等
可能长时间挂起的文件系统上，一次同步读取可能卡住，`spawn_blocking` 不会被取消令牌
中止。因此 watcher 任务受 `ServiceLifecycle` 既有关闭期限约束：超期后服务按 Phase 18
的强制停止语义返回 `ShutdownTimeout`，不会无限期等待。残留的阻塞线程不写任何状态：
若读取最终返回，它最多再读 1 MiB 就结束；若文件系统操作一直卡住，该线程可能在关闭
期限之后仍被阻塞，这是 §Drawbacks 写明的已知边界。未提交的批次随轮询一起丢弃。
取消后定时器不再唤醒任何任务。

## 5. 持久化、游标与去重

迁移 `0010_signal_ingestion.sql`：

```sql
CREATE TABLE external_signals (
  source_id    TEXT NOT NULL,
  key          TEXT NOT NULL,
  content_digest BLOB NOT NULL,
  headline     TEXT NOT NULL,
  observed_at_millis INTEGER NOT NULL,
  cost_class  TEXT NOT NULL DEFAULT 'free' CHECK (cost_class = 'free'),
  PRIMARY KEY (source_id, key, content_digest)
) WITHOUT ROWID;

CREATE TABLE signal_source_state (
  source_id   TEXT PRIMARY KEY,
  cursor_value TEXT NOT NULL,
  etag         TEXT,
  last_modified TEXT,
  resume_after TEXT,
  feed_url     TEXT,
  body_digest  BLOB,
  last_polled_at_millis INTEGER NOT NULL
);

CREATE TABLE signal_source_files (
  source_id TEXT NOT NULL, rel_path TEXT NOT NULL,
  mtime_millis INTEGER NOT NULL, len INTEGER NOT NULL, digest BLOB NOT NULL,
  PRIMARY KEY (source_id, rel_path)
) WITHOUT ROWID;
```

Port `SignalRepository::commit_poll(source_id, signals, &SignalCommit)` 在一个
`BEGIN IMMEDIATE` 事务内插入信号（`ON CONFLICT DO NOTHING`）并替换源状态与文件状态，
返回新插入条数。`resume_after` 随游标在同一事务里写入与清空，所以重启后续扫位置不丢。
每次提交只负责一个 leg：`(previous resume point, new resume point]`；续扫游标必须严格前进，或以 `None` 表示扫描完成。文件状态仅替换该 leg，多个轮询后仍会收敛到完整文件表。
信号与游标同事务提交：重启后要么都生效，要么都不生效，不会重复生成
已确认信号，也不会丢失已写入的信号。查询全部为运行期查询，`.sqlx/` 保持为空，与
Phase 4 以来的做法一致。

`cost_class` 在 Phase 19 只允许 `free`；Phase 20 若引入会消耗 Token 的信号类型，必须
通过迁移放宽约束，不能静默写入。

## 6. 依赖

不新增 crate，`Cargo.lock` 不变，`octog-archcheck` 的依赖允许清单不受影响。两个
现有依赖的 feature 声明会变化（Windows 目录源的例外见文末修订 A3，冲突时以修订为准）：

1. `tokio` 的 `net`：校验解析器需要 `tokio::net::lookup_host`。`cargo tree -e features`
   显示该 feature 在产品依赖图里**已经**被 `sqlx-core` 与 `hyper-util` 激活，所以这只是
   把隐式激活改为显式声明，不新增任何能力。
2. `rustix` 的 `fs`（仅 Unix）：目录 Adapter 需要 `openat` + `O_NOFOLLOW`，当前只启用了
   `process`。Windows 一侧使用标准库的 `FILE_FLAG_OPEN_REPARSE_POINT`，不需要新依赖。

实现说明（octog/octog#48）。Unix 目录源还需要 `rustix/std` 提供目录迭代、标准库路径与
I/O 错误转换。产品依赖与 `fs` 一同显式声明该特性，使二进制独立构建时无需测试依赖激活它。
这一声明支持既有 Unix 实现，不增加 crate、平台或文件系统操作。

实现 PR 仍须在规格 §15.2 的 Phase 19 行注明这两处 feature 变化。

已对照本机 `reqwest 0.12.28` 源码核实：`redirect::Policy::none()`、
`ClientBuilder::{dns_resolver, no_proxy, https_only, connect_timeout}`、
`RequestBuilder::timeout`、`Response::{content_length, bytes_stream}` 与
`reqwest::dns::{Resolve, Name, Addrs, Resolving}` 均为公开 API（核实日期 2026-12-18）。

## 7. 生产装配与可观测

- `build_persistent` 在配置了至少一个信号源时构造 `SignalMonitor` 并通过
  `ServiceLifecycle::with_task` 接入；零个源时不启动任务。
- 日志只出现 `source_id`、耗时、各类计数（`inserted` / `unchanged` / `skipped_*`）与错误
  分类；不出现文件内容、Feed 正文、URL 的 query 部分、凭据或敏感路径。
- 路由、Task、Operation、Outbox 在 Phase 19 不因信号而发生变化；信号只是表里的新行。

## 8. 测试映射（规格 §17.19）

计划测试文件 `tests/phase19_signal_ingestion.rs`，用可注入的 `WatcherTiming` 与可控时钟，
不等待生产间隔：

| 规格用例 | 计划测试 |
| --- | --- |
| 轮询默认值、10 秒最小值 | `defaults_are_five_minutes`；`nine_seconds_is_rejected` |
| 慢请求防重入 | `slow_source_is_not_polled_concurrently`（源内计数器，断言最大并发为 1） |
| 取消 | `cancel_during_poll_discards_the_batch`；`cancel_while_idle_exits_promptly` |
| 重启恢复 | `restart_resumes_from_committed_cursor`（重建 watcher，断言既无重复行也无缺失行） |
| 目录逃逸 | `escape_via_symlink_outside_root_is_rejected`；`root_through_symlink_is_rejected` |
| 符号链接 | `symlinked_entry_is_skipped`；`entry_swapped_for_symlink_after_check_is_rejected`（Unix，`cfg(unix)`） |
| Windows 重解析点 | `junction_entry_is_skipped`（`cfg(windows)`） |
| 特殊文件 | `fifo_entry_is_skipped_without_blocking`（`cfg(unix)`） |
| 超限文件 | `oversized_file_is_skipped_without_signal` |
| 预算续扫 | `budget_exhaustion_resumes_after_last_processed_file` |
| 续扫点之前的修改 | `change_before_continuation_point_is_detected_on_next_full_pass` |
| 删除 / 重建 | `recreated_same_content_is_deduplicated`；`recreated_new_content_is_new_signal` |
| 相同 mtime 不同内容 | `same_mtime_different_content_is_detected` |
| Feed 304 | `not_modified_is_unchanged` |
| Feed 地址变更 | `changed_feed_url_drops_saved_validators` |
| 未带条件头的 304 | `unconditional_304_is_malformed` |
| ETag 更新 | `changed_etag_yields_entries` |
| 超时 | `slow_feed_times_out_without_retry` |
| 响应过大 | `oversized_body_is_rejected`（含无 `Content-Length` 的流式用例） |
| 重定向 | `redirect_is_revalidated_per_hop`；`redirect_to_private_host_is_rejected` |
| 内网 / 元数据地址、非法协议 | 表驱动用例覆盖回环、私网、链路本地、`169.254.169.254`、IPv4 映射、NAT64 `[64:ff9b::a9fe:a9fe]`、6to4、`http`、`file`，主机名与 IP 字面量各一遍 |
| 重复输入 | `duplicate_input_yields_one_row`；`two_sources_same_file_yield_two_rows` |
| Zero-Cost | `watcher_never_touches_engine_or_tools` |

Zero-Cost 证明由两部分组成：

1. 行为：组合根注入探针 Engine / Router / Tool Registry（任何调用都记录并 panic），
   运行若干轮询后断言探针零调用，`sessions`、`operations`、`outbox` 行数不变，
   `external_signals.cost_class` 全部为 `free`。
2. 结构：`SignalMonitor` 的构造函数只接收信号源、`SignalRepository`、计时与时钟，
   没有任何 engine、模型提供方或工具注册表参数，因此模块内不存在可达的调用路径；
   组合测试以该签名构造 watcher。`use` 列表检查只作为辅助证据，不作为证明。

# Drawbacks

- 一轮完整扫描最终会重新哈希每个符合条件的文件；扫描超过单次预算时会跨多次轮询
  继续，每次轮询的读取量受合计预算约束。换来的是不依赖 mtime 的确定性，代价可接受。
- 只支持 JSON Feed：大部分现有 Feed 是 RSS / Atom，首版可订阅的范围有限。
- 按句柄打开使目录 Adapter 带有平台分支（Unix `openat` / Windows 重解析点标志），
  两条平台路径都需要各自的测试。
- 启用 `rustix` 的 `fs` feature 让 Unix 侧多出一组文件系统调用，只被目录 Adapter 使用。
- 内容改回曾经出现过的摘要（A → B → A）不会产生新信号：唯一键把“回到旧内容”也视为
  已确认信号。Phase 19 接受这一点，换取严格去重。
- 不防御硬链接：对被观察目录有写权限、且能读取根外某个文件的人，可以在目录内放一个
  指向它的硬链接。该文件此时本来就是“目录里的一个文件”，本 RFC 的边界是符号链接与
  重解析点，不是对目录写权限的防御。
- 退出保证是工作量有界而非时间有界，依赖服务关闭期限兜底；卡住的文件系统操作可能在
  关闭后留下一个仍在阻塞的线程（不写状态）。建议只观察本地文件系统。

# Rationale and alternatives

- **用 inotify / ReadDirectoryChangesW 替代轮询**：拒绝。两平台语义不同，且事件丢失后
  仍需要全量对账；轮询更简单，也更容易证明确定性。
- **用 mtime + 长度判断变化**：拒绝。规格明确要求识别“相同 mtime 不同内容”。
- **解析后校验 IP、再由客户端自行解析**：拒绝。存在校验与使用之间的竞态；校验必须在
  解析器内部完成。
- **允许最多 N 次自动重定向**：拒绝。重定向是最常见的 SSRF 绕过点，逐跳校验成本很低。
- **引入 XML 解析依赖以支持 Atom / RSS**：推迟。收益明显，但它是一个新依赖与一类新
  攻击面，应在独立 RFC 中评审。
- **存储条目正文**：推迟。Phase 19 的消费者只需要“变了什么”，正文的摘要与 DLP 规则
  属于 Phase 20。

# Prior art

轮询循环、可注入计时与“后台任务随取消令牌有界退出”沿用 Phase 18 Outbox Publisher 的
做法；SQLite 写事务沿用 Phase 4 的 `BEGIN IMMEDIATE` 规则；迁移编号顺延 Phase 18。

# Unresolved questions

- Atom / RSS 支持：需要决定是否引入 XML 解析依赖，以及对应的实体展开防护。
- Feed 的条件校验器按源保存；若同一 Feed 被配置为两个 `source_id`，两者各自请求。
  是否合并为同一上游的共享缓存不在本 RFC 范围。

# Future possibilities

Phase 20 在本契约之上定义显著度、静默与 Inbox；后续 RFC 可以增加 Atom / RSS、按平台的
文件系统事件通知作为轮询的“提前唤醒”提示，以及把信号暴露为只读查询。

# Amendments

以下修订于 2026-12-18 经多视角评审后加入；与前文冲突时以本节为准。修订原因与取舍记录在
对应的实现 PR 中。

- **A1（§1）** `SourcePoll::Unchanged` 携带游标：`Unchanged { cursor }`。`200` 但正文摘要不变
  时新校验器必须能落盘，所以 `commit_poll` 对两种结果都替换状态行。
- **A2（§2）平台范围。** “Unix”指 Linux 与 macOS，二者都通过 rustix 的 `fs` 调用使用
  `openat` + `O_NOFOLLOW | O_NONBLOCK`；Linux 默认走 `linux_raw` backend，macOS 走 libc
  backend（其 `fs` 调用含 `cfg(apple)`）。条目键、`resume_after` 的排序与比较一律按相对
  路径的 UTF-8 字节序，不做 locale 排序、大小写折叠或归一化。信号身份是
  `(source_id, key, content_digest)`：重命名（含大小写不敏感文件系统如默认 APFS 上仅大小写
  不同的重命名）改变了 `key`，因此是主键不同的新信号，即使内容未变；只有整个主键相同
  才去重。非 UTF-8 文件名跳过
  并计为 `skipped_non_utf8_name`，不做有损转换。
- **A3（§2、§6）Windows 目录源。** 原文要求“相对父目录句柄打开 + 比对卷序列号与文件索引”，
  但 Rust 1.95 的标准库在 Windows 上没有相对目录句柄的打开，`file_index` /
  `volume_serial_number` 仍是 unstable（`windows_by_handle`），用标准库做不到。
  `windows-sys` 暴露了所需的底层 Win32 API，但调用这些 FFI 函数必须写 `unsafe` 块，
  而本仓库禁止在应用代码中写 `unsafe`，所以这些调用必须封装在一个经过审计的安全抽象之后。
  因此 Windows 一侧改用一个经过审计的、能力式（capability-based）的目录抽象，提供句柄相对
  打开、不跟随重解析点与文件身份读取且不需要调用方写 `unsafe`。`cap-std 4.0.3` 的 Spike
  证明目录能力约束不等于拒绝一切重解析点，且文件身份不在其公开安全接口上，因此不采用它。
  2026-12-18 的后续 Spike 接受 `cap-primitives = "=4.0.3"` 作为唯一仅 Windows 生效的直接依赖：
  `open_ambient_dir` 打开已解析的祖先，`stat(..., FollowSymlinks::No)` 与
  `open_dir_nofollow` / `open(..., OpenOptions::_cap_fs_ext_follow(FollowSymlinks::No))`
  始终相对目录句柄操作，`Metadata::from_file` 读取已打开句柄的元数据，
  `_WindowsByHandle::{volume_serial_number, file_index}` 提供安全身份读取。实现还显式检查
  `FILE_ATTRIBUTE_REPARSE_POINT`，并在打开失败后重新做一次 no-follow 句柄相对检查，以区分
  条目替换与真实 I/O 失败。调用方没有 `unsafe`；版本精确锁定是因为两个扩展入口在依赖中
  标为 `doc(hidden)`，升级必须重新执行本节 Spike 与 A10 用例。
  固定版本的 `read_base_dir` 会从目录句柄反查路径并移除 `\\?\` 前缀；对 UNC 句柄该转换会
  得到无效的 `UNC\...` 路径，因此实现明确拒绝 UNC 与 verbatim UNC 根（启动即
  `InvalidConfig`），不把该依赖限制隐藏成运行期 `Transport`。升级依赖时必须重新验证该
  边界，不能在未修复列表实现前宣称支持 UNC。
  三项能力已由真实 Windows 测试演示：句柄相对打开、替换后的重解析点拒绝、卷序列号 + 文件
  索引的身份接受与拒绝。macOS 运行证据仍按 A11 单独记录，不因 Windows 实现而改变。
  这构成对“不新增 crate”的唯一例外：允许新增**一个仅 Windows 生效**的直接依赖，
  必须在同一个 PR 内更新根 `phase`、`PHASE_SCOPES`、allow / deny 语料与规格 §15.2。
  在该抽象落地之前，Windows 上的目录源在启动时即返回 `InvalidConfig`；该临时状态已经由
  本修订替换为真实实现。Windows 验收必须同时给出 A10 用例与本机运行证据，不能只凭编译结果。
- **A4（§3.3）超时范围。** 8 秒是**整条重定向链加读体**的总期限（外层
  `tokio::time::timeout`），每跳的 `RequestBuilder::timeout` 与连接超时作为兜底。
- **A5（§3.3、§4）持续失败的源。** 按配置间隔重试，不退避、不挂起，保留最后一次已提交
  状态，每次只记录错误分类。与固定轮询模型一致，不引入额外状态机。
- **A6（§5）源配置变更。** `signal_source_state` 增加 `kind` 与 `root` 两列。“规范根”的
  定义：只解析祖先路径分量（词法归一化 + 解析祖先上的符号链接），**保留最终分量**交给
  §2 的不跟随打开检查；最终分量是符号链接 / 重解析点时在持久化根身份之前就以
  `InvalidConfig` 拒绝。持久化与比较的字符串就是这一计算得到的绝对路径文本（祖先已解析、
  已词法归一化、最终分量保留），不从目录句柄反查路径，不做大小写折叠或 Unicode 归一化；
  每次启动都按同一规则重新计算，不另存设备号 / inode。两列的类型与约束：
  `kind TEXT NOT NULL CHECK (kind IN ('directory', 'feed'))`、`root TEXT`（目录源必填、
  Feed 源为 NULL；Feed URL 仍存于既有的 `feed_url` 列）。启动时配置的类型、规范根或 Feed URL 与持久化值不一致，
  就清空游标、校验器、响应体摘要、`resume_after` 与该源的文件行，按全新源做基线扫描。
  这只重置轮询状态：`external_signals` 里已有的行保留，`source_id` 不变，因此主键
  `(source_id, key, content_digest)` 已存在的信号仍然去重、不会再次落盘；要让同样的内容
  重新产生信号，必须换一个新的 `source_id`。
- **A7（§7）配置面。** 配置文件新增 `[[signal_sources]]`：`id`、`kind`、类型相关参数与
  每源限额；`id` 必须匹配 `[a-z0-9_-]{1,64}` 且唯一。启动失败的错误包含 `id` 与字段名，
  不包含字段值（路径与 URL 可能敏感）。可执行入口通过 `OCTOG_SIGNAL_SOURCES_FILE`
  指定仅含这些表项的 UTF-8 TOML 文件；未设置时不配置信号源，读取、UTF-8 或解析失败均
  使启动失败，且文件读取错误不包含路径。
- **A7a（§7）配置 schema。** 每个表项的字段固定如下，不存在未列出的字段：
  - 共用：`id`（string，`[a-z0-9_-]{1,64}`，唯一）、`kind`（`"directory"` 或 `"feed"`）。
  - `kind = "directory"`：必填 `root`（绝对路径）；可选限额均为正整数，缺省取 §2 的值：
    `max_files_per_poll = 10000`、`max_file_bytes = 1048576`、`max_total_bytes = 67108864`、
    `max_dir_entries_per_poll = 100000`、`max_depth = 16`（取值 `1..=64`）。
  - `kind = "feed"`：必填 `feed_url`（§3.3 校验）；可选 `max_body_bytes = 1048576`（正整数）。
  - 轮询间隔不属于单个源：沿用全局 `WatcherTiming.poll_interval`（§4）。
  - 对所选 `kind` 不适用的字段（如 feed 源上的 `root`）、未知字段、缺失必填字段或越界值
    都在启动时拒绝，错误包含 `id` 与字段名。
- **A8（§7）清洗。** `headline` 按固定顺序处理，以便测试可确定：先移除完整的 ECMA-48
  终端控制序列，各序列按各自的终止规则识别——CSI 以 `0x40–0x7E` 的最终字节终止；OSC 以
  ST 终止（为兼容常见终端，另接受 BEL 作为 OSC 终止符，这是显式的兼容扩展，不是
  ECMA-48 的要求）；DCS、SOS、PM、APC 只以 ST 终止；其余 `ESC` 序列（`ESC Fe` 与带
  中间字节的 `ESC nF`，如 `ESC c`、`ESC ( B`）整个消费到 `0x30–0x7E` 的最终字节，不能只
  删掉 `ESC` 留下后缀；引入符同时接受 7 位形式
  （`ESC [`、`ESC ]`…）与 8 位 C1 形式（解码后的 `U+0080–U+009F`）；到字符串末尾仍未
  终止的序列连同其引入符一并移除。然后移除其余所有 General Category 为 `Cc`、`Zl`、
  `Zp` 的字符，最后按 UTF-8 边界（不拆分码点）截断到 512 字节。日志只出现已校验的
  `id`、耗时、类型化计数与错误分类，与 §7 一致。
- **A9（§3.4）摘要算法。** Feed 条目摘要使用仓库现有的 Canonical JSON（`kernel/json_digest`）
  对完整条目对象计算，不直接对任意序列化结果哈希。
- **A10（§8）新增测试。** `unchanged_response_persists_new_validators`、
  `root_or_kind_change_resets_state`、`case_only_rename_is_a_new_signal_if_key_differs`
  （`cfg(target_os = "macos")`，依赖默认 APFS 的大小写不敏感）、
  `non_utf8_name_is_skipped`、`whole_redirect_chain_exceeds_deadline_is_timeout`、
  `failing_source_retries_at_fixed_interval`。Windows 抽象现已落地，必须通过
  `windows_opens_relative_to_root_handle`、
  `windows_reparse_point_substituted_after_stat_is_rejected`、
  `windows_file_replaced_between_stat_and_open_is_rejected`、
  `windows_unchanged_volume_serial_and_file_index_is_accepted`、
  `windows_changed_volume_serial_or_file_index_is_rejected`
  、`windows_parent_reparse_point_substituted_after_enumeration_is_skipped`、
  `opened_external_regular_target_is_rejected_by_identity`、
  `unc_roots_are_rejected_before_open`
  （均 `cfg(target_os = "windows")`），并通过 §8 表中既有的 Windows 目录遍历用例
  （含 `junction_entry_is_skipped`）。原先的
  `windows_directory_source_is_invalid_config_until_supported` 过渡断言不再代表 Windows
  当前行为；只有真实 Windows 运行通过后才计入验收。
- **A11（§8）平台证据。** 普通 PR 的 CI test job 只在 Ubuntu 上运行；macOS 证据来自手动
  触发的 `workflow_dispatch`（输入 `runner = macos-latest`）并在验收记录里注明运行链接；
  Windows 不在 CI 中，证据来自本机运行并注明。未运行的平台写 `NOT_RUN`，不得写成 PASS。
- **A12（§6）** “不新增 crate”仅被 A3 的 Windows 例外打破。
 - **A12（§6）** “不新增 crate”仅被 A3 的 Windows 例外打破。
 - **A13（§1、§2、§5）** `SourcePoll` 两个变体均携带 `files`；文件表按每次轮询的 leg 替换，续扫游标必须严格前进；提交契约固定为 `SignalCommit` 与 `commit_poll(source_id, signals, &SignalCommit)`。
