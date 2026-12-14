# ADR 0019：CLI `--output json` 对齐公开协议 v1、新增 `served get` 并移除 `history --json`

- 状态：已接受
- 日期：2026-12-14
- 更新：ADR 0018（公共 NDJSON v1 协议的 CLI 单次调用投影）；替代 ADR 0002 / ADR 0012 / ADR 0017 中的旧 CLI JSON 独立 DTO（`schema_version: 3`）、`history --json` 与泛化 `operation_failed` 错误分类。

## 背景

ADR 0018 将 `served.sock` 全面升级为公开 NDJSON v1 协议（[docs/PROTOCOL.md](../PROTOCOL.md)）后，CLI `--output json` 仍沿用一套独立的 `schema_version: 3` 封套与 DTO（`src/cli/output.rs`），导致两套本应同源的接口出现多处割裂：

1. **错误码全部坍缩**：协议层已具备 16 个结构化错误码与 `details`，但 CLI JSON 把所有运行期失败统一压扁为 `operation_failed`，脚本无法区分 `service_not_found`、`manager_unavailable`、`history_not_found` 或 `invalid_config`。
2. **变更命令丢弃返回体**：`enable`/`start`/`stop`/`restart` 在协议层已返回最新 `Service`，CLI JSON 却丢弃为空对象 `{}`，调用方不得不二次执行全量 `list`。
3. **重复 DTO 与命名漂移**：`src/cli/output.rs` 重复定义 `Service` 与 `Record`，并把 `HistoryRecord.run_id` 重命名为 `id`；无载荷命令返回 `{}` 而协议返回 `null`。
4. **缺少单服务查询且保留旧包袱**：CLI 缺少对齐协议 `get` 的子命令，同时保留了与 `--output json` 互斥的无封套 `served history --json`。

## 决策

- **CLI 输入保持普通命令行参数不变**，不引入 JSON stdin，也不提供 `--legacy` 兼容开关。
- **CLI `--output json` 收敛为 `PROTOCOL.md` v1 的单次调用投影**：
  - 封套字段统一为 `version: 1`（与 `PUBLIC_PROTOCOL_VERSION` 共享），去掉长连接专用的 `id` 与 `reply_to`：
    - 成功：`{"version":1,"ok":true,"data":...}`（无载荷命令显式返回 `null`）；
    - 失败：`{"version":1,"ok":false,"error":{"code":"...","message":"...","details":...}}`（复用 `protocol::ErrorObject`，无细节时 `details` 显式为 `null`）。
  - 删除 `src/cli/output.rs` 中重复的 `Service` 与 `Record` DTO，直接序列化 `protocol::Service`、`protocol::HistoryRecord`（统一使用 `run_id`）与 `protocol::ErrorObject`。
  - `enable`/`start`/`stop`/`restart` 直接透出协议返回的 `{"service": Service}`；`disable`/`shutdown`/`daemon --handoff|--relinquish` 返回 `data: null`。
  - `history` 聚合全文输出同步将 `id` 更名为 `run_id`。
  - `version`（及 `-V`/`--version`）、`edit --path`、`history --path` 保留各自本地载荷。
- **结构化错误透传**：
  - `served.sock` 与 `control.sock` 返回的 `ErrorObject`（`code`/`message`/`details`）原样透传至 CLI JSON。
  - CLI 侧细化 `invalid_arguments`（退出码 2）、`manager_unavailable`（socket 不可连，含 `details.socket`）、`service_not_found`（按当前目录未匹配到服务，含 `details.directory`）、`history_not_found`（本地未找到指定 `run_id`，含 `details.name`/`details.run_id`），其余本地 I/O 或环境错误归入 `operation_failed`。
- **新增 `served get [name]`，移除 `served history --json`**：
  - `served get [name]` 对齐协议 `get` op（省略 `name` 时按当前工作目录匹配），文本模式打印单行摘要，JSON 模式返回 `{"service": Service}`。
  - 删除无封套的 `served history --json`，统一由 `served history [name] --output json` 提供。

## 结果

`served.sock` 公开协议与 CLI `--output json` 共享同一套 `Service`、`HistoryRecord` 与 `ErrorObject` 模型，消除重复 DTO 与错误码信息丢失；调用方无需为单服务查询或变更后读取最新状态拉取全量 `list`。
