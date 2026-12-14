# ADR 0018：公共 NDJSON v1 协议、私有 control.sock 分离与 runner 协议 v2

- 状态：已接受
- 日期：2026-12-14
- 替代：ADR 0004（独立的第二个 resize socket 连接被单连接内联 `attach_resize` 替代）；更新 ADR 0008 / ADR 0010 中的 manager 公共接口与内部 runner 协议边界。

## 背景

此前 `served.sock` 使用 4 字节大端长度前缀 JSON 帧、与原始 PTY 字节切换的裸流协议、独立的第二个尺寸控制连接，以及混杂在公共协议中的 `ManagerHandoff` / `ManagerRelinquish` / `Shutdown` 生命周期运维操作。这导致：

1. 外部客户端（GUI、Web 网关、其他语言 SDK）难以直接对接 `served.sock`：需要手写二进制帧、处理裸字节切换和双连接 token 协调，也缺乏统一的结构化错误码与实时状态推送机制；
2. 公共业务操作与内部守护进程运维控制（handoff / relinquish / shutdown）共享同一 socket 和协议面；
3. TUI 需要每 250ms 轮询 `list` 刷新服务状态；
4. 内部 `runner_protocol` 累积了历史兼容包袱（`supports_start_stop`、旧 runner 轮询回退、`WireLaunchSpec` 兼容层），且错误仅靠自由文本字符串返回，难以向公共协议精确映射结构化错误码。

## 决策

完整的对外协议规范由 [docs/PROTOCOL.md](../PROTOCOL.md) 定义，核心架构决策如下：

- **公共协议 `served.sock` 全面切换为 NDJSON v1**：
  - 帧格式改为单行紧凑 JSON + `\n`（兼容 `\r\n`），客户端单行上限 `1 MiB`，服务端单行上限 `8 MiB`。
  - 统一封套：`version: 1`、`id`（非空字符串），以及 `Request`（`op` + `params`）、`Response`（`reply_to` + `ok` + `data`/`error`）、`Event`（`event` + `data`）三种形态；空参数/可选空值显式传 `null`；除配置兼容保留的 `restart` 策略值（`never | on-failure | always`）外，字段和枚举统一 `snake_case`。
  - 连接状态机收敛为 `Connected`（必须先完成 `hello` 握手）→ `Ready`（严格串行单在途 RPC）→ 专用 `Watch` 模式或专用 `Attach` 模式。
  - 暴露 12 个公共操作：`hello`、`list`、`get`、`enable`（`{kind: "directory"|"file", path}`）、`disable`、`start`、`stop`、`restart`、`history_list`、`history_chunk`、`watch`、`attach`（`{name, cols, rows}`）。
  - 提供 16 个稳定结构化错误码（如 `service_not_found`、`history_not_found`、`attach_busy`、`attach_crash_loop`、`invalid_config` 等），并保留 `Service.config_file: string | null` 与 `HistoryRecord.run_id`。
- **实时 `watch` 订阅采用按服务名合并的脏状态模型（State-based Coalescing）**：
  - `watch` 响应先返回全量 `services` 快照，随后推送 `service_updated`、`service_removed`、`manager_closing` 事件。
  - 每个订阅者维护按服务名索引的有界脏状态表（$O(N)$，仅保留每个服务的最新变更），既不会因慢消费引发 OOM 或阻塞 manager，也不会直接踢断慢客户端。
  - TUI 改为订阅 `watch` 流实时刷新，取代 250ms 轮询。
- **单连接双向 NDJSON + Base64 `attach`**：
  - 移除独立的 resize 控制 socket 与 opaque attach token；`attach` 成功后在同一连接上通过 `attach_output` / `attach_input`（标准 RFC 4648 Base64）/ `attach_resize` / `attach_detach` / `attach_closed` 交互。
  - 进入 `Attach` 模式后，S→C 只发送 `AttachServerEvent`（任何客户端协议错误均返回 `attach_closed(reason="error")` 并关闭连接）；`syncRowsCols: false` 时静默忽略初始尺寸与 `attach_resize`。
- **私有控制面分离至 `control.sock`**：
  - `shutdown`、`handoff`、`relinquish` 迁至 `$HOME/.local/state/served/runtime/control.sock`（权限 `0600`），同样使用 NDJSON 协议；公共 `served.sock` 对任何控制操作一律返回 `unknown_op`。
- **跨大版本升级采用一次性受控重启，同步升级内部 `runner_protocol` 至 v2**：
  - 不保留针对 `<= v0.18.0` 旧二进制 framed manager 或旧 v1 runner 的热升级/降级兼容层。
  - `scripts/install.sh` 与 `scripts/install-macos.sh` 通过检测 `served.sock` 存在而 `control.sock` 缺失识别旧协议实例，输出醒目提示并执行一次受控重启；同代升级（存在 `control.sock`）继续保留零停机 `handoff` / `relinquish`。
  - 内部 `runner_protocol` 升至 v2，引入结构化 `RunnerErrorCode`（`AttachBusy`、`NotRunning`、`HistoryNotFound`、`InvalidRequest`、`Internal`），并移除 `supports_start_stop`、旧 runner 轮询回退与 `WireLaunchSpec` 兼容层。

## 结果

`served.sock` 成为稳定、自描述、易于跨语言实现的公开本地协议，同时单连接 attach 与按服务合并的 `watch` 消除了双连接尺寸控制和 TUI 轮询开销；控制面隔离至 `control.sock` 且内部 runner 协议清理掉历史兼容包袱，整体实现更简洁清晰。跨协议大版本升级需经历一次受控重启，同代升级继续无感热替换。
