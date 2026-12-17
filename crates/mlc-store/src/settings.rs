//! Key → JSON settings (UI layout, preferences…).

use crate::Store;
use crate::codec;
use crate::error::Result;
use rusqlite::{OptionalExtension, params};
use serde_json::Value;

impl Store {
    pub fn get_setting(&self, key: &str) -> Result<Option<Value>> {
        self.read(|c| {
            Ok(c.prepare_cached("SELECT value FROM settings WHERE key = ?1")?
                .query_row([key], |r| codec::json(r, 0))
                .optional()?)
        })
    }

    /// Set (insert or overwrite) a setting.
    pub fn set_setting(&self, key: &str, value: &Value) -> Result<()> {
        let json = serde_json::to_string(value)?;
        self.write(|c| {
            c.prepare_cached(
                "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )?
            .execute(params![key, json])?;
            Ok(())
        })
    }

    pub fn delete_setting(&self, key: &str) -> Result<bool> {
        self.write(|c| Ok(c.prepare_cached("DELETE FROM settings WHERE key = ?1")?.execute([key])? > 0))
    }

    /// All settings whose key starts with `prefix` (`""` = all), sorted by key.
    pub fn list_settings(&self, prefix: &str) -> Result<Vec<(String, Value)>> {
        self.read(|c| {
            let rows = c
                .prepare_cached(
                    "SELECT key, value FROM settings WHERE substr(key, 1, length(?1)) = ?1 ORDER BY key",
                )?
                .query_map([prefix], |r| Ok((r.get::<_, String>(0)?, codec::json(r, 1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }
}
