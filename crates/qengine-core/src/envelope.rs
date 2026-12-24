//! The one JSON document a request writes to stdout.
//!
//! Every result carries the API version, so a caller can reject a qengine it does
//! not understand before reading anything else, and either a result or an error,
//! never both. Fields are only ever added within one API version.

use crate::error::{Error, Status};
use serde::Serialize;
use serde_json::Value;

/// Bumped only for a change an existing caller could misread. Additive fields do
/// not bump it.
pub const API_VERSION: u32 = 1;

pub const QENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Serialize)]
pub struct Envelope {
    pub api_version: u32,
    pub qengine_version: String,
    pub operation: String,
    /// The object the operation acted on: an instance name, product code, firmware
    /// path or session ID. Null for listings.
    pub id: Option<String>,
    pub status: Status,
    /// The host it was done on, for a request sent to one. `id` is then the
    /// reference later commands take, and the result is that host's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The connection was lost while a session started, and this was found out
    /// afterwards.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub reconciled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Error>,
}

impl Envelope {
    pub fn ok(operation: &str, id: Option<String>, result: Value) -> Self {
        Envelope {
            api_version: API_VERSION,
            qengine_version: QENGINE_VERSION.to_string(),
            operation: operation.to_string(),
            id,
            status: Status::Ok,
            host: None,
            reconciled: false,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(operation: &str, id: Option<String>, error: Error) -> Self {
        Envelope {
            api_version: API_VERSION,
            qengine_version: QENGINE_VERSION.to_string(),
            operation: operation.to_string(),
            id,
            status: error.status,
            host: None,
            reconciled: false,
            result: None,
            error: Some(error),
        }
    }

    /// The envelope another qengine wrote, or None for anything else.
    pub fn from_host(v: &Value) -> Option<Self> {
        if v["api_version"] != API_VERSION {
            return None;
        }
        let status: Status = serde_json::from_value(v["status"].clone()).ok()?;
        let error = match &v["error"] {
            Value::Null => None,
            e => Some(Error {
                status,
                code: e["code"].as_str()?.to_string(),
                message: e["message"].as_str()?.to_string(),
                details: e.get("details").cloned(),
            }),
        };
        if error.is_some() == (status == Status::Ok) {
            return None;
        }
        Some(Envelope {
            api_version: API_VERSION,
            qengine_version: v["qengine_version"].as_str()?.to_string(),
            operation: v["operation"].as_str()?.to_string(),
            id: v["id"].as_str().map(str::to_string),
            status,
            host: None,
            reconciled: false,
            result: v.get("result").cloned(),
            error,
        })
    }

    pub fn exit_code(&self) -> i32 {
        self.status.exit_code()
    }
}
