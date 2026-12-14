use std::{
    collections::HashMap,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio::{sync::mpsc, task::JoinHandle, time::sleep};
use tracing::{info, warn};

use crate::{
    config::{LoadedService, ServiceSource, load_source},
    paths::ServedPaths,
    process,
    protocol::{
        HandoffStream, HistoryRecord, Request, Response, ServiceInfo,
        ServiceState as PublicServiceState, Target, into_handoff, receive_json, send_json,
    },
    runner_protocol::{
        LaunchSpec, RunnerMetadata, RunnerRequest, RunnerResponse, RunnerServiceState, RunnerStatus,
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
mod watcher;

pub use daemon::run_daemon;

struct AttachSetup {
    token: String,
    runner_stream: HandoffStream,
}

#[derive(Debug)]
enum PrepareAttachError {
    Message(String),
    CrashLoop {
        name: String,
        recent_failures: u32,
        latest_log: Option<String>,
    },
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

struct ManagerState {
    paths: ServedPaths,
    base_environment: std::collections::BTreeMap<String, String>,
    services: HashMap<String, ManagedService>,
    runner_updates: mpsc::Sender<RunnerUpdate>,
    next_watcher_generation: u64,
}

use watcher::RunnerUpdate;

impl ManagerState {
    fn new(
        paths: ServedPaths,
        base_environment: std::collections::BTreeMap<String, String>,
        runner_updates: mpsc::Sender<RunnerUpdate>,
    ) -> Self {
        Self {
            paths,
            base_environment,
            services: HashMap::new(),
            runner_updates,
            next_watcher_generation: 1,
        }
    }

    async fn restore_services(&mut self) {
        self.restore_enabled().await;
        self.warn_legacy_run_artifacts();
        self.cleanup_orphan_runners().await;
    }

    async fn restore_enabled(&mut self) {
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
                    if self.services.contains_key(&name) {
                        warn!(service = %name, "ignoring duplicate enabled service");
                    } else if let Err(error) = self.ensure_service(service).await {
                        warn!(service = %name, %error, "cannot restore enabled service");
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
        validate_target_name(name)?;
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

    async fn ensure_service(&mut self, service: LoadedService) -> Result<(), String> {
        let name = service.config.name.clone();
        validate_target_name(&name)?;
        let runner_socket = self.ensure_runner_socket(&name).await?;
        let status = self.fetch_runner_status(&runner_socket, &name).await?;
        if status.manually_stopped {
            return self.track_service(service, runner_socket, status);
        }
        let preserve_stop = self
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
        self.track_service(service, runner_socket, status)
    }

    async fn runner_ok(
        &self,
        socket: &Path,
        name: &str,
        request: RunnerRequest,
    ) -> Result<(), String> {
        match crate::runner_protocol::request(socket, name, request)
            .await
            .map_err(|error| error.to_string())?
        {
            RunnerResponse::Ok => Ok(()),
            response => Err(format!("unexpected runner response: {response:?}")),
        }
    }

    fn track_service(
        &mut self,
        service: LoadedService,
        runner_socket: PathBuf,
        status: RunnerStatus,
    ) -> Result<(), String> {
        let name = service.config.name.clone();
        let watcher_generation = self.next_watcher_generation;
        self.next_watcher_generation = self.next_watcher_generation.wrapping_add(1).max(1);
        let watcher = watcher::spawn(
            runner_socket.clone(),
            name.clone(),
            watcher_generation,
            self.runner_updates.clone(),
        );
        if let Some(previous) = self.services.insert(
            name,
            ManagedService {
                definition: service,
                runner_socket,
                status,
                watcher_generation,
                watcher,
            },
        ) {
            previous.watcher.abort();
        }
        Ok(())
    }

    async fn ensure_runner_socket(&self, name: &str) -> Result<PathBuf, String> {
        let runner_dir = self.paths.runner_dir(name);
        fs::create_dir_all(&runner_dir).map_err(|error| {
            format!("create runner directory {}: {error}", runner_dir.display())
        })?;
        fs::set_permissions(&runner_dir, fs::Permissions::from_mode(0o700)).map_err(|error| {
            format!(
                "restrict runner directory {}: {error}",
                runner_dir.display()
            )
        })?;
        let socket = self.paths.runner_socket(name);

        if crate::runner_protocol::connect(&socket, name).await.is_ok() {
            return Ok(socket);
        }

        if runner_identity_alive(&self.paths.runner_metadata(name)) {
            return Err(format!(
                "runner for service {name:?} is alive but its control socket is unavailable"
            ));
        }
        remove_stale_runner_files(&self.paths, name);
        let binary = std::env::current_exe().map_err(|error| error.to_string())?;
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
            .map_err(|error| format!("spawn runner for {name:?}: {error}"))?;
        tokio::spawn(async move {
            let _ = child.wait().await;
        });

        for _ in 0..RUNNER_START_ATTEMPTS {
            if crate::runner_protocol::connect(&socket, name).await.is_ok() {
                return Ok(socket);
            }
            sleep(RUNNER_START_DELAY).await;
        }
        Err(format!("runner for service {name:?} did not become ready"))
    }

    async fn fetch_runner_status(&self, socket: &Path, name: &str) -> Result<RunnerStatus, String> {
        match crate::runner_protocol::request(socket, name, RunnerRequest::Status)
            .await
            .map_err(|error| error.to_string())?
        {
            RunnerResponse::Status { status } => Ok(status),
            response => Err(format!("unexpected runner status response: {response:?}")),
        }
    }

    async fn handle_request(&mut self, request: Request) -> std::result::Result<Response, String> {
        match request {
            Request::Hello { .. } => Err("handshake must be the first protocol message".to_owned()),
            Request::List => Ok(Response::Services {
                services: self.list_services(),
            }),
            Request::Enable { directory, file } => {
                self.enable(PathBuf::from(directory), file.map(PathBuf::from))
                    .await
            }
            Request::Disable { target } => self.disable(target).await,
            Request::Restart { target } => self.restart(target, false).await,
            Request::Start { target } => self.restart(target, true).await,
            Request::Stop { target } => self.stop_service(target).await,
            Request::Attach { .. } => Err("attach requires a raw socket handoff".to_owned()),
            Request::Resize {
                name,
                token,
                cols,
                rows,
            } => self.resize(name, token, cols, rows).await,
            Request::HistoryList { target } => self.history_list(target).await,
            Request::HistoryChunk {
                target,
                id,
                offset,
                limit,
            } => self.history_chunk(target, id, offset, limit).await,
            Request::ManagerShutdown
            | Request::ManagerHandoff { .. }
            | Request::ManagerRelinquish => {
                Err("manager lifecycle requests must use their dedicated control path".to_owned())
            }
        }
    }

    async fn history_list(&mut self, target: Target) -> std::result::Result<Response, String> {
        let (name, _) = self.resolve_target(&target)?;
        let service = self
            .services
            .get(&name)
            .ok_or_else(|| format!("service {name:?} is not managed"))?;
        match crate::runner_protocol::request(
            &service.runner_socket,
            &name,
            RunnerRequest::HistoryList,
        )
        .await
        .map_err(|error| error.to_string())?
        {
            RunnerResponse::HistoryList { records } => Ok(Response::HistoryList {
                service: name,
                records: records
                    .into_iter()
                    .map(|record| HistoryRecord {
                        id: record.id,
                        bytes: record.bytes,
                        current: record.current,
                        persisted: record.persisted,
                    })
                    .collect(),
            }),
            response => Err(format!("unexpected runner history response: {response:?}")),
        }
    }

    async fn history_chunk(
        &mut self,
        target: Target,
        id: String,
        offset: u64,
        limit: u32,
    ) -> std::result::Result<Response, String> {
        let (name, _) = self.resolve_target(&target)?;
        let service = self
            .services
            .get(&name)
            .ok_or_else(|| format!("service {name:?} is not managed"))?;
        match crate::runner_protocol::request(
            &service.runner_socket,
            &name,
            RunnerRequest::HistoryChunk {
                id: id.clone(),
                offset,
                limit,
            },
        )
        .await
        .map_err(|error| error.to_string())?
        {
            RunnerResponse::HistoryChunk {
                id,
                offset,
                next_offset,
                total,
                total_lines,
                eof,
                content,
            } => Ok(Response::HistoryChunk {
                service: name,
                id,
                offset,
                next_offset,
                total,
                total_lines,
                eof,
                content,
            }),
            response => Err(format!("unexpected runner history response: {response:?}")),
        }
    }

    async fn enable(
        &mut self,
        directory: PathBuf,
        file: Option<PathBuf>,
    ) -> std::result::Result<Response, String> {
        let source = match file {
            Some(path) => {
                if !path.is_absolute() {
                    return Err("configuration path must be absolute".to_owned());
                }
                let parent =
                    fs::canonicalize(path.parent().ok_or("configuration path must name a file")?)
                        .map_err(|error| error.to_string())?;
                let file_path = parent.join(
                    path.file_name()
                        .ok_or("configuration path must name a file")?,
                );
                if !file_path.is_file() {
                    return Err(format!(
                        "configuration path is not a regular file: {}",
                        file_path.display()
                    ));
                }
                ServiceSource::File(file_path)
            }
            None => ServiceSource::Directory(
                fs::canonicalize(&directory).map_err(|error| error.to_string())?,
            ),
        };
        let service =
            load_source(&source, &self.base_environment).map_err(|error| error.to_string())?;
        let link = self.paths.registry_dir().join(&service.config.name);
        if let Ok(metadata) = fs::symlink_metadata(&link) {
            if !metadata.file_type().is_symlink() {
                return Err(format!(
                    "service name {:?} has a legacy non-symlink entry at {}; remove it and re-enable",
                    service.config.name,
                    link.display()
                ));
            }
            return Err(format!(
                "service name {:?} is already enabled",
                service.config.name
            ));
        }
        if self.services.contains_key(&service.config.name) {
            return Err(format!(
                "service name {:?} is already managed",
                service.config.name
            ));
        }
        let target = match &source {
            ServiceSource::Directory(path) | ServiceSource::File(path) => path,
        };
        symlink(target, &link)
            .map_err(|error| format!("create enable link {}: {error}", link.display()))?;
        if let Err(error) = self.ensure_service(service).await {
            return match fs::remove_file(&link) {
                Ok(()) => Err(error),
                Err(rollback_error) => Err(format!(
                    "{error}; rollback failed removing enable link {}: {rollback_error}",
                    link.display()
                )),
            };
        }
        info!(path = %target.display(), "service enabled");
        Ok(Response::Ok)
    }

    async fn disable(&mut self, target: Target) -> std::result::Result<Response, String> {
        let (name, _) = self.resolve_target(&target)?;
        let socket = self
            .services
            .get(&name)
            .map(|service| service.runner_socket.clone())
            .ok_or_else(|| format!("service {name:?} is not managed"))?;
        stop_runner(&socket, &name).await?;
        let link = self.paths.registry_dir().join(&name);
        fs::remove_file(&link).map_err(|error| format!("remove enable link: {error}"))?;
        if let Some(service) = self.services.remove(&name) {
            service.watcher.abort();
        }
        let _ = fs::remove_dir(self.paths.runner_dir(&name));
        info!(service = %name, "service removed");
        Ok(Response::Ok)
    }

    async fn stop_service(&mut self, target: Target) -> Result<Response, String> {
        let (name, _) = self.resolve_target(&target)?;
        let service = self.services[&name].definition.clone();
        let socket = self.ensure_runner_socket(&name).await?;
        let status = self.fetch_runner_status(&socket, &name).await?;
        require_start_stop(&name, &status)?;
        if status.spec.is_none() {
            self.runner_ok(
                &socket,
                &name,
                RunnerRequest::ConfigureStopped {
                    spec: LaunchSpec::from_loaded(&service),
                    log_directory: self.paths.logs_dir().join(&name).display().to_string(),
                },
            )
            .await?;
        } else {
            self.runner_ok(&socket, &name, RunnerRequest::StopService)
                .await?;
        }
        let status = self.fetch_runner_status(&socket, &name).await?;
        self.track_service(service, socket, status)?;
        Ok(Response::Ok)
    }

    async fn restart(
        &mut self,
        target: Target,
        start_only: bool,
    ) -> std::result::Result<Response, String> {
        let (name, _) = self.resolve_target(&target)?;
        if start_only {
            let socket = self.ensure_runner_socket(&name).await?;
            let status = self.fetch_runner_status(&socket, &name).await?;
            require_start_stop(&name, &status)?;
            if matches!(
                status.state,
                RunnerServiceState::Starting
                    | RunnerServiceState::Running
                    | RunnerServiceState::Restarting
            ) {
                self.services.get_mut(&name).unwrap().status = status;
                return Ok(Response::Ok);
            }
        }
        let source = read_enabled_source(&self.paths.registry_dir().join(&name))?;
        let service =
            load_source(&source, &self.base_environment).map_err(|error| error.to_string())?;
        if service.config.name != name {
            return Err(format!(
                "start/restart cannot rename enabled service from {name:?} to {:?}; disable it first",
                service.config.name
            ));
        }
        let socket = self.ensure_runner_socket(&name).await?;
        let spec = LaunchSpec::from_loaded(&service);
        let log_directory = self.paths.logs_dir().join(&name).display().to_string();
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
        self.runner_ok(&socket, &name, request).await?;
        let status = self.fetch_runner_status(&socket, &name).await?;
        self.track_service(service, socket, status)?;
        info!(service = %name, "service restarted");
        Ok(Response::Ok)
    }

    fn resolve_target(&self, target: &Target) -> std::result::Result<(String, PathBuf), String> {
        match target {
            Target::Name(name) => {
                validate_target_name(name)?;
                let service = self
                    .services
                    .get(name)
                    .ok_or_else(|| format!("service {name:?} is not managed"))?;
                Ok((name.clone(), service.definition.directory.clone()))
            }
            Target::Directory(directory) => {
                let directory = fs::canonicalize(directory).map_err(|error| error.to_string())?;
                let names = self
                    .services
                    .iter()
                    .filter(|(_, service)| service.definition.directory == directory)
                    .map(|(name, _)| name.clone());
                let name = crate::client::unique_service_name_for_directory(names, &directory)
                    .map_err(|error| error.to_string())?;
                Ok((name, directory))
            }
        }
    }

    async fn prepare_attach(
        &mut self,
        name: String,
    ) -> std::result::Result<AttachSetup, PrepareAttachError> {
        let service = self.services.get(&name).ok_or_else(|| {
            PrepareAttachError::Message(format!("service {name:?} is not managed"))
        })?;
        let socket = service.runner_socket.clone();
        let status = self
            .fetch_runner_status(&socket, &name)
            .await
            .map_err(|error| {
                PrepareAttachError::Message(format!("cannot query service runner: {error}"))
            })?;
        if let Some(service) = self.services.get_mut(&name) {
            service.status = status.clone();
        }
        if !matches!(status.state, RunnerServiceState::Running) || status.pid.is_none() {
            if status.recent_failures >= 3 {
                return Err(PrepareAttachError::CrashLoop {
                    name,
                    recent_failures: status.recent_failures,
                    latest_log: status.latest_log,
                });
            }
            return Err(PrepareAttachError::Message(format!(
                "service {:?} is not running",
                name
            )));
        }

        let mut frame = crate::runner_protocol::connect(&socket, &name)
            .await
            .map_err(|error| PrepareAttachError::Message(error.to_string()))?;
        send_json(&mut frame, &RunnerRequest::Attach)
            .await
            .map_err(|error| PrepareAttachError::Message(error.to_string()))?;
        let response = receive_json::<RunnerResponse>(&mut frame)
            .await
            .map_err(|error| PrepareAttachError::Message(error.to_string()))?;
        match response {
            RunnerResponse::Attach { token } => Ok(AttachSetup {
                token,
                runner_stream: into_handoff(frame)
                    .map_err(|error| PrepareAttachError::Message(error.to_string()))?,
            }),
            RunnerResponse::AttachUnavailable {
                name,
                recent_failures,
                window_seconds: _,
                latest_log,
            } => Err(PrepareAttachError::CrashLoop {
                name,
                recent_failures,
                latest_log,
            }),
            RunnerResponse::Error { message } => Err(PrepareAttachError::Message(message)),
            response => Err(PrepareAttachError::Message(format!(
                "unexpected runner attach response: {response:?}"
            ))),
        }
    }

    async fn resize(
        &mut self,
        name: String,
        token: String,
        cols: u16,
        rows: u16,
    ) -> std::result::Result<Response, String> {
        if cols == 0 || rows == 0 {
            return Err("resize dimensions must be greater than zero".to_owned());
        }
        let service = self
            .services
            .get(&name)
            .ok_or_else(|| format!("service {name:?} is not managed"))?;
        match crate::runner_protocol::request(
            &service.runner_socket,
            &name,
            RunnerRequest::Resize { token, cols, rows },
        )
        .await
        .map_err(|error| error.to_string())?
        {
            RunnerResponse::Ok => Ok(Response::Ok),
            response => Err(format!("unexpected runner resize response: {response:?}")),
        }
    }

    async fn stop_all(&mut self) -> std::result::Result<(), String> {
        let services: Vec<_> = self
            .services
            .iter()
            .map(|(name, service)| (name.clone(), service.runner_socket.clone()))
            .collect();
        let mut first_error = None;
        for (name, socket) in services {
            if let Err(error) = stop_runner(&socket, &name).await {
                warn!(service = %name, %error, "cannot stop runner during manager shutdown");
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        for service in self.services.drain().map(|(_, service)| service) {
            service.watcher.abort();
        }
        first_error.map_or(Ok(()), Err)
    }

    async fn handle_runner_update(&mut self, update: RunnerUpdate) {
        match update {
            RunnerUpdate::Status {
                name,
                generation,
                status,
            } => {
                let Some(service) = self.services.get_mut(&name) else {
                    return;
                };
                if service.watcher_generation == generation {
                    service.status = *status;
                }
            }
            RunnerUpdate::Unavailable {
                name,
                generation,
                error,
            } => {
                let Some(service) = self.services.get(&name) else {
                    return;
                };
                if service.watcher_generation != generation {
                    return;
                }
                let definition = service.definition.clone();
                match self.ensure_service(definition).await {
                    Ok(()) => warn!(service = %name, "recreated unavailable runner"),
                    Err(recovery_error) => {
                        warn!(service = %name, %error, %recovery_error, "runner unavailable");
                        if let Some(service) = self.services.get_mut(&name) {
                            service.status.state = RunnerServiceState::Failed;
                            service.status.pid = None;
                            service.status.attach_active = false;
                        }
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
            if self.services.contains_key(&name)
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

    fn list_services(&self) -> Vec<ServiceInfo> {
        let mut services: Vec<_> = self
            .services
            .values()
            .map(|service| ServiceInfo {
                config_file: service
                    .definition
                    .config_file
                    .as_ref()
                    .map(|path| path.display().to_string()),
                name: service.definition.config.name.clone(),
                directory: service.definition.directory.display().to_string(),
                state: public_service_state(&service.status.state),
                pid: service.status.pid,
                tty: service.definition.config.tty,
                restart: service.status.restart.clone(),
                persist_logs: service.status.persist_logs,
                attach_active: service.status.attach_active,
                output_tail: service.status.output_tail.clone(),
            })
            .collect();
        services.sort_by(|left, right| left.name.cmp(&right.name));
        services
    }
}

fn require_start_stop(name: &str, status: &RunnerStatus) -> Result<(), String> {
    if status.supports_start_stop {
        return Ok(());
    }
    Err(format!(
        "service {name:?} uses an older runner without start/stop support; disable it, then enable it again. This stops the service and discards its in-memory history; persistent logs are retained"
    ))
}

fn public_service_state(state: &RunnerServiceState) -> PublicServiceState {
    match state {
        RunnerServiceState::Starting => PublicServiceState::Starting,
        RunnerServiceState::Running => PublicServiceState::Running,
        RunnerServiceState::Restarting => PublicServiceState::Restarting,
        RunnerServiceState::Stopped => PublicServiceState::Stopped,
        RunnerServiceState::Failed => PublicServiceState::Failed,
    }
}

async fn stop_runner(socket: &Path, name: &str) -> Result<(), String> {
    match crate::runner_protocol::request(socket, name, RunnerRequest::Stop)
        .await
        .map_err(|error| error.to_string())?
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

fn validate_target_name(name: &str) -> std::result::Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name
            .chars()
            .any(|character| !character.is_ascii_alphanumeric() && !"._-".contains(character))
    {
        return Err(format!("invalid service name {name:?}"));
    }
    Ok(())
}

pub async fn request_shutdown(paths: ServedPaths) -> Result<()> {
    match crate::protocol::request(&paths.socket_path(), Request::ManagerShutdown).await {
        Ok(Response::Ok) => Ok(()),
        Ok(Response::Error { message }) => stop_all_runners(&paths).await.map_err(|runner_error| {
            anyhow::anyhow!("manager shutdown failed: {message}; fallback failed: {runner_error}")
        }),
        Ok(response) => bail!("unexpected manager shutdown response: {response:?}"),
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
    match crate::protocol::transfer_request(
        &paths.socket_path(),
        Request::ManagerHandoff { executable },
    )
    .await?
    {
        Response::Ok => {}
        response => bail!("unexpected manager handoff response: {response:?}"),
    }
    for _ in 0..RUNNER_START_ATTEMPTS {
        let current_generation = fs::read_to_string(paths.manager_generation()).ok();
        let replaced = match (&previous_generation, &current_generation) {
            (Some(previous), Some(current)) => previous != current,
            (None, Some(_)) => true,
            _ => false,
        };
        if replaced {
            if let Ok(Response::Services { .. }) =
                crate::protocol::request(&paths.socket_path(), Request::List).await
            {
                return Ok(());
            }
        }
        sleep(RUNNER_START_DELAY).await;
    }
    Err(anyhow::anyhow!(
        "new manager did not become ready after handoff"
    ))
}

pub async fn request_relinquish(paths: ServedPaths) -> Result<()> {
    match crate::protocol::transfer_request(&paths.socket_path(), Request::ManagerRelinquish)
        .await?
    {
        Response::Ok => {}
        response => bail!("unexpected manager relinquish response: {response:?}"),
    }
    for _ in 0..RUNNER_START_ATTEMPTS {
        if !paths.socket_path().exists() && !paths.manager_generation().exists() {
            return Ok(());
        }
        sleep(RUNNER_START_DELAY).await;
    }
    Err(anyhow::anyhow!(
        "manager did not release its socket after relinquish"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServiceConfig;
    use tempfile::tempdir;

    #[tokio::test]
    async fn old_runner_rejects_start_stop_without_receiving_a_mutating_request() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let root = tempfile::Builder::new()
            .prefix("served-old-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = ServedPaths::from_home(root.path());
        fs::create_dir_all(paths.runner_dir("api")).unwrap();
        let socket = paths.runner_socket("api");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let status: RunnerStatus = serde_json::from_value(serde_json::json!({
            "name":"api", "runner_pid":10, "state":"Running", "pid":11, "pid_start_time":12,
            "tty":false, "restart":"always", "persist_logs":false, "attach_active":false,
            "output_tail":"kept", "recent_failures":0, "window_seconds":60, "latest_log":null, "spec":null
        })).unwrap();
        let unexpected = Arc::new(AtomicUsize::new(0));
        let received = unexpected.clone();
        let old_status = status.clone();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut frame = crate::ipc::framed(stream);
                let request = crate::ipc::receive_json::<RunnerRequest>(&mut frame)
                    .await
                    .unwrap();
                assert!(matches!(request, RunnerRequest::Hello { .. }));
                crate::ipc::send_json(
                    &mut frame,
                    &RunnerResponse::Hello {
                        version: 1,
                        name: "api".to_owned(),
                    },
                )
                .await
                .unwrap();
                if let Ok(request) = crate::ipc::receive_json::<RunnerRequest>(&mut frame).await {
                    let response = match request {
                        RunnerRequest::Status => RunnerResponse::Status {
                            status: old_status.clone(),
                        },
                        _ => {
                            received.fetch_add(1, Ordering::SeqCst);
                            RunnerResponse::Error {
                                message: "unsupported request".to_owned(),
                            }
                        }
                    };
                    crate::ipc::send_json(&mut frame, &response).await.unwrap();
                }
            }
        });
        let (updates, _) = mpsc::channel(16);
        let mut manager = ManagerState::new(paths, Default::default(), updates);
        let mut config = ServiceConfig::template(root.path());
        config.name = "api".to_owned();
        manager.services.insert(
            "api".to_owned(),
            ManagedService {
                definition: LoadedService {
                    config_file: None,
                    directory: root.path().to_owned(),
                    config,
                    environment: Default::default(),
                },
                runner_socket: socket,
                status,
                watcher_generation: 1,
                watcher: tokio::spawn(std::future::pending()),
            },
        );
        let start = manager
            .restart(Target::Name("api".to_owned()), true)
            .await
            .unwrap_err();
        let stop = manager
            .stop_service(Target::Name("api".to_owned()))
            .await
            .unwrap_err();
        for error in [start, stop] {
            assert!(error.contains("older runner"));
            assert!(error.contains("in-memory history"));
        }
        assert_eq!(unexpected.load(Ordering::SeqCst), 0);
        assert_eq!(manager.services["api"].status.pid, Some(11));
        manager.services.remove("api").unwrap().watcher.abort();
        server.abort();
    }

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
