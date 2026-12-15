use std::{
    fs,
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
    sync::{Notify, mpsc, oneshot, watch},
};
use tracing::{info, warn};

use super::{
    AttachSetup, DaemonExit, ManagerState,
    watch_hub::{WatchHub, WatchSubscription},
    watcher::RunnerUpdate,
};
use crate::{
    config::manager_environment,
    control_protocol::{
        ControlErrResponse, ControlOkResponse, ControlOp, parse_control_frame_error,
        parse_control_request,
    },
    ndjson::{
        CLIENT_MAX_LINE_BYTES, FrameReadError, FrameWriteError, NdjsonReader,
        SERVER_MAX_LINE_BYTES, write_ndjson, write_ndjson_checked,
    },
    paths::ServedPaths,
    protocol::{
        ATTACH_CHUNK_MAX_RAW_BYTES, AttachClientEvent, AttachCloseReason, AttachOkData,
        AttachServerEvent, ClosingReason, ErrResponsePacket, OkResponsePacket, ProtocolError,
        RequestOp, ServerMeta, WatchEvent, decode_base64, encode_base64, frame_error_to_response,
        parse_attach_client_event, parse_rpc_request,
    },
    runner_protocol::{RunnerRequest, RunnerResponse},
};

const CLOSING_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Default)]
struct ActiveStreamTracker {
    count: AtomicUsize,
    notify: Notify,
}

struct ActiveStreamGuard {
    tracker: Arc<ActiveStreamTracker>,
}

impl ActiveStreamTracker {
    fn enter(self: &Arc<Self>) -> ActiveStreamGuard {
        self.count.fetch_add(1, Ordering::AcqRel);
        ActiveStreamGuard {
            tracker: self.clone(),
        }
    }

    async fn wait_for_zero(&self) {
        loop {
            let notified = self.notify.notified();
            if self.count.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        if self.tracker.count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.tracker.notify.notify_waiters();
        }
    }
}

enum LifecycleCommand {
    Shutdown {
        reply: oneshot::Sender<std::result::Result<(), String>>,
        finished: oneshot::Receiver<()>,
    },
    Handoff {
        executable: PathBuf,
    },
    Relinquish,
}

pub async fn run_daemon(paths: ServedPaths) -> Result<DaemonExit> {
    bootstrap_paths(&paths)?;
    let (public_listener, public_socket_path) =
        bind_socket(&paths.socket_path(), "manager").await?;
    let (control_listener, control_socket_path) =
        match bind_socket(&paths.control_socket_path(), "manager control").await {
            Ok(bound) => bound,
            Err(error) => {
                let _ = fs::remove_file(&public_socket_path);
                return Err(error);
            }
        };
    let generation_path = write_generation(&paths)?;
    // Register before scanning/reaping so an exit during startup cannot be missed.
    let mut sigchld = signal(SignalKind::child()).context("install SIGCHLD handler")?;
    let mut inherited = super::reaper::InheritedRunners::capture(&paths);
    inherited.reap();
    let (lifecycle_tx, mut lifecycle_rx) = mpsc::channel(16);
    let (runner_updates, mut runner_update_receiver) = mpsc::channel(256);
    let (closing_tx, closing_rx) = watch::channel::<Option<ClosingReason>>(None);
    let active_streams = Arc::new(ActiveStreamTracker::default());
    let watch_hub = WatchHub::default();
    let state = Arc::new(ManagerState::new(
        paths,
        manager_environment(),
        runner_updates,
        watch_hub.clone(),
    ));
    state.restore_services().await;
    info!("served manager is ready");

    // Dedicated accept loops prevent slow per-service operations from starving
    // incoming connections or handshakes on either socket.
    let public_accept = {
        let state = state.clone();
        let closing_rx = closing_rx.clone();
        let active_streams = active_streams.clone();
        tokio::spawn(async move {
            loop {
                match public_listener.accept().await {
                    Ok((stream, _)) => {
                        let state = state.clone();
                        let closing_rx = closing_rx.clone();
                        let active_streams = active_streams.clone();
                        tokio::spawn(async move {
                            if let Err(error) =
                                handle_public_connection(stream, state, closing_rx, active_streams)
                                    .await
                            {
                                warn!(%error, "manager connection ended with error");
                            }
                        });
                    }
                    Err(error) => {
                        warn!(%error, "accept manager connection failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        })
    };
    let control_accept = {
        let lifecycle_tx = lifecycle_tx.clone();
        tokio::spawn(async move {
            loop {
                match control_listener.accept().await {
                    Ok((stream, _)) => {
                        let lifecycle_tx = lifecycle_tx.clone();
                        tokio::spawn(async move {
                            if let Err(error) =
                                handle_control_connection(stream, lifecycle_tx).await
                            {
                                warn!(%error, "control connection ended with error");
                            }
                        });
                    }
                    Err(error) => {
                        warn!(%error, "accept control connection failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        })
    };

    let mut sigterm = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
    let mut sigint = signal(SignalKind::interrupt()).context("install SIGINT handler")?;
    let mut handoff_executable = None;
    let mut relinquished = false;

    loop {
        tokio::select! {
            Some(command) = lifecycle_rx.recv() => match command {
                LifecycleCommand::Shutdown { reply, finished } => {
                    public_accept.abort();
                    control_accept.abort();
                    notify_closing(
                        &watch_hub,
                        &closing_tx,
                        &active_streams,
                        ClosingReason::Shutdown,
                    )
                    .await;
                    let _gate = state.lifecycle_gate.write().await;
                    let result = state.stop_all().await;
                    let _ = reply.send(result);
                    let _ = finished.await;
                    break;
                }
                LifecycleCommand::Handoff { executable } => {
                    public_accept.abort();
                    control_accept.abort();
                    let _gate = state.lifecycle_gate.write().await;
                    notify_closing(
                        &watch_hub,
                        &closing_tx,
                        &active_streams,
                        ClosingReason::Handoff,
                    )
                    .await;
                    handoff_executable = Some(executable);
                    break;
                }
                LifecycleCommand::Relinquish => {
                    public_accept.abort();
                    control_accept.abort();
                    let _gate = state.lifecycle_gate.write().await;
                    notify_closing(
                        &watch_hub,
                        &closing_tx,
                        &active_streams,
                        ClosingReason::Relinquish,
                    )
                    .await;
                    relinquished = true;
                    break;
                }
            },
            Some(update) = runner_update_receiver.recv() => {
                match update {
                    RunnerUpdate::Status { name, generation, status } => {
                        state.apply_runner_status(&name, generation, *status);
                    }
                    RunnerUpdate::Unavailable { name, generation, error } => {
                        let state = state.clone();
                        tokio::spawn(async move {
                            state.recover_unavailable_runner(name, generation, error).await;
                        });
                    }
                }
            }
            _ = sigchld.recv() => inherited.reap(),
            _ = sigterm.recv() => {
                public_accept.abort();
                control_accept.abort();
                notify_closing(
                    &watch_hub,
                    &closing_tx,
                    &active_streams,
                    ClosingReason::Shutdown,
                )
                .await;
                let _gate = state.lifecycle_gate.write().await;
                let _ = state.stop_all().await;
                break;
            }
            _ = sigint.recv() => {
                public_accept.abort();
                control_accept.abort();
                notify_closing(
                    &watch_hub,
                    &closing_tx,
                    &active_streams,
                    ClosingReason::Shutdown,
                )
                .await;
                let _gate = state.lifecycle_gate.write().await;
                let _ = state.stop_all().await;
                break;
            }
            else => break,
        }
    }

    public_accept.abort();
    control_accept.abort();
    let _ = public_accept.await;
    let _ = control_accept.await;
    let _ = fs::remove_file(&public_socket_path);
    let _ = fs::remove_file(&control_socket_path);
    let _ = fs::remove_file(&generation_path);
    if let Some(executable) = handoff_executable {
        reexec_manager(&executable).context("handoff manager process")?;
    }
    Ok(if relinquished {
        DaemonExit::Relinquished
    } else {
        DaemonExit::Stopped
    })
}

async fn notify_closing(
    watch_hub: &WatchHub,
    closing_tx: &watch::Sender<Option<ClosingReason>>,
    active_streams: &ActiveStreamTracker,
    reason: ClosingReason,
) {
    watch_hub.broadcast_closing(reason);
    let _ = closing_tx.send(Some(reason));
    // Wait actively until all watch/attach tasks flush their closing frames,
    // bounded by CLOSING_FLUSH_TIMEOUT so stalled peers cannot block shutdown.
    let _ = tokio::time::timeout(CLOSING_FLUSH_TIMEOUT, active_streams.wait_for_zero()).await;
}

fn bootstrap_paths(paths: &ServedPaths) -> Result<()> {
    fs::create_dir_all(paths.registry_dir()).context("create served enable registry")?;
    let state_served_dir = paths.state_home.join("served");
    fs::create_dir_all(&state_served_dir).context("create served state directory")?;
    fs::set_permissions(&state_served_dir, fs::Permissions::from_mode(0o700))
        .context("restrict served state directory")?;
    fs::create_dir_all(&paths.runtime_dir).context("create served runtime directory")?;
    fs::set_permissions(&paths.runtime_dir, fs::Permissions::from_mode(0o700))
        .context("restrict served runtime directory")?;
    fs::create_dir_all(paths.runners_dir()).context("create served runner directory")?;
    fs::set_permissions(paths.runners_dir(), fs::Permissions::from_mode(0o700))
        .context("restrict served runner directory")?;
    let log_directory = paths.logs_dir();
    if let Err(error) = fs::create_dir_all(&log_directory) {
        warn!(path = %log_directory.display(), %error, "cannot create log directory; persistent logs will fall back to memory");
    } else if let Err(error) =
        fs::set_permissions(&log_directory, fs::Permissions::from_mode(0o700))
    {
        warn!(path = %log_directory.display(), %error, "cannot restrict served log directory");
    }
    Ok(())
}

async fn bind_socket(socket_path: &Path, label: &str) -> Result<(UnixListener, PathBuf)> {
    if let Ok(metadata) = fs::symlink_metadata(socket_path) {
        if metadata.file_type().is_socket() {
            match UnixStream::connect(socket_path).await {
                Ok(_) => bail!(
                    "{label} already running; socket is in use at {}",
                    socket_path.display()
                ),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
                {
                    fs::remove_file(socket_path)
                        .with_context(|| format!("remove stale {label} socket"))?;
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("check existing {label} socket {}", socket_path.display())
                    });
                }
            }
        } else {
            bail!(
                "{label} socket path is not a socket: {}",
                socket_path.display()
            );
        }
    }
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("bind {label} socket {}", socket_path.display()))?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("set {label} socket permissions"))?;
    Ok((listener, socket_path.to_owned()))
}

fn write_generation(paths: &ServedPaths) -> Result<PathBuf> {
    let generation_path = paths.manager_generation();
    let generation = format!("{:032x}", rand::random::<u128>());
    fs::write(&generation_path, generation)
        .with_context(|| format!("write manager generation {}", generation_path.display()))?;
    fs::set_permissions(&generation_path, fs::Permissions::from_mode(0o600))
        .context("set manager generation permissions")?;
    Ok(generation_path)
}

async fn write_rpc_ok<D: Serialize>(
    write_half: &mut tokio::net::unix::OwnedWriteHalf,
    request_id: String,
    data: D,
) -> Result<bool> {
    let response = OkResponsePacket::new(request_id.clone(), data);
    match write_ndjson_checked(write_half, &response, SERVER_MAX_LINE_BYTES).await {
        Ok(()) => Ok(true),
        Err(FrameWriteError::FrameTooLarge { actual, max_bytes }) => {
            warn!(
                actual,
                max_bytes, "RPC response exceeds SERVER_MAX_LINE_BYTES; returning internal_error"
            );
            let error_response = ErrResponsePacket::new(
                Some(request_id),
                ProtocolError::internal_error(format!(
                    "response frame size {actual} exceeds maximum {max_bytes} bytes"
                )),
            );
            write_ndjson(write_half, &error_response, SERVER_MAX_LINE_BYTES).await?;
            Ok(false)
        }
        Err(FrameWriteError::Io(error)) => Err(error.into()),
    }
}

async fn handle_public_connection(
    stream: UnixStream,
    state: Arc<ManagerState>,
    closing_rx: watch::Receiver<Option<ClosingReason>>,
    active_streams: Arc<ActiveStreamTracker>,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = NdjsonReader::new(read_half);
    let mut handshake_done = false;

    loop {
        let map = match reader.read_object(CLIENT_MAX_LINE_BYTES).await {
            Ok(map) => map,
            Err(error) => {
                if let Some(parsed) = frame_error_to_response(error) {
                    let _ = write_ndjson(&mut write_half, &parsed.response, SERVER_MAX_LINE_BYTES)
                        .await;
                }
                return Ok(());
            }
        };

        let request = match parse_rpc_request(map, handshake_done) {
            Ok(request) => request,
            Err(error) => {
                let _ = write_ndjson(&mut write_half, &error.response, SERVER_MAX_LINE_BYTES).await;
                if error.disconnect {
                    return Ok(());
                }
                continue;
            }
        };

        match request.op {
            RequestOp::Hello { .. } => {
                handshake_done = true;
                write_rpc_ok(
                    &mut write_half,
                    request.id,
                    json!({
                        "server": ServerMeta {
                            name: "served".to_owned(),
                            version: env!("CARGO_PKG_VERSION").to_owned(),
                        }
                    }),
                )
                .await?;
            }
            RequestOp::Watch => {
                let (services, subscription) = state.subscribe_watch();
                if write_rpc_ok(&mut write_half, request.id, json!({ "services": services }))
                    .await?
                {
                    let _stream_guard = active_streams.enter();
                    run_watch_stream(reader, write_half, subscription).await;
                    return Ok(());
                }
            }
            RequestOp::Attach { name, cols, rows } => {
                match state.prepare_attach(name, cols, rows).await {
                    Ok(setup) => {
                        if write_rpc_ok(
                            &mut write_half,
                            request.id,
                            AttachOkData {
                                service: setup.service.clone(),
                                tty: setup.tty,
                                writable: setup.writable,
                            },
                        )
                        .await?
                        {
                            let _stream_guard = active_streams.enter();
                            run_attach_stream(reader, write_half, setup, closing_rx).await;
                            return Ok(());
                        }
                    }
                    Err(error) => {
                        let response = ErrResponsePacket::new(Some(request.id), error);
                        write_ndjson(&mut write_half, &response, SERVER_MAX_LINE_BYTES).await?;
                    }
                }
            }
            op => match state.handle_request(op).await {
                Ok(data) => {
                    write_rpc_ok(&mut write_half, request.id, data).await?;
                }
                Err(error) => {
                    let response = ErrResponsePacket::new(Some(request.id), error);
                    write_ndjson(&mut write_half, &response, SERVER_MAX_LINE_BYTES).await?;
                }
            },
        }
    }
}

async fn run_watch_stream(
    mut reader: NdjsonReader<tokio::net::unix::OwnedReadHalf>,
    mut writer: tokio::net::unix::OwnedWriteHalf,
    subscription: WatchSubscription,
) {
    loop {
        tokio::select! {
            incoming = reader.read_object(CLIENT_MAX_LINE_BYTES) => {
                match incoming {
                    Err(FrameReadError::Eof | FrameReadError::Io(_)) => return,
                    Ok(map) => {
                        let reply_to = map
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|v| !v.is_empty())
                            .map(str::to_owned);
                        let response = ErrResponsePacket::new(
                            reply_to,
                            ProtocolError::invalid_state(
                                "client packets are not allowed in Watch mode",
                            ),
                        );
                        let _ = write_ndjson(&mut writer, &response, SERVER_MAX_LINE_BYTES).await;
                        return;
                    }
                    Err(_) => {
                        let response = ErrResponsePacket::new(
                            None,
                            ProtocolError::invalid_state(
                                "client packets are not allowed in Watch mode",
                            ),
                        );
                        let _ = write_ndjson(&mut writer, &response, SERVER_MAX_LINE_BYTES).await;
                        return;
                    }
                }
            }
            (events, closing) = subscription.next_batch() => {
                if let Some(reason) = closing {
                    // Prioritize manager_closing over stale state updates so subscribers
                    // observe the closing reason immediately before the socket shuts down.
                    let packet = WatchEvent::ManagerClosing { reason }.into_packet();
                    let _ = write_ndjson(&mut writer, &packet, SERVER_MAX_LINE_BYTES).await;
                    let _ = writer.shutdown().await;
                    return;
                }
                for event in events {
                    if write_ndjson(&mut writer, &event.into_packet(), SERVER_MAX_LINE_BYTES)
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    }
}

async fn run_attach_stream(
    mut reader: NdjsonReader<tokio::net::unix::OwnedReadHalf>,
    mut writer: tokio::net::unix::OwnedWriteHalf,
    setup: AttachSetup,
    mut closing_rx: watch::Receiver<Option<ClosingReason>>,
) {
    let AttachSetup {
        service,
        tty,
        writable,
        token,
        runner_socket,
        runner_stream,
    } = setup;
    let (mut runner_read, mut runner_write) = tokio::io::split(runner_stream);
    let mut output_buf = vec![0_u8; ATTACH_CHUNK_MAX_RAW_BYTES];

    loop {
        if closing_rx.borrow().is_some() {
            drop(runner_read);
            drop(runner_write);
            send_attach_closed(&mut writer, AttachCloseReason::ManagerClosing, None).await;
            return;
        }
        tokio::select! {
            changed = closing_rx.changed() => {
                if changed.is_ok() && closing_rx.borrow().is_some() {
                    drop(runner_read);
                    drop(runner_write);
                    send_attach_closed(&mut writer, AttachCloseReason::ManagerClosing, None).await;
                    return;
                }
            }
            read_result = runner_read.read(&mut output_buf) => {
                match read_result {
                    Ok(0) => {
                        send_attach_closed(&mut writer, AttachCloseReason::Eof, None).await;
                        return;
                    }
                    Ok(count) => {
                        let chunk = encode_base64(&output_buf[..count]);
                        let packet = AttachServerEvent::AttachOutput { chunk }.into_packet();
                        if write_ndjson(&mut writer, &packet, SERVER_MAX_LINE_BYTES).await.is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        send_attach_closed(
                            &mut writer,
                            AttachCloseReason::Error,
                            Some(format!("runner attach stream error: {error}")),
                        )
                        .await;
                        return;
                    }
                }
            }
            incoming = reader.read_object(CLIENT_MAX_LINE_BYTES) => {
                match incoming {
                    Err(FrameReadError::Eof | FrameReadError::Io(_)) => {
                        return;
                    }
                    Err(FrameReadError::FrameTooLarge { max_bytes }) => {
                        drop(runner_read);
                        drop(runner_write);
                        send_attach_closed(
                            &mut writer,
                            AttachCloseReason::Error,
                            Some(format!("attach frame exceeds {max_bytes} bytes")),
                        )
                        .await;
                        return;
                    }
                    Err(FrameReadError::InvalidJson(message)) => {
                        drop(runner_read);
                        drop(runner_write);
                        send_attach_closed(&mut writer, AttachCloseReason::Error, Some(message))
                            .await;
                        return;
                    }
                    Ok(map) => {
                        let event = match parse_attach_client_event(map) {
                            Ok(event) => event,
                            Err(message) => {
                                drop(runner_read);
                                drop(runner_write);
                                send_attach_closed(
                                    &mut writer,
                                    AttachCloseReason::Error,
                                    Some(message),
                                )
                                .await;
                                return;
                            }
                        };
                        match event {
                            AttachClientEvent::AttachInput { chunk } => {
                                if !writable || chunk.is_empty() {
                                    continue;
                                }
                                let decoded = match decode_base64(&chunk) {
                                    Ok(bytes) => bytes,
                                    Err(message) => {
                                        drop(runner_read);
                                        drop(runner_write);
                                        send_attach_closed(
                                            &mut writer,
                                            AttachCloseReason::Error,
                                            Some(message),
                                        )
                                        .await;
                                        return;
                                    }
                                };
                                if runner_write.write_all(&decoded).await.is_err() {
                                    send_attach_closed(&mut writer, AttachCloseReason::Eof, None)
                                        .await;
                                    return;
                                }
                            }
                            AttachClientEvent::AttachResize { cols, rows } => {
                                if !tty {
                                    continue;
                                }
                                let _ = crate::runner_protocol::request(
                                    &runner_socket,
                                    &service,
                                    RunnerRequest::Resize {
                                        token: token.clone(),
                                        cols,
                                        rows,
                                    },
                                )
                                .await;
                            }
                            AttachClientEvent::AttachDetach => {
                                drop(runner_read);
                                drop(runner_write);
                                if tty {
                                    wait_for_runner_attach_release(&runner_socket, &service).await;
                                }
                                send_attach_closed(&mut writer, AttachCloseReason::Detached, None)
                                    .await;
                                return;
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn wait_for_runner_attach_release(runner_socket: &Path, service: &str) {
    // Wait briefly for the runner to observe the closed raw attach socket and clear
    // `attach_active` before sending `attach_closed(detached)`, so an immediate
    // re-attach on another connection does not race into `attach_busy` (including
    // against live 0.20.0 runners retained across a hot handoff).
    let delays_ms = [0_u64, 1, 2, 5, 10, 10, 15, 20, 25, 30, 35];
    for delay_ms in delays_ms {
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        match crate::runner_protocol::request(runner_socket, service, RunnerRequest::Status).await {
            Ok(RunnerResponse::Status { status }) if !status.attach_active => return,
            Ok(_) => {}
            Err(_) => return,
        }
    }
}

async fn send_attach_closed(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    reason: AttachCloseReason,
    message: Option<String>,
) {
    let packet = AttachServerEvent::AttachClosed { reason, message }.into_packet();
    let _ = write_ndjson(writer, &packet, SERVER_MAX_LINE_BYTES).await;
    let _ = writer.shutdown().await;
}

async fn handle_control_connection(
    stream: UnixStream,
    commands: mpsc::Sender<LifecycleCommand>,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = NdjsonReader::new(read_half);
    let mut handshake_done = false;

    loop {
        let map = match reader.read_object(CLIENT_MAX_LINE_BYTES).await {
            Ok(map) => map,
            Err(error) => {
                if let Some(parsed) = parse_control_frame_error(error) {
                    let _ = write_ndjson(&mut write_half, &parsed.response, SERVER_MAX_LINE_BYTES)
                        .await;
                }
                return Ok(());
            }
        };

        let request = match parse_control_request(map, handshake_done) {
            Ok(request) => request,
            Err(error) => {
                let _ = write_ndjson(&mut write_half, &error.response, SERVER_MAX_LINE_BYTES).await;
                if error.disconnect {
                    return Ok(());
                }
                continue;
            }
        };

        match request.op {
            ControlOp::Hello => {
                handshake_done = true;
                let response = ControlOkResponse::new(request.id, Value::Null);
                write_ndjson(&mut write_half, &response, SERVER_MAX_LINE_BYTES).await?;
            }
            ControlOp::Handoff { executable } => {
                let executable = match validate_handoff_executable(&executable) {
                    Ok(executable) => executable,
                    Err(message) => {
                        let response = ControlErrResponse::new(
                            Some(request.id),
                            "invalid_request",
                            message,
                            Some(json!({ "field": "executable" })),
                        );
                        write_ndjson(&mut write_half, &response, SERVER_MAX_LINE_BYTES).await?;
                        continue;
                    }
                };
                let response = ControlOkResponse::new(request.id, Value::Null);
                write_ndjson(&mut write_half, &response, SERVER_MAX_LINE_BYTES).await?;
                commands
                    .send(LifecycleCommand::Handoff { executable })
                    .await
                    .context("request manager handoff")?;
                return Ok(());
            }
            ControlOp::Relinquish => {
                let response = ControlOkResponse::new(request.id, Value::Null);
                write_ndjson(&mut write_half, &response, SERVER_MAX_LINE_BYTES).await?;
                commands
                    .send(LifecycleCommand::Relinquish)
                    .await
                    .context("request manager relinquish")?;
                return Ok(());
            }
            ControlOp::Shutdown => {
                let (reply, receiver) = oneshot::channel();
                let (finished_sender, finished_receiver) = oneshot::channel();
                commands
                    .send(LifecycleCommand::Shutdown {
                        reply,
                        finished: finished_receiver,
                    })
                    .await
                    .context("request manager shutdown")?;
                match receiver.await.context("receive manager shutdown")? {
                    Ok(()) => {
                        let response = ControlOkResponse::new(request.id, Value::Null);
                        let _ =
                            write_ndjson(&mut write_half, &response, SERVER_MAX_LINE_BYTES).await;
                    }
                    Err(message) => {
                        let response = ControlErrResponse::new(
                            Some(request.id),
                            "internal_error",
                            message,
                            None,
                        );
                        let _ =
                            write_ndjson(&mut write_half, &response, SERVER_MAX_LINE_BYTES).await;
                    }
                }
                let _ = finished_sender.send(());
                return Ok(());
            }
        }
    }
}

fn validate_handoff_executable(value: &str) -> std::result::Result<PathBuf, String> {
    let executable = PathBuf::from(value);
    if !executable.is_absolute() {
        return Err("manager handoff executable must be an absolute path".to_owned());
    }
    let metadata = fs::metadata(&executable)
        .map_err(|error| format!("inspect manager handoff executable: {error}"))?;
    if !metadata.is_file() {
        return Err("manager handoff executable is not a regular file".to_owned());
    }
    if metadata.permissions().mode() & 0o111 == 0 {
        return Err("manager handoff executable is not executable".to_owned());
    }
    Ok(executable)
}

fn reexec_manager(binary: &Path) -> Result<()> {
    let error = Command::new(binary).arg("daemon").exec();
    Err(error).context("exec new served daemon")
}
