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
    pub fn list_settings(&self, prefix: &str) -> Result<Vec<(String, Value)>> { self.list_settings_of(prefix, "") }

    /// [`Store::list_settings`], only those whose key also ends with `suffix`: `("agent.", ".meta")` is one setting of
    /// every agent. The values of the others are not read.
    pub fn list_settings_of(&self, prefix: &str, suffix: &str) -> Result<Vec<(String, Value)>> {
        self.read(|c| {
            let rows = c
                .prepare_cached(LIST)?
                .query_map([prefix, &after(prefix), suffix], |r| Ok((r.get::<_, String>(0)?, codec::json(r, 1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }
}

const LIST: &str = "SELECT key, value FROM settings WHERE key >= ?1 AND key < ?2 AND substr(key, length(key) - length(?3) + 1) = ?3 ORDER BY key";

/// The first key behind all that start with `prefix` (keys are in the order of their characters).
fn after(prefix: &str) -> String {
    let mut chars = prefix.chars();
    match chars.next_back().and_then(|last| char::from_u32(u32::from(last) + 1)) {
        Some(next) => format!("{}{next}", chars.as_str()),
        None => char::MAX.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_of_settings_reads_only_its_keys() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path().join("m.db")).unwrap();
        for key in ["agent", "agent.1.meta", "agent.1.told", "agent.2.meta", "agent.é.meta", "agent/", "agents.x.meta", "meta", "z"] {
            s.set_setting(key, &1.into()).unwrap();
        }
        let keys = |prefix: &str, suffix: &str| s.list_settings_of(prefix, suffix).unwrap().into_iter().map(|(k, _)| k).collect::<Vec<_>>();
        assert_eq!(keys("agent.", ""), ["agent.1.meta", "agent.1.told", "agent.2.meta", "agent.é.meta"]);
        assert_eq!(keys("agent.", ".meta"), ["agent.1.meta", "agent.2.meta", "agent.é.meta"]);
        assert_eq!(keys("agent.1", ".told"), ["agent.1.told"]);
        assert_eq!(keys("agent.1.meta", "agent.1.meta.and.more"), [""; 0]);
        assert_eq!(keys("", "").len(), 9);
        let plan: String = s.read(|c| Ok(c.query_row(&format!("EXPLAIN QUERY PLAN {LIST}"), ["a.", "a/", ""], |r| r.get(3))?)).unwrap();
        assert!(plan.contains("SEARCH") && plan.contains("key>? AND key<?"), "{plan}");
    }
}
