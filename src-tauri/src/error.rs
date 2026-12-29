use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

fn deserialize_details<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum IpcErrorCode {
    ValidationError,
    NotFound,
    Conflict,
    NotImplemented,
    Internal,
}

pub type AppErrorCode = IpcErrorCode;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppError {
    pub code: IpcErrorCode,
    pub message: String,
    #[serde(
        default,
        deserialize_with = "deserialize_details",
        skip_serializing_if = "Option::is_none"
    )]
    pub details: Option<Value>,
}

pub type StructuredIpcError = AppError;
pub type AppResult<T> = Result<T, AppError>;

impl fmt::Display for AppError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AppError {}
