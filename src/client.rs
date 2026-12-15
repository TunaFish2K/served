use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::net::{
    UnixStream,
    unix::{OwnedReadHalf, OwnedWriteHalf},
};

use crate::{
    ndjson::{
        CLIENT_MAX_LINE_BYTES, FrameReadError, NdjsonReader, SERVER_MAX_LINE_BYTES, new_packet_id,
        write_ndjson,
    },
    paths::ServedPaths,
    protocol::{
        AttachClientEvent, AttachCloseReason, AttachOkData, AttachServerEvent, ClientMeta,
        ClientRequestWire, ClosingReason, EnableKind, ErrorObject, HistoryChunkData, HistoryRecord,
        PUBLIC_PROTOCOL_VERSION, Service, WatchEvent, encode_base64,
    },
};

#[derive(Debug, Clone, Error)]
#[error(
    "attach: service {name:?} is not running after {recent_failures} failures in {window_seconds} seconds"
)]
pub struct AttachUnavailable {
    pub name: String,
    pub recent_failures: u32,
    pub window_seconds: u64,
    pub latest_log: Option<PathBuf>,
}

#[derive(Debug, Error)]
#[error("connect to manager socket {}: {source}", socket.display())]
pub struct ManagerUnavailable {
    pub socket: PathBuf,
    #[source]
    pub source: std::io::Error,
}

#[derive(Debug, Error)]
pub enum RpcError {
    #[error("{0}")]
    Transport(#[from] anyhow::Error),
    #[error("{}", .0.message)]
    Protocol(ErrorObject),
}

pub struct ClientConnection {
    reader: NdjsonReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl ClientConnection {
    pub async fn connect(paths: &ServedPaths) -> Result<Self> {
        Self::connect_socket(&paths.socket_path()).await
    }

    pub async fn connect_socket(socket_path: &Path) -> Result<Self> {
        let stream =
            UnixStream::connect(socket_path)
                .await
                .map_err(|source| ManagerUnavailable {
                    socket: socket_path.to_owned(),
                    source,
                })?;
        let (read_half, write_half) = stream.into_split();
        let mut conn = Self {
            reader: NdjsonReader::new(read_half),
            writer: write_half,
        };
        let client = ClientMeta {
            name: "served-cli".to_owned(),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        };
        conn.rpc("hello", json!({ "client": client }))
            .await
            .map_err(|error| match error {
                RpcError::Protocol(err) => RpcError::Protocol(err).into(),
                RpcError::Transport(err) => anyhow::anyhow!("manager handshake failed: {err}"),
            })?;
        Ok(conn)
    }

    pub async fn rpc(&mut self, op: &'static str, params: Value) -> Result<Value, RpcError> {
        let id = new_packet_id();
        let packet = ClientRequestWire {
            version: PUBLIC_PROTOCOL_VERSION,
            id: id.clone(),
            op,
            params,
        };
        write_ndjson(&mut self.writer, &packet, CLIENT_MAX_LINE_BYTES)
            .await
            .context("send manager request")?;
        let response = self
            .reader
            .read_object(SERVER_MAX_LINE_BYTES)
            .await
            .map_err(|error| anyhow::anyhow!("read manager response: {error:?}"))?;
        if response.get("version").and_then(Value::as_u64)
            != Some(u64::from(PUBLIC_PROTOCOL_VERSION))
        {
            return Err(RpcError::Transport(anyhow::anyhow!(
                "manager protocol version mismatch"
            )));
        }
        if response.get("reply_to").and_then(Value::as_str) != Some(id.as_str()) {
            return Err(RpcError::Transport(anyhow::anyhow!(
                "manager response reply_to mismatch"
            )));
        }
        match response.get("ok").and_then(Value::as_bool) {
            Some(true) => Ok(response.get("data").cloned().unwrap_or(Value::Null)),
            Some(false) => {
                let err_value = response
                    .get("error")
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("error response missing error object"))?;
                let error: ErrorObject =
                    serde_json::from_value(err_value).context("decode manager error object")?;
                Err(RpcError::Protocol(error))
            }
            None => Err(RpcError::Transport(anyhow::anyhow!(
                "invalid manager response envelope"
            ))),
        }
    }

    pub async fn list(&mut self) -> Result<Vec<Service>> {
        let data = self.rpc("list", Value::Null).await?;
        #[derive(Deserialize)]
        struct ListData {
            services: Vec<Service>,
        }
        let parsed: ListData = serde_json::from_value(data).context("decode list response")?;
        Ok(parsed.services)
    }

    pub async fn get(&mut self, name: &str) -> Result<Service> {
        let data = self.rpc("get", json!({ "name": name })).await?;
        decode_service_data(data)
    }

    pub async fn enable(&mut self, kind: EnableKind, path: &Path) -> Result<Service> {
        let data = self
            .rpc(
                "enable",
                json!({ "kind": kind, "path": path.display().to_string() }),
            )
            .await?;
        decode_service_data(data)
    }

    pub async fn disable(&mut self, name: &str) -> Result<()> {
        self.rpc("disable", json!({ "name": name })).await?;
        Ok(())
    }

    pub async fn start(&mut self, name: &str) -> Result<Service> {
        let data = self.rpc("start", json!({ "name": name })).await?;
        decode_service_data(data)
    }

    pub async fn stop(&mut self, name: &str) -> Result<Service> {
        let data = self.rpc("stop", json!({ "name": name })).await?;
        decode_service_data(data)
    }

    pub async fn restart(&mut self, name: &str) -> Result<Service> {
        let data = self.rpc("restart", json!({ "name": name })).await?;
        decode_service_data(data)
    }

    pub async fn history_list(&mut self, name: &str) -> Result<(String, Vec<HistoryRecord>)> {
        let data = self.rpc("history_list", json!({ "name": name })).await?;
        #[derive(Deserialize)]
        struct HistoryListData {
            service: String,
            records: Vec<HistoryRecord>,
        }
        let parsed: HistoryListData =
            serde_json::from_value(data).context("decode history_list response")?;
        Ok((parsed.service, parsed.records))
    }

    pub async fn history_chunk(
        &mut self,
        name: &str,
        run_id: &str,
        offset: u64,
        limit: u32,
    ) -> Result<HistoryChunkData> {
        let data = self
            .rpc(
                "history_chunk",
                json!({
                    "name": name,
                    "run_id": run_id,
                    "offset": offset,
                    "limit": limit,
                }),
            )
            .await?;
        serde_json::from_value(data).context("decode history_chunk response")
    }

    pub async fn resolve_name(&mut self, name: Option<String>, directory: &Path) -> Result<String> {
        if let Some(name) = name {
            return Ok(name);
        }
        let directory = fs::canonicalize(directory).context("canonicalize current directory")?;
        let services = self.list().await?;
        service_name_for_directory(&services, &directory)
    }
}

pub struct WatchStream {
    reader: NdjsonReader<OwnedReadHalf>,
    _writer: OwnedWriteHalf,
}

impl WatchStream {
    pub async fn next_event(&mut self) -> Result<Option<WatchEvent>> {
        let map = match self.reader.read_object(SERVER_MAX_LINE_BYTES).await {
            Ok(map) => map,
            Err(FrameReadError::Eof) => return Ok(None),
            Err(error) => bail!("read watch event: {error:?}"),
        };
        if map.get("version").and_then(Value::as_u64) != Some(u64::from(PUBLIC_PROTOCOL_VERSION)) {
            bail!("watch event protocol version mismatch");
        }
        let event = map
            .get("event")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("watch packet missing event field"))?;
        let data = map
            .get("data")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("watch packet missing data field"))?;
        match event {
            "service_updated" => {
                #[derive(Deserialize)]
                struct Payload {
                    service: Service,
                }
                let payload: Payload =
                    serde_json::from_value(data).context("decode service_updated event")?;
                Ok(Some(WatchEvent::ServiceUpdated {
                    service: payload.service,
                }))
            }
            "service_removed" => {
                #[derive(Deserialize)]
                struct Payload {
                    name: String,
                }
                let payload: Payload =
                    serde_json::from_value(data).context("decode service_removed event")?;
                Ok(Some(WatchEvent::ServiceRemoved { name: payload.name }))
            }
            "manager_closing" => {
                #[derive(Deserialize)]
                struct Payload {
                    reason: ClosingReason,
                }
                let payload: Payload =
                    serde_json::from_value(data).context("decode manager_closing event")?;
                Ok(Some(WatchEvent::ManagerClosing {
                    reason: payload.reason,
                }))
            }
            other => bail!("unknown watch event {other:?}"),
        }
    }
}

pub struct AttachSession {
    pub info: AttachOkData,
    reader: NdjsonReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

pub struct AttachReader {
    reader: NdjsonReader<OwnedReadHalf>,
}

pub struct AttachWriter {
    writer: OwnedWriteHalf,
}

impl AttachSession {
    pub fn split(self) -> (AttachOkData, AttachReader, AttachWriter) {
        (
            self.info,
            AttachReader {
                reader: self.reader,
            },
            AttachWriter {
                writer: self.writer,
            },
        )
    }
}

impl AttachReader {
    pub async fn next_event(&mut self) -> Result<Option<AttachServerEvent>> {
        let map = match self.reader.read_object(SERVER_MAX_LINE_BYTES).await {
            Ok(map) => map,
            Err(FrameReadError::Eof) => return Ok(None),
            Err(error) => bail!("read attach event: {error:?}"),
        };
        if map.get("version").and_then(Value::as_u64) != Some(u64::from(PUBLIC_PROTOCOL_VERSION)) {
            bail!("attach event protocol version mismatch");
        }
        let event = map
            .get("event")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("attach packet missing event field"))?;
        let data = map
            .get("data")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("attach packet missing data field"))?;
        match event {
            "attach_output" => {
                #[derive(Deserialize)]
                struct Payload {
                    chunk: String,
                }
                let payload: Payload =
                    serde_json::from_value(data).context("decode attach_output event")?;
                Ok(Some(AttachServerEvent::AttachOutput {
                    chunk: payload.chunk,
                }))
            }
            "attach_closed" => {
                #[derive(Deserialize)]
                struct Payload {
                    reason: AttachCloseReason,
                    message: Option<String>,
                }
                let payload: Payload =
                    serde_json::from_value(data).context("decode attach_closed event")?;
                Ok(Some(AttachServerEvent::AttachClosed {
                    reason: payload.reason,
                    message: payload.message,
                }))
            }
            other => bail!("unknown attach server event {other:?}"),
        }
    }
}

impl AttachWriter {
    pub async fn send_input(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let packet = AttachClientEvent::AttachInput {
            chunk: encode_base64(bytes),
        }
        .into_packet();
        write_ndjson(&mut self.writer, &packet, CLIENT_MAX_LINE_BYTES)
            .await
            .context("send attach_input")
    }

    pub async fn send_resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        let packet = AttachClientEvent::AttachResize { cols, rows }.into_packet();
        write_ndjson(&mut self.writer, &packet, CLIENT_MAX_LINE_BYTES)
            .await
            .context("send attach_resize")
    }

    pub async fn send_detach(&mut self) -> Result<()> {
        let packet = AttachClientEvent::AttachDetach.into_packet();
        write_ndjson(&mut self.writer, &packet, CLIENT_MAX_LINE_BYTES)
            .await
            .context("send attach_detach")
    }
}

pub async fn list(paths: &ServedPaths) -> Result<Vec<Service>> {
    ClientConnection::connect(paths).await?.list().await
}

pub async fn get(paths: &ServedPaths, name: &str) -> Result<Service> {
    ClientConnection::connect(paths).await?.get(name).await
}

pub async fn enable(paths: &ServedPaths, kind: EnableKind, path: &Path) -> Result<Service> {
    ClientConnection::connect(paths)
        .await?
        .enable(kind, path)
        .await
}

pub async fn disable(paths: &ServedPaths, name: &str) -> Result<()> {
    ClientConnection::connect(paths).await?.disable(name).await
}

pub async fn start(paths: &ServedPaths, name: &str) -> Result<Service> {
    ClientConnection::connect(paths).await?.start(name).await
}

pub async fn stop(paths: &ServedPaths, name: &str) -> Result<Service> {
    ClientConnection::connect(paths).await?.stop(name).await
}

pub async fn restart(paths: &ServedPaths, name: &str) -> Result<Service> {
    ClientConnection::connect(paths).await?.restart(name).await
}

pub async fn history_list(paths: &ServedPaths, name: &str) -> Result<(String, Vec<HistoryRecord>)> {
    ClientConnection::connect(paths)
        .await?
        .history_list(name)
        .await
}

pub async fn history_chunk(
    paths: &ServedPaths,
    name: &str,
    run_id: &str,
    offset: u64,
    limit: u32,
) -> Result<HistoryChunkData> {
    ClientConnection::connect(paths)
        .await?
        .history_chunk(name, run_id, offset, limit)
        .await
}

pub async fn watch(paths: &ServedPaths) -> Result<(Vec<Service>, WatchStream)> {
    let mut conn = ClientConnection::connect(paths).await?;
    let data = conn.rpc("watch", Value::Null).await?;
    #[derive(Deserialize)]
    struct WatchData {
        services: Vec<Service>,
    }
    let parsed: WatchData = serde_json::from_value(data).context("decode watch snapshot")?;
    Ok((
        parsed.services,
        WatchStream {
            reader: conn.reader,
            _writer: conn.writer,
        },
    ))
}

pub async fn attach(
    paths: &ServedPaths,
    name: &str,
    cols: Option<u16>,
    rows: Option<u16>,
) -> Result<AttachSession> {
    let mut conn = ClientConnection::connect(paths).await?;
    let data = match conn
        .rpc(
            "attach",
            json!({ "name": name, "cols": cols, "rows": rows }),
        )
        .await
    {
        Ok(data) => data,
        Err(RpcError::Protocol(error)) if error.code == "attach_crash_loop" => {
            #[derive(Deserialize)]
            struct CrashDetails {
                name: String,
                recent_failures: u32,
                window_seconds: u64,
                latest_log: Option<String>,
            }
            if let Some(details) = error.details {
                if let Ok(parsed) = serde_json::from_value::<CrashDetails>(details) {
                    return Err(AttachUnavailable {
                        name: parsed.name,
                        recent_failures: parsed.recent_failures,
                        window_seconds: parsed.window_seconds,
                        latest_log: parsed.latest_log.map(PathBuf::from),
                    }
                    .into());
                }
            }
            bail!("attach: {}", error.message);
        }
        Err(RpcError::Protocol(error)) => bail!("attach: {}", error.message),
        Err(RpcError::Transport(error)) => return Err(error),
    };
    let info: AttachOkData = serde_json::from_value(data).context("decode attach response")?;
    Ok(AttachSession {
        info,
        reader: conn.reader,
        writer: conn.writer,
    })
}

pub async fn resolve_name(
    paths: &ServedPaths,
    name: Option<String>,
    directory: &Path,
) -> Result<String> {
    if let Some(name) = name {
        return Ok(name);
    }
    let directory = fs::canonicalize(directory).context("canonicalize current directory")?;
    let services = list(paths).await?;
    service_name_for_directory(&services, &directory)
}

fn decode_service_data(data: Value) -> Result<Service> {
    #[derive(Deserialize)]
    struct ServiceData {
        service: Service,
    }
    let parsed: ServiceData = serde_json::from_value(data).context("decode service response")?;
    Ok(parsed.service)
}

pub(crate) fn service_name_for_directory(services: &[Service], directory: &Path) -> Result<String> {
    let names = services
        .iter()
        .filter(|service| Path::new(&service.directory) == directory)
        .map(|service| service.name.clone());
    unique_service_name_for_directory(names, directory)
}

pub(crate) fn unique_service_name_for_directory(
    names: impl IntoIterator<Item = String>,
    directory: &Path,
) -> Result<String> {
    let mut names: Vec<_> = names.into_iter().collect();
    names.sort();
    match names.as_slice() {
        [] => Err(RpcError::Protocol(ErrorObject {
            code: "service_not_found".to_owned(),
            message: format!(
                "no managed service for current directory {}",
                directory.display()
            ),
            details: Some(json!({ "directory": directory.display().to_string() })),
        })
        .into()),
        [name] => Ok(name.clone()),
        _ => bail!(
            "multiple services for directory {}; specify a service name: {}",
            directory.display(),
            names.join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::RestartPolicy, protocol::ServiceState};

    fn service(directory: &str, name: &str) -> Service {
        Service {
            config_file: Some(format!("{directory}/.served.json5")),
            name: name.to_owned(),
            directory: directory.to_owned(),
            state: ServiceState::Running,
            pid: Some(42),
            tty: true,
            restart: RestartPolicy::Never,
            persist_logs: false,
            attach_active: false,
            output_tail: String::new(),
        }
    }

    #[test]
    fn resolves_current_directory_to_enabled_service_name() {
        let services = vec![service("/srv/api", "api")];
        assert_eq!(
            service_name_for_directory(&services, Path::new("/srv/api")).expect("service"),
            "api"
        );
    }

    #[test]
    fn rejects_directory_without_managed_service() {
        let services = vec![service("/srv/api", "api")];
        let error = service_name_for_directory(&services, Path::new("/srv/worker"))
            .expect_err("directory must not resolve");
        assert!(error.to_string().contains("no managed service"));
    }
}
