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

#[derive(Debug, Serialize)]
pub struct Envelope {
    pub api_version: u32,
    pub qengine_version: &'static str,
    pub operation: String,
    /// The object the operation acted on: an instance name, product code, firmware
    /// path or session ID. Null for listings.
    pub id: Option<String>,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Error>,
}

impl Envelope {
    pub fn ok(operation: &str, id: Option<String>, result: Value) -> Self {
        Envelope {
            api_version: API_VERSION,
            qengine_version: QENGINE_VERSION,
            operation: operation.to_string(),
            id,
            status: Status::Ok,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(operation: &str, id: Option<String>, error: Error) -> Self {
        Envelope {
            api_version: API_VERSION,
            qengine_version: QENGINE_VERSION,
            operation: operation.to_string(),
            id,
            status: error.status,
            result: None,
            error: Some(error),
        }
    }

    pub fn exit_code(&self) -> i32 {
        self.status.exit_code()
    }
}
