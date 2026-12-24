//! Errors every operation can return, and the exit codes the CLI maps them to.
//!
//! A caller branches on `status`, which is one of a small fixed set, and on `code`,
//! which names the specific failure and is stable once published. The message is
//! for people and may change.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// The outcome class of a request. Distinguishes what a caller can do about it:
/// fix the request, try another host, wait, or report a bug.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    InvalidRequest,
    Unsupported,
    Conflict,
    GuestFailure,
    TransportFailure,
    Timeout,
    Cancelled,
    InternalError,
}

impl Status {
    /// The process exit code for this status. Fixed before anything external
    /// depends on it: 2 matches the usage error convention of argument parsers.
    pub fn exit_code(self) -> i32 {
        match self {
            Status::Ok => 0,
            Status::InternalError => 1,
            Status::InvalidRequest => 2,
            Status::Unsupported => 3,
            Status::Conflict => 4,
            Status::GuestFailure => 5,
            Status::TransportFailure => 6,
            Status::Timeout => 7,
            Status::Cancelled => 8,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Error {
    #[serde(skip)]
    pub status: Status,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(status: Status, code: &str, message: impl Into<String>) -> Self {
        Error {
            status,
            code: code.to_string(),
            message: message.into(),
            details: None,
        }
    }

    pub fn invalid(code: &str, message: impl Into<String>) -> Self {
        Error::new(Status::InvalidRequest, code, message)
    }

    pub fn unsupported(code: &str, message: impl Into<String>) -> Self {
        Error::new(Status::Unsupported, code, message)
    }

    pub fn conflict(code: &str, message: impl Into<String>) -> Self {
        Error::new(Status::Conflict, code, message)
    }

    pub fn internal(code: &str, message: impl Into<String>) -> Self {
        Error::new(Status::InternalError, code, message)
    }

    pub fn transport(code: &str, message: impl Into<String>) -> Self {
        Error::new(Status::TransportFailure, code, message)
    }

    pub fn timeout(code: &str, message: impl Into<String>) -> Self {
        Error::new(Status::Timeout, code, message)
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// An I/O failure on a path QEngine owns or was pointed at.
    pub fn io(context: &str, path: &std::path::Path, err: std::io::Error) -> Self {
        Error::internal("io_error", format!("{context} {}: {err}", path.display()))
            .with_details(serde_json::json!({ "path": path, "os_error": err.to_string() }))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for Error {}
