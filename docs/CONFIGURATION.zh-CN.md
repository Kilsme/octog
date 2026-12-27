# octog 配置参考

简体中文 | [English](CONFIGURATION.md)

本文汇总当前二进制真实读取的配置入口。它不扩展能力，也不把 HTTP 不可达模块写成用户入口；
安全语义以 [PROJECT_SPEC.md](PROJECT_SPEC.md) 为准，生产 HTTP 行为见 [API.zh-CN.md](API.zh-CN.md)。

## 配置入口

| 配置面 | 入口 | 说明 |
| --- | --- | --- |
| 主服务环境变量 | `OCTOG_*` | 由 `src/bootstrap/config.rs` 的 `Config::from_env` 加载 |
| Signal / Notification Policy / Evolution | `OCTOG_SIGNAL_SOURCES_FILE` 指向的 YAML | 按单个严格 YAML 文档解析；未知键、缺失键或类型错误在启动前拒绝 |
| Supervisor | `octog-supervisor run|anchor --config <file>` | 一份严格 YAML 文档：顶层为 `supervisor` 映射，可选 `probe` 子映射；不提供 TOML 兼容层 |

示例模板见 [config/octog.example.env](../config/octog.example.env)。仓库不提供完整生产配置；
没有认证和 TLS，不要把服务暴露到公网。

## 环境变量

### 基础服务与 Agent 校验

| 变量 | 默认 | 语义 |
| --- | --- | --- |
| `OCTOG_DATA_DIR` | `~/.octog/workspace` | 运行数据目录。建议使用绝对路径。显式设置的相对路径按进程当前工作目录解析。需要使用默认值时，如果找不到绝对路径形式的用户主目录，服务启动失败。 |
| `OCTOG_HOME` | `~/.octog` | `octog agents validate` 在 `$OCTOG_HOME/plugins` 中查找用户插件。未设置或值为空时使用默认值。相对路径按进程当前工作目录解析。此设置不影响 `OCTOG_DATA_DIR`。 |
| `OCTOG_SERVICE_BIND` | `127.0.0.1:8080` | HTTP 监听地址。默认是 loopback；代码不拒绝非 loopback 值，部署必须显式保证 loopback-only |
| `OCTOG_SERVICE_SHUTDOWN_TIMEOUT_MS` | `10000` | 优雅停机预算，必须大于 0。完整停机最长约为该值的 3 倍 |
| `OCTOG_BOOT_ID` | 随机生成 | 32 位十六进制 boot identity。Supervisor 可注入；普通部署无需设置 |
| `OCTOG_COMMIT` | 编译期注入，缺省 `unknown` | `/healthz` 报告的构建提交。Supervisor 的预期身份检查要求它是 40 位小写十六进制 |

上述两个默认值中的 `~` 取第一个可用的用户主目录绝对路径。Windows 先检查 `USERPROFILE`，再检查
`HOME`。POSIX 先检查 `HOME`，再检查 `USERPROFILE`。如果找不到绝对路径，校验命令会跳过默认用户插件目录。

### 双引擎与模型提供方

引擎 ID 必须是 `<acp|llm>:<name>`。默认路由由 `OCTOG_ENGINE_CHAT` 与 `OCTOG_ENGINE_TASK` 决定；
未设置时使用内置默认值。模型提供方是可选的：只给 endpoint 或只给 model 都会在启动前拒绝。

| 变量 | 语义 |
| --- | --- |
| `OCTOG_ENGINE_CHAT` | Interactive Track 首选 Engine |
| `OCTOG_ENGINE_TASK` | Background Track 首选 Engine |
| `OCTOG_ENGINE_FALLBACK_CHAT` | Interactive Track fallback |
| `OCTOG_ENGINE_FALLBACK_TASK` | Background Track fallback |
| `OCTOG_LLM_BASE_URL` / `OCTOG_LLM_MODEL` | Interactive Track 模型提供方，两者必须一起设置 |
| `OCTOG_LLM_TASK_BASE_URL` / `OCTOG_LLM_TASK_MODEL` | Background Track 模型提供方，两者必须一起设置 |
| `OCTOG_LLM_PROVIDER` / `OCTOG_LLM_TASK_PROVIDER` | 只允许 `openai` 或 `openai-compatible` |
| `OCTOG_LLM_API_KEY_ENV` / `OCTOG_LLM_TASK_API_KEY_ENV` | 存放 API key 的变量名；不能在 octog 配置里放 key 值 |

被 `OCTOG_LLM_API_KEY_ENV` 或 `OCTOG_LLM_TASK_API_KEY_ENV` 命名的变量必须真实存在于进程环境中。
在 Supervisor 下运行时，它们和这些选择器本身都必须显式列入 `child_env`；漏掉会导致子进程没有
模型 Engine，而不是静默使用空 key。

## Signal、Notification Policy 与 Evolution 文件

设置 `OCTOG_SIGNAL_SOURCES_FILE` 后，octog 从一个 UTF-8 YAML 文件读取三个严格配置面。文件可以只包含
其中一部分；`evolution` 映射存在时，对应能力才会装配到 Composition，但仍然没有 HTTP 入口。

### `signal_sources`

| 字段 | 适用 kind | 语义 |
| --- | --- | --- |
| `id` | 全部 | 必填、唯一、经过验证的 source 标识 |
| `kind` | 全部 | 只允许 `directory` 或 `feed` |
| `root` | `directory` | 必填目录根 |
| `feed_url` | `feed` | 必填 HTTPS feed URL |
| `urgency` | 全部 | 可选 `normal`（默认）或 `urgent` |
| 目录限额 | `directory` | 见源码常量；轮询、文件数、大小、深度和总字节数都有上限 |

未知字段不会被视为扩展点；跨 kind 使用错误字段也会拒绝启动。

目录源的 `max_files_per_poll` 只统计成功计算哈希的文件，包括空文件（RFC 0229 §2）。
跳过的文件不占用这一额度，但计入目录枚举上限 `max_dir_entries_per_poll`，跳过前已读取的字节也计入
`max_total_bytes`。超过枚举上限时，本轮轮询返回 `TooLarge`，不提交任何状态。

目录扫描跳过候选文件后，断点会越过该路径，本轮清单不记录该文件，也不发送信号。
若文件可在新一轮预算内读完、仅本轮剩余预算不足，则留待续扫。续扫完成后的下一次全量扫描
会重新检查跳过的路径。可通过跳过计数排查文件持续超过单文件限额等问题。
轮询取消或读取不可靠时，保留上一次成功轮询的计数和断点。

### `notification_policy`

所有字段可选，但一旦出现就按 RFC 0246 校验：`threshold`、`min_delta`、`normal_delta`、
`urgent_delta`、`dismiss_penalty`、`cooldown_secs`、`daily_quota`、`priority_cap`，以及
`notification_policy.quiet_hours` 的 `start`、`end`、`utc_offset`。时间和 UTC 偏移必须是规定格式，偏移范围
有限制。畸形 quiet gate 在 watcher 启动前失败。

### `evolution`

`evolution`、`evolution.tool` 和 `evolution.core` 的完整契约由 RFC 0268 固定。关键运行规则：

- 四个根路径都必须相对 `OCTOG_DATA_DIR` 且解析后仍严格位于数据目录内。
- `worktree_root` 额外要求向上找不到任何 `.git`；因此 data directory 不能放在源代码仓库内。
- `evolution.core.stable_commit` 必填且是 40 位十六进制；`allowed_paths` 必填、非空且禁止覆盖
  Supervisor 路径。
- Skill 写入 `skills_dir`；Tool 注册表写入 `tools_registry`；Core 使用 `worktree_root`。
- 这些能力只通过 Composition 专用访问器使用，没有 HTTP 入口或自动触发器。

完整字段、默认值、失败语义和审计边界见
[docs/rfcs/0268-phase21-controlled-evolution.md](rfcs/0268-phase21-controlled-evolution.md)。

## Supervisor 配置

`run` 和 `anchor` 共用同一份配置文件。生产示例与逐字段说明见
[DEPLOYMENT.zh-CN.md](DEPLOYMENT.zh-CN.md)「进程 Supervisor」。摘要：

- 必填：`managed_root`、`checkout`、`child_command`、`bind`；`run` 还需要可执行的
  `rebuild_command`。
- `bind` 必须等于转发给子进程的 `OCTOG_SERVICE_BIND`。
- `child_env` 是子进程唯一白名单。Windows 默认额外注入 `SystemRoot`；`OCTOG_SUPERVISOR_*` 永不转发。
- 被选择器命名的 key 变量必须与选择器一起列出；否则对应配置不会到达子进程。
- 路径不得包含空格；Windows 上 `.cmd` / `.bat` 不会被解析，需要写完整可执行文件路径。
- 在受管检出内并发编辑不受支持。

## 错误定位

配置错误只输出键名、字段名和脱敏原因，不输出路径值、凭据或请求体。常见退出码与处理步骤见
[TROUBLESHOOTING.zh-CN.md](TROUBLESHOOTING.zh-CN.md)。主服务退出码 `2` 表示配置加载或校验失败。
