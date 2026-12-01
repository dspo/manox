# Lean headless embed：把 manox 静态链进宿主进程

> 面向把 manox 当库内嵌的宿主（GPUI 桌面、napi addon、Qt/C++ 桌面等）。
> 本文描述「lean embed 边」的 feature 面与编译门禁；协议语义见
> [ahp-architecture.md](ahp-architecture.md)。

## 1. 什么是 lean embed 边

manox 的宿主半边（`manox-ahp` + `manox-ahp-runtime` + `manox-session-core` +
`manox-agent` + `manox-harness`）可以在**进程内**装配，经 `AhpRuntime::inproc()`
/ `Host::accept` 拿一对内存 transport，宿主自己实现 `ahp::Transport` 把帧搬进
自己的 UI 运行时。这条腿**不绑端口、不起 HTTP/WS 网关**——网关（`cx web` 的
loopback `/ahp`）是另一条可选腿。

lean embed 的目标：**静态链进宿主二进制时，不携带宿主用不到的子系统**。
对 Qt/C++ 宿主尤其重要——单二进制单进程交付，axum/hyper 服务栈、MCP、
terminal 拒绝面等都不该进二进制。

## 2. feature 面（选择住在每个消费边）

workspace 根对 `manox-agent` / `manox-session-core` / `manox-ahp-runtime` /
`manox-harness` 声明 `default-features = false`，把子系统选择下放到每个消费边。
各 crate 的 feature：

| crate | feature | 承载 | lean 时 |
|---|---|---|---|
| `manox-session-core` | `ws-gateway` | `src/ws/` loopback 网关（axum）+ `manox-ahp/axum-ws` + `manox-ahp-runtime/ws-gateway` | 关 → 无 axum |
| `manox-session-core` | `mcp` | agent 侧 registry + ahp-runtime 侧 start/stop | 关 → 无 rmcp |
| `manox-ahp-runtime` | `ws-gateway` | `AhpRuntime::router()`（axum `/ahp` helper） | 关 → 无 axum |
| `manox-ahp-runtime` | `terminal` | terminal 通道拒绝面（无 PTY） | 关 → 路由层拒绝 |
| `manox-ahp-runtime` | `mcp` | customizations 种子 + start/stop | 关 → 无 rmcp |
| `manox-ahp` | `axum-ws` | axum WebSocket transport arm | 关 → 无 axum |
| `manox-harness` | `codemode` | ToolsPipe 工具（内核侧，QuickJS） | 关 → 无 QuickJS |
| `manox-agent` | `mcp` | MCP client registry | 关 → 无 rmcp |
| `manox-agent` | `codemode` | ToolsPipe 工具（QuickJS，经 harness passthrough） | 关 → 无 QuickJS |
| `manox-agent` | `goal` | GoalBridge/goal 工具/driver rounds（GoalCapability seam 之后的逻辑） | 关 → seam 之外的目标逻辑缺席，类型/fold 保留 |
| `manox-agent` | `web` | WebExplore 浏览器套件 + web_fetch（suite 切换机械保留） | 关 → 工具缺席，capability seam handler 保留 |
| `manox-agent` | `plugins` | 插件 registry/marketplace/lifecycle hooks（plugin_surface seam 之后的逻辑） | 关 → surface 扫空，registry 机械缺席 |
| `manox-providers` | `remote-models` | 远程模型目录拉取（reqwest/url） | 关 → 仅本地配置 |

直连消费边（如 `manox-napi`）的 `default` 必须把这些域 passthrough 全带上
（否则 workspace 的 `default-features = false` 边会静默缩水）。

`manox-napi` 是这套 passthrough 模式的现成范例：`default` 携带完整 runtime，
内嵌者 `--no-default-features` 后只重新启用自己服务的子系统。

## 3. ws-gateway 共选（本 PR 修复的泄漏）

`manox-session-core` 曾在依赖行**无条件**强开 `manox-ahp-runtime/ws-gateway`：

```toml
manox-ahp-runtime = { workspace = true, features = ["ws-gateway"] }  # 旧：泄漏
```

后果：即使消费边关掉 session-core 的 `ws-gateway`，ahp-runtime 的 `router()`
arm 仍被编译，axum 进每一个 lean embed 二进制——与 feature 注释宣称的
「opting out drops the axum/hyper server stack」矛盾。

而 session-core 自己的 `ws/` listener **自挂 upgrade gate**（token + origin
校验），直接用 `manox_ahp::transport::axum_ws::serve`，**从不调用**
`AhpRuntime::router()`。所以那个 arm 对 session-core 纯属多余。

修复：把 `manox-ahp-runtime/ws-gateway` 改为随 session-core 的 `ws-gateway`
feature **共选**：

```toml
manox-ahp-runtime = { workspace = true }
ws-gateway = ["dep:axum", "manox-ahp/axum-ws", "manox-ahp-runtime/ws-gateway"]
```

- full build（session-core 默认 `ws-gateway` on）：`router()` 仍在，下游
  （`cx web`）行为不变。
- lean embed（`--no-default-features`）：axum 彻底不进依赖图。

## 4. 编译门禁

`script/gates.sh` 的 `libs` leg 第三半 + CI `build.yml` 的 `Lean embed core
check` 守住这条边：

```sh
cargo check -p manox-session-core -p manox-ahp-runtime -p manox-ahp \
    --no-default-features --lib
```

它证明 lean embed core 在**无 axum、无 MCP、无 terminal** 的形状下编译通过。
验证 axum 确实缺席：

```sh
cargo tree -p manox-session-core --no-default-features -e normal | grep -i axum
# 期望：无输出
```

## 5. 已门控的域（本 PR）

以下域已在本 PR feature 化（默认 on；`manox-agent` 的
`codemode` / `goal` / `web` / `plugins` 四 feature；codemode 经 harness
passthrough 到 `manox-tools-pipe`，napi 直连边同样 passthrough，见 §2）：

- codemode / tools-pipe（QuickJS；最大二进制死重）
- browser suites / WebExplore + web_fetch（`web`）
- goal（持久自治；GoalCapability seam）
- plugins / marketplaces / lifecycle hooks（`plugins`；plugin_surface seam）

Title 旁路 agent 已在上游退役（#1031，titles 走 OSC 2）；审批无 reviewer
旁路（`approval.rs` 是纯模式门）——两者无需门控。

门控这些域**只作用于逻辑层**（driver/tools/通道 + 重依赖），**不作用于
journal schema 层**。`core/session/event` 的域事件 payload 是 opaque
`JsonValue`/基本类型，零依赖域逻辑模块——所以词汇由构造恒全：lean build
仍认识全部事件、能 fold 任何 journal，被关域的行只是「不生产」而非「不认识」。
**无需兼容契约、无需隔离状态根、无需版本轴**；严格拒收只对真正未知的行生效。

结构原则：feature 门控作用于逻辑层（生产/服务），永不作用于 schema 层
（识别/fold）。后续剪裁 PR 须尊重这条既有解耦，并加结构门禁防止 typed
payload 漏进 schema 层重新耦合。

## 6. 承重件（不可剪）

`supervisor`（subagent/MCP 进程总线）、`brush`（bash 引擎）、`sandbox`
（安全边界）、`image`（附件）、`tera`（提示词）、`rusqlite`（对象库）、
`manox-workspace`（session-core 硬依赖）是核心，lean build 也保留。
