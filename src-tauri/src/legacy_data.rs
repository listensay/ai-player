use crate::db;
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

const NOTES_DATABASE: &str = "notes.sqlite";
const NOTES_MARKER: &str = ".study-helper-notes";
const NOTES_MARKER_CONTENT: &[u8] = b"Study Helper notes v1\n";

/// Called for an existing Study Helper database before it can be copied to another device.
/// Never opens a missing database or follows links to another database.
pub(crate) fn purge_note_tables(path: &Path) -> db::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err("数据文件无效".into()),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        match fs::symlink_metadata(name) {
            Ok(metadata) if !metadata.is_file() => return Err("数据日志文件无效".into()),
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    let mut connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| e.to_string())?;
    connection
        .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA secure_delete=ON;")
        .map_err(|e| e.to_string())?;
    let legacy: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table'
             AND name IN ('notes','note_images'))",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if legacy {
        let transaction = connection.transaction().map_err(|e| e.to_string())?;
        transaction
            .execute_batch("DROP TABLE IF EXISTS note_images; DROP TABLE IF EXISTS notes;")
            .map_err(|e| e.to_string())?;
        transaction.commit().map_err(|e| e.to_string())?;
        // Reclaim pages that could contain earlier revisions of notes, not just live rows.
        connection
            .execute_batch("VACUUM;")
            .map_err(|e| e.to_string())?;
    }
    crate::data_storage::checkpoint(&connection)
}

fn remove_file(path: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() || metadata.is_symlink() => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::FileTypeExt;
                if metadata.file_type().is_symlink_dir() {
                    return fs::remove_dir(path);
                }
            }
            fs::remove_file(path)
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn remove_note_database(directory: &Path) -> std::io::Result<()> {
    for name in [
        NOTES_DATABASE,
        "notes.sqlite-wal",
        "notes.sqlite-shm",
        "notes.sqlite-journal",
    ] {
        remove_file(&directory.join(name))?;
    }
    Ok(())
}

fn remove_notes_from_app_data(directory: &Path) -> std::io::Result<()> {
    remove_note_database(directory)?;
    remove_file(&directory.join(".notes-import-pending"))
}

/// Only call on a validated, locked shared-data folder.
pub(crate) fn clear_shared_notes(directory: &Path) -> db::Result<()> {
    if let Err(error) = remove_notes_from_app_data(directory) {
        eprintln!("旧笔记文件清理失败：{error}");
    }
    purge_note_tables(&directory.join("ai-player.db"))
}

#[derive(Deserialize)]
struct NotesLocations {
    active: Option<PathBuf>,
    pending: Option<PathBuf>,
}

fn clear_linked_notes(path: &Path) -> std::io::Result<()> {
    // Old releases only created this dedicated folder under a canonical user-selected parent.
    // A saved path alone does not authorize deletion; require the original ownership marker too.
    if !path.is_absolute()
        || path
            .file_name()
            .is_none_or(|name| name != "Study Helper Notes")
    {
        return Ok(());
    }
    if path.canonicalize()? != path {
        return Ok(());
    }
    let marker = path.join(NOTES_MARKER);
    if !fs::symlink_metadata(&marker).is_ok_and(|metadata| {
        metadata.is_file() && metadata.len() == NOTES_MARKER_CONTENT.len() as u64
    }) || fs::read(&marker)? != NOTES_MARKER_CONTENT
    {
        return Ok(());
    }
    remove_note_database(path)?;
    remove_file(&marker)
}

pub(crate) fn clear_local_notes(directory: &Path) -> db::Result<()> {
    let clear_files = || -> std::io::Result<()> {
        remove_notes_from_app_data(directory)?;
        remove_file(&directory.join("affine-port"))?;
        let profile = directory.join("affine-profile");
        match fs::symlink_metadata(&profile) {
            Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(profile)?,
            Ok(_) => remove_file(&profile)?,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let config = directory.join("notes-storage.json");
        if fs::symlink_metadata(&config).is_ok_and(|metadata| metadata.is_file()) {
            if let Ok(locations) = serde_json::from_slice::<NotesLocations>(&fs::read(&config)?) {
                let mut retry = false;
                for path in [locations.active, locations.pending].into_iter().flatten() {
                    if let Err(error) = clear_linked_notes(&path) {
                        eprintln!("旧外置笔记清理失败，下次启动将重试：{error}");
                        retry = true;
                    }
                }
                if retry {
                    // An unplugged notes disk should not prevent access to learning data.
                    return Ok(());
                }
            }
        }
        remove_file(&config)
    };
    clear_files().map_err(|e| format!("旧笔记文件清理失败：{e}"))
}

/// Remove retired feature data without copying it or touching Notion/session data.
pub fn clear(directory: &Path, connection: &mut Connection) -> db::Result<()> {
    connection
        .execute_batch("PRAGMA secure_delete=ON;")
        .map_err(|e| e.to_string())?;
    let transaction = connection.transaction().map_err(|e| e.to_string())?;
    transaction
        .execute_batch(
            "DELETE FROM app_settings WHERE key = 'milestones:v1' OR key GLOB 'pomodoro:*'
               OR key GLOB 'home-tasks:*' OR key = 'desktop-auto-open-companion';
             UPDATE app_settings SET value_json = json_remove(value_json,
               '$.contracts', '$.works', '$.cards', '$.flows', '$.protections', '$.preferences.flowPrompt')
             WHERE key = 'learning-management:v1' AND CASE WHEN json_valid(value_json)
               THEN json_type(value_json, '$.contracts') IS NOT NULL
                 OR json_type(value_json, '$.works') IS NOT NULL
                 OR json_type(value_json, '$.cards') IS NOT NULL
                 OR json_type(value_json, '$.flows') IS NOT NULL
                 OR json_type(value_json, '$.protections') IS NOT NULL
                 OR json_type(value_json, '$.preferences.flowPrompt') IS NOT NULL ELSE 0 END;
             UPDATE app_settings SET value_json = json_remove(value_json, '$.rewardDays')
             WHERE key = 'learning-management:v1' AND CASE WHEN json_valid(value_json)
               THEN json_type(value_json, '$.rewardDays') IS NOT NULL ELSE 0 END;
             UPDATE app_settings
             SET value_json = json_remove(value_json, '$.preferences.quietFocus', '$.preferences.shortcut')
             WHERE key = 'learning-management:v1' AND CASE WHEN json_valid(value_json)
               THEN json_type(value_json, '$.preferences') = 'object'
                 AND (json_type(value_json, '$.preferences.quietFocus') IS NOT NULL
                   OR json_type(value_json, '$.preferences.shortcut') IS NOT NULL)
               ELSE 0 END;",
        )
        .map_err(|e| e.to_string())?;
    let practices = {
        let mut statement = transaction
            .prepare("SELECT course_id, video_path, records_json FROM lesson_practices")
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    for (course, path, raw) in practices {
        let Ok(mut records) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) else {
            continue;
        };
        let count = records.len();
        records.retain(|record| {
            !record["sources"]
                .as_array()
                .is_some_and(|sources| sources.iter().any(|source| source["id"] == "weak1"))
        });
        if records.len() != count {
            transaction.execute(
                "UPDATE lesson_practices SET records_json=?1 WHERE course_id=?2 AND video_path=?3",
                rusqlite::params![serde_json::to_string(&records).map_err(|e| e.to_string())?, course, path],
            ).map_err(|e| e.to_string())?;
        }
    }
    transaction.commit().map_err(|e| e.to_string())?;
    for entry in fs::read_dir(directory).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let retired = matches!(
            name.as_ref(),
            "backups"
                | "backup-settings.json"
                | "restore-pending.sqlite"
                | "ai-player.db.bak"
                | "ai-player.db-wal.bak"
                | "ai-player.db-shm.bak"
        ) || (name.starts_with("restore-rejected-") && name.ends_with(".sqlite"));
        if !retired {
            continue;
        }
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        // file_type does not follow symlinks: never traverse a linked directory.
        let result = if kind.is_dir() {
            fs::remove_dir_all(entry.path())
        } else {
            fs::remove_file(entry.path())
        };
        result.map_err(|e| format!("旧功能数据清理失败（{name}）：{e}"))?;
    }
    connection
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .map_err(|e| e.to_string())?;
    Ok(())
}
