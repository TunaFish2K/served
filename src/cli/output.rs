//! CLI JSON output envelope aligned with the public NDJSON v1 protocol (without connection framing).
use crate::protocol::{ErrorObject, PUBLIC_PROTOCOL_VERSION};
use serde::Serialize;
use serde_json::Value;

#[derive(Serialize)]
pub(super) struct Document {
    pub version: u32,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObject>,
}

impl Document {
    pub fn success(data: Value) -> Self {
        Self {
            version: PUBLIC_PROTOCOL_VERSION,
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn failure(error: ErrorObject) -> Self {
        Self {
            version: PUBLIC_PROTOCOL_VERSION,
            ok: false,
            data: None,
            error: Some(error),
        }
    }
}
