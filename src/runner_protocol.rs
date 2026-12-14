use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;

use crate::{
    config::{LoadedService, RestartPolicy, ServiceConfig},
    ipc::{Frame, framed, receive_json, send_json},
};

/// Internal runner IPC protocol (v2).
pub const RUNNER_PROTOCOL_VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchSpec {
    pub directory: String,
    pub config: ServiceConfig,
    pub environment: BTreeMap<String, String>,
}

impl LaunchSpec {
    pub fn from_loaded(service: &LoadedService) -> Self {
        let mut config = service.config.clone();
        config.cwd = None;
        Self {
            directory: service.directory.display().to_string(),
            config,
            environment: service.environment.clone(),
        }
    }

    pub fn into_loaded(self) -> Result<LoadedService> {
        Ok(LoadedService {
            config_file: None,
            directory: PathBuf::from(&self.directory),
            config: self.config,
            environment: self.environment,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunnerServiceState {
    Starting,
    Running,
    Restarting,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerHistoryRecord {
    pub id: String,
    pub bytes: u64,
    pub current: bool,
    pub persisted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerStatus {
    pub manually_stopped: bool,
    pub name: String,
    pub runner_pid: u32,
    pub state: RunnerServiceState,
    pub pid: Option<u32>,
    pub pid_start_time: Option<u64>,
    pub tty: bool,
    pub restart: RestartPolicy,
    pub persist_logs: bool,
    pub attach_active: bool,
    pub output_tail: String,
    pub recent_failures: u32,
    pub window_seconds: u64,
    pub latest_log: Option<String>,
    pub spec: Option<Box<LaunchSpec>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerMetadata {
    pub name: String,
    pub runner_pid: u32,
    #[serde(default)]
    pub runner_start_time: Option<u64>,
    pub service_pid: Option<u32>,
    pub service_start_time: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunnerErrorCode {
    AttachBusy,
    NotRunning,
    HistoryNotFound,
    InvalidRequest,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerError {
    pub code: RunnerErrorCode,
    pub message: String,
}

impl RunnerError {
    pub fn new(code: RunnerErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for RunnerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RunnerError {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RunnerRequest {
    Hello {
        version: u32,
        name: String,
    },
    Configure {
        spec: LaunchSpec,
        log_directory: String,
    },
    Restart {
        spec: LaunchSpec,
        log_directory: String,
    },
    /// Stop the process but retain the runner and its history.
    StopService,
    StartService {
        spec: LaunchSpec,
        log_directory: String,
    },
    /// Restore a manually stopped service into a replacement runner without spawning it.
    ConfigureStopped {
        spec: LaunchSpec,
        log_directory: String,
    },
    Stop,
    Status,
    WatchStatus,
    Attach,
    Resize {
        token: String,
        cols: u16,
        rows: u16,
    },
    HistoryList,
    HistoryChunk {
        id: String,
        offset: u64,
        limit: u32,
    },
    Ping,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RunnerResponse {
    Hello {
        version: u32,
        name: String,
    },
    Ok,
    Status {
        status: RunnerStatus,
    },
    Attach {
        token: String,
    },
    AttachUnavailable {
        name: String,
        recent_failures: u32,
        window_seconds: u64,
        latest_log: Option<String>,
    },
    HistoryList {
        records: Vec<RunnerHistoryRecord>,
    },
    HistoryChunk {
        id: String,
        offset: u64,
        next_offset: u64,
        total: u64,
        total_lines: u64,
        eof: bool,
        content: String,
    },
    Error {
        code: RunnerErrorCode,
        message: String,
    },
}

pub async fn connect(socket_path: &std::path::Path, name: &str) -> Result<Frame> {
    let stream = UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("connect to runner socket {}", socket_path.display()))?;
    let mut frame = framed(stream);
    send_json(
        &mut frame,
        &RunnerRequest::Hello {
            version: RUNNER_PROTOCOL_VERSION,
            name: name.to_owned(),
        },
    )
    .await?;
    match receive_json::<RunnerResponse>(&mut frame).await? {
        RunnerResponse::Hello {
            version,
            name: actual,
        } if version == RUNNER_PROTOCOL_VERSION => {
            if actual != name {
                bail!("runner socket belongs to service {actual:?}, not {name:?}");
            }
            Ok(frame)
        }
        RunnerResponse::Hello { version, .. } => {
            bail!("runner protocol version {version} is unsupported")
        }
        RunnerResponse::Error { message, .. } => bail!("runner handshake failed: {message}"),
        _ => bail!("invalid runner handshake response"),
    }
}

pub async fn request(
    socket_path: &std::path::Path,
    name: &str,
    request: RunnerRequest,
) -> std::result::Result<RunnerResponse, RunnerError> {
    let mut frame = connect(socket_path, name)
        .await
        .map_err(|error| RunnerError::new(RunnerErrorCode::Internal, error.to_string()))?;
    send_json(&mut frame, &request)
        .await
        .map_err(|error| RunnerError::new(RunnerErrorCode::Internal, error.to_string()))?;
    let response = receive_json::<RunnerResponse>(&mut frame)
        .await
        .map_err(|error| RunnerError::new(RunnerErrorCode::Internal, error.to_string()))?;
    if let RunnerResponse::Error { code, message } = response {
        return Err(RunnerError { code, message });
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> LaunchSpec {
        LaunchSpec {
            directory: "/tmp/service".to_owned(),
            config: ServiceConfig {
                cwd: None,
                name: "service".to_owned(),
                command: "echo ok".to_owned(),
                tty: false,
                sync_rows_cols: true,
                no_new_privileges: false,
                restart: RestartPolicy::Always,
                persist_logs: true,
                log_max_bytes: 128,
                log_max_files: 4,
                env: BTreeMap::new(),
            },
            environment: BTreeMap::new(),
        }
    }

    #[test]
    fn runner_v2_spec_and_errors_round_trip() {
        assert_eq!(RUNNER_PROTOCOL_VERSION, 2);
        let original = spec();
        let encoded = serde_json::to_vec(&original).unwrap();
        let decoded: LaunchSpec = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded, original);

        let err = RunnerResponse::Error {
            code: RunnerErrorCode::AttachBusy,
            message: "busy".to_owned(),
        };
        let encoded = serde_json::to_vec(&err).unwrap();
        let decoded: RunnerResponse = serde_json::from_slice(&encoded).unwrap();
        assert!(matches!(
            decoded,
            RunnerResponse::Error {
                code: RunnerErrorCode::AttachBusy,
                message,
            } if message == "busy"
        ));
    }
}
