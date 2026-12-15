use std::{
    io::{ErrorKind, IsTerminal},
    path::{Path, PathBuf},
    process,
};

use crate::{
    attach, client,
    config::{prepare_config_file, prepare_explicit_config},
    editor,
    logs::DEFAULT_CHUNK_LIMIT,
    manager,
    paths::ServedPaths,
    protocol::{EnableKind, ErrorObject, HistoryRecord, Service},
    runner,
};
use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};
mod output;
use serde::Serialize;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tracing_subscriber::EnvFilter;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    #[default]
    Text,
    Json,
}

#[derive(Debug, Parser)]
#[command(
    name = "served",
    disable_version_flag = true,
    about = "lightweight per-user service manager"
)]
struct Cli {
    /// Print build version and capabilities (same as the version command).
    #[arg(short = 'V', long)]
    version: bool,
    /// Output format for one-shot commands (JSON output version 1).
    #[arg(long, global = true, value_enum)]
    output: Option<OutputFormat>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print build version and capabilities (same as --version).
    Version,
    /// Run the manager in the foreground under a process supervisor.
    Daemon {
        /// Ask the running manager to replace itself while keeping runners alive.
        #[arg(long, conflicts_with = "relinquish")]
        handoff: bool,
        /// Ask the running manager to exit while keeping runners alive.
        #[arg(long, conflicts_with = "handoff")]
        relinquish: bool,
    },
    /// Stop the manager and all managed runners.
    Shutdown,
    /// Replace the manager process while keeping runners alive.
    #[command(hide = true)]
    Runner {
        #[arg(long)]
        name: String,
        #[arg(long)]
        socket: std::path::PathBuf,
    },
    /// Internal helper to apply process-level restrictions before execing a service shell.
    #[command(hide = true)]
    Exec {
        #[arg(long)]
        no_new_privileges: bool,
        #[arg(last = true, required = true, num_args = 1..)]
        argv: Vec<String>,
    },
    /// Edit service settings in a form (full builds) or an external editor.
    Edit {
        /// Configuration path; defaults to .served.json5 or legacy .served.json.
        #[arg(short = 'f', long, value_name = "PATH")]
        file: Option<PathBuf>,
        #[arg(short = 'e', long, value_name = "COMMAND", conflicts_with = "path")]
        editor: Option<String>,
        #[arg(long, conflicts_with = "editor")]
        path: bool,
    },
    /// Enable a service configuration and start it.
    Enable {
        /// Explicit configuration path, parsed as JSON5 regardless of filename.
        #[arg(short = 'f', long, value_name = "PATH")]
        file: Option<PathBuf>,
    },
    /// Disable the current service, or a managed service by name.
    Disable { name: Option<String> },
    /// Restart the current service, or a managed service by name.
    Restart { name: Option<String> },
    /// Start a stopped managed service without changing a running service.
    Start { name: Option<String> },
    /// Stop a service while retaining its registration and history.
    Stop { name: Option<String> },
    /// Attach directly to the current service, or a managed service by name.
    Attach {
        name: Option<String>,
        /// Transfer raw bytes without terminal setup or prompts.
        #[arg(long)]
        stream: bool,
        /// Receive output without reading stdin.
        #[arg(long)]
        no_stdin: bool,
    },
    /// Read service output history, open its raw file, or print its path.
    History {
        name: Option<String>,
        /// Enumerate history records instead of reading one record.
        #[arg(long, conflicts_with_all = ["run", "editor", "path", "stdout"])]
        list: bool,
        #[arg(long)]
        run: Option<String>,
        #[arg(
            short = 'e',
            long,
            value_name = "COMMAND",
            conflicts_with_all = ["path", "stdout"]
        )]
        editor: Option<String>,
        #[arg(long, conflicts_with_all = ["editor", "stdout"])]
        path: bool,
        /// Write sanitized history content to stdout.
        #[arg(long, conflicts_with_all = ["editor", "path"])]
        stdout: bool,
    },
    /// Print one managed service by name, or for the current directory.
    Get { name: Option<String> },
    /// Print services known to the manager.
    List,
}

#[derive(Debug, thiserror::Error)]
#[error("command exited with status {0}")]
pub struct ReportedExit(pub i32);

pub async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::from_default_env())
        .with_target(false)
        .try_init()
        .ok();
    let args: Vec<_> = std::env::args_os().collect();
    let mut cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(error) => {
            if error.kind() == clap::error::ErrorKind::DisplayHelp {
                print_text(&error.to_string()).await?;
                return Ok(());
            }
            let json = args
                .iter()
                .take_while(|arg| *arg != "--")
                .collect::<Vec<_>>();
            let json = json.iter().any(|arg| **arg == "--output=json")
                || json
                    .windows(2)
                    .any(|pair| pair[0] == "--output" && pair[1] == "json");
            return report_failure(
                json,
                cli_error("invalid_arguments", error.to_string(), None),
                2,
            )
            .await;
        }
    };
    let json = cli.output == Some(OutputFormat::Json);
    if cli.version {
        if !matches!(cli.command, None | Some(Command::Version)) {
            return report_failure(
                json,
                cli_error(
                    "invalid_arguments",
                    "--version cannot be combined with another command".to_owned(),
                    None,
                ),
                2,
            )
            .await;
        }
        cli.command = Some(Command::Version);
    }
    if let Err(message) = validate(&cli) {
        return report_failure(
            json,
            cli_error("invalid_arguments", message.to_owned(), None),
            2,
        )
        .await;
    }
    match execute(cli.command, json).await {
        Ok(data) => {
            if json {
                print_json(&output::Document::success(data)).await?;
            }
            Ok(())
        }
        Err(error) if error.is::<attach::Interrupted>() => Err(error),
        Err(error) => report_failure(json, error_to_object(&error), 1).await,
    }
}

fn validate(cli: &Cli) -> std::result::Result<(), &'static str> {
    let json = cli.output == Some(OutputFormat::Json);
    if json {
        match &cli.command {
            None | Some(Command::Attach { .. } | Command::Runner { .. } | Command::Exec { .. }) => {
                return Err("--output json requires a one-shot command; attach uses raw bytes");
            }
            Some(Command::Daemon {
                handoff: false,
                relinquish: false,
            }) => return Err("foreground daemon does not support --output json"),
            Some(Command::Edit { path: false, .. }) => {
                return Err("JSON edit requires --path; editors cannot run in JSON mode");
            }
            Some(
                Command::History {
                    editor: Some(_), ..
                }
                | Command::History { stdout: true, .. },
            ) => return Err("JSON history conflicts with --editor and --stdout"),
            _ => {}
        }
    }
    if (!std::io::stdin().is_terminal() || !std::io::stdout().is_terminal())
        && matches!(
            &cli.command,
            Some(Command::Edit {
                path: false,
                editor: None,
                ..
            })
        )
    {
        return Err("non-interactive edit requires --path or an explicit --editor");
    }
    Ok(())
}

fn cli_error(code: &'static str, message: String, details: Option<Value>) -> ErrorObject {
    ErrorObject {
        code: code.to_owned(),
        message,
        details,
    }
}

fn error_to_object(error: &anyhow::Error) -> ErrorObject {
    if let Some(client::RpcError::Protocol(err)) = error.downcast_ref::<client::RpcError>() {
        return err.clone();
    }
    if let Some(unavailable) = error.downcast_ref::<client::ManagerUnavailable>() {
        return cli_error(
            "manager_unavailable",
            unavailable.to_string(),
            Some(json!({ "socket": unavailable.socket.display().to_string() })),
        );
    }
    cli_error("operation_failed", format!("{error:#}"), None)
}

async fn report_failure(json: bool, error: ErrorObject, status: i32) -> Result<()> {
    if json {
        print_json(&output::Document::failure(error)).await?;
    } else {
        eprintln!("error: {}", error.message);
    }
    Err(ReportedExit(status).into())
}

async fn print_json(value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(value).context("encode CLI JSON")?;
    bytes.push(b'\n');
    print_bytes(&bytes).await
}
async fn print_text(value: &str) -> Result<()> {
    print_bytes(value.as_bytes()).await
}
async fn print_bytes(value: &[u8]) -> Result<()> {
    let mut out = tokio::io::stdout();
    if write_output(&mut out, value).await? {
        flush_output(&mut out).await?;
    }
    Ok(())
}

async fn execute(command: Option<Command>, json_output: bool) -> Result<Value> {
    match command {
        None => {
            #[cfg(feature = "tui")]
            if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                crate::tui::run(ServedPaths::from_environment()?).await?;
                return Ok(json!({}));
            }
            print_text(&Cli::command().render_help().to_string()).await?;
            return Ok(json!({}));
        }
        Some(Command::Version) => {
            let variant = if cfg!(feature = "tui") {
                "full"
            } else {
                "headless"
            };
            let features: &[&str] = if cfg!(feature = "tui") { &["tui"] } else { &[] };
            if !json_output {
                print_text(&format!(
                    "served {} ({variant})\n",
                    env!("CARGO_PKG_VERSION")
                ))
                .await?;
            }
            return Ok(
                json!({"version": env!("CARGO_PKG_VERSION"), "variant": variant, "features": features}),
            );
        }
        Some(Command::Edit { file, editor, path }) => {
            let directory = std::env::current_dir().context("read current directory")?;
            return edit_config(&directory, file.as_deref(), editor, path, json_output).await;
        }
        Some(Command::Exec {
            no_new_privileges,
            argv,
        }) => return run_exec(no_new_privileges, argv),
        _ => {}
    }
    let paths = ServedPaths::from_environment().context("served requires HOME")?;
    match command {
        Some(Command::Daemon {
            handoff,
            relinquish,
        }) => {
            if handoff {
                manager::request_handoff(paths).await?;
            } else if relinquish {
                manager::request_relinquish(paths).await?;
            } else if matches!(
                manager::run_daemon(paths).await?,
                manager::DaemonExit::Relinquished
            ) {
                process::exit(manager::SUPERVISOR_RELINQUISH_EXIT_CODE);
            }
        }
        Some(Command::Shutdown) => manager::request_shutdown(paths).await?,
        Some(Command::Runner { name, socket }) => runner::run(name, socket).await?,
        Some(Command::Exec { .. }) => unreachable!("exec handled before loading paths"),
        Some(Command::Enable { file }) => {
            let current = std::env::current_dir().context("read current directory")?;
            let (kind, path) = match file {
                Some(file) => (EnableKind::File, current.join(file)),
                None => (EnableKind::Directory, current),
            };
            let service = client::enable(&paths, kind, &path).await?;
            return Ok(json!({ "service": service }));
        }
        Some(Command::Disable { name }) => {
            let current = std::env::current_dir().context("read current directory")?;
            let mut conn = client::ClientConnection::connect(&paths).await?;
            let service = conn.resolve_name(name, &current).await?;
            conn.disable(&service).await?;
        }
        Some(Command::Restart { name }) => {
            let current = std::env::current_dir().context("read current directory")?;
            let mut conn = client::ClientConnection::connect(&paths).await?;
            let service = conn.resolve_name(name, &current).await?;
            let service = conn.restart(&service).await?;
            return Ok(json!({ "service": service }));
        }
        Some(Command::Start { name }) => {
            let current = std::env::current_dir().context("read current directory")?;
            let mut conn = client::ClientConnection::connect(&paths).await?;
            let service = conn.resolve_name(name, &current).await?;
            let service = conn.start(&service).await?;
            return Ok(json!({ "service": service }));
        }
        Some(Command::Stop { name }) => {
            let current = std::env::current_dir().context("read current directory")?;
            let mut conn = client::ClientConnection::connect(&paths).await?;
            let service = conn.resolve_name(name, &current).await?;
            let service = conn.stop(&service).await?;
            return Ok(json!({ "service": service }));
        }
        Some(Command::Attach {
            name,
            stream,
            no_stdin,
        }) => attach::attach(paths, name, stream, no_stdin).await?,
        Some(Command::Get { name }) => {
            let current = std::env::current_dir().context("read current directory")?;
            let mut conn = client::ClientConnection::connect(&paths).await?;
            let service = conn.resolve_name(name, &current).await?;
            return print_get(&mut conn, &service, json_output).await;
        }
        Some(Command::List) => return print_list(&paths, json_output).await,
        Some(Command::History {
            name,
            run,
            editor,
            path,
            stdout,
            list,
        }) => {
            let current = std::env::current_dir().context("read current directory")?;
            let mut conn = client::ClientConnection::connect(&paths).await?;
            let service = conn.resolve_name(name, &current).await?;
            return print_history(
                &mut conn,
                &paths,
                &service,
                HistoryOptions {
                    run,
                    editor,
                    path_only: path,
                    stdout,
                    list,
                },
                json_output,
            )
            .await;
        }
        None | Some(Command::Edit { .. } | Command::Version) => unreachable!("handled above"),
    }
    Ok(Value::Null)
}

fn run_exec(no_new_privileges: bool, argv: Vec<String>) -> Result<Value> {
    #[cfg(target_os = "linux")]
    if no_new_privileges {
        nix::sys::prctl::set_no_new_privs().context("enable no_new_privs")?;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = no_new_privileges;
    let Some((program, args)) = argv.split_first() else {
        bail!("exec requires a program");
    };
    let error =
        std::os::unix::process::CommandExt::exec(std::process::Command::new(program).args(args));
    Err(anyhow::Error::new(error).context(format!("execute {program}")))
}

fn format_service_line(service: &Service) -> String {
    format!(
        "{:<18} {:<11} pid={:<7} tty={} restart={} {}\n",
        service.name,
        service.state.as_str(),
        service
            .pid
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "-".to_owned()),
        service.tty,
        service.restart.as_str(),
        service.directory
    )
}

async fn print_get(
    conn: &mut client::ClientConnection,
    name: &str,
    json_output: bool,
) -> Result<Value> {
    let service = conn.get(name).await?;
    if !json_output {
        print_text(&format_service_line(&service)).await?;
    }
    Ok(json!({ "service": service }))
}

async fn print_list(paths: &ServedPaths, json_output: bool) -> Result<Value> {
    let services = client::list(paths).await?;
    if !json_output {
        let mut text = String::new();
        for service in &services {
            text.push_str(&format_service_line(service));
        }
        print_text(&text).await?;
    }
    Ok(json!({ "services": services }))
}

struct HistoryOptions {
    run: Option<String>,
    editor: Option<String>,
    path_only: bool,
    stdout: bool,
    list: bool,
}

async fn print_history(
    conn: &mut client::ClientConnection,
    paths: &ServedPaths,
    service: &str,
    options: HistoryOptions,
    json_output: bool,
) -> Result<Value> {
    let HistoryOptions {
        run,
        editor,
        path_only,
        stdout,
        list,
    } = options;
    let (service, records) = conn.history_list(service).await?;
    if list {
        if !json_output {
            let text = records
                .iter()
                .map(|r| {
                    format!(
                        "{} {} B {}{}\n",
                        r.run_id,
                        r.bytes,
                        if r.persisted { "disk" } else { "memory" },
                        if r.current { " current" } else { "" }
                    )
                })
                .collect::<String>();
            print_text(&text).await?;
        }
        return Ok(json!({ "service": service, "records": records }));
    }
    let id = run.unwrap_or_else(|| "latest".to_owned());
    let record = records
        .into_iter()
        .find(|record| record.run_id == id)
        .ok_or_else(|| {
            client::RpcError::Protocol(cli_error(
                "history_not_found",
                format!("history record {id:?} was not found"),
                Some(json!({ "name": service, "run_id": id })),
            ))
        })?;
    if stdout
        || (!json_output
            && !path_only
            && editor.is_none()
            && (!std::io::stdin().is_terminal() || !std::io::stdout().is_terminal()))
    {
        let mut output = tokio::io::stdout();
        write_history_text(conn, &service, &record, &mut output).await?;
        return Ok(Value::Null);
    }
    if json_output && !path_only {
        let content = read_history_content(conn, &service, &record).await?;
        let document = HistoryJson {
            service: &service,
            run_id: &record.run_id,
            current: record.current,
            persisted: record.persisted,
            raw_bytes: record.bytes,
            total_lines: content.lines().count() as u64,
            content: &content,
        };
        return Ok(serde_json::to_value(document)?);
    }
    if !record.persisted {
        bail!(
            "history record {id:?} is memory-only and has no path; use --stdout or --output json to read it"
        );
    }

    let file_name = if id == "latest" {
        "latest.log"
    } else {
        id.as_str()
    };
    let path = paths.logs_dir().join(service).join(file_name);
    if path_only {
        if !json_output {
            print_text(&format!("{}\n", path.display())).await?;
        }
        return Ok(json!({"path": path}));
    }

    let editor = editor::resolve(editor)?;
    open_editor_or_exit(&editor, &path).await?;
    Ok(Value::Null)
}

#[derive(Serialize)]
struct HistoryJson<'a> {
    service: &'a str,
    run_id: &'a str,
    current: bool,
    persisted: bool,
    raw_bytes: u64,
    total_lines: u64,
    content: &'a str,
}

struct HistoryPage {
    next_offset: u64,
    eof: bool,
    content: String,
}

async fn write_history_text<W>(
    conn: &mut client::ClientConnection,
    service: &str,
    record: &HistoryRecord,
    output: &mut W,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut offset = 0_u64;
    while offset < record.bytes {
        let page = history_page(conn, service, &record.run_id, offset, record.bytes).await?;
        if !write_output(output, page.content.as_bytes()).await? {
            return Ok(());
        }
        if page.eof {
            break;
        }
        if page.next_offset <= offset {
            bail!("history reader made no progress")
        }
        offset = page.next_offset;
    }
    flush_output(output).await
}

async fn read_history_content(
    conn: &mut client::ClientConnection,
    service: &str,
    record: &HistoryRecord,
) -> Result<String> {
    let mut content = String::new();
    let mut offset = 0_u64;
    while offset < record.bytes {
        let page = history_page(conn, service, &record.run_id, offset, record.bytes).await?;
        content.push_str(&page.content);
        if page.eof {
            break;
        }
        if page.next_offset <= offset {
            bail!("history reader made no progress")
        }
        offset = page.next_offset;
    }
    Ok(content)
}

async fn history_page(
    conn: &mut client::ClientConnection,
    service: &str,
    id: &str,
    offset: u64,
    snapshot_bytes: u64,
) -> Result<HistoryPage> {
    let remaining = snapshot_bytes.saturating_sub(offset);
    let limit = remaining.min(u64::from(DEFAULT_CHUNK_LIMIT)) as u32;
    let chunk = conn.history_chunk(service, id, offset, limit).await?;
    if chunk.service != service || chunk.run_id != id || chunk.offset != offset {
        bail!("history response does not match the selected record")
    }
    if chunk.next_offset > snapshot_bytes || chunk.next_offset < offset {
        bail!("history response contains an invalid offset")
    }
    Ok(HistoryPage {
        next_offset: chunk.next_offset,
        eof: chunk.eof,
        content: chunk.content,
    })
}

async fn write_output<W>(output: &mut W, bytes: &[u8]) -> Result<bool>
where
    W: AsyncWrite + Unpin,
{
    match output.write_all(bytes).await {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(false),
        Err(error) => Err(error).context("write history output"),
    }
}

async fn flush_output<W>(output: &mut W) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    match output.flush().await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error).context("flush history output"),
    }
}

async fn edit_config(
    directory: &Path,
    file: Option<&Path>,
    editor: Option<String>,
    path_only: bool,
    json_output: bool,
) -> Result<Value> {
    let config_file = match file {
        Some(file) => prepare_explicit_config(&directory.join(file)),
        None => prepare_config_file(directory),
    }
    .context("prepare service configuration")?;
    if let Some(warning) = config_file.deprecation_warning() {
        eprintln!("warning: {warning}");
    }
    let path = config_file.path();
    if path_only {
        if !json_output {
            print_text(&format!("{}\n", path.display())).await?;
        }
        return Ok(json!({"path": path}));
    }

    #[cfg(feature = "tui")]
    if editor.is_none() {
        crate::tui::config_form::run(path).await?;
        return Ok(json!({}));
    }
    let editor = editor::resolve(editor)?;
    open_editor_or_exit(&editor, path).await?;
    Ok(json!({}))
}

async fn open_editor_or_exit(editor_command: &str, path: &Path) -> Result<()> {
    let status = editor::run(editor_command, path).await?;
    if status.success() {
        return Ok(());
    }
    if let Some(code) = status.code() {
        process::exit(code);
    }
    bail!("external editor terminated by signal")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn start_stop_get_accept_names_or_current_directory_but_not_config_files() {
        for verb in ["start", "stop", "get"] {
            assert!(Cli::try_parse_from(["served", verb]).is_ok());
            assert!(Cli::try_parse_from(["served", verb, "api"]).is_ok());
            assert!(Cli::try_parse_from(["served", verb, "-f", "api.json5"]).is_err());
        }
    }

    #[test]
    fn program_version_flags_are_preserved_after_exec_separator() {
        let cli = Cli::try_parse_from([
            "served",
            "exec",
            "--no-new-privileges",
            "--",
            "program",
            "-V",
            "--version",
            "--output",
            "json",
        ])
        .unwrap();
        assert!(!cli.version);
        assert!(cli.output.is_none());
        let Some(Command::Exec {
            no_new_privileges: true,
            argv,
        }) = cli.command
        else {
            panic!("exec expected")
        };
        assert_eq!(argv, ["program", "-V", "--version", "--output", "json"]);
    }

    #[test]
    fn attach_accepts_an_optional_name() {
        let without_name = Cli::try_parse_from(["served", "attach"]).expect("parse attach");
        assert!(matches!(
            without_name.command,
            Some(Command::Attach { name: None, .. })
        ));

        let with_name =
            Cli::try_parse_from(["served", "attach", "api"]).expect("parse named attach");
        assert!(matches!(
            with_name.command,
            Some(Command::Attach { name: Some(name), .. }) if name == "api"
        ));
    }

    #[test]
    fn removed_run_subcommand_and_enable_workdir_are_rejected() {
        assert!(Cli::try_parse_from(["served", "run", "--", "true"]).is_err());
        assert!(Cli::try_parse_from(["served", "enable", "--workdir", "/tmp"]).is_err());
        let enable = Cli::try_parse_from(["served", "enable", "-f", "service.json5"])
            .expect("parse enable with file");
        assert!(matches!(
            enable.command,
            Some(Command::Enable { file: Some(file) }) if file == Path::new("service.json5")
        ));

        let exec = Cli::try_parse_from([
            "served",
            "exec",
            "--no-new-privileges",
            "--",
            "/bin/sh",
            "-c",
            "echo -n ok",
        ])
        .expect("parse internal exec");
        assert!(matches!(
            exec.command,
            Some(Command::Exec {
                no_new_privileges: true,
                argv,
            }) if argv == ["/bin/sh", "-c", "echo -n ok"]
        ));
    }

    #[test]
    fn supervisor_lifecycle_commands_are_public() {
        let daemon =
            Cli::try_parse_from(["served", "daemon", "--handoff"]).expect("parse daemon handoff");
        assert!(matches!(
            daemon.command,
            Some(Command::Daemon {
                handoff: true,
                relinquish: false,
            })
        ));

        let relinquish =
            Cli::try_parse_from(["served", "daemon", "--relinquish"]).expect("parse relinquish");
        assert!(matches!(
            relinquish.command,
            Some(Command::Daemon {
                handoff: false,
                relinquish: true,
            })
        ));
        assert!(Cli::try_parse_from(["served", "daemon", "--handoff", "--relinquish"]).is_err());

        let shutdown = Cli::try_parse_from(["served", "shutdown"]).expect("parse shutdown");
        assert!(matches!(shutdown.command, Some(Command::Shutdown)));
    }

    #[test]
    fn edit_accepts_editor_and_path_options() {
        let command =
            Cli::try_parse_from(["served", "edit", "-e", "nvim -f"]).expect("parse edit editor");
        assert!(matches!(
            command.command,
            Some(Command::Edit {
                editor: Some(editor),
                path: false,
                file: None,
            }) if editor == "nvim -f"
        ));

        let path = Cli::try_parse_from(["served", "edit", "--path"]).expect("parse edit path");
        assert!(matches!(
            path.command,
            Some(Command::Edit {
                editor: None,
                path: true,
                file: None,
            })
        ));
        assert!(Cli::try_parse_from(["served", "edit", "--path", "-e", "nvim"]).is_err());
    }

    #[tokio::test]
    async fn edit_path_creates_template_without_editor() {
        let directory = tempdir().expect("tempdir");

        edit_config(directory.path(), None, None, true, false)
            .await
            .expect("create config path");

        let path = directory.path().join(crate::config::CONFIG_FILE);
        assert!(path.is_file());
        assert!(
            std::fs::read_to_string(path)
                .expect("read config")
                .contains("// Globally unique service name")
        );
    }

    #[test]
    fn history_accepts_optional_name_and_run_selector() {
        let command = Cli::try_parse_from([
            "served",
            "history",
            "api",
            "--run",
            "20260724-233045.log",
            "-e",
            "nvim -f",
        ])
        .expect("parse history");
        assert!(matches!(
            command.command,
            Some(Command::History {
                name: Some(name),
                run: Some(run),
                editor: Some(editor),
                path: false,
                stdout: false,
                list: false,
            }) if name == "api" && run == "20260724-233045.log" && editor == "nvim -f"
        ));

        let path = Cli::try_parse_from(["served", "history", "api", "--path"])
            .expect("parse history path");
        assert!(matches!(
            path.command,
            Some(Command::History {
                path: true,
                editor: None,
                ..
            })
        ));
        assert!(Cli::try_parse_from(["served", "history", "api", "--path", "-e", "nvim"]).is_err());

        let stdout = Cli::try_parse_from(["served", "history", "api", "--stdout"])
            .expect("parse history stdout");
        assert!(matches!(
            stdout.command,
            Some(Command::History { stdout: true, .. })
        ));

        assert!(Cli::try_parse_from(["served", "history", "api", "--json"]).is_err());
        assert!(Cli::try_parse_from(["served", "history", "--stdout", "--path"]).is_err());
    }
}
