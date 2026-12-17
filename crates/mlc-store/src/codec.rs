//! Row <-> model conversion helpers.

use mlc_protocol::Millis;
use rusqlite::Row;
use rusqlite::types::Type;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::str::FromStr;

pub(crate) fn conv_err(idx: usize, e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(idx, Type::Text, e.into())
}

/// Parse a typed ULID id (or anything `FromStr`) from a TEXT column.
pub(crate) fn id<T>(row: &Row<'_>, idx: usize) -> rusqlite::Result<T>
where
    T: FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    let s: String = row.get(idx)?;
    s.parse::<T>().map_err(|e| conv_err(idx, e))
}

pub(crate) fn opt_id<T>(row: &Row<'_>, idx: usize) -> rusqlite::Result<Option<T>>
where
    T: FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    let s: Option<String> = row.get(idx)?;
    s.map(|s| s.parse::<T>().map_err(|e| conv_err(idx, e))).transpose()
}

pub(crate) fn json<T: DeserializeOwned>(row: &Row<'_>, idx: usize) -> rusqlite::Result<T> {
    let s: String = row.get(idx)?;
    serde_json::from_str(&s).map_err(|e| conv_err(idx, e))
}

pub(crate) fn millis(row: &Row<'_>, idx: usize) -> rusqlite::Result<Millis> {
    let v: i64 = row.get(idx)?;
    Ok(v.max(0) as Millis)
}

pub(crate) fn u32_col(row: &Row<'_>, idx: usize) -> rusqlite::Result<u32> {
    let v: i64 = row.get(idx)?;
    Ok(v.clamp(0, u32::MAX as i64) as u32)
}

/// Clamp an unsigned value into SQLite's signed 64-bit integer.
pub(crate) fn sql_u64(v: u64) -> i64 { v.min(i64::MAX as u64) as i64 }

/// Serialize a unit-only enum (`rename_all = "snake_case"`) to its tag string.
pub(crate) fn enum_tag<T: Serialize>(v: &T) -> serde_json::Result<String> {
    match serde_json::to_value(v)? {
        serde_json::Value::String(s) => Ok(s),
        other => Ok(other.to_string()),
    }
}

/// Inverse of [`enum_tag`].
pub(crate) fn enum_from_tag<T: DeserializeOwned>(row: &Row<'_>, idx: usize) -> rusqlite::Result<T> {
    let s: String = row.get(idx)?;
    serde_json::from_value(serde_json::Value::String(s)).map_err(|e| conv_err(idx, e))
}
