# served

[English](README.md)

served 让你自己的项目在后台长期运行，例如机器人、Webhook、个人 API 和 Worker。把它指向一个
已经能运行的项目目录，served 会启动它、在崩溃后重启它、保存日志，并且随时可以 attach 到它的
终端。它直接管理宿主机进程，不使用容器，也不负责构建或上传代码。

**不适用于** `sshd`、登录、网络等主机关键服务。served 以普通用户运行，适合那些停掉也不会让你
失去主机访问能力的服务。

支持平台：Linux（glibc 与 musl 静态二进制）和 macOS，amd64 与 arm64。

## 安装

```bash
curl -fsSL https://raw.githubusercontent.com/TunaFish2K/served/main/scripts/install-online.sh | sh
```

安装需要 `sudo`。脚本会安装 `served` 和手册，并通过 systemd（Linux）或 launchd（macOS）启动
当前用户的 manager。再次运行同一命令即可升级。

在服务器上或只通过脚本使用时，在 `sh` 后加 `-s -- --variant headless`。无头版保留全部命令，
但没有交互菜单和配置表单。

使用其他 supervisor 或 musl Linux？从 [Releases](https://github.com/TunaFish2K/served/releases)
下载独立的 `served-linux-*` 或静态 `served-linux-musl-*` `binary` 资产，让 supervisor 以你的用户身份
运行 `served daemon`（一键安装脚本仅适配 Linux glibc + systemd 与 macOS launchd）。详见
[Operating served](docs/OPERATIONS.md)。

## 快速开始

在项目目录中：

```bash
served edit      # 创建 .served.json5 并填写命令
served enable    # 注册并启动服务
served list      # 确认服务正在运行
served attach    # 查看输出；Ctrl-C 退出 attach，服务继续运行
```

不带参数运行 `served` 打开交互式服务菜单。

## 配置

`served edit` 会生成带注释的模板。常见配置如下：

```json5
{
  name: "api",                 // 唯一；字母、数字、. _ -
  command: "python app.py",    // 通过 /bin/sh -c 运行
  restart: "on-failure",       // never | on-failure | always
  persist_logs: true,          // 日志保存到磁盘
  env: { PORT: "8080" },
}
```

| 字段 | 默认值 | 含义 |
| --- | --- | --- |
| `cwd` | 配置文件所在目录 | 工作目录 |
| `tty` | `true` | 在终端中运行；`false` 使用管道（attach 只读） |
| `syncRowsCols` | `true` | attach 时让服务终端尺寸跟随你的终端 |
| `restart` | `never` | 程序退出后何时重启 |
| `persist_logs` | `false` | 输出保存到 `~/.local/state/served/logs/<name>/` |
| `log_max_bytes` / `log_max_files` | 10 MiB / 3 | 日志轮转 |
| `env` | `{}` | 额外环境变量，覆盖 manager 的同名变量 |

修改配置后运行 `served restart` 生效；它会先校验新配置，再停止旧进程。配置放在项目目录外时，
在配置文件中填写 `cwd`，然后执行 `served enable -f path/to/api.json5`。完整说明见 `man 5 served`。

## 常用命令

| 命令 | 作用 |
| --- | --- |
| `served` | 打开交互菜单 |
| `served list` | 查看所有服务及其状态 |
| `served get [name]` | 查看单个服务及其状态 |
| `served attach [name]` | 连接服务终端；Ctrl-C 退出 |
| `served restart [name]` | 重新加载配置并重启（也会启动已停止的服务） |
| `served stop [name]` / `start [name]` | 暂停或恢复，不取消注册 |
| `served history [name]` | 打开最新日志；`--stdout` 直接输出 |
| `served edit` | 编辑配置 |
| `served enable [-f path]` | 注册并启动当前目录项目或指定配置文件 |
| `served disable [name]` | 停止并取消注册；磁盘日志保留 |

在项目目录中可以省略名称。除非 disable，服务在重启主机后会自动恢复。脚本使用时加
`--output json`（见 [CLI contract](docs/CLI-INTERFACE.md)）。全部命令和选项见 `man served`。

## 出问题时

1. `served list` 查看服务是运行、停止还是在重启中。
2. `served history <name> --stdout` 输出最近一次运行的日志，服务已退出也可以查看；
   `served history <name> --list` 列出更早的运行记录。
3. 服务反复崩溃时，`served attach` 会提示并询问是否打开 `latest.log`。
4. 设置 `persist_logs: true` 后，日志在 runner 重启和轮转后仍然保留。

服务继承 manager 启动时的环境，再叠加配置中的 `env`。修改 `/etc/profile` 等文件后，需要重启
manager。

## 限制

- 不提供 root 服务、容器、资源限制、依赖顺序或健康检查。
- 自行脱离的进程（`nohup`、`&`、守护化）不会随服务一起停止。
- macOS 上，位于桌面、文稿或下载目录的项目需要给 `/usr/local/bin/served` 授予“完全磁盘访问权限”。

## 卸载

以安装时的用户身份运行发布包中的 `./uninstall.sh`。配置和日志会保留。

## 更多文档

- `man served` 与 `man 5 served`：完整的命令和配置参考（英文）。
- **AI skill** 帮助编程智能体用 served 配置和排查服务。把 [skills/served/](skills/served/SKILL.md)
  （安装位置为 `/usr/local/share/served/skills/served/`，或从 Releases 下载
  `served-v<version>-skill.tar.gz`）复制到智能体的技能目录，然后可以说“用 served 运行我的 API，
  并查看它为什么重启”。升级 served 后重新复制。
- [Operating served](docs/OPERATIONS.md)：systemd、launchd、多用户、升级与运行时细节。
- [CLI contract](docs/CLI-INTERFACE.md)：供脚本使用的 JSON 输出与退出码。
- [对外协议规范](docs/PROTOCOL.md)：`served.sock` 公共 NDJSON v1 协议，面向自研客户端、面板与 SDK。
- [Developing served](docs/DEVELOPMENT.md)：构建、测试与发布。

## 许可证

[Unlicense](LICENSE)：公有领域，不提供任何担保。
