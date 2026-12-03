mod asr;
mod data_storage;
mod db;
mod desktop;
mod files;
mod learning_integrations;
mod legacy_data;
mod mac_reminders;
mod media_duration;
mod programming;
mod programming_process;
mod reminder_links;
use rusqlite::Connection;
use serde_json::Value;
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};
use tauri::{Emitter, Manager};
use tauri_plugin_dialog::DialogExt;

pub struct AppState {
    db: Mutex<Connection>,
    roots: Mutex<HashSet<PathBuf>>,
    frontend_ready: AtomicBool,
}

#[tauri::command]
async fn database_request(
    app: tauri::AppHandle,
    endpoint: String,
    method: String,
    query: Value,
    body: Value,
) -> db::Result<Value> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let mut conn = state.db.lock().map_err(|e| e.to_string())?;
        db::request(&mut conn, &endpoint, &method, query, body)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn export_learning_plan(
    app: tauri::AppHandle,
    name: String,
    content: String,
) -> db::Result<bool> {
    tauri::async_runtime::spawn_blocking(move || {
        let safe_name = PathBuf::from(name)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "学习路线.json".into());
        let Some(path) = app
            .dialog()
            .file()
            .set_title("导出学习路线")
            .set_file_name(safe_name)
            .add_filter("JSON", &["json"])
            .blocking_save_file()
        else {
            return Ok(false);
        };
        std::fs::write(path.into_path().map_err(|e| e.to_string())?, content)
            .map_err(|e| e.to_string())?;
        Ok(true)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn export_study_digest(
    app: tauri::AppHandle,
    name: String,
    format: String,
    bytes: Vec<u8>,
) -> db::Result<bool> {
    if bytes.len() > 20_000_000 || !matches!(format.as_str(), "md" | "png" | "ics") {
        return Err("报告格式或大小无效".into());
    }
    if (format == "png" && !bytes.starts_with(b"\x89PNG\r\n\x1a\n"))
        || (matches!(format.as_str(), "md" | "ics") && std::str::from_utf8(&bytes).is_err())
    {
        return Err("报告内容无效".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let safe_name = PathBuf::from(name)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("Study Helper-report.{format}"));
        let Some(path) = app
            .dialog()
            .file()
            .set_title("导出学习报告")
            .set_file_name(safe_name)
            .add_filter("学习报告", &[format.as_str()])
            .blocking_save_file()
        else {
            return Ok(false);
        };
        std::fs::write(path.into_path().map_err(|e| e.to_string())?, bytes)
            .map_err(|e| e.to_string())?;
        Ok(true)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn export_performance_report(app: tauri::AppHandle, content: String) -> db::Result<bool> {
    if content.len() > 32_768 || serde_json::from_str::<Value>(&content).is_err() {
        return Err("性能报告格式无效".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let Some(path) = app
            .dialog()
            .file()
            .set_title("导出本地性能报告")
            .set_file_name("Study-Helper-performance.json")
            .add_filter("JSON", &["json"])
            .blocking_save_file()
        else {
            return Ok(false);
        };
        std::fs::write(path.into_path().map_err(|e| e.to_string())?, content)
            .map_err(|e| e.to_string())?;
        Ok(true)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn frontend_ready(state: tauri::State<AppState>) {
    state.frontend_ready.store(true, Ordering::SeqCst);
}

#[tauri::command]
fn finish_close(app: tauri::AppHandle) {
    app.exit(0);
}

pub fn run() {
    tauri::Builder::default()
        .manage(desktop::DesktopState::default())
        .manage(asr::AsrManager::default())
        .manage(programming::ProgrammingManager::default())
        .manage(reminder_links::ReminderLinks::default())
        .manage(learning_integrations::CalendarServer::default())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .app_name("Study Helper")
                .arg("--autostart")
                .build(),
        )
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if matches!(
                    event,
                    tauri::WindowEvent::Focused(_) | tauri::WindowEvent::Resized(_)
                ) {
                    let app = window.app_handle();
                    if let Ok(visible) = desktop::desktop_window_visible(app.clone()) {
                        let _ = app.emit("desktop-window-visible", visible);
                    }
                }
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let app = window.app_handle();
                    if app
                        .try_state::<AppState>()
                        .is_some_and(|state| state.frontend_ready.load(Ordering::SeqCst))
                    {
                        let _ = app.emit("desktop-hide-requested", ());
                    } else {
                        let _ = desktop::hide_main_window(app.clone());
                    }
                }
            }
        })
        .setup(|app| {
            let directory = app.path().app_data_dir()?;
            let directory = if std::env::var("AI_PLAYER_DEV_ISOLATE")
                .map(|v| v == "1")
                .unwrap_or(false)
            {
                directory.join("development")
            } else {
                directory
            };
            app.manage(data_storage::StorageStartup {
                directory,
                gate: Mutex::new(()),
            });
            desktop::setup(app)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            asr::confirm_asr_quit,
            asr::asr_start,
            asr::asr_stop,
            asr::asr_health,
            asr::asr_transcribe,
            asr::asr_cancel,
            programming::programming_environments,
            programming::choose_programming_directory,
            programming::run_programming,
            programming::cancel_programming,
            frontend_ready,
            finish_close,
            desktop::show_main_window,
            desktop::hide_main_window,
            desktop::desktop_window_visible,
            desktop::autostart_enabled,
            desktop::set_autostart,
            desktop::play_reminder_sound,
            data_storage::initialize_data_storage,
            data_storage::data_storage_info,
            data_storage::choose_data_directory,
            data_storage::cancel_data_directory,
            data_storage::data_storage_flush,
            database_request,
            export_learning_plan,
            export_study_digest,
            learning_integrations::publish_learning_calendar,
            learning_integrations::subscribe_learning_calendar,
            learning_integrations::open_learning_resource,
            export_performance_report,
            mac_reminders::mac_reminders_status,
            mac_reminders::mac_reminders_export,
            mac_reminders::mac_reminders_remove,
            reminder_links::pending_reminder_link,
            reminder_links::acknowledge_reminder_link,
            reminder_links::resolve_reminder_link,
            reminder_links::resolve_lesson_link,
            files::choose_course_folder,
            files::course_locations,
            files::save_course_location,
            files::fs_stat,
            files::fs_video_metadata,
            files::fs_entries,
            files::fs_child,
            files::fs_read,
            files::fs_write
        ])
        .build(tauri::generate_context!())
        .expect("启动 Study Helper 失败")
        .run(|app, event| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                let _ = desktop::show_main_window(app.clone());
            }
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Opened { ref urls } = event {
                reminder_links::opened(app, urls);
            }
            if matches!(event, tauri::RunEvent::Exit) {
                app.state::<asr::AsrManager>().shutdown();
                app.state::<programming::ProgrammingManager>().shutdown();
            }
            if let tauri::RunEvent::ExitRequested { api, code, .. } = event {
                if code.is_none()
                    && app
                        .try_state::<AppState>()
                        .is_some_and(|state| state.frontend_ready.load(Ordering::SeqCst))
                {
                    api.prevent_exit();
                    desktop::request_quit(app);
                }
            }
        });
}
