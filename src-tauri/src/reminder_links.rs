use crate::{db, AppState};
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::Mutex;
use tauri::{Emitter, Manager, Url};

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OpenRequest {
    token: String,
    reminder_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    lesson_link: Option<LessonLink>,
}
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LessonLink {
    course_id: String,
    path: String,
    seconds: f64,
}
fn lesson_link(url: &Url) -> Option<LessonLink> {
    if url.scheme() != "aiplayer"
        || url.host_str() != Some("lesson")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return None;
    }
    let pairs: Vec<_> = url.query_pairs().collect();
    if pairs.len() != 3 {
        return None;
    }
    let find = |key: &str| {
        pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.to_string())
    };
    let course_id = find("course")?;
    let path = find("lesson")?;
    let seconds: f64 = find("at")?.parse().ok()?;
    if course_id.is_empty()
        || course_id.len() > 200
        || path.is_empty()
        || path.len() > 4000
        || path.starts_with('/')
        || path.contains('\\')
        || path.split('/').any(|p| p == ".." || p == ".")
        || !seconds.is_finite()
        || !(0.0..=864000.0).contains(&seconds)
    {
        return None;
    }
    Some(LessonLink {
        course_id,
        path,
        seconds,
    })
}

#[derive(Default)]
pub struct ReminderLinks(Mutex<Option<OpenRequest>>);

fn reminder_id(url: &Url) -> Option<String> {
    if url.scheme() != "aiplayer-study"
        || url.host_str() != Some("reminder")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let id = url.path().strip_prefix('/')?;
    if id.len() != 36 {
        return None;
    }
    let parsed = uuid::Uuid::parse_str(id).ok()?.hyphenated().to_string();
    (parsed == id.to_ascii_lowercase()).then_some(parsed)
}

impl ReminderLinks {
    fn receive(&self, urls: &[Url]) -> db::Result<bool> {
        let Some((id, lesson_link)) = urls.iter().rev().find_map(|url| {
            reminder_id(url)
                .map(|id| (id, None))
                .or_else(|| lesson_link(url).map(|link| (String::new(), Some(link))))
        }) else {
            return Ok(false);
        };
        *self.0.lock().map_err(|e| e.to_string())? = Some(OpenRequest {
            token: uuid::Uuid::new_v4().to_string(),
            reminder_id: id,
            lesson_link,
        });
        Ok(true)
    }
    fn pending(&self) -> db::Result<Option<OpenRequest>> {
        Ok(self.0.lock().map_err(|e| e.to_string())?.clone())
    }
    fn acknowledge(&self, token: &str) -> db::Result<()> {
        let mut pending = self.0.lock().map_err(|e| e.to_string())?;
        if pending.as_ref().is_some_and(|p| p.token == token) {
            *pending = None;
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub fn opened(app: &tauri::AppHandle, urls: &[Url]) {
    if !app.state::<ReminderLinks>().receive(urls).unwrap_or(false) {
        return;
    }
    // Keep a pending request as well as emitting: macOS can open URLs before the webview has mounted.
    let _ = app.emit("study-reminder-open", ());
    if let Some(window) = app.get_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

#[tauri::command]
pub fn pending_reminder_link(
    state: tauri::State<ReminderLinks>,
) -> db::Result<Option<OpenRequest>> {
    state.pending()
}

#[tauri::command]
pub fn acknowledge_reminder_link(
    state: tauri::State<ReminderLinks>,
    token: String,
) -> db::Result<()> {
    state.acknowledge(&token)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Destination {
    course_id: Option<String>,
    lesson: Option<String>,
    notice: String,
}

fn study_page(notice: &str) -> Destination {
    Destination {
        course_id: None,
        lesson: None,
        notice: notice.into(),
    }
}

fn resolve(conn: &mut rusqlite::Connection, id: &str) -> db::Result<Destination> {
    let id = uuid::Uuid::parse_str(id)
        .map_err(|_| "学习提醒链接无效。")?
        .hyphenated()
        .to_string();
    let data = db::request(
        conn,
        "settings",
        "GET",
        json!({"key":"study-tools"}),
        Value::Null,
    )?;
    if data.is_null() {
        return Ok(study_page("这条学习提醒已不存在，请在学习管理中查看。"));
    }
    let reminders = data["reminders"]
        .as_array()
        .ok_or("学习提醒读取失败，请重试。")?;
    let Some(reminder) = reminders.iter().find(|r| r["id"].as_str() == Some(&id)) else {
        return Ok(study_page("这条学习提醒已在软件中删除。"));
    };
    let course_id = reminder["courseId"]
        .as_str()
        .ok_or("关联课程读取失败，请重试。")?;
    if course_id.is_empty() {
        return Ok(study_page(""));
    }
    let course = db::request(conn, "library", "GET", json!({"id":course_id}), Value::Null)?;
    let Some(id) = course["id"].as_str() else {
        return Ok(study_page("关联课程已不存在，请重新选择课程。"));
    };
    // Only local records decide the destination. The external URL never supplies a path or playback time.
    Ok(Destination {
        course_id: Some(id.into()),
        lesson: course["lastVideoPath"]
            .as_str()
            .filter(|p| !p.is_empty())
            .map(str::to_owned),
        notice: String::new(),
    })
}

#[tauri::command]
pub async fn resolve_reminder_link(
    app: tauri::AppHandle,
    reminder_id: String,
) -> db::Result<Destination> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let mut conn = state.db.lock().map_err(|e| e.to_string())?;
        resolve(&mut conn, &reminder_id)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn resolve_lesson_link(
    app: tauri::AppHandle,
    course_id: String,
    path: String,
    seconds: f64,
) -> db::Result<LessonLink> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let mut conn = state.db.lock().map_err(|e| e.to_string())?;
        let course = db::request(
            &mut conn,
            "library",
            "GET",
            json!({"id":course_id}),
            Value::Null,
        )?;
        let course_id = course["id"]
            .as_str()
            .ok_or("链接对应的课程暂不可用。")?
            .to_string();
        let guide = db::request(
            &mut conn,
            "guide",
            "GET",
            json!({"courseId":course_id}),
            Value::Null,
        )?;
        let progress = db::request(
            &mut conn,
            "progress",
            "GET",
            json!({"courseId":course_id}),
            Value::Null,
        )?;
        if path.is_empty()
            || path.starts_with('/')
            || path.split('/').any(|p| p == ".." || p == ".")
            || !seconds.is_finite()
            || !(0.0..=864000.0).contains(&seconds)
            || (guide["metadata"][&path].is_null() && progress[&path].is_null())
        {
            return Err("链接对应的课节暂不可用。".into());
        }
        Ok(LessonLink {
            course_id,
            path,
            seconds,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}
