use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::net::UnixStream;

use crate::ndjson::{
    CLIENT_MAX_LINE_BYTES, FrameReadError, NdjsonReader, SERVER_MAX_LINE_BYTES, new_packet_id,
    write_ndjson,
};

pub const CONTROL_PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlOp {
    Hello,
    Shutdown,
    Handoff { executable: String },
    Relinquish,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlRequest {
    pub id: String,
    pub op: ControlOp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlError {
    pub code: String,
    pub message: String,
    pub details: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ControlOkResponse {
    pub version: u32,
    pub id: String,
    pub reply_to: String,
    pub ok: bool,
    pub data: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct ControlErrResponse {
    pub version: u32,
    pub id: String,
    pub reply_to: Option<String>,
    pub ok: bool,
    pub error: ControlError,
}

impl ControlOkResponse {
    pub fn new(reply_to: String, data: Value) -> Self {
        Self {
            version: CONTROL_PROTOCOL_VERSION,
            id: new_packet_id(),
            reply_to,
            ok: true,
            data,
        }
    }
}

impl ControlErrResponse {
    pub fn new(
        reply_to: Option<String>,
        code: impl Into<String>,
        message: impl Into<String>,
        details: Option<Value>,
    ) -> Self {
        Self {
            version: CONTROL_PROTOCOL_VERSION,
            id: new_packet_id(),
            reply_to,
            ok: false,
            error: ControlError {
                code: code.into(),
                message: message.into(),
                details,
            },
        }
    }
}

#[derive(Debug)]
pub struct ParsedControlError {
    pub response: Box<ControlErrResponse>,
    pub disconnect: bool,
}

impl ParsedControlError {
    fn new(response: ControlErrResponse, disconnect: bool) -> Self {
        Self {
            response: Box::new(response),
            disconnect,
        }
    }
}

pub fn parse_control_frame_error(error: FrameReadError) -> Option<ParsedControlError> {
    match error {
        FrameReadError::Eof | FrameReadError::Io(_) => None,
        FrameReadError::FrameTooLarge { max_bytes } => Some(ParsedControlError::new(
            ControlErrResponse::new(
                None,
                "frame_too_large",
                format!("frame exceeds {max_bytes} bytes"),
                Some(json!({ "max_bytes": max_bytes })),
            ),
            true,
        )),
        FrameReadError::InvalidJson(message) => Some(ParsedControlError::new(
            ControlErrResponse::new(None, "invalid_json", message, None),
            true,
        )),
    }
}

pub fn parse_control_request(
    map: Map<String, Value>,
    handshake_done: bool,
) -> std::result::Result<ControlRequest, ParsedControlError> {
    let reply_to = map
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);

    match map.get("version") {
        Some(value) if value.is_u64() || value.is_i64() => {
            if value.as_u64() != Some(u64::from(CONTROL_PROTOCOL_VERSION)) {
                return Err(ParsedControlError::new(
                    ControlErrResponse::new(
                        reply_to,
                        "unsupported_version",
                        format!("unsupported control protocol version {value}"),
                        Some(json!({ "supported_versions": [CONTROL_PROTOCOL_VERSION] })),
                    ),
                    true,
                ));
            }
        }
        _ => {
            return Err(ParsedControlError::new(
                ControlErrResponse::new(
                    reply_to.clone(),
                    "invalid_request",
                    "missing or invalid integer version",
                    Some(json!({ "field": "version" })),
                ),
                !handshake_done || reply_to.is_none(),
            ));
        }
    }

    let Some(id) = reply_to else {
        return Err(ParsedControlError::new(
            ControlErrResponse::new(
                None,
                "invalid_request",
                "missing or empty request id",
                Some(json!({ "field": "id" })),
            ),
            true,
        ));
    };

    if map.contains_key("event") {
        return Err(if !handshake_done {
            ParsedControlError::new(
                ControlErrResponse::new(
                    Some(id),
                    "handshake_required",
                    "control handshake required",
                    None,
                ),
                true,
            )
        } else {
            ParsedControlError::new(
                ControlErrResponse::new(
                    Some(id),
                    "invalid_request",
                    "event packets are not allowed on control socket",
                    Some(json!({ "field": "op" })),
                ),
                false,
            )
        });
    }

    let Some(op_name) = map.get("op").and_then(Value::as_str) else {
        return Err(ParsedControlError::new(
            ControlErrResponse::new(
                Some(id),
                if handshake_done {
                    "invalid_request"
                } else {
                    "handshake_required"
                },
                if handshake_done {
                    "missing or invalid op"
                } else {
                    "control handshake required"
                },
                if handshake_done {
                    Some(json!({ "field": "op" }))
                } else {
                    None
                },
            ),
            !handshake_done,
        ));
    };

    if !handshake_done && op_name != "hello" {
        return Err(ParsedControlError::new(
            ControlErrResponse::new(
                Some(id),
                "handshake_required",
                "control handshake required",
                None,
            ),
            true,
        ));
    }
    if handshake_done && op_name == "hello" {
        return Err(ParsedControlError::new(
            ControlErrResponse::new(
                Some(id),
                "invalid_state",
                "handshake already completed",
                None,
            ),
            false,
        ));
    }

    let Some(params) = map.get("params") else {
        return Err(ParsedControlError::new(
            ControlErrResponse::new(
                Some(id),
                "invalid_request",
                "missing params field",
                Some(json!({ "field": "params" })),
            ),
            !handshake_done,
        ));
    };

    for key in map.keys() {
        if !matches!(key.as_str(), "version" | "id" | "op" | "params") {
            return Err(ParsedControlError::new(
                ControlErrResponse::new(
                    Some(id),
                    "invalid_request",
                    format!("unexpected envelope field {key:?}"),
                    Some(json!({ "field": key })),
                ),
                !handshake_done,
            ));
        }
    }

    let op = match op_name {
        "hello" => {
            if !params.is_null() {
                return Err(ParsedControlError::new(
                    ControlErrResponse::new(
                        Some(id),
                        "invalid_request",
                        "hello params must be null",
                        Some(json!({ "field": "params" })),
                    ),
                    true,
                ));
            }
            ControlOp::Hello
        }
        "shutdown" => {
            if !params.is_null() {
                return Err(ParsedControlError::new(
                    ControlErrResponse::new(
                        Some(id),
                        "invalid_request",
                        "shutdown params must be null",
                        Some(json!({ "field": "params" })),
                    ),
                    false,
                ));
            }
            ControlOp::Shutdown
        }
        "relinquish" => {
            if !params.is_null() {
                return Err(ParsedControlError::new(
                    ControlErrResponse::new(
                        Some(id),
                        "invalid_request",
                        "relinquish params must be null",
                        Some(json!({ "field": "params" })),
                    ),
                    false,
                ));
            }
            ControlOp::Relinquish
        }
        "handoff" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct HandoffParams {
                executable: String,
            }
            let parsed: HandoffParams =
                serde_json::from_value(params.clone()).map_err(|error| {
                    ParsedControlError::new(
                        ControlErrResponse::new(
                            Some(id.clone()),
                            "invalid_request",
                            format!("invalid handoff params: {error}"),
                            Some(json!({ "field": "params" })),
                        ),
                        false,
                    )
                })?;
            ControlOp::Handoff {
                executable: parsed.executable,
            }
        }
        unknown => {
            return Err(ParsedControlError::new(
                ControlErrResponse::new(
                    Some(id),
                    "unknown_op",
                    format!("unknown control op {unknown:?}"),
                    Some(json!({ "op": unknown })),
                ),
                false,
            ));
        }
    };

    Ok(ControlRequest { id, op })
}

pub async fn request(socket_path: &Path, op: ControlOp) -> Result<()> {
    let stream = UnixStream::connect(socket_path).await.map_err(|source| {
        crate::client::ManagerUnavailable {
            socket: socket_path.to_owned(),
            source,
        }
    })?;
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = NdjsonReader::new(read_half);

    send_control(&mut reader, &mut write_half, "hello", Value::Null).await?;
    let (op_name, params) = match op {
        ControlOp::Hello => return Ok(()),
        ControlOp::Shutdown => ("shutdown", Value::Null),
        ControlOp::Relinquish => ("relinquish", Value::Null),
        ControlOp::Handoff { executable } => ("handoff", json!({ "executable": executable })),
    };
    send_control(&mut reader, &mut write_half, op_name, params).await
}

async fn send_control(
    reader: &mut NdjsonReader<tokio::net::unix::OwnedReadHalf>,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    op: &str,
    params: Value,
) -> Result<()> {
    let id = new_packet_id();
    let packet = json!({
        "version": CONTROL_PROTOCOL_VERSION,
        "id": id,
        "op": op,
        "params": params,
    });
    write_ndjson(writer, &packet, CLIENT_MAX_LINE_BYTES)
        .await
        .context("send control request")?;
    let response = reader
        .read_object(SERVER_MAX_LINE_BYTES)
        .await
        .map_err(|error| anyhow::anyhow!("read control response: {error:?}"))?;
    if response.get("version").and_then(Value::as_u64) != Some(u64::from(CONTROL_PROTOCOL_VERSION))
    {
        bail!("control protocol version mismatch");
    }
    if response.get("reply_to").and_then(Value::as_str) != Some(id.as_str()) {
        bail!("control response reply_to mismatch");
    }
    match response.get("ok").and_then(Value::as_bool) {
        Some(true) => Ok(()),
        Some(false) => {
            if let Some(err_value) = response.get("error").cloned() {
                if let Ok(error) = serde_json::from_value::<crate::protocol::ErrorObject>(err_value)
                {
                    return Err(crate::client::RpcError::Protocol(error).into());
                }
            }
            bail!("control request failed")
        }
        None => bail!("invalid control response envelope"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn control_envelope_rejects_unknown_fields_events_and_non_null_hello_params() {
        let err = parse_control_request(
            obj(json!({
                "version": 1,
                "id": "c1",
                "op": "hello",
                "params": null,
                "extra": 123
            })),
            false,
        )
        .unwrap_err();
        assert_eq!(err.response.error.code, "invalid_request");
        assert_eq!(
            err.response.error.details,
            Some(json!({ "field": "extra" }))
        );
        assert!(err.disconnect);

        let err = parse_control_request(
            obj(json!({
                "version": 1,
                "id": "c2",
                "op": "hello",
                "params": { "unexpected": true }
            })),
            false,
        )
        .unwrap_err();
        assert_eq!(err.response.error.code, "invalid_request");
        assert!(err.disconnect);

        let err = parse_control_request(
            obj(json!({
                "version": 1,
                "id": "c3",
                "event": "attach_detach",
                "data": null
            })),
            true,
        )
        .unwrap_err();
        assert_eq!(err.response.error.code, "invalid_request");
        assert!(!err.disconnect);

        let ok = parse_control_request(
            obj(json!({
                "version": 1,
                "id": "c4",
                "op": "hello",
                "params": null
            })),
            false,
        )
        .unwrap();
        assert_eq!(ok.op, ControlOp::Hello);
    }
}
