use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub type Result<T> = std::result::Result<T, String>;
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
pub fn open(path: &Path) -> Result<Connection> {
    let db = Connection::open(path).map_err(|e| e.to_string())?;
    db.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")
        .map_err(|e| e.to_string())?;
    db.execute_batch(include_str!("schema.sql"))
        .map_err(|e| e.to_string())?;
    let has_practice: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('check_ins') WHERE name='practice_seconds')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !has_practice {
        db.execute_batch(
            "ALTER TABLE check_ins ADD COLUMN practice_seconds REAL NOT NULL DEFAULT 0",
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(db)
}
fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("缺少参数：{key}"))
}
fn sql(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::Number(n) => n
            .as_i64()
            .map(SqlValue::Integer)
            .unwrap_or_else(|| SqlValue::Real(n.as_f64().unwrap_or_default())),
        Value::String(s) => SqlValue::Text(s.clone()),
        _ => SqlValue::Text(value.to_string()),
    }
}
fn rows(db: &Connection, query: &str, args: Vec<SqlValue>) -> Result<Vec<Value>> {
    let mut stmt = db.prepare(query).map_err(|e| e.to_string())?;
    let columns: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let result = stmt
        .query_map(params_from_iter(args), |row| {
            let mut object = Map::new();
            for (i, name) in columns.iter().enumerate() {
                let val = match row.get::<_, SqlValue>(i)? {
                    SqlValue::Null => Value::Null,
                    SqlValue::Integer(n) => json!(n),
                    SqlValue::Real(n) => json!(n),
                    SqlValue::Text(s) => json!(s),
                    SqlValue::Blob(_) => Value::Null,
                };
                object.insert(name.clone(), val);
            }
            Ok(Value::Object(object))
        })
        .map_err(|e| e.to_string())?;
    result
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}
fn decoded(row: &Value, key: &str, fallback: Value) -> Value {
    row[key]
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(fallback)
}
fn upsert(
    db: &Connection,
    table: &str,
    columns: &str,
    conflict: &str,
    values: Vec<Value>,
) -> Result<()> {
    let names: Vec<&str> = columns.split(',').collect();
    let keys: Vec<&str> = conflict.split(',').collect();
    let update = names
        .iter()
        .filter(|n| !keys.contains(n) && **n != "created_at")
        .map(|n| format!("{n}=excluded.{n}"))
        .collect::<Vec<_>>()
        .join(",");
    let placeholders = vec!["?"; names.len()].join(",");
    db.execute(&format!("INSERT INTO {table} ({columns}) VALUES ({placeholders}) ON CONFLICT({conflict}) DO UPDATE SET {update}"), params_from_iter(values.iter().map(sql))).map_err(|e| e.to_string())?;
    Ok(())
}
pub fn canonical(db: &Connection, id: &str) -> Result<String> {
    Ok(db
        .query_row(
            "SELECT course_id FROM course_aliases WHERE alias_id=?",
            [id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| id.to_string()))
}
pub fn request(
    db: &mut Connection,
    endpoint: &str,
    method: &str,
    query: Value,
    body: Value,
) -> Result<Value> {
    if method == "GET" {
        return read(db, endpoint, &query);
    }
    let tx = db.transaction().map_err(|e| e.to_string())?;
    let result = write(&tx, endpoint, method, &query, &body)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(result)
}
fn read(db: &Connection, endpoint: &str, q: &Value) -> Result<Value> {
    let course =
        || -> Result<SqlValue> { Ok(SqlValue::Text(canonical(db, text(q, "courseId")?)?)) };
    match endpoint {
        "library" => {
            let (query, args) = if let Some(id) = q["id"].as_str() {
                (
                    "SELECT c.*,COALESCE(p.display_name,c.name) AS display_name FROM course_library c LEFT JOIN course_library_preferences p ON p.course_id=c.id WHERE c.id=? AND (COALESCE(p.deleted,0)=0 OR ?)",
                    vec![SqlValue::Text(canonical(db, id)?), SqlValue::Integer(i64::from(q["includeDeleted"] == "true"))],
                )
            } else {
                (
                    "SELECT c.*,COALESCE(p.display_name,c.name) AS display_name FROM course_library c LEFT JOIN course_library_preferences p ON p.course_id=c.id WHERE COALESCE(p.deleted,0)=0 ORDER BY c.pinned DESC,c.last_opened_at DESC",
                    vec![],
                )
            };
            let list: Vec<Value> = rows(db, query, args)?.iter().map(|r| json!({"id":r["id"],"name":r["display_name"],"sourceName":r["name"],"videoCount":r["video_count"],"lastOpenedAt":r["last_opened_at"],"lastVideoPath":r["last_video_path"],"status":r["status"],"pinned":r["pinned"]==1})).collect();
            Ok(if q["id"].is_string() {
                list.into_iter().next().unwrap_or(Value::Null)
            } else {
                json!(list)
            })
        }
        "practice-scopes" => {
            let id = canonical(db, text(q, "courseId")?)?;
            let value = read(
                db,
                "settings",
                &json!({"key":format!("daily-practice:{id}")}),
            )?;
            Ok(json!(value
                .as_object()
                .map(|records| records
                    .keys()
                    .filter(|key| key.starts_with("daily:"))
                    .cloned()
                    .collect::<Vec<_>>())
                .unwrap_or_default()))
        }
        "day-snapshots" => {
            let mut result = json!({});
            for row in rows(db, "SELECT date,snapshot_json FROM daily_plan_snapshots WHERE course_id=? ORDER BY date DESC LIMIT 366", vec![course()?])? {
                let snapshot: Value = serde_json::from_str(row["snapshot_json"].as_str().unwrap_or("")).map_err(|_| "每日计划记录格式异常".to_string())?;
                result[row["date"].as_str().unwrap_or_default()] = snapshot;
            }
            Ok(result)
        }
        "dashboard" => {
            let library = if let Some(id) = q["courseId"].as_str() {
                let entry = read(db, "library", &json!({"id":id}))?;
                if entry.is_null() {
                    json!([])
                } else {
                    json!([entry])
                }
            } else {
                read(db, "library", &json!({}))?
            };
            let mut result = Vec::new();
            for entry in library.as_array().ok_or("课程库格式异常")? {
                let id = entry["id"].as_str().ok_or("课程编号无效")?;
                let data = (|| -> Result<Value> {
                    let query = json!({"courseId":id});
                    Ok(
                        json!({"guide":read(db,"guide",&query)?,"progress":read(db,"progress",&query)?,
                        "days":read(db,"check-in",&query)?,"snapshots":read(db,"day-snapshots",&query)?,"practiceScopes":read(db,"practice-scopes",&query)?,
                        "records":read(db,"settings",&json!({"key":format!("study-records:{id}")}))?}),
                    )
                })();
                result.push(match data {
                    Ok(data) => json!({"course":entry,"data":data}),
                    Err(error) => json!({"course":entry,"error":error}),
                });
            }
            Ok(json!(result))
        }
        "recent-courses" => {
            let (query, args) = if let Some(id) = q["id"].as_str() {
                (
                    "SELECT r.*,COALESCE(p.display_name,r.name) AS display_name FROM recent_courses r LEFT JOIN course_library_preferences p ON p.course_id=r.id WHERE r.id=? AND COALESCE(p.deleted,0)=0",
                    vec![SqlValue::Text(canonical(db, id)?)],
                )
            } else {
                (
                    "SELECT r.*,COALESCE(p.display_name,r.name) AS display_name FROM recent_courses r LEFT JOIN course_library_preferences p ON p.course_id=r.id WHERE COALESCE(p.deleted,0)=0 ORDER BY r.last_opened_at DESC LIMIT 20",
                    vec![],
                )
            };
            let list: Vec<Value> = rows(db, query, args)?.iter().map(|r| json!({"id":r["id"],"name":r["display_name"],"sourceName":r["name"],"videoCount":r["video_count"],"lastOpenedAt":r["last_opened_at"],"lastVideoPath":r["last_video_path"]})).collect();
            Ok(if q["id"].is_string() {
                list.into_iter().next().unwrap_or(Value::Null)
            } else {
                json!(list)
            })
        }
        "progress" => {
            let (query, args) = if q["courseId"].is_string() {
                (
                    "SELECT * FROM video_progress WHERE course_id=?",
                    vec![course()?],
                )
            } else {
                ("SELECT * FROM video_progress", vec![])
            };
            let mut result = json!({});
            for r in rows(db, query, args)? {
                let item = json!({"time":r["time"],"duration":r["duration"],"ratio":r["ratio"],"done":r["done"]==1,"updatedAt":r["updated_at"]});
                let path = r["video_path"].as_str().unwrap_or_default();
                if q["courseId"].is_string() {
                    result[path] = item;
                } else {
                    let id = r["course_id"].as_str().unwrap_or_default();
                    if result[id].is_null() {
                        result[id] = json!({});
                    }
                    result[id][path] = item;
                }
            }
            Ok(result)
        }
        "check-in" => {
            let mut result = json!({});
            for r in rows(
                db,
                "SELECT * FROM check_ins WHERE course_id=?",
                vec![course()?],
            )? {
                result[r["date"].as_str().unwrap_or_default()] = json!({"date":r["date"],"seconds":r["seconds"],"practiceSeconds":r["practice_seconds"],"targetSeconds":r["target_seconds"],"checkedAt":r["checked_at"]});
            }
            Ok(result)
        }
        "guide" => {
            let list = rows(
                db,
                "SELECT * FROM learning_guides WHERE course_id=?",
                vec![course()?],
            )?;
            // 损坏的数据与“没有记录”必须区分，避免前端用空值覆盖可恢复内容。
            if let Some(row) = list.first() {
                for key in [
                    "plan_json",
                    "metadata_json",
                    "mastery_json",
                    "questions_json",
                    "today_json",
                ] {
                    if let Some(value) = row[key].as_str() {
                        serde_json::from_str::<Value>(value)
                            .map_err(|_| "导学记录格式异常，原始数据已保留".to_string())?;
                    }
                }
            }
            Ok(list.first().map(|r| json!({"plan":decoded(r,"plan_json",Value::Null),"metadata":decoded(r,"metadata_json",json!({})),"view":r["view"],"includeOptional":r["include_optional"]==1,"mastery":decoded(r,"mastery_json",json!({})),"questions":decoded(r,"questions_json",json!([])),"today":decoded(r,"today_json",Value::Null),"updatedAt":r["updated_at"]})).unwrap_or(Value::Null))
        }
        "practice" => {
            let mut result = json!({});
            for r in rows(
                db,
                "SELECT video_path,records_json FROM lesson_practices WHERE course_id=?",
                vec![course()?],
            )? {
                result[r["video_path"].as_str().unwrap_or_default()] =
                    decoded(&r, "records_json", json!([]));
            }
            Ok(result)
        }
        "settings" => {
            if let Some(key) = q["key"].as_str() {
                let values = rows(
                    db,
                    "SELECT value_json FROM app_settings WHERE key=?",
                    vec![sql(&json!(key))],
                )?;
                return match values.first() {
                    Some(row) => serde_json::from_str(row["value_json"].as_str().unwrap_or("null"))
                        .map_err(|_| "设置记录格式异常，原始数据已保留".to_string()),
                    None => Ok(Value::Null),
                };
            }
            let mut result = json!({});
            for r in rows(db, "SELECT key,value_json FROM app_settings", vec![])? {
                result[r["key"].as_str().unwrap_or_default()] =
                    decoded(&r, "value_json", Value::Null);
            }
            Ok(result)
        }
        _ => Err("不支持的数据操作".into()),
    }
}
fn write(db: &Connection, endpoint: &str, method: &str, q: &Value, b: &Value) -> Result<Value> {
    if method == "DELETE" && endpoint == "library" {
        let id = canonical(db, text(q, "id")?)?;
        if read(db, "library", &json!({"id":id,"includeDeleted":"true"}))?.is_null() {
            return Err("课程不存在".into());
        }
        db.execute("INSERT INTO course_library_preferences(course_id,deleted) VALUES (?,1) ON CONFLICT(course_id) DO UPDATE SET deleted=1", [&id]).map_err(|e| e.to_string())?;
        db.execute("DELETE FROM recent_courses WHERE id=?", [&id])
            .map_err(|e| e.to_string())?;
        return Ok(json!({"success":true}));
    }
    if endpoint == "ai-batch-cache" {
        if method == "POST" {
            let key = text(b, "key")?;
            if !key.starts_with("ai-batches:v1:") {
                return Err("无效的 AI 批次键".into());
            }
            let raw: Option<String> = db
                .query_row(
                    "SELECT value_json FROM app_settings WHERE key=?",
                    [key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            if let Some(raw) = raw {
                let mut value: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                if value["version"] != 1 || !value["values"].is_array() {
                    return Err("无效的 AI 批次记录".into());
                }
                value["completedAt"] = json!(now());
                db.execute(
                    "UPDATE app_settings SET value_json=? WHERE key=?",
                    params![value.to_string(), key],
                )
                .map_err(|e| e.to_string())?;
            }
        } else if method != "DELETE" {
            return Err("不支持的数据操作".into());
        }
        // Incomplete and legacy checkpoints have no completedAt and are never removed.
        let cutoff = now() - 30 * 24 * 60 * 60 * 1000;
        let removed = db.execute("DELETE FROM app_settings WHERE key LIKE 'ai-batches:v1:%' AND CASE WHEN json_valid(value_json) THEN json_type(value_json,'$.completedAt')='integer' AND json_extract(value_json,'$.completedAt') < ? ELSE 0 END", [cutoff]).map_err(|e| e.to_string())?;
        return Ok(json!({"success":true,"removed":removed}));
    }
    if method == "DELETE" && endpoint == "recent-courses" {
        db.execute(
            "DELETE FROM recent_courses WHERE id=?",
            [canonical(db, text(q, "id")?)?],
        )
        .map_err(|e| e.to_string())?;
        return Ok(json!({"success":true}));
    }
    if method != "POST" {
        return Err("不支持的数据操作".into());
    }
    let time = json!(now());
    let course = || -> Result<Value> { Ok(json!(canonical(db, text(b, "courseId")?)?)) };
    let default = |key: &str, fallback: Value| {
        if b[key].is_null() {
            fallback
        } else {
            b[key].clone()
        }
    };
    match endpoint {
        "library" => {
            let id = canonical(db, text(b, "id")?)?;
            if read(db,"library",&json!({"id":id}))?.is_null() { return Err("课程不存在或已删除".into()); }
            if let Some(value) = b.get("name") {
                let name = value.as_str().ok_or("课程名称无效")?.trim();
                if name.is_empty() || name.chars().count() > 120 || name.chars().any(char::is_control) {
                    return Err("课程名称应为 1–120 个字符".into());
                }
                db.execute("INSERT INTO course_library_preferences(course_id,display_name) VALUES (?,?) ON CONFLICT(course_id) DO UPDATE SET display_name=excluded.display_name", params![id,name]).map_err(|e| e.to_string())?;
            }
            if let Some(status) = b["status"].as_str() {
                if !["active","paused","archived"].contains(&status) { return Err("课程状态无效".into()); }
                db.execute("UPDATE course_library SET status=? WHERE id=?", params![status,id]).map_err(|e| e.to_string())?;
            }
            if let Some(pinned) = b["pinned"].as_bool() {
                db.execute("UPDATE course_library SET pinned=? WHERE id=?", params![pinned,id]).map_err(|e| e.to_string())?;
            }
        }
        "day-snapshots" => {
            let snapshot = &b["snapshot"];
            let date = text(snapshot,"date")?;
            let valid_date = date.len() == 10 && date.as_bytes()[4] == b'-' && date.as_bytes()[7] == b'-'
                && date.bytes().enumerate().all(|(i,c)| i == 4 || i == 7 || c.is_ascii_digit());
            if !valid_date || !snapshot["tasks"].is_array() || !snapshot["capturedAt"].is_u64()
                || !snapshot["plannedMinutes"].as_u64().is_some_and(|n| n <= 1440) { return Err("每日计划快照无效".into()); }
            let previous = rows(db,"SELECT snapshot_json FROM daily_plan_snapshots WHERE course_id=? AND date=?",vec![sql(&course()?),sql(&json!(date))])?;
            let mut next = snapshot.clone();
            if let Some(row) = previous.first() {
                let old: Value = serde_json::from_str(row["snapshot_json"].as_str().unwrap_or("")).map_err(|_| "原每日计划记录损坏，已暂停保存".to_string())?;
                if old["capturedAt"].as_u64() > snapshot["capturedAt"].as_u64() { return Ok(json!({"success":true})); }
                next["initialMinutes"] = old["initialMinutes"].clone();
            } else { next["initialMinutes"] = snapshot["plannedMinutes"].clone(); }
            upsert(db,"daily_plan_snapshots","course_id,date,snapshot_json","course_id,date",vec![course()?,json!(date),next])?;
        }
        "recent-courses" => {
            let id = canonical(db,text(b,"id")?)?;
            let deleted = db.query_row("SELECT deleted FROM course_library_preferences WHERE course_id=?", [&id], |row| row.get::<_,bool>(0)).optional().map_err(|e| e.to_string())?.unwrap_or(false);
            if deleted {
                if b["restore"] != true { return Err("课程已删除，请重新打开".into()); }
                db.execute("UPDATE course_library_preferences SET deleted=0 WHERE course_id=?", [&id]).map_err(|e| e.to_string())?;
                db.execute("UPDATE course_library SET status='active',pinned=0 WHERE id=?", [&id]).map_err(|e| e.to_string())?;
            }
            upsert(db,"recent_courses","id,name,video_count,last_opened_at,last_video_path,created_at,updated_at","id",vec![json!(id),json!(text(b,"name")?),default("videoCount",json!(0)),default("lastOpenedAt",time.clone()),b["lastVideoPath"].clone(),time.clone(),time.clone()])?;
        },
        "progress" => upsert(db,"video_progress","course_id,video_path,time,duration,ratio,done,updated_at","course_id,video_path",vec![course()?,json!(text(b,"path")?),default("time",json!(0)),default("duration",json!(0)),default("ratio",json!(0)),json!(b["done"]==true),time.clone()])?,
        "check-in" => {
            for day in b["days"].as_array().ok_or("打卡数据无效")? {
                let practice = day.get("practiceSeconds").cloned().unwrap_or(json!(0));
                if !practice.as_f64().is_some_and(|seconds| (0.0..=86400.0).contains(&seconds)) {
                    return Err("实践时长无效".into());
                }
                // 学习时长只累计；另一窗口较旧的快照不能倒退时长或撤销打卡。
                db.execute("INSERT INTO check_ins (course_id,date,seconds,target_seconds,checked_at,created_at,updated_at,practice_seconds) VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(course_id,date) DO UPDATE SET seconds=MAX(check_ins.seconds,excluded.seconds),practice_seconds=MAX(check_ins.practice_seconds,excluded.practice_seconds),target_seconds=excluded.target_seconds,checked_at=COALESCE(check_ins.checked_at,excluded.checked_at),updated_at=excluded.updated_at",
                    params_from_iter([course()?,json!(text(day,"date")?),day["seconds"].clone(),day["targetSeconds"].clone(),day["checkedAt"].clone(),time.clone(),time.clone(),practice].iter().map(sql))).map_err(|e| e.to_string())?;
            }
        }
        "guide" => upsert(db,"learning_guides","course_id,plan_json,metadata_json,view,include_optional,mastery_json,questions_json,today_json,updated_at","course_id",vec![course()?,b["plan"].clone(),b["metadata"].clone(),default("view",json!("all")),json!(b["includeOptional"]==true),b["mastery"].clone(),b["questions"].clone(),b["today"].clone(),time.clone()])?,
        "learning-plan" => {
            let id = canonical(db,text(b,"courseId")?)?;
            let guide = read(db,"guide",&json!({"courseId":id}))?;
            if guide["plan"] != b["expectedPlan"] { return Err("计划已修改，请重新预览。".into()); }
            let plan = &b["plan"];
            if !plan.is_object() || !plan["program"].is_object() || !plan["lessons"].is_array() { return Err("学习计划无效".into()); }
            let key = format!("study-records:{id}");
            let mut records = read(db,"settings",&json!({"key":key}))?;
            if records.is_null() { records = json!({"entries":[],"checks":{},"activeModuleId":"","undo":null}); }
            if !records.is_object() { return Err("阶段记录无效".into()); }
            if b["undo"] == true {
                if records["undo"]["plan"] != *plan || records["undo"]["label"] != "自适应减负" { return Err("撤销记录已变化，请重新读取。".into()); }
                records["undo"] = Value::Null;
            } else { records["undo"] = json!({"plan":guide["plan"],"includeOptional":guide["includeOptional"],"view":guide["view"],"label":"自适应减负","at":now(),"scheduleOnly":true}); }
            // A schedule preview may normalize display fields. Preserve the original route and conversation.
            let mut scheduled = guide["plan"].clone();
            scheduled["program"] = plan["program"].clone();
            scheduled["dailyMinutes"] = plan["dailyMinutes"].clone();
            if let Some(modules) = scheduled["modules"].as_array_mut() {
                for module in modules {
                    if let Some(next) = plan["modules"].as_array().and_then(|ms|ms.iter().find(|m|m["id"] == module["id"])) {
                        if module["practice"].is_object() && next["practice"].is_object() {
                            module["practice"]["startDay"] = next["practice"]["startDay"].clone();
                            module["practice"]["endDay"] = next["practice"]["endDay"].clone();
                        }
                    }
                }
            }
            upsert(db,"app_settings","key,value_json,updated_at","key",vec![json!(key),json!(records.to_string()),time.clone()])?;
            db.execute("UPDATE learning_guides SET plan_json=?,updated_at=? WHERE course_id=?", params![scheduled.to_string(),now(),id]).map_err(|e|e.to_string())?;
        }
        "practice" => {
            if !b["records"].is_array() { return Err("练习记录无效".into()); }
            upsert(db,"lesson_practices","course_id,video_path,records_json,updated_at","course_id,video_path",vec![course()?,json!(text(b,"videoPath")?),b["records"].clone(),time.clone()])?;
        }
        "settings" => {
            let key = text(b, "key")?;
            if key.starts_with("home-tasks:") {
                return Err("首页待办功能已移除".into());
            }
            let mut value = b["value"].clone();
            if key == "learning-management:v1" {
                if let Some(object) = value.as_object_mut() {
                    for key in ["contracts", "works", "cards", "flows", "protections"] {
                        object.remove(key);
                    }
                    if let Some(preferences) = object.get_mut("preferences").and_then(Value::as_object_mut) {
                        preferences.remove("flowPrompt");
                    }
                }
            }
            upsert(db,"app_settings","key,value_json,updated_at","key",vec![json!(key),json!(value.to_string()),time.clone()])?;
        }
        _ => return Err("不支持的数据操作".into()),
    }
    Ok(json!({"success":true,"updatedAt":time}))
}
