use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    config::RestartPolicy,
    ndjson::{FrameReadError, new_packet_id},
};

pub const PUBLIC_PROTOCOL_VERSION: u32 = 1;
pub const ATTACH_CHUNK_MAX_RAW_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    Starting,
    Running,
    Restarting,
    Stopped,
    Failed,
}

impl ServiceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Restarting => "restarting",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Service {
    pub name: String,
    pub directory: String,
    pub config_file: Option<String>,
    pub state: ServiceState,
    pub pid: Option<u32>,
    pub tty: bool,
    pub restart: RestartPolicy,
    pub persist_logs: bool,
    pub attach_active: bool,
    pub output_tail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRecord {
    pub run_id: String,
    pub bytes: u64,
    pub current: bool,
    pub persisted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientMeta {
    pub name: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerMeta {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnableKind {
    Directory,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosingReason {
    Shutdown,
    Handoff,
    Relinquish,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachCloseReason {
    Eof,
    Detached,
    ManagerClosing,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestOp {
    Hello {
        client: Option<ClientMeta>,
    },
    List,
    Get {
        name: String,
    },
    Enable {
        kind: EnableKind,
        path: String,
    },
    Disable {
        name: String,
    },
    Start {
        name: String,
    },
    Stop {
        name: String,
    },
    Restart {
        name: String,
    },
    HistoryList {
        name: String,
    },
    HistoryChunk {
        name: String,
        run_id: String,
        offset: u64,
        limit: u32,
    },
    Watch,
    Attach {
        name: String,
        cols: Option<u16>,
        rows: Option<u16>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestPacket {
    pub id: String,
    pub op: RequestOp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryChunkData {
    pub service: String,
    pub run_id: String,
    pub offset: u64,
    pub next_offset: u64,
    pub total_bytes: u64,
    pub total_lines: u64,
    pub eof: bool,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachOkData {
    pub service: String,
    pub tty: bool,
    pub writable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    ServiceUpdated { service: Service },
    ServiceRemoved { name: String },
    ManagerClosing { reason: ClosingReason },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachServerEvent {
    AttachOutput {
        chunk: String,
    },
    AttachClosed {
        reason: AttachCloseReason,
        message: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachClientEvent {
    AttachInput { chunk: String },
    AttachResize { cols: u16, rows: u16 },
    AttachDetach,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorObject {
    pub code: String,
    pub message: String,
    pub details: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolError {
    pub code: &'static str,
    pub message: String,
    pub details: Option<Value>,
}

impl ProtocolError {
    pub fn frame_too_large(max_bytes: usize) -> Self {
        Self {
            code: "frame_too_large",
            message: format!("frame exceeds maximum size of {max_bytes} bytes"),
            details: Some(json!({ "max_bytes": max_bytes })),
        }
    }

    pub fn invalid_json(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_json",
            message: message.into(),
            details: None,
        }
    }

    pub fn invalid_request(field: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            code: "invalid_request",
            message: message.into(),
            details: field.map(|f| json!({ "field": f })),
        }
    }

    pub fn handshake_required() -> Self {
        Self {
            code: "handshake_required",
            message: "protocol handshake required; send op \"hello\" first".to_owned(),
            details: None,
        }
    }

    pub fn unsupported_version(version: &Value) -> Self {
        Self {
            code: "unsupported_version",
            message: format!("unsupported protocol version {version}"),
            details: Some(json!({ "supported_versions": [PUBLIC_PROTOCOL_VERSION] })),
        }
    }

    pub fn unknown_op(op: &str) -> Self {
        Self {
            code: "unknown_op",
            message: format!("unknown op {op:?}"),
            details: Some(json!({ "op": op })),
        }
    }

    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_state",
            message: message.into(),
            details: None,
        }
    }

    pub fn service_not_found(name: &str) -> Self {
        Self {
            code: "service_not_found",
            message: format!("service {name:?} is not managed"),
            details: Some(json!({ "name": name })),
        }
    }

    pub fn service_already_exists(name: &str, message: impl Into<String>) -> Self {
        Self {
            code: "service_already_exists",
            message: message.into(),
            details: Some(json!({ "name": name })),
        }
    }

    pub fn invalid_config(path: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            code: "invalid_config",
            message: message.into(),
            details: path.map(|p| json!({ "path": p })),
        }
    }

    pub fn service_not_running(name: &str, state: ServiceState) -> Self {
        Self {
            code: "service_not_running",
            message: format!("service {name:?} is not running"),
            details: Some(json!({ "name": name, "state": state })),
        }
    }

    pub fn attach_crash_loop(
        name: &str,
        recent_failures: u32,
        window_seconds: u64,
        latest_log: Option<String>,
    ) -> Self {
        Self {
            code: "attach_crash_loop",
            message: format!(
                "service {name:?} is not running after {recent_failures} failures in {window_seconds} seconds"
            ),
            details: Some(json!({
                "name": name,
                "recent_failures": recent_failures,
                "window_seconds": window_seconds,
                "latest_log": latest_log,
            })),
        }
    }

    pub fn attach_busy(name: &str) -> Self {
        Self {
            code: "attach_busy",
            message: format!("service {name:?} already has an active attach client"),
            details: Some(json!({ "name": name })),
        }
    }

    pub fn history_not_found(name: &str, run_id: &str) -> Self {
        Self {
            code: "history_not_found",
            message: format!("history record {run_id:?} was not found for service {name:?}"),
            details: Some(json!({ "name": name, "run_id": run_id })),
        }
    }

    pub fn runner_unavailable(name: &str, message: impl Into<String>) -> Self {
        Self {
            code: "runner_unavailable",
            message: message.into(),
            details: Some(json!({ "name": name })),
        }
    }

    pub fn internal_error(message: impl Into<String>) -> Self {
        Self {
            code: "internal_error",
            message: message.into(),
            details: None,
        }
    }

    pub fn into_error_object(self) -> ErrorObject {
        ErrorObject {
            code: self.code.to_owned(),
            message: self.message,
            details: self.details,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct OkResponsePacket<D: Serialize> {
    pub version: u32,
    pub id: String,
    pub reply_to: String,
    pub ok: bool,
    pub data: D,
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrResponsePacket {
    pub version: u32,
    pub id: String,
    pub reply_to: Option<String>,
    pub ok: bool,
    pub error: ErrorObject,
}

#[derive(Debug, Clone, Serialize)]
pub struct EventPacket<D: Serialize> {
    pub version: u32,
    pub id: String,
    pub event: &'static str,
    pub data: D,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClientRequestWire<P: Serialize> {
    pub version: u32,
    pub id: String,
    pub op: &'static str,
    pub params: P,
}

impl<D: Serialize> OkResponsePacket<D> {
    pub fn new(reply_to: String, data: D) -> Self {
        Self {
            version: PUBLIC_PROTOCOL_VERSION,
            id: new_packet_id(),
            reply_to,
            ok: true,
            data,
        }
    }
}

impl ErrResponsePacket {
    pub fn new(reply_to: Option<String>, error: ProtocolError) -> Self {
        Self {
            version: PUBLIC_PROTOCOL_VERSION,
            id: new_packet_id(),
            reply_to,
            ok: false,
            error: error.into_error_object(),
        }
    }
}

impl WatchEvent {
    pub fn into_packet(self) -> EventPacket<Value> {
        let (event, data) = match self {
            Self::ServiceUpdated { service } => ("service_updated", json!({ "service": service })),
            Self::ServiceRemoved { name } => ("service_removed", json!({ "name": name })),
            Self::ManagerClosing { reason } => ("manager_closing", json!({ "reason": reason })),
        };
        EventPacket {
            version: PUBLIC_PROTOCOL_VERSION,
            id: new_packet_id(),
            event,
            data,
        }
    }
}

impl AttachServerEvent {
    pub fn into_packet(self) -> EventPacket<Value> {
        let (event, data) = match self {
            Self::AttachOutput { chunk } => ("attach_output", json!({ "chunk": chunk })),
            Self::AttachClosed { reason, message } => (
                "attach_closed",
                json!({ "reason": reason, "message": message }),
            ),
        };
        EventPacket {
            version: PUBLIC_PROTOCOL_VERSION,
            id: new_packet_id(),
            event,
            data,
        }
    }
}

impl AttachClientEvent {
    pub fn into_packet(self) -> EventPacket<Value> {
        let (event, data) = match self {
            Self::AttachInput { chunk } => ("attach_input", json!({ "chunk": chunk })),
            Self::AttachResize { cols, rows } => {
                ("attach_resize", json!({ "cols": cols, "rows": rows }))
            }
            Self::AttachDetach => ("attach_detach", Value::Null),
        };
        EventPacket {
            version: PUBLIC_PROTOCOL_VERSION,
            id: new_packet_id(),
            event,
            data,
        }
    }
}

#[derive(Debug)]
pub struct ParsedRequestError {
    pub response: Box<ErrResponsePacket>,
    pub disconnect: bool,
}

impl ParsedRequestError {
    fn new(response: ErrResponsePacket, disconnect: bool) -> Self {
        Self {
            response: Box::new(response),
            disconnect,
        }
    }
}

pub fn frame_error_to_response(error: FrameReadError) -> Option<ParsedRequestError> {
    match error {
        FrameReadError::Eof | FrameReadError::Io(_) => None,
        FrameReadError::FrameTooLarge { max_bytes } => Some(ParsedRequestError::new(
            ErrResponsePacket::new(None, ProtocolError::frame_too_large(max_bytes)),
            true,
        )),
        FrameReadError::InvalidJson(message) => Some(ParsedRequestError::new(
            ErrResponsePacket::new(None, ProtocolError::invalid_json(message)),
            true,
        )),
    }
}

pub fn parse_rpc_request(
    map: Map<String, Value>,
    handshake_done: bool,
) -> std::result::Result<RequestPacket, ParsedRequestError> {
    let reply_to = map
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);

    match map.get("version") {
        Some(value) if value.is_u64() || value.is_i64() => {
            if value.as_u64() != Some(u64::from(PUBLIC_PROTOCOL_VERSION)) {
                return Err(ParsedRequestError::new(
                    ErrResponsePacket::new(reply_to, ProtocolError::unsupported_version(value)),
                    true,
                ));
            }
        }
        _ => {
            return Err(ParsedRequestError::new(
                ErrResponsePacket::new(
                    reply_to.clone(),
                    ProtocolError::invalid_request(
                        Some("version"),
                        "missing or invalid integer version",
                    ),
                ),
                !handshake_done || reply_to.is_none(),
            ));
        }
    }

    let Some(id) = reply_to else {
        return Err(ParsedRequestError::new(
            ErrResponsePacket::new(
                None,
                ProtocolError::invalid_request(Some("id"), "missing or empty packet id"),
            ),
            true,
        ));
    };

    if map.contains_key("event") {
        return Err(if !handshake_done {
            ParsedRequestError::new(
                ErrResponsePacket::new(Some(id), ProtocolError::handshake_required()),
                true,
            )
        } else {
            ParsedRequestError::new(
                ErrResponsePacket::new(
                    Some(id),
                    ProtocolError::invalid_request(
                        Some("op"),
                        "event packets are not allowed in Ready RPC mode",
                    ),
                ),
                false,
            )
        });
    }

    let Some(op_name) = map.get("op").and_then(Value::as_str) else {
        return Err(if !handshake_done {
            ParsedRequestError::new(
                ErrResponsePacket::new(Some(id), ProtocolError::handshake_required()),
                true,
            )
        } else {
            ParsedRequestError::new(
                ErrResponsePacket::new(
                    Some(id),
                    ProtocolError::invalid_request(Some("op"), "missing or invalid op"),
                ),
                false,
            )
        });
    };

    if !handshake_done && op_name != "hello" {
        return Err(ParsedRequestError::new(
            ErrResponsePacket::new(Some(id), ProtocolError::handshake_required()),
            true,
        ));
    }
    if handshake_done && op_name == "hello" {
        return Err(ParsedRequestError::new(
            ErrResponsePacket::new(
                Some(id),
                ProtocolError::invalid_state("handshake already completed"),
            ),
            false,
        ));
    }

    let Some(params) = map.get("params") else {
        return Err(ParsedRequestError::new(
            ErrResponsePacket::new(
                Some(id),
                ProtocolError::invalid_request(Some("params"), "missing params field"),
            ),
            !handshake_done,
        ));
    };

    // Reject unknown top-level envelope keys to keep contract strict.
    for key in map.keys() {
        if !matches!(key.as_str(), "version" | "id" | "op" | "params") {
            return Err(ParsedRequestError::new(
                ErrResponsePacket::new(
                    Some(id),
                    ProtocolError::invalid_request(
                        Some(key),
                        format!("unexpected envelope field {key:?}"),
                    ),
                ),
                !handshake_done,
            ));
        }
    }

    let op = parse_request_op(op_name, params).map_err(|error| {
        ParsedRequestError::new(
            ErrResponsePacket::new(Some(id.clone()), error),
            !handshake_done,
        )
    })?;

    Ok(RequestPacket { id, op })
}

fn parse_request_op(op_name: &str, params: &Value) -> Result<RequestOp, ProtocolError> {
    match op_name {
        "hello" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct HelloParams {
                client: Option<ClientMeta>,
            }
            let obj = params.as_object().ok_or_else(|| {
                ProtocolError::invalid_request(Some("params"), "hello params must be an object")
            })?;
            if !obj.contains_key("client") {
                return Err(ProtocolError::invalid_request(
                    Some("client"),
                    "hello params must explicitly include \"client\" (object or null)",
                ));
            }
            let parsed: HelloParams = serde_json::from_value(params.clone()).map_err(|error| {
                ProtocolError::invalid_request(
                    Some("params"),
                    format!("invalid hello params: {error}"),
                )
            })?;
            if let Some(client) = &parsed.client {
                if let Some(client_obj) = obj.get("client").and_then(Value::as_object) {
                    if !client_obj.contains_key("version") {
                        return Err(ProtocolError::invalid_request(
                            Some("client.version"),
                            "client.version must be explicitly present (string or null)",
                        ));
                    }
                }
                if client.name.is_empty() {
                    return Err(ProtocolError::invalid_request(
                        Some("client.name"),
                        "client.name must not be empty",
                    ));
                }
            }
            Ok(RequestOp::Hello {
                client: parsed.client,
            })
        }
        "list" => {
            expect_null_params(params, "list")?;
            Ok(RequestOp::List)
        }
        "watch" => {
            expect_null_params(params, "watch")?;
            Ok(RequestOp::Watch)
        }
        "get" => Ok(RequestOp::Get {
            name: parse_name_params(params)?,
        }),
        "disable" => Ok(RequestOp::Disable {
            name: parse_name_params(params)?,
        }),
        "start" => Ok(RequestOp::Start {
            name: parse_name_params(params)?,
        }),
        "stop" => Ok(RequestOp::Stop {
            name: parse_name_params(params)?,
        }),
        "restart" => Ok(RequestOp::Restart {
            name: parse_name_params(params)?,
        }),
        "history_list" => Ok(RequestOp::HistoryList {
            name: parse_name_params(params)?,
        }),
        "enable" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct EnableParams {
                kind: EnableKind,
                path: String,
            }
            let parsed: EnableParams = serde_json::from_value(params.clone()).map_err(|error| {
                ProtocolError::invalid_request(
                    Some("params"),
                    format!("invalid enable params: {error}"),
                )
            })?;
            if !std::path::Path::new(&parsed.path).is_absolute() {
                return Err(ProtocolError::invalid_request(
                    Some("path"),
                    "enable path must be an absolute path",
                ));
            }
            Ok(RequestOp::Enable {
                kind: parsed.kind,
                path: parsed.path,
            })
        }
        "history_chunk" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct HistoryChunkParams {
                name: String,
                run_id: String,
                offset: u64,
                limit: u32,
            }
            let parsed: HistoryChunkParams =
                serde_json::from_value(params.clone()).map_err(|error| {
                    ProtocolError::invalid_request(
                        Some("params"),
                        format!("invalid history_chunk params: {error}"),
                    )
                })?;
            if parsed.name.is_empty() {
                return Err(ProtocolError::invalid_request(
                    Some("name"),
                    "service name must not be empty",
                ));
            }
            if parsed.run_id.is_empty() {
                return Err(ProtocolError::invalid_request(
                    Some("run_id"),
                    "run_id must not be empty",
                ));
            }
            if parsed.limit == 0 {
                return Err(ProtocolError::invalid_request(
                    Some("limit"),
                    "limit must be greater than zero",
                ));
            }
            Ok(RequestOp::HistoryChunk {
                name: parsed.name,
                run_id: parsed.run_id,
                offset: parsed.offset,
                limit: parsed.limit,
            })
        }
        "attach" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct AttachParams {
                name: String,
                cols: Option<u64>,
                rows: Option<u64>,
            }
            let obj = params.as_object().ok_or_else(|| {
                ProtocolError::invalid_request(Some("params"), "attach params must be an object")
            })?;
            for required in ["name", "cols", "rows"] {
                if !obj.contains_key(required) {
                    return Err(ProtocolError::invalid_request(
                        Some(required),
                        format!("attach params must explicitly include {required:?}"),
                    ));
                }
            }
            let parsed: AttachParams = serde_json::from_value(params.clone()).map_err(|error| {
                ProtocolError::invalid_request(
                    Some("params"),
                    format!("invalid attach params: {error}"),
                )
            })?;
            if parsed.name.is_empty() {
                return Err(ProtocolError::invalid_request(
                    Some("name"),
                    "service name must not be empty",
                ));
            }
            let (cols, rows) = match (parsed.cols, parsed.rows) {
                (None, None) => (None, None),
                (Some(c), Some(r)) => {
                    let cols = validate_dimension("cols", c)?;
                    let rows = validate_dimension("rows", r)?;
                    (Some(cols), Some(rows))
                }
                (Some(_), None) | (None, Some(_)) => {
                    return Err(ProtocolError::invalid_request(
                        Some("cols"),
                        "cols and rows must both be null or both be positive integers",
                    ));
                }
            };
            Ok(RequestOp::Attach {
                name: parsed.name,
                cols,
                rows,
            })
        }
        unknown => Err(ProtocolError::unknown_op(unknown)),
    }
}

fn expect_null_params(params: &Value, op: &str) -> Result<(), ProtocolError> {
    if !params.is_null() {
        return Err(ProtocolError::invalid_request(
            Some("params"),
            format!("{op} params must be null"),
        ));
    }
    Ok(())
}

fn parse_name_params(params: &Value) -> Result<String, ProtocolError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct NameParams {
        name: String,
    }
    let parsed: NameParams = serde_json::from_value(params.clone()).map_err(|error| {
        ProtocolError::invalid_request(Some("params"), format!("invalid name params: {error}"))
    })?;
    if parsed.name.is_empty() {
        return Err(ProtocolError::invalid_request(
            Some("name"),
            "service name must not be empty",
        ));
    }
    Ok(parsed.name)
}

fn validate_dimension(field: &'static str, value: u64) -> Result<u16, ProtocolError> {
    if value == 0 || value > u64::from(u16::MAX) {
        return Err(ProtocolError::invalid_request(
            Some(field),
            format!("{field} must be between 1 and {}", u16::MAX),
        ));
    }
    Ok(value as u16)
}

pub fn parse_attach_client_event(map: Map<String, Value>) -> Result<AttachClientEvent, String> {
    match map.get("version") {
        Some(value) if value.as_u64() == Some(u64::from(PUBLIC_PROTOCOL_VERSION)) => {}
        Some(value) => return Err(format!("unsupported protocol version {value}")),
        None => return Err("missing protocol version".to_owned()),
    }
    match map.get("id").and_then(Value::as_str) {
        Some(id) if !id.is_empty() => {}
        _ => return Err("missing or empty packet id".to_owned()),
    }
    for key in map.keys() {
        if !matches!(key.as_str(), "version" | "id" | "event" | "data") {
            return Err(format!("unexpected attach event field {key:?}"));
        }
    }
    let Some(event) = map.get("event").and_then(Value::as_str) else {
        return Err("only attach event packets are allowed in Attach mode".to_owned());
    };
    let Some(data) = map.get("data") else {
        return Err("missing data field in attach event".to_owned());
    };
    match event {
        "attach_input" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct InputData {
                chunk: String,
            }
            let parsed: InputData = serde_json::from_value(data.clone())
                .map_err(|error| format!("invalid attach_input data: {error}"))?;
            Ok(AttachClientEvent::AttachInput {
                chunk: parsed.chunk,
            })
        }
        "attach_resize" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct ResizeData {
                cols: u64,
                rows: u64,
            }
            let parsed: ResizeData = serde_json::from_value(data.clone())
                .map_err(|error| format!("invalid attach_resize data: {error}"))?;
            let cols = validate_dimension("cols", parsed.cols).map_err(|e| e.message)?;
            let rows = validate_dimension("rows", parsed.rows).map_err(|e| e.message)?;
            Ok(AttachClientEvent::AttachResize { cols, rows })
        }
        "attach_detach" => {
            if !data.is_null() {
                return Err("attach_detach data must be null".to_owned());
            }
            Ok(AttachClientEvent::AttachDetach)
        }
        unknown => Err(format!("unknown attach client event {unknown:?}")),
    }
}

pub fn encode_base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn decode_base64(chunk: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD
        .decode(chunk)
        .map_err(|error| format!("invalid RFC 4648 base64 chunk: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn handshake_and_envelope_rules_match_spec() {
        // Non-hello before handshake -> handshake_required + disconnect
        let err = parse_rpc_request(
            obj(json!({"version":1,"id":"r1","op":"list","params":null})),
            false,
        )
        .unwrap_err();
        assert_eq!(err.response.error.code, "handshake_required");
        assert_eq!(err.response.reply_to.as_deref(), Some("r1"));
        assert!(err.disconnect);

        // Event before handshake -> handshake_required + disconnect
        let err = parse_rpc_request(
            obj(json!({"version":1,"id":"e1","event":"attach_detach","data":null})),
            false,
        )
        .unwrap_err();
        assert_eq!(err.response.error.code, "handshake_required");
        assert!(err.disconnect);

        // Unsupported version -> unsupported_version + disconnect
        let err = parse_rpc_request(
            obj(json!({"version":2,"id":"r1","op":"hello","params":{"client":null}})),
            false,
        )
        .unwrap_err();
        assert_eq!(err.response.error.code, "unsupported_version");
        assert_eq!(
            err.response.error.details,
            Some(json!({"supported_versions":[1]}))
        );
        assert!(err.disconnect);

        // Missing id -> reply_to: null + disconnect
        let err = parse_rpc_request(obj(json!({"version":1,"op":"list","params":null})), true)
            .unwrap_err();
        assert_eq!(err.response.error.code, "invalid_request");
        assert_eq!(err.response.reply_to, None);
        assert!(err.disconnect);

        // Valid hello with null client or meta
        let hello = parse_rpc_request(
            obj(json!({"version":1,"id":"r1","op":"hello","params":{"client":null}})),
            false,
        )
        .unwrap();
        assert_eq!(hello.op, RequestOp::Hello { client: None });

        let hello_meta = parse_rpc_request(
            obj(json!({"version":1,"id":"r2","op":"hello","params":{"client":{"name":"web","version":"1.0"}}})),
            false,
        )
        .unwrap();
        assert_eq!(
            hello_meta.op,
            RequestOp::Hello {
                client: Some(ClientMeta {
                    name: "web".to_owned(),
                    version: Some("1.0".to_owned()),
                }),
            }
        );

        // Duplicate hello in Ready -> invalid_state, keep connection alive
        let err = parse_rpc_request(
            obj(json!({"version":1,"id":"r3","op":"hello","params":{"client":null}})),
            true,
        )
        .unwrap_err();
        assert_eq!(err.response.error.code, "invalid_state");
        assert!(!err.disconnect);

        // Event in Ready -> invalid_request, keep connection alive
        let err = parse_rpc_request(
            obj(json!({"version":1,"id":"e2","event":"attach_detach","data":null})),
            true,
        )
        .unwrap_err();
        assert_eq!(err.response.error.code, "invalid_request");
        assert!(!err.disconnect);

        // Unknown op in Ready -> unknown_op, keep connection alive
        let err = parse_rpc_request(
            obj(json!({"version":1,"id":"r4","op":"bogus","params":null})),
            true,
        )
        .unwrap_err();
        assert_eq!(err.response.error.code, "unknown_op");
        assert_eq!(err.response.error.details, Some(json!({"op":"bogus"})));
        assert!(!err.disconnect);
    }

    #[test]
    fn enable_and_attach_params_are_strictly_validated() {
        let enable = parse_rpc_request(
            obj(json!({"version":1,"id":"r1","op":"enable","params":{"kind":"file","path":"/srv/api.json5"}})),
            true,
        )
        .unwrap();
        assert_eq!(
            enable.op,
            RequestOp::Enable {
                kind: EnableKind::File,
                path: "/srv/api.json5".to_owned(),
            }
        );

        // Relative path rejected
        let err = parse_rpc_request(
            obj(json!({"version":1,"id":"r2","op":"enable","params":{"kind":"directory","path":"relative/dir"}})),
            true,
        )
        .unwrap_err();
        assert_eq!(err.response.error.code, "invalid_request");
        assert!(!err.disconnect);

        // Attach with mismatched null cols/rows rejected
        let err = parse_rpc_request(
            obj(json!({"version":1,"id":"r3","op":"attach","params":{"name":"api","cols":80,"rows":null}})),
            true,
        )
        .unwrap_err();
        assert_eq!(err.response.error.code, "invalid_request");

        // Attach with zero dimension rejected
        let err = parse_rpc_request(
            obj(json!({"version":1,"id":"r4","op":"attach","params":{"name":"api","cols":0,"rows":24}})),
            true,
        )
        .unwrap_err();
        assert_eq!(err.response.error.code, "invalid_request");

        // Attach with both null accepted
        let attach = parse_rpc_request(
            obj(json!({"version":1,"id":"r5","op":"attach","params":{"name":"api","cols":null,"rows":null}})),
            true,
        )
        .unwrap();
        assert_eq!(
            attach.op,
            RequestOp::Attach {
                name: "api".to_owned(),
                cols: None,
                rows: None,
            }
        );
    }

    #[test]
    fn wire_shapes_serialize_explicit_nulls_and_snake_case() {
        let service = Service {
            name: "api".to_owned(),
            directory: "/srv/api".to_owned(),
            config_file: None,
            state: ServiceState::Running,
            pid: Some(42),
            tty: true,
            restart: RestartPolicy::OnFailure,
            persist_logs: false,
            attach_active: false,
            output_tail: "ready\n".to_owned(),
        };
        let value = serde_json::to_value(&service).unwrap();
        assert_eq!(
            value,
            json!({
                "name": "api",
                "directory": "/srv/api",
                "config_file": null,
                "state": "running",
                "pid": 42,
                "tty": true,
                "restart": "on-failure",
                "persist_logs": false,
                "attach_active": false,
                "output_tail": "ready\n"
            })
        );

        let closed = AttachServerEvent::AttachClosed {
            reason: AttachCloseReason::ManagerClosing,
            message: None,
        }
        .into_packet();
        let closed_json = serde_json::to_value(closed).unwrap();
        assert_eq!(closed_json["version"], 1);
        assert_eq!(closed_json["event"], "attach_closed");
        assert_eq!(
            closed_json["data"],
            json!({"reason":"manager_closing","message":null})
        );
    }

    #[test]
    fn base64_enforces_strict_rfc4648_padding() {
        let encoded = encode_base64(b"hello\x00\xffworld");
        assert_eq!(decode_base64(&encoded).unwrap(), b"hello\x00\xffworld");
        assert_eq!(decode_base64("").unwrap(), b"");
        // Missing padding '=' must fail under STANDARD engine
        assert!(decode_base64("YQ").is_err());
        assert!(decode_base64("not!base64").is_err());
    }
}
