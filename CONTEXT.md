# served 项目上下文

状态：已确认。本文记录个人非关键服务部署、attach、输出历史和服务安装行为。

## 术语表

- **个人非关键服务**：停止后不会影响主机登录、排查和恢复的个人服务。该术语描述故障
  影响，不描述 CPU、内存或代码规模。
- **部署已有项目目录**：用户先准备项目目录、启动命令和依赖，served 再负责让该命令长期
  运行。代码上传、构建和依赖安装不属于 served 的部署职责。
- **第二屏**：终端备用屏幕，不是 manager 的输出历史，也不是嵌套的终端模拟器。
- **TTY 服务**：配置为 `tty: true`、由 runner 持有 PTY 的服务。它的 attach 会话支持双向
  通信，但同时只有一个写入者。
- **管道服务**：配置为 `tty: false` 的服务。它的 attach 会话只显示实时输出。
- **PTY 尺寸同步**：活动的 TTY attach 客户端把终端 rows 和 cols 应用到 runner 持有的
  PTY。该行为由 `syncRowsCols` 控制，不会回放终端屏幕状态。
- **Attach**：TUI 的 `a` 操作和 `served attach [name]` 命令使用的同一种单连接 NDJSON v1 终端/管道流会话（`attach_output` / `attach_input` / `attach_resize` / `attach_detach` / `attach_closed`）。
- **输出历史**：runner 按每次进程运行记录的 stdout/stderr 或 PTY 输出。它不是 shell
  命令历史，也不能回放成终端屏幕。
- **历史位置**：TUI 显示的从 1 开始的逻辑行位置 `current/total`。它统计清理后的
  `str::lines()` 记录，不统计视觉换行。
- **Attach 快照**：当前运行的清理后输出尾部，只显示最近 48 个逻辑行，最多 16 KiB。
  它不是终端状态回放。
- **持久化日志**：固定 HOME 状态目录下的完整 raw 运行日志文件。非持久化日志是有上限的
  内存运行记录。
- **近期崩溃循环**：runner 在滚动 60 秒内记录到至少 3 次非成功退出，或 worker 启动、
  运行错误。
- **Runner**：隐藏的 `served runner` 进程。它负责一个服务的进程、PTY、输出历史、
  重启循环和私有 runner socket。
- **System service 实例**：可选的 Linux 集成，由共享的 `served@.service` 模板实例化为
  `served@<user>.service`，由 system manager 管理，不是 `systemd --user` unit。
- **LaunchDaemon 实例**：可选的 macOS 集成，使用
  `io.github.tunafish2k.served.<uid>` 标识，由 system launchd 管理，但以安装用户身份运行。
- **安装用户**：运行某个 manager 的普通用户。外部守护程序和该 manager 的所有受管子
  进程都使用该身份；一台主机可以有多个相互隔离的安装用户。
- **固定 HOME 路径**：配置使用 `$HOME/.config`，状态使用 `$HOME/.local/state`。
  `XDG_CONFIG_HOME`、`XDG_STATE_HOME` 和 `XDG_RUNTIME_DIR` 不会改变 served 的路径。
- **安装用户 home**：已安装 system service 使用的规范 home。该用户直接运行
  `served daemon` 时也使用相同的 `$HOME` 路径。主动覆盖 `HOME` 不在支持范围内。
- **服务配置文件**：可显式指定任意文件名；自动查找首选 `.served.json5`；`.served.json` 是弃用的兼容文件名。两个文件
  同时存在时只使用 `.served.json5`，且不会因它无效而回退。
- **旧版 served 环境文件**：服务配置旁边可选的 `.env.served`。它是 dotenv 兼容
  回退输入；项目 `.env` 不属于 served 配置。
- **受管服务**：所有受管服务均由静态配置文件定义，并通过 `$HOME/.config/served/enabled/<name>`
  下的纯软链接注册（指向服务目录或显式配置文件）。manager 启动时恢复所有合规软链接服务。

## 已确认的决策

- ADR 0019 将 CLI `--output json` 收敛为 `PROTOCOL.md` v1 的单次调用投影：
  - 封套统一使用 `version: 1`（无 `id`/`reply_to`）、直接复用 `protocol::Service`、`protocol::HistoryRecord`（`run_id`）与 `protocol::ErrorObject`（透传结构化错误码与 `details`，无载荷与空细节显式输出 `null`）；
  - `enable`/`start`/`stop`/`restart` 返回 `{"service": ...}`，`disable`/`shutdown`/`daemon --handoff|--relinquish` 返回 `data: null`；
  - 新增 `served get [name]` 单服务查询，移除遗留的无封套 `served history --json`。

- ADR 0018 定义对外 NDJSON v1 公共协议（详见 [docs/PROTOCOL.md](docs/PROTOCOL.md)）、私有控制 socket 与内部 runner 协议 v2：
  - `served.sock` 全面切换为 NDJSON v1（单行紧凑 JSON + `\n`，客户端上限 1 MiB，服务端上限 8 MiB），统一封套（`version: 1`、`id`、`Request`/`Response`/`Event`）与 16 个结构化错误码；
  - 新增 `get` 与 `watch`（初始快照 + 按服务名脏状态合并推送 `service_updated` / `service_removed` / `manager_closing`），TUI 改为实时 `watch` 订阅，不再 250ms 轮询 `list`；
  - `attach` 升级为单连接双向 NDJSON + 严格 RFC 4648 Base64 事件流，内联支持初始 `cols`/`rows` 与 `attach_resize` / `attach_detach`，移除独立的第二个 resize socket；
  - `shutdown`、`handoff`、`relinquish` 迁至私有 `$HOME/.local/state/served/runtime/control.sock`（`0600`），公共 `served.sock` 拒绝控制面操作；
  - 内部 `runner_protocol` 升至 v2，引入结构化 `RunnerErrorCode` 并移除旧 runner 轮询回退与历史兼容字段；跨大版本（从 `<= v0.18.0`）升级由安装器检测并执行一次受控重启，同代升级继续零停机 `handoff` / `relinquish`。

- ADR 0017 收敛服务与注册表模型，替代 ADR 0011、ADR 0016 以及 ADR 0014 的 `--workdir` 与双轨
  JSON 注册表：
  - 移除 `served run`、`~/.config/served/run/`、`transient.json` 与 `ServiceKind`；
  - 移除 `served enable --workdir`，工作目录完全由配置文件中的 `cwd`（缺省为配置文件所在目录）
    单一决定；
  - `$HOME/.config/served/enabled/<name>` 回归纯软链接，支持指向目录（默认 `enable`）或指向
    配置文件本身（`enable -f`）；
  - 启动时如检测到遗留的 `enabled/` 非软链接条目、`~/.config/served/run/` 或 `transient.json`，
    输出清晰警告并忽略（保留原文件不删除），不影响合规软链接服务运行；安装/升级脚本同步输出醒目提示。
  - 原 ADR 0017 曾将 CLI JSON 升至 schema v3（移除 `kind` 字段），现由 ADR 0019 收敛至 `version: 1` 协议投影。

- ADR 0015 定义 start/stop：stop 保留注册、runner 和历史，取消自动重启；start 只启动
  已受管的停止服务，运行、启动或退避中为无操作，不读取配置。真正 start 前重新加载并校验
  配置文件；restart 也解除手动停止。
- 手动停止跨存活 runner 的 manager handoff、relinquish 和崩溃接管保留；接管不应用
  编辑后的配置。manager 存活时重建 runner 保留已知意图；两者都丢失时不承诺恢复。
  正常 shutdown 后重启 manager 或主机重启，所有已启用服务都会恢复。
- 公共协议为 NDJSON v1（详见 [docs/PROTOCOL.md](docs/PROTOCOL.md)），内置 `start`/`stop` 操作；
  私有控制面位于 `control.sock`；内部 runner 协议为 v2（原生支持 `StartService`、`StopService`、
  `ConfigureStopped` 与 `WatchStatus` 流式推送，不再保留旧 v1 runner 兼容层）。
- TUI 采用 [无框单列设计规范](docs/TUI-DESIGN.md)：Enter 打开动作菜单，? 显示上下文帮助。
  保留 a/s/x/r/h/d 快捷键，disable 默认取消；移除随机 tips，管理页使用紧凑工作区，页脚跟随正文；阅读页使用全尺寸区域，窄屏页脚使用相邻两行。

- 英文 `served(1)` 与 `served(5)` 是命令和配置参考的维护源，使用 mdoc；skill 的离线
  Markdown 参考由 mandoc 生成并提交。`make docs-check` 检查同步和引用。
- 通用 `served` skill 面向操作服务，使用 `SKILL.md` 和按需加载的参考。中英文 README
  提供使用与导入说明。完整包包含手册和 skill，Release 另发带 SHA-256 的独立 skill 包。
- 安装器将手册安装到 `/usr/local/share/man`，skill 安装到
  `/usr/local/share/served/skills/served`。文档参与安装回滚；同版本仅文档更新不重启服务。
  共享文件卸载时同时移除文档，仍有其他用户实例时保留。AI 工具中的用户副本由用户导入。

- 配置来源与工作目录独立。`enable`、`edit` 支持 `-f/--file`；显式文件统一按 JSON5 解析，
  不执行默认文件发现、警告或回退。
- 工作目录由配置文件中的 `cwd`（相对配置文件所在目录或绝对路径）决定；省略或为 `null` 时
  使用配置文件所在目录。`.env.served` 始终在配置文件旁读取。
- `$HOME/.config/served/enabled/<name>` 始终是纯软链接：默认 `enable` 指向目录，显式 `enable -f`
  指向配置文件本身。restart 和恢复直接沿软链接目标重新加载配置。
- 服务名全局唯一，多个服务可共用工作目录。管理命令只支持名称或当前目录，不增加 `-f`。
  目录匹配多个服务时列出排序后的名称并拒绝操作。
- `Service.directory` 表示最终工作目录，`config_file`（`string | null`）表示已加载的配置路径。runner 只接收
  解析后的目录，不接收来源元数据或原始 `cwd`。

- macOS 和 Linux/glibc 都支持 amd64、arm64。每种宿主架构都能构建同一系统的另一架构。
  外部守护程序以前台 `served daemon` 托管 manager；systemd 和 LaunchDaemon 是可选集成。
- 直接 attach 进入备用屏幕，清屏并启用 raw mode。detach、EOF 或错误发生后，恢复 shell
  屏幕和终端模式。
- TUI attach 继续使用 TUI 已持有的备用屏幕。它为服务会话清屏，detach 后完整重绘
  manager，不嵌套第二个备用屏幕所有者。
- 只有 attach 客户端进入备用屏幕。`tty` 仍只控制 PTY 分配；服务启动时 manager 不会
  注入终端控制序列。
- Attach 先显示当前运行的 48 行清理快照，再显示实时输出。快照只用于显示，不会发送给
  服务 PTY。完整输出历史仍由独立的 TUI 历史页和 `served history` 命令提供；历史记录
  不会作为终端状态回放。TUI 保留列表、内容浏览器和位置行。CLI 选择 `latest` 或
  `--run <id>`；编辑器和 `--path` 访问持久化 raw 日志，`--stdout` 和 `--output json` 通过分页
  IPC 输出持久化或内存记录的清理后内容。内存输出不会创建临时文件。
- 管道 attach 转发 stdout/stderr raw 字节，忽略输入，并允许多个观察者。PTY attach
  仍然双向通信，并且只有一个写入者。
- Attach 中的 `Ctrl-C` 只执行 detach，不会把该字节转发给任何服务。
- 只有 attach 失败时才显示面向用户的崩溃循环警告。CLI 和 TUI 使用协议中的结构化诊断，
  有可用的当前持久化 `latest.log` 时通过统一编辑器解析器提供打开选项。内存历史不会
  导出到临时文件，可在 attach 失败后用 `served history --stdout` 或 `--output json` 读取。离开
  编辑器后不重试 attach。
- 主 TUI 不再显示最近输出面板。无论 TTY 模式如何，都显示 `a attach`。
- `.served.json5` 和兼容的 `.served.json` 都按 JSON5 解析。新文件优先；只有旧文件时原地
  使用，两个文件同时存在时忽略旧文件。自动发现的两种兼容情况都输出 warning，不自动迁移，也没有
  预定移除版本。新的 `served edit` 模板为每个字段添加详细行内注释；已有文件打开时不重写。
  编辑器依次使用 `-e/--editor COMMAND`、`$EDITOR`，或从 `PATH` 查找 `editor`、
  `sensible-editor`、`nvim`、`vim`、`vi`、`nano`、`micro`、`hx`；`--path` 创建缺失模板后只
  打印绝对配置路径，warning 写入 stderr。
- 每个服务的环境优先级为 manager 启动环境、旧版 `.env.served` dotenv 值、JSON5 字面量
  `env` 值。新模板不创建 `.env.served`，项目 `.env` 永远不读取。
- `persist_logs` 默认值为 `false`，下次进程启动或重启时生效。持久化日志使用
  `$HOME/.local/state/served/logs/<service>/`，默认保留 `latest.log` 和 3 个磁盘归档（每段 10 MiB，可配置），并使用
  `0700`/`0600` 私有权限。
- 每次进程启动都会按 `.latest.started` 旋转已有的 `latest.log`，即使新运行不持久化，
  这样历史模型仍然有一个 `latest` 记录。
- TTY 和管道输出都按 raw 字节捕获。历史显示会移除 ANSI 和其他不安全控制序列，raw
  文件保持不变。
- `syncRowsCols` 默认值为 `true`，下次服务启动或重启时生效。管道服务不会使用它。
- 尺寸控制在同一个 attach NDJSON 连接上完成：客户端在 `attach` 请求中传入可选初始 `cols`/`rows`，
  随后约每 250ms 轮询变化并发送 `attach_resize` 事件。`syncRowsCols: false` 时静默忽略尺寸请求；
  detach 后保留最后的 PTY 尺寸，新建 PTY 使用默认尺寸。
- system service 模板以实例用户身份运行，拒绝 root，不覆盖该用户的主组，设置 `NoNewPrivileges=no`，并使用其规范
  home 作为登录环境和工作目录。每个服务默认在 Linux 下启用 `noNewPrivileges: true`（可通过配置关闭）。system manager 的 home 展开不属于服务路径约定。
- `/usr/local/bin/served` 和 `served@.service` 是共享文件；每个实例的 socket、registry、
  runner 和服务仍按固定 HOME 路径隔离。共享升级会 handoff 所有活动实例。
- macOS LaunchDaemon 使用 `io.github.tunafish2k.served.<uid>` 标识、安装用户的规范 HOME
  和登录 shell。共享升级会 handoff 所有活动实例；plist 变化时通过 relinquish 和重新
  bootstrap 保留 runner。
- GitHub Release、source archive、systemd 和 LaunchDaemon 完整包及统一在线安装脚本是仓库
  维护的发行边界。发行版包管理器元数据和其他 init 集成不属于兼容性承诺。
- 在线脚本检测 Linux/macOS 与 amd64/arm64，下载最新稳定 full 包并验证 SHA-256。重复运行
  同一命令即升级；不提供 CLI 自更新或自动更新任务。
- 每个受管服务在 `$HOME/.local/state/served/runtime/runners/<name>/` 下拥有一个 runner。
  manager 失败或收到非预期信号时，不会停止 runner 或服务。明确的 shutdown、disable 会停止
  runner；服务 stop/restart 保留 runner 及其历史。
- runner 状态包含有上限的内存历史、重启退避和近期崩溃窗口。manager 重启不会清除这些
  状态。已有 attach 流是 manager 代理，在 manager 替换时会断开。
- manager 维护 runner 状态缓存并通过 `WatchHub` 向 `watch` 订阅者按服务名合并推送增量状态，
  `served list` 和 TUI 列表直接读取缓存/实时推送。runner 通过 v2 `WatchStatus` 长连接推送初始状态和后续变化。
- TTY 和管道服务共用一个 worker supervisor。进程退出、stop、restart、attach、resize、
  进程组终止和输出分发只有一套状态机；PTY 和 pipe 只保留各自的进程与 I/O 适配代码。
- NDJSON 传输、公共 manager 协议（`served.sock`）、私有控制面协议（`control.sock`）、framed Unix 传输和私有 runner 协议（v2）分别拥有独立模块。runner wire
  DTO 不复用 manager DTO，日志存储记录也不作为 wire DTO 使用。

## 兼容性

公共客户端协议为 NDJSON v1（详见 [docs/PROTOCOL.md](docs/PROTOCOL.md)），运行于
`$HOME/.local/state/served/runtime/served.sock`。握手阶段严格校验 `"version": 1`，拒绝不匹配版本。
`attach` 接受服务名与可选初始终端尺寸，并在同一连接上通过 Base64 NDJSON 事件承载终端/管道 I/O、
内联 `attach_resize` 与 `attach_detach`，无需第二个控制连接。

内部守护进程控制（`shutdown`、`handoff`、`relinquish`）独立运行于 `$HOME/.local/state/served/runtime/control.sock`；
内部 runner IPC 使用 v2 协议，带结构化 `RunnerErrorCode`。从旧版二进制 framed 协议（`<= v0.18.0`）升级到
NDJSON v1 时不做跨大版本热升级，由安装器自动执行一次受控重启；同代升级继续支持零停机 `handoff` 与 `relinquish`。

## 无头构建与 CLI 封装

- 默认 Cargo feature `tui` 提供管理菜单；`--no-default-features` 裁掉菜单及专用依赖，保留全部 CLI、PTY 和终端／管道 attach。
- attach 与管理界面独立，stdin EOF 后继续接收输出，取消仅解除连接。
- `--output json` 与 `PROTOCOL.md` v1 共用 `version: 1`、数据模型与结构化错误体（去掉连接级 `id`/`reply_to`），移除旧 `history --json`。字段、退出码和非交互行为见 [CLI 接口](docs/CLI-INTERFACE.md)。
- 四个平台同时提供 full/headless 二进制和安装包；在线安装 `--variant` 可显式切换，省略时保留已安装类型。包内程序名称和服务单元不随类型变化。

跨协议大版本（从 `<= v0.18.0` 二进制 framed 协议）升级不做热替换，安装器自动执行一次性受控重启；同代版本通过 `control.sock` 执行零停机 handoff/relinquish。
