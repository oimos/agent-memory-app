//! Typed application errors with stable exit codes and JSON error codes.

use serde::Serialize;
use std::fmt;

/// Stable error classes. Exit codes are part of the CLI contract (docs/CLI_REFERENCE.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    General,
    Usage,
    NotEnrolled,
    PolicyBlocked,
    BudgetBlocked,
    Conflict,
    Integrity,
    Incompatible,
    NotFound,
    ConfirmationRequired,
}

impl Code {
    pub fn exit_code(self) -> i32 {
        match self {
            Code::General => 1,
            Code::Usage => 2,
            Code::NotEnrolled => 3,
            Code::PolicyBlocked => 4,
            Code::BudgetBlocked => 5,
            Code::Conflict => 6,
            Code::Integrity => 7,
            Code::Incompatible => 8,
            Code::NotFound => 9,
            Code::ConfirmationRequired => 10,
        }
    }
}

#[derive(Debug)]
pub struct AppError {
    pub code: Code,
    pub message: String,
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for AppError {}

pub fn app_err(code: Code, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(AppError { code, message: message.into() })
}

/// Extract the stable code from an error chain (defaults to General).
pub fn code_of(e: &anyhow::Error) -> Code {
    for cause in e.chain() {
        if let Some(a) = cause.downcast_ref::<AppError>() {
            return a.code;
        }
    }
    Code::General
}

#[macro_export]
macro_rules! bail_code {
    ($code:expr, $($arg:tt)*) => {
        return Err($crate::error::app_err($code, format!($($arg)*)))
    };
}
