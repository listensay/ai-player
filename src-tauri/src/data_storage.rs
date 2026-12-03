use crate::{db, legacy_data};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};
use tauri::{Manager, Webview};
use tauri_plugin_dialog::DialogExt;

const FOLDER: &str = "Study Helper Data";
const MARKER: &str = ".study-helper-data";
const DATABASE: &str = "ai-player.db";

#[derive(Clone, Default, Deserialize, Serialize)]
struct Config {
    active: Option<PathBuf>,
    #[serde(default, deserialize_with = "deserialize_pending")]
    pending: Option<Pending>,
}
#[derive(Clone, Deserialize, Serialize)]
struct Pending {
    path: PathBuf,
    // Only a directory created by this migration may receive copied data.
    migration: Option<String>,
}
fn deserialize_pending<'de, D>(deserializer: D) -> std::result::Result<Option<Pending>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum SavedPending {
        Current(Pending),
        Path(PathBuf),
    }
    Ok(
        Option::<SavedPending>::deserialize(deserializer)?.map(|saved| match saved {
            SavedPending::Current(pending) => pending,
            // A path without a migration ID can only open an already ready folder.
            SavedPending::Path(path) => Pending {
                path,
                migration: None,
            },
        }),
    )
}
#[derive(Deserialize, Serialize)]
struct Manifest {
    version: u32,
    id: Option<String>,
    ready: bool,
}
pub struct DataStorage {
    local: PathBuf,
    pub directory: PathBuf,
    config: Mutex<Config>,
    _local_lock: Mutex<Connection>,
    _data_lock: Option<Mutex<Connection>>,
}
fn config_path(local: &Path) -> PathBuf {
    local.join("data-storage.json")
}
fn load_config(local: &Path) -> db::Result<Config> {
    match fs::read(config_path(local)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "数据位置配置读取失败".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e.to_string()),
    }
}
fn write_json(path: &Path, value: &impl Serialize) -> db::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().ok_or("数据目录无效")?)
        .map_err(|e| e.to_string())?;
    file.write_all(&serde_json::to_vec(value).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    file.as_file().sync_all().map_err(|e| e.to_string())?;
    file.persist(path).map_err(|e| e.to_string())?;
    Ok(())
}
fn regular(path: &Path) -> db::Result<()> {
    if !fs::symlink_metadata(path)
        .map_err(|_| "数据文件缺失，请检查存储设备或同步是否完成")?
        .is_file()
    {
        return Err("数据文件无效".into());
    }
    Ok(())
}
fn lock(directory: &Path) -> db::Result<Connection> {
    if !directory.is_dir() {
        return Err("数据文件夹无法访问，请连接存储设备".into());
    }
    let path = directory.join(".study-helper-lock");
    if fs::symlink_metadata(&path).is_ok() {
        regular(&path)?;
    }
    let connection = Connection::open(path).map_err(|e| e.to_string())?;
    connection
        .busy_timeout(std::time::Duration::ZERO)
        .map_err(|e| e.to_string())?;
    connection
        .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
        .map_err(|_| "数据正在使用，请先关闭另一份应用".to_owned())?;
    Ok(connection)
}
fn manifest(directory: &Path) -> db::Result<Manifest> {
    if !fs::symlink_metadata(directory)
        .map_err(|_| "数据文件夹无法访问，请连接存储设备")?
        .is_dir()
    {
        return Err("数据文件夹无效".into());
    }
    regular(&directory.join(MARKER))?;
    let value: Manifest =
        serde_json::from_slice(&fs::read(directory.join(MARKER)).map_err(|e| e.to_string())?)
            .map_err(|_| "请选择 Study Helper 数据文件夹")?;
    if value.version != 1 {
        return Err("该数据需要更新版本的 Study Helper".into());
    }
    Ok(value)
}
fn validate_database(path: &Path) -> db::Result<()> {
    regular(path)?;
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    let result: String = conn
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='app_settings'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if result != "ok" || count != 1 {
        return Err("数据校验失败，请检查同步是否完成".into());
    }
    Ok(())
}
fn validate(directory: &Path) -> db::Result<()> {
    if !manifest(directory)?.ready {
        return Err("数据迁移尚未完成".into());
    }
    validate_database(&directory.join(DATABASE))
}
fn copy_database(source: &Path, target: &Path) -> db::Result<()> {
    regular(source)?;
    let source = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    let temporary = tempfile::NamedTempFile::new_in(target.parent().ok_or("数据目录无效")?)
        .map_err(|e| e.to_string())?;
    let mut next = Connection::open(temporary.path()).map_err(|e| e.to_string())?;
    rusqlite::backup::Backup::new(&source, &mut next)
        .map_err(|e| e.to_string())?
        .run_to_completion(128, std::time::Duration::from_millis(5), None)
        .map_err(|e| e.to_string())?;
    let result: String = next
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if result != "ok" {
        return Err("数据迁移校验失败".into());
    }
    next.close().map_err(|(_, e)| e.to_string())?;
    temporary.as_file().sync_all().map_err(|e| e.to_string())?;
    temporary.persist(target).map_err(|e| e.to_string())?;
    Ok(())
}
impl DataStorage {
    pub fn open(local: &Path) -> db::Result<Self> {
        let local = local.canonicalize().map_err(|e| e.to_string())?;
        let local_lock = lock(&local)?;
        let mut config = load_config(&local)?;
        let source = config.active.clone().unwrap_or_else(|| local.clone());
        if let Err(error) = legacy_data::clear_local_notes(&local) {
            eprintln!("{error}");
        }
        let mut data_lock = None;
        if let Some(pending) = config.pending.as_ref() {
            manifest(&pending.path)?;
            data_lock = Some(lock(&pending.path)?);
            // Re-read under the lock before writing a migration target.
            let mut marker = manifest(&pending.path)?;
            let needs_copy = pending.migration.is_some() && !marker.ready;
            if let Some(id) = pending.migration.as_ref() {
                if marker.id.as_ref() != Some(id) {
                    return Err("数据迁移目标已变化，请重新选择".into());
                }
                if !marker.ready {
                    let _source_lock = if config.active.is_some() {
                        manifest(&source)?;
                        let guard = lock(&source)?;
                        validate(&source)?;
                        Some(guard)
                    } else {
                        None
                    };
                    // SQLite backup copies pages, including freelist pages. Scrub the source
                    // before copying, so the storage move never retains retired note content.
                    if config.active.is_some() {
                        legacy_data::clear_shared_notes(&source)?;
                    } else {
                        legacy_data::purge_note_tables(&source.join(DATABASE))?;
                    }
                    copy_database(&source.join(DATABASE), &pending.path.join(DATABASE))?;
                    marker.ready = true;
                    write_json(&pending.path.join(MARKER), &marker)?;
                }
            } else if !marker.ready {
                return Err("数据迁移尚未完成".into());
            }
            validate(&pending.path)?;
            legacy_data::clear_shared_notes(&pending.path)?;
            if !needs_copy && config.active.is_some() && source != pending.path {
                // Opening another existing folder does not require the old device to be mounted.
                let cleanup = || -> db::Result<()> {
                    manifest(&source)?;
                    let _guard = lock(&source)?;
                    validate(&source)?;
                    legacy_data::clear_shared_notes(&source)
                };
                if let Err(error) = cleanup() {
                    eprintln!("旧数据目录的笔记清理失败：{error}");
                }
            }
            config.active = Some(pending.path.clone());
            config.pending = None;
            write_json(&config_path(&local), &config)?;
        }
        let directory = config.active.clone().unwrap_or_else(|| local.clone());
        if config.active.is_some() {
            if data_lock.is_none() {
                manifest(&directory)?;
                data_lock = Some(lock(&directory)?);
                validate(&directory)?;
                legacy_data::clear_shared_notes(&directory)?;
            }
            // Portable installations may still have a dormant local database. Do not
            // make valid shared data unavailable if that old, unused file is unreadable.
            if let Err(error) = legacy_data::purge_note_tables(&local.join(DATABASE)) {
                eprintln!("旧本机笔记清理失败：{error}");
            }
        } else {
            legacy_data::purge_note_tables(&local.join(DATABASE))?;
        }
        Ok(Self {
            local,
            directory,
            config: Mutex::new(config),
            _local_lock: Mutex::new(local_lock),
            _data_lock: data_lock.map(Mutex::new),
        })
    }
    pub(crate) fn info(&self) -> db::Result<Value> {
        let config = self.config.lock().map_err(|e| e.to_string())?;
        Ok(
            json!({"path":self.directory,"pendingPath":config.pending.as_ref().map(|p|&p.path),"pendingAction":config.pending.as_ref().map(|p|if p.migration.is_some(){"move"}else{"open"})}),
        )
    }
    pub(crate) fn choose(&self, parent: &Path, existing: bool) -> db::Result<Value> {
        let mut saved = self.config.lock().map_err(|e| e.to_string())?;
        let mut config = saved.clone();
        let parent = parent.canonicalize().map_err(|_| "所选文件夹无法访问")?;
        let target = if existing || parent.file_name().is_some_and(|n| n == FOLDER) {
            parent
        } else {
            parent.join(FOLDER)
        };
        if target == self.directory {
            config.pending = None;
        } else if config.pending.as_ref().is_some_and(|p| p.path == target) {
            return Err("该位置已等待切换".into());
        } else if existing {
            manifest(&target)?;
            let _lock = lock(&target)?;
            validate(&target)?;
            config.pending = Some(Pending {
                path: target,
                migration: None,
            });
        } else {
            if target.starts_with(&self.directory) || self.directory.starts_with(&target) {
                return Err("请选择当前数据文件夹之外的位置".into());
            }
            if target.exists() {
                return Err("该位置已有数据文件夹，请使用“打开已有数据”或选择其他位置".into());
            }
            fs::create_dir(&target).map_err(|e| format!("无法创建数据文件夹：{e}"))?;
            let id = uuid::Uuid::new_v4().to_string();
            write_json(
                &target.join(MARKER),
                &Manifest {
                    version: 1,
                    id: Some(id.clone()),
                    ready: false,
                },
            )?;
            config.pending = Some(Pending {
                path: target,
                migration: Some(id),
            });
        }
        write_json(&config_path(&self.local), &config)?;
        *saved = config;
        drop(saved);
        self.info()
    }
    fn cancel(&self) -> db::Result<Value> {
        let mut config = self.config.lock().map_err(|e| e.to_string())?;
        let next = Config {
            active: config.active.clone(),
            pending: None,
        };
        write_json(&config_path(&self.local), &next)?;
        *config = next;
        drop(config);
        self.info()
    }
    // Used only after an explicit native folder selection during startup recovery.
    pub fn recover(local: &Path, target: &Path) -> db::Result<()> {
        let _local_lock = lock(local)?;
        let target = target.canonicalize().map_err(|e| e.to_string())?;
        let is_local = target == local.canonicalize().map_err(|e| e.to_string())?;
        if !is_local {
            manifest(&target)?;
        }
        let _target_lock = if is_local { None } else { Some(lock(&target)?) };
        if is_local {
            validate_database(&target.join(DATABASE))?;
        } else {
            validate(&target)?;
        }
        write_json(
            &config_path(local),
            &Config {
                active: if is_local { None } else { Some(target) },
                pending: None,
            },
        )
    }
}
fn main_only(view: &Webview) -> db::Result<()> {
    if view.label() == "main" {
        Ok(())
    } else {
        Err("设置请求来源无效".into())
    }
}
#[tauri::command]
pub fn data_storage_info(app: tauri::AppHandle, webview: Webview) -> db::Result<Value> {
    main_only(&webview)?;
    app.state::<DataStorage>().info()
}
#[tauri::command]
pub async fn choose_data_directory(
    app: tauri::AppHandle,
    webview: Webview,
    existing: bool,
) -> db::Result<Value> {
    main_only(&webview)?;
    tauri::async_runtime::spawn_blocking(move || {
        let Some(path) = app
            .dialog()
            .file()
            .set_title(if existing {
                "打开 Study Helper 数据文件夹"
            } else {
                "选择数据存储位置"
            })
            .blocking_pick_folder()
        else {
            return app.state::<DataStorage>().info();
        };
        app.state::<DataStorage>()
            .choose(&path.into_path().map_err(|e| e.to_string())?, existing)
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub fn cancel_data_directory(app: tauri::AppHandle, webview: Webview) -> db::Result<Value> {
    main_only(&webview)?;
    app.state::<DataStorage>().cancel()
}
#[tauri::command]
pub async fn data_storage_flush(app: tauri::AppHandle, webview: Webview) -> db::Result<()> {
    main_only(&webview)?;
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<crate::AppState>();
        let conn = state.db.lock().map_err(|e| e.to_string())?;
        checkpoint(&conn)
    })
    .await
    .map_err(|e| e.to_string())?
}
pub(crate) fn checkpoint(conn: &Connection) -> db::Result<()> {
    let busy: i64 = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if busy != 0 {
        return Err("数据仍在写入，请稍后重试".into());
    }
    Ok(())
}

pub struct StorageStartup {
    pub directory: PathBuf,
    pub gate: Mutex<()>,
}
#[tauri::command]
pub async fn initialize_data_storage(app: tauri::AppHandle, webview: Webview) -> db::Result<()> {
    main_only(&webview)?;
    tauri::async_runtime::spawn_blocking(move || {
        let startup = app.state::<StorageStartup>();
        let _gate = startup.gate.lock().map_err(|e| e.to_string())?;
        if app.try_state::<DataStorage>().is_some() {
            return Ok(());
        }
        let directory = startup.directory.clone();
        std::fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
        let storage = match DataStorage::open(&directory) {
            Ok(storage) => storage,
            Err(error) => {
                if !app
                    .dialog()
                    .message(&error)
                    .title("数据无法打开")
                    .buttons(tauri_plugin_dialog::MessageDialogButtons::OkCancelCustom(
                        "重新选择数据文件夹".into(),
                        "退出".into(),
                    ))
                    .blocking_show()
                {
                    app.exit(0);
                    return Err(error);
                }
                let path = app
                    .dialog()
                    .file()
                    .set_title("选择已有数据文件夹")
                    .blocking_pick_folder()
                    .ok_or("未选择数据文件夹")?;
                DataStorage::recover(&directory, &path.into_path().map_err(|e| e.to_string())?)?;
                DataStorage::open(&directory)?
            }
        };
        let mut conn = db::open(&storage.directory.join("ai-player.db"))?;
        legacy_data::clear(&directory, &mut conn)?;
        let roots = crate::files::saved_roots(&conn)?;
        let roots = roots
            .into_iter()
            .filter(|path| path.is_absolute() && path.is_dir())
            .collect::<std::collections::HashSet<_>>();
        for root in &roots {
            app.asset_protocol_scope()
                .allow_directory(root, true)
                .map_err(|e| e.to_string())?;
        }
        app.manage(storage);
        app.manage(crate::AppState {
            db: Mutex::new(conn),
            roots: Mutex::new(roots),
            frontend_ready: std::sync::atomic::AtomicBool::new(false),
        });

        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}
