//! What Pouch remembers from one session to the next.
//!
//! One SQLite table of JSON values in `storage.db`, next to `hook.conf.toml`.
//! SQLite, because it writes a value completely or not at all. Nothing in here
//! is essential: whatever goes wrong is logged, and Pouch does without it.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use rusqlite::{params, Connection, ErrorCode, OptionalExtension};
use serde::{de::DeserializeOwned, Serialize};
use tracing::warn;

use crate::util::{user_data_path, UserDataKind};

const FILE_NAME: &str = "storage.db";

/// The value saved under `key`.
pub(crate) fn get<T: DeserializeOwned>(key: &str) -> Option<T> {
    read(&*db()?, key)
}

/// Save `value` under `key`.
pub(crate) fn set<T: Serialize>(key: &str, value: &T) {
    if let Some(db) = db() {
        write(&db, key, value);
    }
}

fn db() -> Option<MutexGuard<'static, Connection>> {
    static DB: OnceLock<Option<Mutex<Connection>>> = OnceLock::new();
    let db = DB.get_or_init(|| {
        let path = path();
        open(&path)
            .inspect_err(|e| warn!(target: "hook", "[storage] no {}: {e}", path.display()))
            .ok()
            .map(Mutex::new)
    });
    db.as_ref()?.lock().ok()
}

fn path() -> PathBuf {
    if let Some(path) = std::env::var_os("POUCH_STORAGE_DB_PATH") {
        return path.into();
    }
    user_data_path(UserDataKind::Config).map_or_else(
        || FILE_NAME.into(),
        |config| config.with_file_name(FILE_NAME),
    )
}

/// Open the database at `path`. A damaged one is put aside for a new one.
fn open(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(folder) = path.parent() {
        // If this fails, so does opening the file, and that error is reported.
        let _ = std::fs::create_dir_all(folder);
    }
    let result = connect(path);
    let Err(error) = &result else {
        return result;
    };
    let is_damaged = matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
    );
    let aside = path.with_extension("db.damaged");
    if !is_damaged || std::fs::rename(path, &aside).is_err() {
        return result;
    }
    warn!(target: "hook", "[storage] {error}; starting over, the old file is now {}", aside.display());
    connect(path)
}

fn connect(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open(path)?;
    db.execute(
        "CREATE TABLE IF NOT EXISTS storage (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
        [],
    )?;
    Ok(db)
}

fn read<T: DeserializeOwned>(db: &Connection, key: &str) -> Option<T> {
    let json: String = db
        .query_row("SELECT value FROM storage WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()
        .inspect_err(|e| warn!(target: "hook", "[storage] reading {key} failed: {e}"))
        .ok()??;
    serde_json::from_str(&json)
        .inspect_err(|e| warn!(target: "hook", "[storage] {key} is not usable: {e}"))
        .ok()
}

fn write<T: Serialize>(db: &Connection, key: &str, value: &T) {
    let json = match serde_json::to_string(value) {
        Ok(json) => json,
        Err(e) => return warn!(target: "hook", "[storage] {key} cannot be saved: {e}"),
    };
    let saved = db.execute(
        "INSERT INTO storage (key, value) VALUES (?1, ?2) \
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, json],
    );
    if let Err(e) = saved {
        warn!(target: "hook", "[storage] saving {key} failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_db() -> Connection {
        connect(Path::new(":memory:")).unwrap()
    }

    #[test]
    fn a_saved_value_replaces_the_one_before() {
        let db = empty_db();
        assert_eq!(read::<u32>(&db, "answer"), None);
        write(&db, "answer", &41);
        write(&db, "answer", &42);
        assert_eq!(read(&db, "answer"), Some(42));
        assert_eq!(read::<u32>(&db, "other"), None);
    }

    #[test]
    fn an_unusable_value_counts_as_none() {
        let db = empty_db();
        write(&db, "answer", &"a text");
        assert_eq!(read::<u32>(&db, "answer"), None);
    }

    #[test]
    fn a_damaged_database_is_put_aside() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("new folder").join(FILE_NAME);
        write(&open(&path).unwrap(), "answer", &42);
        assert_eq!(read(&open(&path).unwrap(), "answer"), Some(42));

        let garbage = "not a database, ".repeat(1000);
        std::fs::write(&path, &garbage).unwrap();
        let db = open(&path).unwrap();
        assert_eq!(read::<u32>(&db, "answer"), None);
        write(&db, "answer", &43);
        assert_eq!(read(&open(&path).unwrap(), "answer"), Some(43));
        let aside = path.with_file_name("storage.db.damaged");
        assert_eq!(std::fs::read_to_string(aside).unwrap(), garbage);
    }
}
