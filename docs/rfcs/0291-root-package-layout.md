---
title: "RFC 0291: Repository Layout — The Product Package at the Root"
description: "仓库布局提案：把产品包迁到仓库根目录并改名为 octog，crates/ 只保留需要隔离的 octog-supervisor；archcheck 同时发现根包与 crates/ 下的产品 crate。"
---

简体中文 | [English](0291-root-package-layout.en.md)

- Proposal Name: `root_package_layout`
- Start Date: 2026-12-20
- RFC PR: [octog/octog#291](https://github.com/octog/octog/pull/291)
- Tracking Issue: [octog/octog#289](https://github.com/octog/octog/issues/289)
- Supersedes: [#276](https://github.com/octog/octog/issues/276)（仓库布局重排提案，已按本 RFC 关闭）

# Summary

仓库当前的 Cargo 布局是虚拟 workspace + `crates/octog-core`。`octog-core` 含全部六层
（`contracts`、`kernel`、`domain`、`runtime`、`adapters`、`bootstrap`）、`migrations/` 与
`tests/`，它就是整个产品而不是「核心」；而仓库根目录已经承担项目根的角色
（`[workspace.metadata.octog] phase`、`[workspace.dependencies]`、`.sqlx/`），却靠
`default-run = "octog"` 这类 workaround 让根目录命令可用。

本 RFC 把产品包迁到仓库根目录并改名为 `octog`：

```text
octog/
├── Cargo.toml          # [package] name = "octog" + [workspace]
├── build.rs
├── src/                # contracts / kernel / domain / runtime / adapters / bootstrap
├── migrations/
├── tests/
├── crates/
│   └── octog-supervisor/   # 需要与业务 Runtime 隔离的产品 crate（RFC 0269）
└── tools/archcheck/
```

`crates/` 从此只放需要隔离的产品 crate。架构门禁的发现规则同步改为「根 `Cargo.toml`
声明了 `[package]` 时根目录是一个产品 crate，加上 `crates/` 下每个声明了 `Cargo.toml`
的目录」，并对新规则配语料与负控。

# Motivation

1. **名字描述产品而非构建工具。** `crates/` 是 Cargo 术语；在只有产品包时它不承载信息，
   而 `octog-core` 的 `-core` 暗示一个并不存在的 core/periphery 划分。
2. **根目录就是项目根。** `phase`、`[workspace.dependencies]`、`.sqlx/`、`Cargo.lock` 都
   在根目录；`sqlx::migrate!("./migrations")` 与 `CARGO_MANIFEST_DIR` 的路径推导在根包下
   变成「manifest 目录 = workspace」，不再需要 `../..`。
3. **去掉 `default-run` workaround。** 根包是 `cargo run` 在根目录的默认对象。
4. **路径短一段。** `src/runtime/` 代替 `crates/octog-core/src/runtime/`。

# Goals

- 一个机械可验证的 PR 完成迁移；不改任何状态机、锁、审批、账本不变量，不改 Phase 范围
  （`phase = 22` 不变），不新增依赖。
- 门禁对新布局 fail-closed：根包必须被扫描；根包缺 `src/` 必须失败；没有根包且 `crates/`
  为空必须失败。
- Supervisor 隔离（RFC 0269 §11 R1–R4）语义不变：R2 的业务依赖名由 `octog-core` 改为
  `octog`，其余规则不动。

# Non-goals

- 不按层拆 crate（`octog-contracts` 等）。分层边界继续由 archcheck 按路径判定；拆 crate
  需要内部 crate 豁免、每 crate 一行 phase 表与独立 RFC，留待有门禁漏放或出现第三个产品
  crate 时再议。
- 不改 `crates/octog-supervisor` 与 `tools/` 的位置；`tools/archcheck` 必须留在 `tools/`
  （发现规则是「根包 + `crates/` 直接子目录中含 `Cargo.toml` 的目录」，`tools/` 不在其中）。
- 不重录与布局无关的历史语料：`tools/archcheck/tests/fixtures/v*` 里的合成树继续使用
  `crates/octog-core` 作为**合成**产品 crate 名，它们证明的是 `crates/*` 发现规则仍然成立。
- RFC 0268 / 0269 等历史设计记录原本保留 `octog-core` 字样；项目尚未发版、没有历史包袱，
  后续由 #75 统一改为现行名称与路径。

# Design

## 1. 根包 manifest

根 `Cargo.toml` 同时声明 `[package]`（`name = "octog"`，`[lib] name = "octog"`，
`[[bin]] name = "octog"`）与 `[workspace]`（`members = ["crates/octog-supervisor",
"tools/archcheck"]`）。`[workspace.package]`、`[workspace.dependencies]`、
`[workspace.metadata.octog]` 原样保留；产品包的依赖表搬到根 manifest。
`Cargo.lock` 的变化只是包名重命名与按名字排序。

## 2. 源码、测试与迁移路径

`src/`、`tests/`、`migrations/`、`build.rs` 整体 `git mv` 到根目录，`git log --follow`
保留历史。需要同步的点：

- 库 crate 名 `octog_core` → `octog`（`use octog::…`）。
- `CARGO_MANIFEST_DIR/../..`（Core 源目录、E-01 检出、`primary_checkout` 判定）→
  `CARGO_MANIFEST_DIR`。
- Core `allowed_paths` 示例与测试由 `crates/octog-core/src/runtime/` 改为 `src/runtime/`；
  路径策略只按相对路径分段比较，不依赖 `crates/` 前缀。`FORBIDDEN_CORE_PATHS` 不变。
- Supervisor 的 `DEFAULT_REBUILD_COMMAND` 由 `-p octog-core` 改为 `-p octog`；
  `rebuild_command` 是运维可见的默认值（见「兼容性」）。

## 3. archcheck 发现规则

`product_crates(root)`：

1. 根 `Cargo.toml` 可解析且声明 `package.name` → 根目录是一个产品 crate（排在最前）；
2. `crates/` 下每个含 `Cargo.toml` 的目录 → 产品 crate（按目录排序）；
3. 两者都为空 → `no product crate found`，exit 1；
4. 任一产品 crate（含根包）缺 `src/` → `source directory not found`，exit 1。

虚拟根 manifest（无 `[package]`）不贡献 crate，所以既有 60 个语料一字不改；
`layer_of`、存储驱动放置、`main.rs` 根层规则、R1–R4 都以每个 crate 自己的 `src/` 为基准，
对根包无需改动。

## 4. 语料与负控

| 用例 | 证明 |
| --- | --- |
| `v58_supervisor_depends_on_core_denied`（重录） | 真实布局下根包被当作业务 Runtime，Supervisor 依赖它触发 R2 |
| `v61_root_package_layer_denied` | 根包的 `src/domain/` 依赖 `crate::runtime` 被报告 |
| `v62_root_package_missing_src` | 根包缺 `src/` 失败，而不是被当成「不是 crate」跳过 |

负控（`FIXTURES.md`）：只扫 `crates/` → `v61` 与 `v58` 变绿；把缺 `src/` 的根包当作无 crate
→ `v62` 的 stderr 变为 `no product crate found`。`EXPECTED_CASES = 63`。

# Alternatives considered

| 方案 | 结论 |
| --- | --- |
| A. #276 原文：`crates/octog-core` → `octog/` 目录 | 同样的改动面，却多出一个与仓库同名的目录；被本 RFC 严格支配 |
| C. 只做表面整理（`api/`、`scripts/`、`docs/{spec,rfcs,adr}/`） | `config/` 已存在，`api/`、`scripts/` 无内容可放，搬 `docs/` 会断链；等于不改 |
| D. 按层拆 crate | 唯一有结构收益的方案，但 `check_phase_dependencies` 无内部 crate 豁免、R2 需泛化为「除自身外的所有产品 crate」、每 crate 一行 phase 表；是门禁契约变更，需独立 RFC |

# Compatibility

- **二进制与命令行**：`octog` 二进制名、退出码、`/healthz` 不变。`cargo run` 在根目录
  行为不变；`cargo run -p octog-core` 不再存在，改为 `cargo run -p octog`。
- **库 crate 名**：下游 `use octog_core::…` 需改为 `use octog::…`。仓库 `publish = false`，
  没有外部下游。
- **Supervisor 默认 `rebuild_command`**：`cargo build --locked --release -p octog-core`
  → `cargo build --locked --release -p octog`。显式配置了 `rebuild_command` 的部署不受影响；
  用默认值的旧 Supervisor 配置文件配新检出需要在升级时一并更新（旧命令在新检出上会因
  包不存在而失败，fail-closed）。
- **Core `allowed_paths`**：用户配置里的 `crates/octog-core/src/runtime/` 需改为
  `src/runtime/`；旧值在新布局下匹配不到任何路径，Core 会拒绝而不是放行。
- **数据目录与迁移**：`migrations/` 内容与顺序不变；数据目录布局不变。

# Security

不引入新依赖、新权限面或新子进程。门禁仍是 fail-closed；Supervisor 隔离规则只改了被
禁止的业务包名。

# Traceability

验收：`cargo fmt --all -- --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、
`cargo test --locked --workspace`、`cargo run --locked --quiet -p octog-archcheck`，
证据记录在 Tracking Issue 的关闭评论。
