use std::{
    collections::HashMap,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock, mpsc},
    task::JoinHandle,
    time::sleep,
};
use tracing::{info, warn};

use crate::{
    config::{LoadedService, ServiceSource, load_source},
    control_protocol::{self, ControlOp},
    ipc::{HandoffStream, into_handoff, receive_json, send_json},
    paths::ServedPaths,
    process,
    protocol::{
        EnableKind, HistoryChunkData, HistoryRecord, ProtocolError, RequestOp, Service,
        ServiceState,
    },
    runner_protocol::{
        LaunchSpec, RunnerErrorCode, RunnerMetadata, RunnerRequest, RunnerResponse,
        RunnerServiceState, RunnerStatus,
    },
};

const RUNNER_START_ATTEMPTS: usize = 100;
const RUNNER_START_DELAY: Duration = Duration::from_millis(20);
pub const SUPERVISOR_RELINQUISH_EXIT_CODE: i32 = 75;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonExit {
    Stopped,
    Relinquished,
}

mod daemon;
mod reaper;
mod watch_hub;
mod watcher;

pub use daemon::run_daemon;

use watch_hub::{WatchHub, WatchSubscription};
use watcher::RunnerUpdate;

struct AttachSetup {
    service: String,
    tty: bool,
    writable: bool,
    token: String,
    runner_socket: PathBuf,
    runner_stream: HandoffStream,
}

fn read_enabled_source(path: &Path) -> Result<ServiceSource, String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if !metadata.file_type().is_symlink() {
        return Err(format!(
            "legacy non-symlink entry {} is ignored; enabled/ only accepts symlinks now — move cwd into the config file, remove this entry, and re-enable with 'served enable [-f <path>]'",
            path.display()
        ));
    }
    let target = fs::canonicalize(path).map_err(|error| error.to_string())?;
    if target.is_dir() {
        Ok(ServiceSource::Directory(target))
    } else if target.is_file() {
        Ok(ServiceSource::File(target))
    } else {
        Err(format!(
            "enable link {} must point to a directory or configuration file",
            path.display()
        ))
    }
}

fn legacy_run_registry_dir(paths: &ServedPaths) -> PathBuf {
    paths.config_home.join("served").join("run")
}

fn has_legacy_run_artifact(paths: &ServedPaths, name: &str) -> bool {
    legacy_run_registry_dir(paths)
        .join(format!("{name}.json"))
        .is_file()
        || paths.runner_dir(name).join("transient.json").is_file()
}

struct ManagedService {
    definition: LoadedService,
    runner_socket: PathBuf,
    status: RunnerStatus,
    watcher_generation: u64,
    watcher: JoinHandle<()>,
}

impl ManagedService {
    fn to_public(&self) -> Service {
        Service {
            name: self.definition.config.name.clone(),
            directory: self.definition.directory.display().to_string(),
            config_file: self
                .definition
                .config_file
                .as_ref()
                .map(|path| path.display().to_string()),
            state: public_service_state(self.status.state),
            pid: self.status.pid,
            tty: self.definition.config.tty,
            restart: self.status.restart,
            persist_logs: self.status.persist_logs,
            attach_active: self.status.attach_active,
            output_tail: self.status.output_tail.clone(),
        }
    }
}

struct ServiceRegistry {
    services: HashMap<String, ManagedService>,
    next_watcher_generation: u64,
}

struct ManagerState {
    paths: ServedPaths,
    base_environment: std::collections::BTreeMap<String, String>,
    runner_updates: mpsc::Sender<RunnerUpdate>,
    watch_hub: WatchHub,
    /// Shared read guard for per-service operations; exclusive write guard for
    /// daemon shutdown/handoff/relinquish so in-flight mutations finish cleanly.
    lifecycle_gate: AsyncRwLock<()>,
    /// Per-service async lock serializing mutations targeting the same service name.
    service_locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    /// Short-lived synchronous lock over the in-memory service map; never held across `.await`.
    registry: StdMutex<ServiceRegistry>,
}

impl ManagerState {
    fn new(
        paths: ServedPaths,
        base_environment: std::collections::BTreeMap<String, String>,
        runner_updates: mpsc::Sender<RunnerUpdate>,
        watch_hub: WatchHub,
    ) -> Self {
        Self {
            paths,
            base_environment,
            runner_updates,
            watch_hub,
            lifecycle_gate: AsyncRwLock::new(()),
            service_locks: StdMutex::new(HashMap::new()),
            registry: StdMutex::new(ServiceRegistry {
                services: HashMap::new(),
                next_watcher_generation: 1,
            }),
        }
    }

    fn service_lock(&self, name: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self
            .service_locks
            .lock()
            .expect("service locks mutex poisoned");
        locks
            .entry(name.to_owned())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    fn prune_service_lock(&self, name: &str) {
        let mut locks = self
            .service_locks
            .lock()
            .expect("service locks mutex poisoned");
        if locks
            .get(name)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            locks.remove(name);
        }
    }

    fn subscribe_watch(&self) -> (Vec<Service>, WatchSubscription) {
        let (mut services, subscription) = {
            let registry = self.registry.lock().expect("registry mutex poisoned");
            let subscription = self.watch_hub.subscribe();
            let services: Vec<_> = registry
                .services
                .values()
                .map(ManagedService::to_public)
                .collect();
            (services, subscription)
        };
        services.sort_by(|left, right| left.name.cmp(&right.name));
        (services, subscription)
    }

    async fn restore_services(&self) {
        self.restore_enabled().await;
        self.warn_legacy_run_artifacts();
        self.cleanup_orphan_runners().await;
    }

    async fn restore_enabled(&self) {
        let directory = self.paths.registry_dir();
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                warn!(path = %directory.display(), %error, "cannot scan enabled registry");
                return;
            }
        };
        for entry in entries.flatten() {
            let link = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let loaded = match read_enabled_source(&link) {
                Ok(source) => self.load_for_restore(&name, &source).await,
                Err(error) => Err(error),
            };
            match loaded {
                Ok(service) if service.config.name == name => {
                    let already_tracked = self
                        .registry
                        .lock()
                        .expect("registry mutex poisoned")
                        .services
                        .contains_key(&name);
                    if already_tracked {
                        warn!(service = %name, "ignoring duplicate enabled service");
                    } else if let Err(error) = self.ensure_service_locked(service).await {
                        warn!(service = %name, error = %error.message, "cannot restore enabled service");
                    }
                }
                Ok(service) => warn!(
                    link = %name,
                    config_name = %service.config.name,
                    "enable link name does not match service config"
                ),
                Err(error) => warn!(service = %name, %error, "ignoring invalid enabled service"),
            }
        }
    }

    fn warn_legacy_run_artifacts(&self) {
        let run_dir = legacy_run_registry_dir(&self.paths);
        if let Ok(entries) = fs::read_dir(&run_dir) {
            let mut names: Vec<_> = entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| !name.starts_with('.'))
                .collect();
            names.sort();
            if !names.is_empty() {
                warn!(
                    path = %run_dir.display(),
                    entries = ?names,
                    "`served run` has been removed; ignoring legacy run definitions and leaving them on disk — create .served.json5 files and register them with `served enable`"
                );
            }
        }
        if let Ok(entries) = fs::read_dir(self.paths.runners_dir()) {
            let mut names: Vec<_> = entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    self.paths
                        .runner_dir(&name)
                        .join("transient.json")
                        .is_file()
                        .then_some(name)
                })
                .collect();
            names.sort();
            if !names.is_empty() {
                warn!(
                    services = ?names,
                    "`served run` has been removed; ignoring legacy transient run definitions and leaving them on disk"
                );
            }
        }
    }

    async fn load_for_restore(
        &self,
        name: &str,
        source: &ServiceSource,
    ) -> Result<LoadedService, String> {
        validate_target_name(name).map_err(|error| error.message)?;
        if let Ok(status) = self
            .fetch_runner_status(&self.paths.runner_socket(name), name)
            .await
        {
            if status.manually_stopped {
                if let Some(spec) = status.spec {
                    let mut service = spec.into_loaded().map_err(|error| error.to_string())?;
                    service.config_file = match source {
                        ServiceSource::File(file) => Some(file.clone()),
                        ServiceSource::Directory(directory) => {
                            crate::config::resolve_config_file(directory)
                                .map(|file| file.path().to_owned())
                        }
                    };
                    return Ok(service);
                }
            }
        }
        load_source(source, &self.base_environment).map_err(|error| error.to_string())
    }

    async fn ensure_service_locked(
        &self,
        service: LoadedService,
    ) -> Result<Service, ProtocolError> {
        let name = service.config.name.clone();
        validate_target_name(&name)?;
        let runner_socket = self.ensure_runner_socket(&name).await?;
        let status = self.fetch_runner_status(&runner_socket, &name).await?;
        if status.manually_stopped {
            return Ok(self.track_service(service, runner_socket, status));
        }
        let preserve_stop = self
            .registry
            .lock()
            .expect("registry mutex poisoned")
            .services
            .get(&name)
            .is_some_and(|service| service.status.manually_stopped);
        let spec = LaunchSpec::from_loaded(&service);
        let log_directory = self.paths.logs_dir().join(&name).display().to_string();
        let request = if preserve_stop && status.spec.is_none() {
            RunnerRequest::ConfigureStopped {
                spec,
                log_directory,
            }
        } else {
            RunnerRequest::Configure {
                spec,
                log_directory,
            }
        };
        self.runner_ok(&runner_socket, &name, request).await?;
        let status = self.fetch_runner_status(&runner_socket, &name).await?;
        Ok(self.track_service(service, runner_socket, status))
    }

    async fn runner_ok(
        &self,
        socket: &Path,
        name: &str,
        request: RunnerRequest,
    ) -> Result<(), ProtocolError> {
        match crate::runner_protocol::request(socket, name, request)
            .await
            .map_err(|error| ProtocolError::runner_unavailable(name, error.message))?
        {
            RunnerResponse::Ok => Ok(()),
            response => Err(ProtocolError::runner_unavailable(
                name,
                format!("unexpected runner response: {response:?}"),
            )),
        }
    }

    fn track_service(
        &self,
        service: LoadedService,
        runner_socket: PathBuf,
        status: RunnerStatus,
    ) -> Service {
        let name = service.config.name.clone();
        let mut registry = self.registry.lock().expect("registry mutex poisoned");
        let watcher_generation = registry.next_watcher_generation;
        registry.next_watcher_generation = registry.next_watcher_generation.wrapping_add(1).max(1);
        let watcher = watcher::spawn(
            runner_socket.clone(),
            name.clone(),
            watcher_generation,
            self.runner_updates.clone(),
        );
        let managed = ManagedService {
            definition: service,
            runner_socket,
            status,
            watcher_generation,
            watcher,
        };
        let snapshot = managed.to_public();
        if let Some(previous) = registry.services.insert(name, managed) {
            previous.watcher.abort();
        }
        self.watch_hub.publish_updated(snapshot.clone());
        snapshot
    }

    async fn ensure_runner_socket(&self, name: &str) -> Result<PathBuf, ProtocolError> {
        let runner_dir = self.paths.runner_dir(name);
        fs::create_dir_all(&runner_dir).map_err(|error| {
            ProtocolError::runner_unavailable(
                name,
                format!("create runner directory {}: {error}", runner_dir.display()),
            )
        })?;
        fs::set_permissions(&runner_dir, fs::Permissions::from_mode(0o700)).map_err(|error| {
            ProtocolError::runner_unavailable(
                name,
                format!(
                    "restrict runner directory {}: {error}",
                    runner_dir.display()
                ),
            )
        })?;
        let socket = self.paths.runner_socket(name);

        let connect_error = match crate::runner_protocol::connect(&socket, name).await {
            Ok(_) => return Ok(socket),
            Err(error) => error,
        };

        if runner_identity_alive(&self.paths.runner_metadata(name)) {
            return Err(ProtocolError::runner_unavailable(
                name,
                format!(
                    "runner for service {name:?} is alive but cannot be contacted ({connect_error}); if it is from an older served release, stop the legacy runner or restart served"
                ),
            ));
        }
        remove_stale_runner_files(&self.paths, name);
        let binary = std::env::current_exe()
            .map_err(|error| ProtocolError::internal_error(error.to_string()))?;
        let mut child = tokio::process::Command::new(binary)
            .arg("runner")
            .arg("--name")
            .arg(name)
            .arg("--socket")
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| {
                ProtocolError::runner_unavailable(
                    name,
                    format!("spawn runner for {name:?}: {error}"),
                )
            })?;
        tokio::spawn(async move {
            let _ = child.wait().await;
        });

        for _ in 0..RUNNER_START_ATTEMPTS {
            if crate::runner_protocol::connect(&socket, name).await.is_ok() {
                return Ok(socket);
            }
            sleep(RUNNER_START_DELAY).await;
        }
        Err(ProtocolError::runner_unavailable(
            name,
            format!("runner for service {name:?} did not become ready"),
        ))
    }

    async fn fetch_runner_status(
        &self,
        socket: &Path,
        name: &str,
    ) -> Result<RunnerStatus, ProtocolError> {
        match crate::runner_protocol::request(socket, name, RunnerRequest::Status)
            .await
            .map_err(|error| ProtocolError::runner_unavailable(name, error.message))?
        {
            RunnerResponse::Status { status } => Ok(status),
            response => Err(ProtocolError::runner_unavailable(
                name,
                format!("unexpected runner status response: {response:?}"),
            )),
        }
    }

    async fn handle_request(&self, op: RequestOp) -> Result<Value, ProtocolError> {
        match op {
            RequestOp::List => Ok(json!({ "services": self.list_services() })),
            RequestOp::Get { name } => {
                let service = self.get_service(&name)?;
                Ok(json!({ "service": service }))
            }
            RequestOp::Enable { kind, path } => {
                let service = self.enable(kind, PathBuf::from(path)).await?;
                Ok(json!({ "service": service }))
            }
            RequestOp::Disable { name } => {
                self.disable(&name).await?;
                Ok(Value::Null)
            }
            RequestOp::Start { name } => {
                let service = self.restart(&name, true).await?;
                Ok(json!({ "service": service }))
            }
            RequestOp::Stop { name } => {
                let service = self.stop_service(&name).await?;
                Ok(json!({ "service": service }))
            }
            RequestOp::Restart { name } => {
                let service = self.restart(&name, false).await?;
                Ok(json!({ "service": service }))
            }
            RequestOp::HistoryList { name } => {
                let records = self.history_list(&name).await?;
                Ok(json!({ "service": name, "records": records }))
            }
            RequestOp::HistoryChunk {
                name,
                run_id,
                offset,
                limit,
            } => {
                let chunk = self.history_chunk(&name, run_id, offset, limit).await?;
                Ok(serde_json::to_value(chunk)
                    .map_err(|error| ProtocolError::internal_error(error.to_string()))?)
            }
            RequestOp::Hello { .. } | RequestOp::Watch | RequestOp::Attach { .. } => Err(
                ProtocolError::invalid_state("operation must use its dedicated connection path"),
            ),
        }
    }

    fn get_service(&self, name: &str) -> Result<Service, ProtocolError> {
        validate_target_name(name)?;
        self.registry
            .lock()
            .expect("registry mutex poisoned")
            .services
            .get(name)
            .map(ManagedService::to_public)
            .ok_or_else(|| ProtocolError::service_not_found(name))
    }

    async fn history_list(&self, name: &str) -> Result<Vec<HistoryRecord>, ProtocolError> {
        validate_target_name(name)?;
        let runner_socket = self
            .registry
            .lock()
            .expect("registry mutex poisoned")
            .services
            .get(name)
            .map(|service| service.runner_socket.clone())
            .ok_or_else(|| ProtocolError::service_not_found(name))?;
        match crate::runner_protocol::request(&runner_socket, name, RunnerRequest::HistoryList)
            .await
            .map_err(|error| ProtocolError::runner_unavailable(name, error.message))?
        {
            RunnerResponse::HistoryList { records } => Ok(records
                .into_iter()
                .map(|record| HistoryRecord {
                    run_id: record.id,
                    bytes: record.bytes,
                    current: record.current,
                    persisted: record.persisted,
                })
                .collect()),
            response => Err(ProtocolError::runner_unavailable(
                name,
                format!("unexpected runner history response: {response:?}"),
            )),
        }
    }

    async fn history_chunk(
        &self,
        name: &str,
        run_id: String,
        offset: u64,
        limit: u32,
    ) -> Result<HistoryChunkData, ProtocolError> {
        validate_target_name(name)?;
        let runner_socket = self
            .registry
            .lock()
            .expect("registry mutex poisoned")
            .services
            .get(name)
            .map(|service| service.runner_socket.clone())
            .ok_or_else(|| ProtocolError::service_not_found(name))?;
        match crate::runner_protocol::request(
            &runner_socket,
            name,
            RunnerRequest::HistoryChunk {
                id: run_id.clone(),
                offset,
                limit,
            },
        )
        .await
        {
            Ok(RunnerResponse::HistoryChunk {
                id,
                offset,
                next_offset,
                total,
                total_lines,
                eof,
                content,
            }) => Ok(HistoryChunkData {
                service: name.to_owned(),
                run_id: id,
                offset,
                next_offset,
                total_bytes: total,
                total_lines,
                eof,
                content,
            }),
            Ok(response) => Err(ProtocolError::runner_unavailable(
                name,
                format!("unexpected runner history response: {response:?}"),
            )),
            Err(error) => match error.code {
                RunnerErrorCode::HistoryNotFound => {
                    Err(ProtocolError::history_not_found(name, &run_id))
                }
                RunnerErrorCode::InvalidRequest => Err(ProtocolError::invalid_request(
                    Some("run_id"),
                    error.message,
                )),
                _ => Err(ProtocolError::runner_unavailable(name, error.message)),
            },
        }
    }

    async fn enable(&self, kind: EnableKind, path: PathBuf) -> Result<Service, ProtocolError> {
        let _gate = self.lifecycle_gate.read().await;
        let path_str = path.display().to_string();
        if !path.is_absolute() {
            return Err(ProtocolError::invalid_request(
                Some("path"),
                "enable path must be absolute",
            ));
        }
        let source = match kind {
            EnableKind::Directory => {
                if !path.exists() {
                    return Err(ProtocolError::invalid_config(
                        Some(&path_str),
                        format!("service directory does not exist: {path_str}"),
                    ));
                }
                if !path.is_dir() {
                    return Err(ProtocolError::invalid_config(
                        Some(&path_str),
                        format!("service directory is not a directory: {path_str}"),
                    ));
                }
                let canonical = fs::canonicalize(&path).map_err(|error| {
                    ProtocolError::invalid_config(Some(&path_str), error.to_string())
                })?;
                ServiceSource::Directory(canonical)
            }
            EnableKind::File => {
                if !path.exists() {
                    return Err(ProtocolError::invalid_config(
                        Some(&path_str),
                        format!("configuration file does not exist: {path_str}"),
                    ));
                }
                if !path.is_file() {
                    return Err(ProtocolError::invalid_config(
                        Some(&path_str),
                        format!("configuration path is not a regular file: {path_str}"),
                    ));
                }
                let parent = path.parent().ok_or_else(|| {
                    ProtocolError::invalid_config(
                        Some(&path_str),
                        "configuration path must name a file",
                    )
                })?;
                let canonical_parent = fs::canonicalize(parent).map_err(|error| {
                    ProtocolError::invalid_config(Some(&path_str), error.to_string())
                })?;
                let file_name = path.file_name().ok_or_else(|| {
                    ProtocolError::invalid_config(
                        Some(&path_str),
                        "configuration path must name a file",
                    )
                })?;
                ServiceSource::File(canonical_parent.join(file_name))
            }
        };

        let service = load_source(&source, &self.base_environment)
            .map_err(|error| ProtocolError::invalid_config(Some(&path_str), error.to_string()))?;
        let name = service.config.name.clone();
        let lock = self.service_lock(&name);
        let _service_guard = lock.lock().await;
        let link = self.paths.registry_dir().join(&name);
        if let Ok(metadata) = fs::symlink_metadata(&link) {
            if !metadata.file_type().is_symlink() {
                return Err(ProtocolError::service_already_exists(
                    &name,
                    format!(
                        "service name {name:?} has a legacy non-symlink entry at {}; remove it and re-enable",
                        link.display()
                    ),
                ));
            }
            return Err(ProtocolError::service_already_exists(
                &name,
                format!("service name {name:?} is already enabled"),
            ));
        }
        if self
            .registry
            .lock()
            .expect("registry mutex poisoned")
            .services
            .contains_key(&name)
        {
            return Err(ProtocolError::service_already_exists(
                &name,
                format!("service name {name:?} is already managed"),
            ));
        }
        let target = match &source {
            ServiceSource::Directory(path) | ServiceSource::File(path) => path,
        };
        symlink(target, &link).map_err(|error| {
            ProtocolError::internal_error(format!("create enable link {}: {error}", link.display()))
        })?;
        match self.ensure_service_locked(service).await {
            Ok(snapshot) => {
                info!(path = %target.display(), "service enabled");
                Ok(snapshot)
            }
            Err(error) => match fs::remove_file(&link) {
                Ok(()) => Err(error),
                Err(rollback_error) => Err(ProtocolError::internal_error(format!(
                    "{}; rollback failed removing enable link {}: {rollback_error}",
                    error.message,
                    link.display()
                ))),
            },
        }
    }

    async fn disable(&self, name: &str) -> Result<(), ProtocolError> {
        validate_target_name(name)?;
        let _gate = self.lifecycle_gate.read().await;
        let result = {
            let lock = self.service_lock(name);
            let _service_guard = lock.lock().await;
            let socket = self
                .registry
                .lock()
                .expect("registry mutex poisoned")
                .services
                .get(name)
                .map(|service| service.runner_socket.clone())
                .ok_or_else(|| ProtocolError::service_not_found(name))?;
            stop_runner(&socket, name)
                .await
                .map_err(|message| ProtocolError::runner_unavailable(name, message))?;
            let link = self.paths.registry_dir().join(name);
            fs::remove_file(&link).map_err(|error| {
                ProtocolError::internal_error(format!("remove enable link: {error}"))
            })?;
            {
                let mut registry = self.registry.lock().expect("registry mutex poisoned");
                if let Some(service) = registry.services.remove(name) {
                    service.watcher.abort();
                }
                self.watch_hub.publish_removed(name);
            }
            let _ = fs::remove_dir(self.paths.runner_dir(name));
            info!(service = %name, "service removed");
            Ok(())
        };
        self.prune_service_lock(name);
        result
    }

    async fn stop_service(&self, name: &str) -> Result<Service, ProtocolError> {
        validate_target_name(name)?;
        let _gate = self.lifecycle_gate.read().await;
        let lock = self.service_lock(name);
        let _service_guard = lock.lock().await;
        let service = self
            .registry
            .lock()
            .expect("registry mutex poisoned")
            .services
            .get(name)
            .ok_or_else(|| ProtocolError::service_not_found(name))?
            .definition
            .clone();
        let socket = self.ensure_runner_socket(name).await?;
        let status = self.fetch_runner_status(&socket, name).await?;
        if status.spec.is_none() {
            self.runner_ok(
                &socket,
                name,
                RunnerRequest::ConfigureStopped {
                    spec: LaunchSpec::from_loaded(&service),
                    log_directory: self.paths.logs_dir().join(name).display().to_string(),
                },
            )
            .await?;
        } else {
            self.runner_ok(&socket, name, RunnerRequest::StopService)
                .await?;
        }
        let status = self.fetch_runner_status(&socket, name).await?;
        Ok(self.track_service(service, socket, status))
    }

    async fn restart(&self, name: &str, start_only: bool) -> Result<Service, ProtocolError> {
        validate_target_name(name)?;
        let _gate = self.lifecycle_gate.read().await;
        let lock = self.service_lock(name);
        let _service_guard = lock.lock().await;
        if !self
            .registry
            .lock()
            .expect("registry mutex poisoned")
            .services
            .contains_key(name)
        {
            return Err(ProtocolError::service_not_found(name));
        }
        if start_only {
            let socket = self.ensure_runner_socket(name).await?;
            let status = self.fetch_runner_status(&socket, name).await?;
            if matches!(
                status.state,
                RunnerServiceState::Starting
                    | RunnerServiceState::Running
                    | RunnerServiceState::Restarting
            ) {
                let mut registry = self.registry.lock().expect("registry mutex poisoned");
                let managed = registry
                    .services
                    .get_mut(name)
                    .ok_or_else(|| ProtocolError::service_not_found(name))?;
                managed.status = status;
                let snapshot = managed.to_public();
                self.watch_hub.publish_updated(snapshot.clone());
                return Ok(snapshot);
            }
        }
        let link = self.paths.registry_dir().join(name);
        let source = read_enabled_source(&link).map_err(|message| {
            ProtocolError::invalid_config(Some(&link.display().to_string()), message)
        })?;
        let source_path = match &source {
            ServiceSource::Directory(p) | ServiceSource::File(p) => p.display().to_string(),
        };
        let service = load_source(&source, &self.base_environment).map_err(|error| {
            ProtocolError::invalid_config(Some(&source_path), error.to_string())
        })?;
        if service.config.name != name {
            return Err(ProtocolError::invalid_config(
                Some(&source_path),
                format!(
                    "start/restart cannot rename enabled service from {name:?} to {:?}; disable it first",
                    service.config.name
                ),
            ));
        }
        let socket = self.ensure_runner_socket(name).await?;
        let spec = LaunchSpec::from_loaded(&service);
        let log_directory = self.paths.logs_dir().join(name).display().to_string();
        let request = if start_only {
            RunnerRequest::StartService {
                spec,
                log_directory,
            }
        } else {
            RunnerRequest::Restart {
                spec,
                log_directory,
            }
        };
        self.runner_ok(&socket, name, request).await?;
        let status = self.fetch_runner_status(&socket, name).await?;
        let snapshot = self.track_service(service, socket, status);
        info!(service = %name, "service restarted");
        Ok(snapshot)
    }

    async fn prepare_attach(
        &self,
        name: String,
        cols: Option<u16>,
        rows: Option<u16>,
    ) -> Result<AttachSetup, ProtocolError> {
        validate_target_name(&name)?;
        let _gate = self.lifecycle_gate.read().await;
        let (socket, tty) = {
            let registry = self.registry.lock().expect("registry mutex poisoned");
            let service = registry
                .services
                .get(&name)
                .ok_or_else(|| ProtocolError::service_not_found(&name))?;
            (service.runner_socket.clone(), service.definition.config.tty)
        };
        let status = self.fetch_runner_status(&socket, &name).await?;
        {
            let mut registry = self.registry.lock().expect("registry mutex poisoned");
            if let Some(service) = registry.services.get_mut(&name) {
                if service.status != status {
                    service.status = status.clone();
                    self.watch_hub.publish_updated(service.to_public());
                }
            }
        }
        if !matches!(status.state, RunnerServiceState::Running) || status.pid.is_none() {
            if status.recent_failures >= 3 {
                return Err(ProtocolError::attach_crash_loop(
                    &name,
                    status.recent_failures,
                    status.window_seconds,
                    status.latest_log,
                ));
            }
            return Err(ProtocolError::service_not_running(
                &name,
                public_service_state(status.state),
            ));
        }

        let mut frame = crate::runner_protocol::connect(&socket, &name)
            .await
            .map_err(|error| ProtocolError::runner_unavailable(&name, error.to_string()))?;
        send_json(&mut frame, &RunnerRequest::Attach)
            .await
            .map_err(|error| ProtocolError::runner_unavailable(&name, error.to_string()))?;
        let response = receive_json::<RunnerResponse>(&mut frame)
            .await
            .map_err(|error| ProtocolError::runner_unavailable(&name, error.to_string()))?;
        match response {
            RunnerResponse::Attach { token } => {
                let runner_stream = into_handoff(frame)
                    .map_err(|error| ProtocolError::internal_error(error.to_string()))?;
                if tty {
                    if let (Some(cols), Some(rows)) = (cols, rows) {
                        let _ = crate::runner_protocol::request(
                            &socket,
                            &name,
                            RunnerRequest::Resize {
                                token: token.clone(),
                                cols,
                                rows,
                            },
                        )
                        .await;
                    }
                }
                Ok(AttachSetup {
                    service: name,
                    tty,
                    writable: tty,
                    token,
                    runner_socket: socket,
                    runner_stream,
                })
            }
            RunnerResponse::AttachUnavailable {
                name,
                recent_failures,
                window_seconds,
                latest_log,
            } => Err(ProtocolError::attach_crash_loop(
                &name,
                recent_failures,
                window_seconds,
                latest_log,
            )),
            RunnerResponse::Error { code, message } => match code {
                RunnerErrorCode::AttachBusy => Err(ProtocolError::attach_busy(&name)),
                RunnerErrorCode::NotRunning => Err(ProtocolError::service_not_running(
                    &name,
                    public_service_state(status.state),
                )),
                _ => Err(ProtocolError::runner_unavailable(&name, message)),
            },
            response => Err(ProtocolError::runner_unavailable(
                &name,
                format!("unexpected runner attach response: {response:?}"),
            )),
        }
    }

    async fn stop_all(&self) -> Result<(), String> {
        let services: Vec<_> = {
            let mut registry = self.registry.lock().expect("registry mutex poisoned");
            registry
                .services
                .drain()
                .map(|(name, service)| {
                    service.watcher.abort();
                    (name, service.runner_socket)
                })
                .collect()
        };
        let mut first_error = None;
        for (name, socket) in services {
            if let Err(error) = stop_runner(&socket, &name).await {
                warn!(service = %name, %error, "cannot stop runner during manager shutdown");
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn apply_runner_status(&self, name: &str, generation: u64, status: RunnerStatus) {
        let mut registry = self.registry.lock().expect("registry mutex poisoned");
        let Some(service) = registry.services.get_mut(name) else {
            return;
        };
        if service.watcher_generation == generation && service.status != status {
            service.status = status;
            self.watch_hub.publish_updated(service.to_public());
        }
    }

    async fn recover_unavailable_runner(&self, name: String, generation: u64, error: String) {
        let Ok(_gate) = self.lifecycle_gate.try_read() else {
            return;
        };
        let lock = self.service_lock(&name);
        let _service_guard = lock.lock().await;
        let definition = {
            let registry = self.registry.lock().expect("registry mutex poisoned");
            let Some(service) = registry.services.get(&name) else {
                return;
            };
            if service.watcher_generation != generation {
                return;
            }
            service.definition.clone()
        };
        match self.ensure_service_locked(definition).await {
            Ok(_) => warn!(service = %name, "recreated unavailable runner"),
            Err(recovery_error) => {
                warn!(service = %name, %error, recovery_error = %recovery_error.message, "runner unavailable");
                let mut registry = self.registry.lock().expect("registry mutex poisoned");
                if let Some(service) = registry.services.get_mut(&name) {
                    if service.watcher_generation == generation {
                        service.status.state = RunnerServiceState::Failed;
                        service.status.pid = None;
                        service.status.attach_active = false;
                        self.watch_hub.publish_updated(service.to_public());
                    }
                }
            }
        }
    }

    async fn cleanup_orphan_runners(&self) {
        let Ok(entries) = fs::read_dir(self.paths.runners_dir()) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if validate_target_name(&name).is_err() {
                continue;
            }
            let tracked = self
                .registry
                .lock()
                .expect("registry mutex poisoned")
                .services
                .contains_key(&name);
            if tracked
                || fs::symlink_metadata(self.paths.registry_dir().join(&name)).is_ok()
                || has_legacy_run_artifact(&self.paths, &name)
            {
                continue;
            }
            if let Err(error) = stop_runner(&self.paths.runner_socket(&name), &name).await {
                warn!(service = %name, %error, "cannot clean orphan runner");
                remove_stale_runner_files(&self.paths, &name);
            }
            let _ = fs::remove_dir(self.paths.runner_dir(&name));
        }
    }

    fn list_services(&self) -> Vec<Service> {
        let mut services: Vec<_> = self
            .registry
            .lock()
            .expect("registry mutex poisoned")
            .services
            .values()
            .map(ManagedService::to_public)
            .collect();
        services.sort_by(|left, right| left.name.cmp(&right.name));
        services
    }
}

fn public_service_state(state: RunnerServiceState) -> ServiceState {
    match state {
        RunnerServiceState::Starting => ServiceState::Starting,
        RunnerServiceState::Running => ServiceState::Running,
        RunnerServiceState::Restarting => ServiceState::Restarting,
        RunnerServiceState::Stopped => ServiceState::Stopped,
        RunnerServiceState::Failed => ServiceState::Failed,
    }
}

async fn stop_runner(socket: &Path, name: &str) -> Result<(), String> {
    match crate::runner_protocol::request(socket, name, RunnerRequest::Stop)
        .await
        .map_err(|error| error.message)?
    {
        RunnerResponse::Ok => {
            // The runner acknowledges process termination before closing its socket.
            // Do not let a following enable or fresh manager adopt that retiring runner.
            for _ in 0..RUNNER_START_ATTEMPTS {
                if !socket.exists() {
                    return Ok(());
                }
                sleep(RUNNER_START_DELAY).await;
            }
            Err(format!(
                "runner for {name:?} did not close its socket after stopping"
            ))
        }
        response => Err(format!("unexpected runner stop response: {response:?}")),
    }
}

async fn stop_all_runners(paths: &ServedPaths) -> Result<(), String> {
    let entries = match fs::read_dir(paths.runners_dir()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("scan runner directory: {error}")),
    };
    let mut first_error = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if validate_target_name(&name).is_err() {
            continue;
        }
        let socket = paths.runner_socket(&name);
        let metadata = paths.runner_metadata(&name);
        if !socket.exists() && !runner_identity_alive(&metadata) {
            remove_stale_runner_files(paths, &name);
            let _ = fs::remove_dir(paths.runner_dir(&name));
            continue;
        }
        if let Err(error) = stop_runner(&socket, &name).await {
            if !runner_identity_alive(&metadata) {
                remove_stale_runner_files(paths, &name);
                let _ = fs::remove_dir(paths.runner_dir(&name));
                continue;
            }
            warn!(service = %name, %error, "cannot stop runner during fallback shutdown");
            if first_error.is_none() {
                first_error = Some(error);
            }
            continue;
        }
        for _ in 0..RUNNER_START_ATTEMPTS {
            if !socket.exists() {
                break;
            }
            sleep(RUNNER_START_DELAY).await;
        }
        let _ = fs::remove_dir(paths.runner_dir(&name));
    }
    first_error.map_or(Ok(()), Err)
}

fn runner_identity_alive(metadata_path: &Path) -> bool {
    let Ok(bytes) = fs::read(metadata_path) else {
        return false;
    };
    let Ok(metadata) = serde_json::from_slice::<RunnerMetadata>(&bytes) else {
        return false;
    };
    process::matches(metadata.runner_pid, metadata.runner_start_time)
        || metadata
            .service_pid
            .zip(metadata.service_start_time)
            .is_some_and(|(pid, start)| process::matches(pid, Some(start)))
}

fn remove_stale_runner_files(paths: &ServedPaths, name: &str) {
    let _ = fs::remove_file(paths.runner_socket(name));
    let _ = fs::remove_file(paths.runner_metadata(name));
}

fn validate_target_name(name: &str) -> Result<(), ProtocolError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name
            .chars()
            .any(|character| !character.is_ascii_alphanumeric() && !"._-".contains(character))
    {
        return Err(ProtocolError::invalid_request(
            Some("name"),
            format!("invalid service name {name:?}"),
        ));
    }
    Ok(())
}

pub async fn request_shutdown(paths: ServedPaths) -> Result<()> {
    match control_protocol::request(&paths.control_socket_path(), ControlOp::Shutdown).await {
        Ok(()) => Ok(()),
        Err(manager_error) => stop_all_runners(&paths).await.map_err(|runner_error| {
            anyhow::anyhow!(
                "manager is unavailable: {manager_error}; fallback shutdown failed: {runner_error}"
            )
        }),
    }
}

pub async fn request_handoff(paths: ServedPaths) -> Result<()> {
    let executable = std::env::current_exe().context("resolve handoff executable")?;
    let executable = executable
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("handoff executable path is not valid UTF-8"))?
        .to_owned();
    let previous_generation = fs::read_to_string(paths.manager_generation()).ok();
    control_protocol::request(
        &paths.control_socket_path(),
        ControlOp::Handoff { executable },
    )
    .await?;
    for _ in 0..RUNNER_START_ATTEMPTS {
        let current_generation = fs::read_to_string(paths.manager_generation()).ok();
        let replaced = match (&previous_generation, &current_generation) {
            (Some(previous), Some(current)) => previous != current,
            (None, Some(_)) => true,
            _ => false,
        };
        if replaced && crate::client::list(&paths).await.is_ok() {
            return Ok(());
        }
        sleep(RUNNER_START_DELAY).await;
    }
    Err(anyhow::anyhow!(
        "new manager did not become ready after handoff"
    ))
}

pub async fn request_relinquish(paths: ServedPaths) -> Result<()> {
    control_protocol::request(&paths.control_socket_path(), ControlOp::Relinquish).await?;
    for _ in 0..RUNNER_START_ATTEMPTS {
        if !paths.socket_path().exists()
            && !paths.control_socket_path().exists()
            && !paths.manager_generation().exists()
        {
            return Ok(());
        }
        sleep(RUNNER_START_DELAY).await;
    }
    Err(anyhow::anyhow!(
        "manager did not release its sockets after relinquish"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn enabled_source_accepts_directory_and_file_symlinks_only() {
        let root = tempdir().unwrap();
        let service_dir = root.path().join("service");
        fs::create_dir(&service_dir).unwrap();
        let config_file = root.path().join("api.custom");
        fs::write(&config_file, "{name:'api', command:'true'}").unwrap();

        let dir_link = root.path().join("dir-link");
        symlink(&service_dir, &dir_link).unwrap();
        assert_eq!(
            read_enabled_source(&dir_link).unwrap(),
            ServiceSource::Directory(fs::canonicalize(&service_dir).unwrap())
        );

        let file_link = root.path().join("file-link");
        symlink(&config_file, &file_link).unwrap();
        assert_eq!(
            read_enabled_source(&file_link).unwrap(),
            ServiceSource::File(fs::canonicalize(&config_file).unwrap())
        );

        let legacy_json = root.path().join("legacy");
        fs::write(
            &legacy_json,
            r#"{"version":1,"source":{"kind":"file","path":"/tmp/api.json5"},"workdir":"/tmp"}"#,
        )
        .unwrap();
        let error = read_enabled_source(&legacy_json).unwrap_err();
        assert!(error.contains("legacy non-symlink"));
        assert!(error.contains("cwd"));
        assert!(legacy_json.is_file());

        let dangling = root.path().join("dangling");
        symlink(root.path().join("missing"), &dangling).unwrap();
        assert!(read_enabled_source(&dangling).is_err());
    }
}
