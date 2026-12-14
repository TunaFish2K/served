# ADR 0017：收敛为纯软链接注册表并移除 served run 与 enable --workdir

- 状态：已接受
- 日期：2026-12-14
- 替代：ADR 0011、ADR 0016（移除 `served run` 与相关持久化/迁移路径）；替代 ADR 0014 中的 `--workdir` 覆盖与 `enabled/` 双轨 JSON 注册表。

## 背景

此前架构中引入了两处与核心心智模型正交的状态复杂度：

1. `served run` 引入了第二套持久化注册目录 `~/.config/served/run/`、遗留迁移文件 `transient.json` 以及贯穿协议、manager、CLI 和 TUI 的 `ServiceKind` 分支。
2. 为了持久化 `served enable --workdir` 覆盖值，`~/.config/served/enabled/` 在同一目录混存目录软链接与版本化 JSON 文件，并与配置文件内的 `cwd` 字段产生优先级冲突。

而运行时与日志存储模型（`~/.local/state/served/{runtime,logs}`）职责单一、边界清晰，无需改动。

## 决策

- **移除 `served run` 全链路**：
  - 删除 CLI `run` 子命令、协议 `Request::Run`、`RunSpec`、`ServiceKind`，以及 `~/.config/served/run/` 和 `runners/<name>/transient.json` 的读写与迁移逻辑。
  - 删除 CLI 文本/JSON 输出中的 `kind` 字段与 TUI 中的 `kind:` 搜索词和 `run` 标记。
- **移除 `served enable --workdir`，工作目录统一收口到配置文件 `cwd`**：
  - 删除 `enable --workdir` 参数、`Request::Enable.workdir` 与配置加载器中的 `workdir` 覆盖参数。
  - 工作目录完全由配置文件内的 `cwd`（相对配置文件所在目录或绝对路径；缺省或 `null` 时为配置文件所在目录）单一决定。
- **`~/.config/served/enabled/<name>` 回归纯软链接**：
  - `served enable` 创建指向服务目录的软链接（自动发现 `.served.json5` / `.served.json`）。
  - `served enable -f <path>` 直接创建指向该配置文件本身的软链接。
  - 删除 `EnabledDefinition` JSON 读写双轨逻辑。
- **保留极简三层状态模型**：
  1. 项目/配置文件：纯静态配置（单一事实来源）；
  2. `~/.config/served/enabled/<name>`：纯软链接（唯一持久化注册表）；
  3. `~/.local/state/served/{runtime,logs}`：现状不动（集中运行时与日志）。
- **旧数据提示并忽略、不影响合规服务**：
  - manager 启动时若发现 `enabled/` 下的非软链接条目、`~/.config/served/run/` 或 `runners/*/transient.json`，记录清晰 warning 并忽略（原文件保留不删除），不影响其他合规软链接服务的恢复与运行。
  - `scripts/install.sh` 与 `scripts/install-macos.sh` 在安装/升级时扫描上述旧数据并输出醒目提示与迁移指引。
- **协议与 CLI Schema 版本升级**：
  - 公共 manager 协议升级为 v12（`transfer_request` 兼容向下协商 v11/v10/v9 以保障升级 handoff/relinquish 不中断 runner）。
  - CLI `--output json` 封套升级为 `schema_version: 3`（移除 `kind` 字段）。
  - runner 协议保持 additive v1 不变。

## 结果

状态模型收敛为单一受管服务类型与纯软链接注册表，消除了双轨注册表、第二套持久化目录以及 `cwd` 与 `--workdir` 的隐藏覆盖冲突；升级时通过启动日志警告与安装器醒目提示平滑告知用户迁移旧记录，同时确保合规服务持续稳定运行。
