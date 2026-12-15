# `served` 外部协议规范（v1）

- **状态**：定稿（Draft Final）
- **协议版本**：`1`
- **适用范围**：`served` manager 对外 Unix Domain Socket 接口（供 `served` CLI/TUI 及第三方后端客户端共用）

---

## 1. 设计目标与边界

1. **传输与安全边界**：
   - 仅通过本机 Unix Domain Socket 暴露，不监听 TCP、不做协议层鉴权或加密。
   - 安全与多用户隔离完全由操作系统文件系统权限保证：
     - 运行时目录：`$HOME/.local/state/served/runtime/`（权限 `0700`）
     - 公开协议 socket：`$HOME/.local/state/served/runtime/served.sock`（权限 `0600`）
   - 远程开发或跨主机接入由外部隧道承担（例如 OpenSSH 原生支持 UDS 转发：`ssh -L /local/served.sock:/remote/.../served.sock`）。
2. **公开与内部物理隔离（双 Socket）**：
   - `served.sock` 仅暴露服务管理与观测能力（公开协议 v1）。
   - manager 自身运维原语（`shutdown` / `handoff` / `relinquish`）隔离在独立私有 socket `$HOME/.local/state/served/runtime/control.sock`（`0600`），不属于本公开规范契约（见附录 A）。
3. **CLI 语法糖不进入线协议**：
   - 协议层所有服务操作统一通过全局唯一的服务 `name` 定位（`enable` 除外）。
   - CLI 的「按当前目录操作」由 CLI 侧调用 `list` 自行匹配 `directory` 解析，不在协议中存在目录目标类型。
4. **TypeScript 友好约定**：
   - 全协议键名、操作名、事件名、错误码统一使用 `snake_case`（仅 `restart` 策略沿用既有配置值 `"never" | "on-failure" | "always"`）。
   - 可选/空载荷统一显式传输 `null`，不靠省略字段表达（例如无参请求 `"params": null`，无载荷成功响应 `"data": null`）。

---

## 2. 传输与分帧（NDJSON）

- **编码**：UTF-8。
- **分帧**：每条消息是一个紧凑的单行 JSON 对象（`{...}`），以单个 LF（`\n`，`0x0A`）结束。
  - 发送方**必须**只输出 `\n`，且 JSON 对象内不得包含未转义的换行符。
  - 接收方**应当**容忍行尾 `\r\n`（剥离末尾 `\r` 后解析）。
- **单行长度上限（含换行符）**：
  - Client → Server：`1 MiB`（`1_048_576` 字节）。超限时服务端返回 `frame_too_large` 错误并立即关闭连接。
  - Server → Client：`8 MiB`（`8_388_608` 字节），为包含大量服务 `output_tail` 的 `list`/`watch` 快照留出充足余量。
- **空行与非对象 JSON**：空行、非 UTF-8 字节、或顶层非 JSON 对象（如数组、字符串、数字）均视为帧错误，服务端返回 `invalid_json` 并关闭连接。

---

## 3. 版本与包封套

### 3.1 版本规则

- 本规范协议版本号为单一整数 `1`，**所有方向上的每一条 JSON 包根部都必须包含 `"version": 1`**。
- 不提供 `capabilities` 能力协商；协议发生结构性变更时直接递增版本号（`+1`），由客户端按版本号同步升级。
- 若任意消息缺少 `version` 或类型不是整数，返回 `invalid_request`；若 `version !== 1`，返回 `unsupported_version` 并关闭连接。

### 3.2 `id` 规则

- 所有包根部均携带 `"id": string`，必须为**非空不透明字符串**（推荐使用 UUIDv4 或 UUIDv7，服务端不强校验 UUID 格式）。
- 协议在 `Ready / RPC` 模式下为**单连接严格串行一问一答**（每次仅允许一个在途请求，服务端按接收顺序逐条处理并回包，响应永不乱序）。
- `id` / `reply_to` 用于请求-响应匹配校验与日志追踪，协议不依赖 `id` 的顺序或单调性。

### 3.3 三种包形

协议只有三种包，语义严格分离：

1. **请求包（Request，Client → Server）**
   - 带有 `"op"` 与 `"params"`。
   - **铁律**：每一条合法请求包**必然**对应服务端返回的一条 `reply_to` 响应包。
   ```json
   {"version":1,"id":"req-1","op":"start","params":{"name":"api"}}
   ```

2. **响应包（Response，Server → Client）**
   - 带有服务端生成的 `"id"`、回填请求的 `"reply_to"` 与布尔值 `"ok"`。
   - 成功时带 `"data"`（无载荷为 `null`）；失败时带 `"error"`。
   - 若请求在解析出有效 `id` 之前即触发帧/JSON 错误，`"reply_to"` 为 `null`。
   ```json
   {"version":1,"id":"srv-1","reply_to":"req-1","ok":true,"data":{"service":{...}}}
   ```
   ```json
   {"version":1,"id":"srv-2","reply_to":"req-1","ok":false,"error":{"code":"service_not_found","message":"service \"api\" is not managed","details":{"name":"api"}}}
   ```

3. **事件/流包（Event，双向单向消息）**
   - 带有 `"event"` 与 `"data"`，不含 `"reply_to"` 与 `"ok"`。
   - **铁律**：事件包**永远不期待回复**。用于 `watch`（S→C）和 `attach`（双向）。
   ```json
   {"version":1,"id":"evt-1","event":"service_updated","data":{"service":{...}}}
   ```

---

## 4. 连接状态机

每条 UDS 连接从 `Connected` 开始，遵循以下单向升级状态机：

```text
[Connected]
    │ 首包必须为 op = "hello"（否则，包括发送 event 包，均返回 handshake_required 并断开）
    ▼
[Ready / RPC 模式]
    │  • 严格一问一答（单在途、按序回包、永不乱序），同一连接可复用发多条 RPC
    │  • 重复发送 hello → 返回 invalid_state（不断开）
    │  • 发送 event 包 → 返回 invalid_request（不断开）
    │
    ├── op = "watch" 成功 ──▶ [Watch 模式（专职）]
    │                           • 服务端持续推送 watch 事件，不再接受 RPC
    │                           • 客户端关闭连接即取消订阅
    │                           • 客户端若继续发送任意包 → 返回 invalid_state 并断开
    │
    └── op = "attach" 成功 ─▶ [Attach 模式（专职）]
                                • 双向收发 attach 事件，不再接受 RPC
                                • 失败时停留在 Ready 模式
                                • 进入后 S→C 只发 AttachServerEvent；任何帧/JSON/版本/参数/非 attach 事件错误均发 attach_closed(reason="error") 后关闭连接
                                • 会话结束时服务端发 attach_closed 后关闭连接
```

---

## 5. 核心数据对象

### 5.1 `Service`

```json
{
  "name": "api",
  "directory": "/srv/api",
  "config_file": "/srv/api/.served.json5",
  "state": "running",
  "pid": 12345,
  "tty": true,
  "restart": "on-failure",
  "persist_logs": false,
  "attach_active": false,
  "output_tail": "listening on :3000\n"
}
```

| 字段 | 类型 | 说明 |
|---|---|---|
| `name` | `string` | 全局唯一服务名 |
| `directory` | `string` | 解析后的服务最终工作目录（绝对路径） |
| `config_file` | `string \| null` | 已加载的配置文件绝对路径；仅当目录软链接服务处于手动停止状态、配置文件在磁盘上暂时缺失并被 manager 接管时为 `null` |
| `state` | `"starting" \| "running" \| "restarting" \| "stopped" \| "failed"` | 当前运行状态 |
| `pid` | `number \| null` | 当前子进程 PID，未运行时为 `null` |
| `tty` | `boolean` | `true` 为 PTY 服务，`false` 为管道服务 |
| `restart` | `"never" \| "on-failure" \| "always"` | 重启策略 |
| `persist_logs` | `boolean` | 是否开启持久化日志 |
| `attach_active` | `boolean` | 当前是否存在活跃的 attach 会话 |
| `output_tail` | `string` | 当前运行经过清理的最近输出尾部（最多 2000 个字符） |

### 5.2 `HistoryRecord`

```json
{
  "run_id": "latest",
  "bytes": 4096,
  "current": true,
  "persisted": false
}
```

| 字段 | 类型 | 说明 |
|---|---|---|
| `run_id` | `string` | 历史运行标识（当前运行通常为 `"latest"`，归档为时间戳/轮转 ID） |
| `bytes` | `number` | 原始日志字节大小 |
| `current` | `boolean` | 是否为当前运行记录 |
| `persisted` | `boolean` | 是否落盘持久化（`false` 表示有上限的内存历史） |

---

## 6. 公开 RPC 操作清单（12 个 `op`）

### 6.1 `hello`（握手）

连接建立后的首包，用于确认协议版本与交换双方元信息。

- **Request `params`**：
  ```json
  {"client": {"name": "served-web-bff", "version": "0.1.0"}}
  ```
  或无客户端元信息时显式传 `null`：
  ```json
  {"client": null}
  ```
- **Response `data`**：
  ```json
  {"server": {"name": "served", "version": "0.19.0"}}
  ```

### 6.2 `list`

列出 manager 当前托管的所有服务，按 `name` 字典序升序排列。

- **Request `params`**：`null`
- **Response `data`**：`{"services": Service[]}`

### 6.3 `get`

查询单个受管服务的最新状态。

- **Request `params`**：`{"name": "api"}`
- **Response `data`**：`{"service": Service}`
- **常见错误**：`service_not_found`

### 6.4 `enable`

注册并启动一个服务配置。

- **Request `params`**：
  ```json
  {"kind": "directory", "path": "/srv/api"}
  ```
  或显式指定配置文件：
  ```json
  {"kind": "file", "path": "/srv/api/custom.json5"}
  ```
  - `kind`: `"directory" | "file"`（显式区分，服务端严格校验路径类型，不做猜测）
    - `"directory"`：要求 `path` 是已存在的绝对目录路径，按默认规则发现 `.served.json5`（或兼容 `.served.json`）。
    - `"file"`：要求 `path` 是已存在的绝对文件路径，直接按 JSON5 解析。
  - `path` 必须为绝对路径，否则返回 `invalid_request`。
- **Response `data`**：`{"service": Service}`
- **常见错误**：`invalid_request`、`invalid_config`、`service_already_exists`、`runner_unavailable`

### 6.5 `disable`

停止服务、销毁对应 runner 并移除启用注册（持久化磁盘日志保留，内存历史丢弃）。

- **Request `params`**：`{"name": "api"}`
- **Response `data`**：`null`
- **常见错误**：`service_not_found`

### 6.6 `start`

启动已停止的受管服务（若已在运行/启动/退避中则为无操作）；实际启动前重新加载并校验配置文件。

- **Request `params`**：`{"name": "api"}`
- **Response `data`**：`{"service": Service}`
- **常见错误**：`service_not_found`、`invalid_config`、`runner_unavailable`

### 6.7 `stop`

停止运行中的服务并取消自动重启，保留启用注册、runner 进程及其输出历史。

- **Request `params`**：`{"name": "api"}`
- **Response `data`**：`{"service": Service}`
- **常见错误**：`service_not_found`、`runner_unavailable`

### 6.8 `restart`

重新加载并校验配置文件、解除手动停止状态并重启服务进程（保留 runner 与历史）。

- **Request `params`**：`{"name": "api"}`
- **Response `data`**：`{"service": Service}`
- **常见错误**：`service_not_found`、`invalid_config`、`runner_unavailable`

### 6.9 `history_list`

枚举指定服务当前可读的全部历史运行记录。

- **Request `params`**：`{"name": "api"}`
- **Response `data`**：
  ```json
  {"service": "api", "records": [HistoryRecord, ...]}
  ```
- **常见错误**：`service_not_found`、`runner_unavailable`

### 6.10 `history_chunk`

分页读取指定历史运行的**清理后文本内容**（已移除不安全控制序列/ANSI 转义）。

- **Request `params`**：
  ```json
  {"name": "api", "run_id": "latest", "offset": 0, "limit": 49152}
  ```
  - `offset`：从 0 开始的字节偏移（非负整数）。
  - `limit`：请求读取的最大字节数（须 `> 0`，服务端可按上限截断）。
- **Response `data`**：
  ```json
  {
    "service": "api",
    "run_id": "latest",
    "offset": 0,
    "next_offset": 1024,
    "total_bytes": 1024,
    "total_lines": 28,
    "eof": true,
    "content": "..."
  }
  ```
- **常见错误**：`service_not_found`、`history_not_found`、`invalid_request`、`runner_unavailable`

### 6.11 `watch`（进入全量状态推送流）

订阅全部受管服务的实时状态变化。

- **Request `params`**：`null`
- **Response `data`**：`{"services": Service[]}`（按 `name` 排序的初始全量快照）
- 响应 `ok: true` 发出后，连接立即进入专职 `Watch` 模式，见第 7 节。

### 6.12 `attach`（进入双向终端/输出流）

附着到指定正在运行的服务。

- **Request `params`**：
  ```json
  {"name": "api", "cols": 120, "rows": 40}
  ```
  - `cols` / `rows`：初始终端尺寸。两者可同时为 `null`（沿用当前 PTY 尺寸）；若其一非 `null` 而另一为 `null`，或任意值 `<= 0`（或超出 `u16` 范围），返回 `invalid_request`。管道服务（`tty: false`）及配置了 `syncRowsCols: false` 的 PTY 服务静默忽略尺寸参数；初始尺寸同步按 best-effort 执行，不因瞬时竞态阻断 attach。
- **Response `data`**：
  ```json
  {"service": "api", "tty": true, "writable": true}
  ```
  - `tty`：是否为 PTY 服务。
  - `writable`：当前会话是否接受 `attach_input`（PTY 服务为 `true`；管道服务为 `false`，且允许多个只读观察者同时 attach）。
- **常见错误**：`service_not_found`、`service_not_running`、`attach_crash_loop`、`attach_busy`、`invalid_request`、`runner_unavailable`
- 响应 `ok: true` 发出后，连接立即进入专职 `Attach` 模式，见第 8 节。

---

## 7. `Watch` 模式事件（Server → Client）

进入 `Watch` 模式后，服务端在状态变化时持续推送以下 `event` 包：

| `event` | `data` | 语义 |
|---|---|---|
| `"service_updated"` | `{"service": Service}` | 服务新增（`enable`）或任意字段变更，客户端按 `service.name` 做幂等 upsert |
| `"service_removed"` | `{"name": string}` | 服务已被 `disable` 移除 |
| `"manager_closing"` | `{"reason": "shutdown" \| "handoff" \| "relinquish"}` | manager 即将关闭或移交；`handoff`/`relinquish` 提示客户端可短暂退避后重连（若连接严重背压阻塞超过有界刷新上限，服务端仍会关闭连接，客户端应同样将意外 EOF 视为可重连信号） |

**状态合并与慢客户端语义（State-based Coalescing）**：

- `watch` 传递的是最终一致的**最新状态快照**而非逐条日志增量。
- 服务端为每个 `watch` 订阅者维护按服务名去重的 $O(N)$ 脏状态集合（$N$ 为受管服务数），在独立发送任务中推送。
- 当客户端消费速度慢于状态变化频率（如高频 `output_tail` 输出或弱网隧道）时，同一服务的连续更新会自动合并为最新一份快照，跳过过期中间态，但保证最终状态与 `service_removed` 不丢失；服务端不会因消费慢而主动踢断连接，也不会阻塞 manager 主循环或其他客户端。

---

## 8. `Attach` 模式双向事件（NDJSON + Base64）

进入 `Attach` 模式后，所有终端/管道字节流与控制动作在同一条 NDJSON 连接上通过 `event` 包双向传输。

- **编码约定**：所有 `chunk` 字段均固定为 **RFC 4648 标准 Base64（带 `=` 填充）**，不再每包重复声明编码字段。
- **分块建议**：单条 `attach_output` / `attach_input` 的原始字节建议不超过 `32 KiB`（Base64 编码后约 `44 KiB`，远低于行上限）。
- **初始快照**：会话建立后，服务端首先将 runner 提供的当前运行清理后尾部快照（最多 48 逻辑行 / 16 KiB）与后续实时原始字节连续分块为 `attach_output` 发出。

### 8.1 Server → Client 事件

| `event` | `data` | 语义 |
|---|---|---|
| `"attach_output"` | `{"chunk": string}` | 服务输出的原始字节块（Base64） |
| `"attach_closed"` | `{"reason": "eof" \| "detached" \| "manager_closing" \| "error", "message": string \| null}` | 会话终止通知；服务端发出后随即关闭连接 |

### 8.2 Client → Server 事件

| `event` | `data` | 语义 |
|---|---|---|
| `"attach_input"` | `{"chunk": string}` | 发往服务 PTY 的输入字节块（Base64）。`writable: false` 或空 `chunk`（`""`）时服务端优先静默忽略（不做 Base64 解码）；其余场景 Base64 非法时服务端发 `attach_closed`（`reason: "error"`）并断开 |
| `"attach_resize"` | `{"cols": number, "rows": number}` | 同步终端窗口尺寸（`cols > 0 && rows > 0`，`u16` 范围）。管道服务及 `syncRowsCols: false` 服务静默忽略；非法尺寸发 `attach_closed`（`reason: "error"`）并断开 |
| `"attach_detach"` | `null` | 请求优雅分离；服务端释放附着状态、发 `attach_closed`（`reason: "detached"`）并关闭连接（客户端直接关闭 socket 也等价于分离） |

> **Attach 模式错误处理约定**：进入 `Attach` 模式后，服务端只向客户端发送 `AttachServerEvent`（`attach_output` 或 `attach_closed`），不再发送 `ErrResponse`。若客户端发送非法 JSON、超长帧、不支持的 `version`、RPC 请求包（`op`）或未知 `event`，服务端一律发送 `attach_closed`（`reason: "error"`，附带诊断 `message`）并关闭连接。

---

## 9. 错误码表（`error.code`）

### 9.1 协议与连接层

| `error.code` | 触发场景 | `details` | 服务端是否断连 |
|---|---|---|---|
| `frame_too_large` | 单行超过 `1 MiB` 上限 | `{"max_bytes": 1048576}` | **是** |
| `invalid_json` | 非合法 UTF-8、空行或非 JSON 对象 | `null` | **是** |
| `invalid_request` | 缺少必填字段、类型错误或参数取值非法 | `{"field": string}` 或 `null` | 握手期/缺 `id` 时是；其余否 |
| `handshake_required` | 未先完成 `hello` 即发送其他 `op` | `null` | **是** |
| `unsupported_version` | `version` 不受支持 | `{"supported_versions": [1]}` | **是** |
| `unknown_op` | 未定义的 `op` 名称 | `{"op": string}` | 否 |
| `invalid_state` | 当前连接状态不允许该消息（如重复 `hello` 或 `Watch` 模式发包） | `null` | `Watch` 模式是；`Ready` 模式否 |

### 9.2 服务与业务层（连接保持可用）

| `error.code` | 触发场景 | `details` |
|---|---|---|
| `service_not_found` | 指定的服务 `name` 未托管 | `{"name": string}` |
| `service_already_exists` | `enable` 时同名服务已注册 | `{"name": string}` |
| `invalid_config` | 配置路径类型不符、文件缺失、JSON5 语法或校验错误、`.env.served` 非法 | `{"path": string}` 或 `null` |
| `service_not_running` | `attach` 时服务未运行（且未达到崩溃循环阈值） | `{"name": string, "state": ServiceState}` |
| `attach_crash_loop` | `attach` 时服务处于近期崩溃循环 | `{"name": string, "recent_failures": number, "window_seconds": number, "latest_log": string \| null}` |
| `attach_busy` | TTY 服务已有活跃的 attach 写入客户端 | `{"name": string}` |
| `history_not_found` | `history_chunk` 指定的 `run_id` 不存在 | `{"name": string, "run_id": string}` |
| `runner_unavailable` | manager 无法连接、启动或通信对应 runner | `{"name": string}` |
| `internal_error` | 未分类的内部或 I/O 错误 | `null` |

---

## 10. 完整 TypeScript 类型定义

可直接供 TypeScript / Node.js 后端使用：

```ts
export const SERVED_PROTOCOL_VERSION = 1 as const;
export type ProtocolVersion = typeof SERVED_PROTOCOL_VERSION;

export type ServiceState =
  | "starting"
  | "running"
  | "restarting"
  | "stopped"
  | "failed";

export type RestartPolicy = "never" | "on-failure" | "always";

export interface Service {
  name: string;
  directory: string;
  config_file: string | null;
  state: ServiceState;
  pid: number | null;
  tty: boolean;
  restart: RestartPolicy;
  persist_logs: boolean;
  attach_active: boolean;
  output_tail: string;
}

export interface HistoryRecord {
  run_id: string;
  bytes: number;
  current: boolean;
  persisted: boolean;
}

export interface ClientMeta {
  name: string;
  version: string | null;
}

export interface ServerMeta {
  name: "served";
  version: string;
}

// ============================================================
// Requests (Client -> Server)
// ============================================================

interface BaseRequest<Op extends string, Params> {
  version: ProtocolVersion;
  id: string;
  op: Op;
  params: Params;
}

export type HelloRequest = BaseRequest<"hello", { client: ClientMeta | null }>;
export type ListRequest = BaseRequest<"list", null>;
export type GetRequest = BaseRequest<"get", { name: string }>;
export type EnableRequest = BaseRequest<
  "enable",
  { kind: "file" | "directory"; path: string }
>;
export type DisableRequest = BaseRequest<"disable", { name: string }>;
export type StartRequest = BaseRequest<"start", { name: string }>;
export type StopRequest = BaseRequest<"stop", { name: string }>;
export type RestartRequest = BaseRequest<"restart", { name: string }>;
export type HistoryListRequest = BaseRequest<"history_list", { name: string }>;
export type HistoryChunkRequest = BaseRequest<
  "history_chunk",
  { name: string; run_id: string; offset: number; limit: number }
>;
export type WatchRequest = BaseRequest<"watch", null>;
export type AttachRequest = BaseRequest<
  "attach",
  { name: string; cols: number | null; rows: number | null }
>;

export type RequestPacket =
  | HelloRequest
  | ListRequest
  | GetRequest
  | EnableRequest
  | DisableRequest
  | StartRequest
  | StopRequest
  | RestartRequest
  | HistoryListRequest
  | HistoryChunkRequest
  | WatchRequest
  | AttachRequest;

// ============================================================
// Responses (Server -> Client)
// ============================================================

export interface OkResponse<Data> {
  version: ProtocolVersion;
  id: string;
  reply_to: string;
  ok: true;
  data: Data;
}

export type ErrorObject =
  | { code: "frame_too_large"; message: string; details: { max_bytes: number } }
  | { code: "invalid_json"; message: string; details: null }
  | { code: "invalid_request"; message: string; details: { field: string } | null }
  | { code: "handshake_required"; message: string; details: null }
  | {
      code: "unsupported_version";
      message: string;
      details: { supported_versions: number[] };
    }
  | { code: "unknown_op"; message: string; details: { op: string } }
  | { code: "invalid_state"; message: string; details: null }
  | { code: "service_not_found"; message: string; details: { name: string } }
  | { code: "service_already_exists"; message: string; details: { name: string } }
  | { code: "invalid_config"; message: string; details: { path: string } | null }
  | {
      code: "service_not_running";
      message: string;
      details: { name: string; state: ServiceState };
    }
  | {
      code: "attach_crash_loop";
      message: string;
      details: {
        name: string;
        recent_failures: number;
        window_seconds: number;
        latest_log: string | null;
      };
    }
  | { code: "attach_busy"; message: string; details: { name: string } }
  | {
      code: "history_not_found";
      message: string;
      details: { name: string; run_id: string };
    }
  | { code: "runner_unavailable"; message: string; details: { name: string } }
  | { code: "internal_error"; message: string; details: null };

export interface ErrResponse {
  version: ProtocolVersion;
  id: string;
  reply_to: string | null;
  ok: false;
  error: ErrorObject;
}

export interface ResponseDataMap {
  hello: { server: ServerMeta };
  list: { services: Service[] };
  get: { service: Service };
  enable: { service: Service };
  disable: null;
  start: { service: Service };
  stop: { service: Service };
  restart: { service: Service };
  history_list: { service: string; records: HistoryRecord[] };
  history_chunk: {
    service: string;
    run_id: string;
    offset: number;
    next_offset: number;
    total_bytes: number;
    total_lines: number;
    eof: boolean;
    content: string;
  };
  watch: { services: Service[] };
  attach: { service: string; tty: boolean; writable: boolean };
}

export type ResponseFor<Op extends keyof ResponseDataMap> =
  | OkResponse<ResponseDataMap[Op]>
  | ErrResponse;

export type AnyResponsePacket =
  | OkResponse<ResponseDataMap[keyof ResponseDataMap]>
  | ErrResponse;

// ============================================================
// Events (Unidirectional Streams)
// ============================================================

interface BaseEvent<Name extends string, Data> {
  version: ProtocolVersion;
  id: string;
  event: Name;
  data: Data;
}

export type WatchEvent =
  | BaseEvent<"service_updated", { service: Service }>
  | BaseEvent<"service_removed", { name: string }>
  | BaseEvent<
      "manager_closing",
      { reason: "shutdown" | "handoff" | "relinquish" }
    >;

export type AttachServerEvent =
  | BaseEvent<"attach_output", { chunk: string }>
  | BaseEvent<
      "attach_closed",
      {
        reason: "eof" | "detached" | "manager_closing" | "error";
        message: string | null;
      }
    >;

export type AttachClientEvent =
  | BaseEvent<"attach_input", { chunk: string }>
  | BaseEvent<"attach_resize", { cols: number; rows: number }>
  | BaseEvent<"attach_detach", null>;

export type ServerPacket = AnyResponsePacket | WatchEvent | AttachServerEvent;
export type ClientPacket = RequestPacket | AttachClientEvent;
```

---

## 附录 A：内部控制通道与升级边界（非公开规范）

> 本节仅记录 `served` 自身的实现边界，第三方客户端**不应**连接 `control.sock`，亦不对其提供稳定性承诺。

### A.1 独立内部控制 Socket

- 路径：`$HOME/.local/state/served/runtime/control.sock`（权限 `0600`）。
- 承载原语：
  - `shutdown`（`served shutdown` / `systemd ExecStop`）：通知订阅者 `manager_closing { reason: "shutdown" }`，停止全部受管 runner 并退出 manager。
  - `handoff { executable }`（`served daemon --handoff` / `systemd ExecReload`）：校验绝对可执行文件路径，通知订阅者 `manager_closing { reason: "handoff" }`，清理 socket 后 `exec` 新二进制，保持全部 runner 存活。
  - `relinquish`（`served daemon --relinquish` / 安装器升级）：通知订阅者 `manager_closing { reason: "relinquish" }`，清理 socket 并退出，保持全部 runner 存活以便新 manager 接管。
- 内部同样使用 NDJSON 编解码与相同封套结构，但版本与演进完全独立于公开 `served.sock` v1。

### A.2 升级边界（不保留 `<= v0.18.0` 跨代热升级）

- **跨代升级（`<= v0.18.0` → 新协议版）直接重启，不做跨代热接管**：
  - 新客户端与新 manager **零旧协议兼容代码**（不保留 4 字节长度前缀 v9–v12 的回退握手）。
  - 安装/升级脚本（`scripts/install.sh`、`scripts/install-macos.sh`）检测到旧版 manager（无 `control.sock` 或 handoff 不可用）时，执行一次受控重启并输出醒目提示，说明旧版服务会被重启一次；重启后所有合规软链接服务自动恢复。
- **同代升级（新协议版之后）继续支持无感热升级**：
  - 后续同代版本升级继续通过 `control.sock` 执行 `handoff` / `relinquish`，保持所有 runner 与受管服务 PID 不变。
- **内部 `runner_protocol` 同步升级至 v2**：
  - 既然不再接管 `<= v0.18.0` 的旧 runner，内部 `runner_protocol` 一并升至 v2：增加结构化错误码（精准映射 `attach_busy`、`history_not_found`、`service_not_running`），移除历史兼容包袱（`supports_start_stop`、旧 runner 轮询回退、`WireLaunchSpec` 兼容层）。
