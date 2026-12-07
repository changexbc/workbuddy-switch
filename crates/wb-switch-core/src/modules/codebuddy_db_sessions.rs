//! CodeBuddy 新版会话库（`~/.codebuddy/codebuddy.db`）的只读列表与账号归属迁移。
//!
//! CodeBuddy 5.0（2026-11-27 之后的内置 CLI 内核）不再把新会话写到旧的
//! `<CodeBuddyExtension>/<uid>/CodeBuddyIDE/<uid>/history` 目录，而是写到：
//!
//! - 正文：`~/.codebuddy/projects/<workspace>/<sessionId>.jsonl`
//! - 归属：`~/.codebuddy/codebuddy.db` 的 `conversations.user_id`
//! - 会话目录缓存：`%APPDATA%/CodeBuddy CN/codebuddy-sessions.vscdb` 的 `session:<id>` 记录
//!
//! 旧目录树仍然保留，用于兼容旧版本；但只读旧树会让升级后的会话在切换工具里不可见，
//! 只写旧树也不会让新版 IDE 看到新账号的会话。本模块只处理新库，旧树继续走
//! `vscode_session` 的复制内核。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};

use crate::modules::config::{backup_dir, home_dir, utc_iso};

/// 列表载荷中用来标记「新版会话库」条目的 workspaceHash 前缀。
///
/// 前端只透传 `workspaceHash` / `conversationId`，不需要新增字段；
/// 后端据此把新库条目与旧目录树条目分流。
pub const STORE_PREFIX: &str = "db:";

const DB_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// 新版会话库路径；不存在时返回 None。
pub fn db_path() -> Option<PathBuf> {
    let path = home_dir().join(".codebuddy").join("codebuddy.db");
    path.is_file().then_some(path)
}

/// 新版会话正文根（`~/.codebuddy/projects`）。
pub fn projects_root() -> Option<PathBuf> {
    let path = home_dir().join(".codebuddy").join("projects");
    path.is_dir().then_some(path)
}

/// 会话库是否可用（用于复制/切换入口的快速判断）。
pub fn available() -> bool {
    db_path().is_some()
}

/// 新版会话数据根（~/.codebuddy）；列表载荷的 dataRoot 用它，避免前端
/// 因为旧 history 根不存在而误报「未找到 CodeBuddy IDE 数据目录」。
pub fn data_root() -> Option<PathBuf> {
    let path = home_dir().join(".codebuddy");
    path.is_dir().then_some(path)
}

/// 是否是本模块列表产生的 workspaceHash。
pub fn is_stored_workspace_hash(hash: &str) -> bool {
    hash.starts_with(STORE_PREFIX)
}

/// 会话 id 只允许字母、数字与 `-`，防止脏数据参与 SQL 参数之外的操作。
pub fn is_safe_conversation_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
}

/// 把新版库中的会话并入旧列表载荷。按 id 去重，按更新时间倒序。
pub fn merge_sessions(payload: &mut Value, uid: &str) {
    let extra = list_sessions(uid);
    if extra.is_empty() {
        return;
    }
    if payload.get("dataRoot").map_or(true, Value::is_null) {
        if let Some(root) = data_root() {
            payload["dataRoot"] = json!(root.to_string_lossy());
        }
    }
    let Some(sessions) = payload.get_mut("sessions").and_then(Value::as_array_mut) else {
        return;
    };
    let existing: HashSet<String> = sessions
        .iter()
        .filter_map(|row| row.get("id").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    sessions.extend(
        extra
            .into_iter()
            .filter(|row| {
                row.get("id")
                    .and_then(Value::as_str)
                    .map_or(true, |id| !existing.contains(id))
            }),
    );
    sessions.sort_by(|left, right| {
        let ts = |row: &Value| row.get("updatedAt").and_then(Value::as_i64).unwrap_or(0);
        ts(right).cmp(&ts(left))
    });
}

/// 列出某账号在新版会话库中的会话（不读正文，避免启动时扫描大量 JSONL）。
pub fn list_sessions(uid: &str) -> Vec<Value> {
    let Some(path) = db_path() else {
        return Vec::new();
    };
    let Ok(conn) = open_read_only(&path) else {
        return Vec::new();
    };
    if !has_table(&conn, "conversations") {
        return Vec::new();
    }
    let has_display_cwd = has_column(&conn, "conversations", "display_cwd");
    let cwd_column = if has_display_cwd {
        "COALESCE(display_cwd, '')"
    } else {
        "''"
    };
    let sql = format!(
        "SELECT id, \
                COALESCE(NULLIF(custom_title, ''), NULLIF(title, '')) AS label, \
                COALESCE(workspace_key, '') AS workspace_key, \
                COALESCE(type, '') AS ctype, \
                COALESCE(last_message_at, created_at, 0) AS updated, \
                {cwd_column} AS cwd \
         FROM conversations \
         WHERE user_id = ?1 AND deleted_at IS NULL AND archived_at IS NULL \
         ORDER BY updated DESC"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![uid], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, String>(5)?,
        ))
    }) else {
        return Vec::new();
    };
    let mut sessions = Vec::new();
    for row in rows.flatten() {
        let (id, label, workspace_key, ctype, updated, cwd_db) = row;
        if !is_safe_conversation_id(&id) {
            continue;
        }
        let title = label
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| "(无标题)".to_string());
        let cwd = if cwd_db.trim().is_empty() {
            workspace_key_to_path(&workspace_key)
        } else {
            cwd_db
        };
        let group_key = if workspace_key.trim().is_empty() {
            "unknown".to_string()
        } else {
            workspace_key.clone()
        };
        sessions.push(json!({
            "id": id,
            "workspaceHash": format!("{STORE_PREFIX}{}", stable_workspace_hash(&group_key)),
            "title": title,
            "updatedAt": updated.max(0),
            "type": ctype,
            // 新库正文是所有账号共用的一份 JSONL；这里只需要让前端显示可勾选，
            // 实际复制/迁移由 conversation id 在库里定位。
            "hasHistory": true,
            "cwd": cwd,
            "spaceId": if workspace_key.trim().is_empty() { Value::Null } else { json!(workspace_key.clone()) },
            "store": "db",
        }));
    }
    sessions
}

/// 把新库中的会话归属从 source_uid 迁到 target_uid。
///
/// `session_ids` 为 None 表示迁移该账号在库中的全部会话（普通「切换账号」用）；
/// 传入 `Some` 时只迁移点名条目（切换弹窗勾选「复制会话」用）。
///
/// 迁移前用 `VACUUM INTO` 做一次完整备份；迁移在一个事务里完成，并同步
/// `conversation_runtime_sources` 与 `codebuddy-sessions.vscdb` 的 `session:` 缓存。
pub fn migrate_sessions(
    source_uid: &str,
    target_uid: &str,
    session_ids: Option<&[String]>,
) -> Result<Value, String> {
    if source_uid == target_uid {
        return Ok(json!({ "copied": [], "skipped": [], "errors": [] }));
    }
    let path = db_path()
        .ok_or_else(|| "未找到 CodeBuddy 新版会话库（~/.codebuddy/codebuddy.db），无法迁移会话".to_string())?;
    let conn = Connection::open(&path)
        .map_err(|error| format!("打开 CodeBuddy 会话库失败：{error}"))?;
    conn.busy_timeout(DB_BUSY_TIMEOUT)
        .map_err(|error| format!("设置会话库忙等超时失败：{error}"))?;
    if !has_table(&conn, "conversations") {
        return Err("当前 CodeBuddy 版本没有 conversations 表，无法迁移会话".to_string());
    }

    let ids: Vec<String> = match session_ids {
        Some(ids) => ids
            .iter()
            .filter(|id| is_safe_conversation_id(id))
            .cloned()
            .collect(),
        None => {
            let mut stmt = conn
                .prepare("SELECT id FROM conversations WHERE user_id = ?1 AND deleted_at IS NULL AND archived_at IS NULL")
                .map_err(|error| error.to_string())?;
            let rows = stmt
                .query_map(params![source_uid], |row| row.get::<_, String>(0))
                .map_err(|error| error.to_string())?;
            rows.flatten().collect()
        }
    };
    if ids.is_empty() {
        return Ok(json!({ "copied": [], "skipped": [], "errors": [] }));
    }

    backup_database(&conn, &path)?;

    let has_revision = has_column(&conn, "conversations", "revision");
    let update_sql = if has_revision {
        "UPDATE conversations SET user_id = ?2, revision = COALESCE(revision, 0) + 1 WHERE id = ?1 AND user_id = ?3"
    } else {
        "UPDATE conversations SET user_id = ?2 WHERE id = ?1 AND user_id = ?3"
    };
    let has_runtime = has_table(&conn, "conversation_runtime_sources")
        && has_column(&conn, "conversation_runtime_sources", "user_id");
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| format!("开始会话库事务失败：{error}"))?;
    let mut moved = Vec::new();
    let mut errors = Vec::new();
    for id in &ids {
        let changed = tx
            .execute(update_sql, params![id, target_uid, source_uid])
            .map_err(|error| format!("写入 CodeBuddy 会话库失败：{error}（请先完全退出 CodeBuddy）"))?;
        if changed == 0 {
            let owner: Option<Option<String>> = tx
                .query_row(
                    "SELECT user_id FROM conversations WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| format!("读取会话归属失败：{error}"))?;
            match owner {
                None => errors.push(json!({ "conversationId": id, "error": "会话不存在" })),
                Some(Some(uid)) if uid == target_uid => {
                    // 已经属于目标账号，不需要重复迁移。
                }
                _ => errors.push(json!({ "conversationId": id, "error": "会话不属于当前账号" })),
            }
            continue;
        }
        if has_runtime {
            tx.execute(
                "UPDATE conversation_runtime_sources SET user_id = ?2 WHERE conversation_id = ?1 AND user_id = ?3",
                params![id, target_uid, source_uid],
            )
            .map_err(|error| format!("写入会话运行时来源失败：{error}"))?;
        }
        moved.push(json!({ "conversationId": id, "store": "db" }));
    }
    tx.commit()
        .map_err(|error| format!("提交会话库事务失败：{error}"))?;

    // 会话列表缓存不是权威数据；失败只影响首次刷新，不能把已经提交的迁移报成失败。
    if let Err(error) = update_session_catalog(&ids, source_uid, target_uid) {
        eprintln!("[codebuddy-db] session catalog update skipped: {error}");
    }
    Ok(json!({ "copied": moved, "errors": errors }))
}

/// 是否至少存在一个 CodeBuddy 会话目录缓存文件（有无新版会话库都可存在）。
pub fn has_session_catalog() -> bool {
    catalog_paths().iter().any(|path| path.is_file())
}

/// 把 codebuddy-sessions.vscdb 中属于 source_uid 的全部 session 记录改到 target_uid。
///
/// 旧版 CodeBuddy 的会话列表缓存（以及从旧 history 迁移到新版前的缓存）都以这里的
/// userId 过滤；切号时如果只改登录态不改这层，客户端仍按旧账号展示会话。
pub fn migrate_catalog_records(source_uid: &str, target_uid: &str) -> Result<usize, String> {
    let mut changed = 0usize;
    for path in catalog_paths() {
        if !path.is_file() {
            continue;
        }
        let conn = Connection::open(&path).map_err(|error| error.to_string())?;
        let tx = conn.unchecked_transaction().map_err(|error| error.to_string())?;
        let mut stmt = tx
            .prepare("SELECT key, value FROM ItemTable WHERE key LIKE 'session:%'")
            .map_err(|error| error.to_string())?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .map_err(|error| error.to_string())?;
        let mut updates: Vec<(String, String)> = Vec::new();
        for (key, value) in rows.flatten() {
            let Ok(mut parsed) = serde_json::from_str::<Value>(&value) else {
                continue;
            };
            if parsed.get("userId").and_then(Value::as_str) != Some(source_uid) {
                continue;
            }
            let Some(obj) = parsed.as_object_mut() else {
                continue;
            };
            obj.insert("userId".to_string(), json!(target_uid));
            let Ok(serialized) = serde_json::to_string(&parsed) else {
                continue;
            };
            updates.push((serialized, key));
        }
        drop(stmt);
        for (value, key) in updates {
            tx.execute(
                "UPDATE ItemTable SET value = ?1 WHERE key = ?2",
                params![value, key],
            )
            .map_err(|error| error.to_string())?;
            changed += 1;
        }
        tx.commit().map_err(|error| error.to_string())?;
    }
    Ok(changed)
}

fn catalog_paths() -> Vec<PathBuf> {
    let Some(base) = dirs::data_dir() else {
        return Vec::new();
    };
    vec![
        base.join("CodeBuddy CN").join("codebuddy-sessions.vscdb"),
        base.join("CodeBuddy").join("codebuddy-sessions.vscdb"),
    ]
}

fn update_session_catalog(ids: &[String], source_uid: &str, target_uid: &str) -> Result<(), String> {
    let Some(base) = dirs::data_dir() else {
        return Ok(());
    };
    for app in ["CodeBuddy CN", "CodeBuddy"] {
        let path = base.join(app).join("codebuddy-sessions.vscdb");
        if !path.is_file() {
            continue;
        }
        let conn = Connection::open(&path).map_err(|error| error.to_string())?;
        let tx = conn.unchecked_transaction().map_err(|error| error.to_string())?;
        for id in ids {
            let key = format!("session:{id}");
            let value: Option<String> = tx
                .query_row("SELECT value FROM ItemTable WHERE key = ?1", params![key], |row| row.get(0))
                .optional()
                .map_err(|error| error.to_string())?;
            let Some(value) = value else { continue; };
            let Ok(mut parsed) = serde_json::from_str::<Value>(&value) else { continue; };
            if parsed.get("userId").and_then(Value::as_str) != Some(source_uid) {
                continue;
            }
            let Some(obj) = parsed.as_object_mut() else { continue; };
            obj.insert("userId".to_string(), json!(target_uid));
            let serialized = serde_json::to_string(&parsed).map_err(|error| error.to_string())?;
            tx.execute(
                "UPDATE ItemTable SET value = ?1 WHERE key = ?2",
                params![serialized, key],
            )
            .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn backup_database(conn: &Connection, source: &Path) -> Result<PathBuf, String> {
    let dir = backup_dir().join("codebuddy-db").join(utc_iso());
    std::fs::create_dir_all(&dir).map_err(|error| format!("创建会话库备份目录失败：{error}"))?;
    let dest = dir.join("codebuddy.db");
    conn.execute("VACUUM INTO ?1", params![dest.to_string_lossy().to_string()])
        .map_err(|error| format!("备份 CodeBuddy 会话库失败：{error}（源库 {}）", source.display()))?;
    Ok(dest)
}

fn open_read_only(path: &Path) -> Result<Connection, rusqlite::Error> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

fn has_table(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name = ?1)",
        params![name],
        |row| row.get::<_, i64>(0),
    )
    .map(|value| value != 0)
    .unwrap_or(false)
}

fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    let mut found = false;
    for name in rows.flatten() {
        if name == column {
            found = true;
            break;
        }
    }
    found
}

/// 工作区目录名的稳定 32 位 hex（仅用于前端分组，不参与文件路径计算）。
fn stable_workspace_hash(input: &str) -> String {
    let a = fnv1a(input.as_bytes(), 0xcbf29ce484222325);
    let b = fnv1a(input.as_bytes(), 0x84222325cbf29ce4);
    format!("{a:016x}{b:016x}")
}

fn fnv1a(bytes: &[u8], seed: u64) -> u64 {
    let mut hash = seed;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// 把 `workspace_key`（形如 `uri-v1:file:///D%3A/ai...`）还原成可读路径。
fn workspace_key_to_path(key: &str) -> String {
    let rest = key
        .strip_prefix("uri-v1:")
        .or_else(|| key.strip_prefix("uri:"))
        .unwrap_or(key);
    let Some(path) = rest.strip_prefix("file://") else {
        return String::new();
    };
    let decoded = percent_decode(path);
    let trimmed = decoded.strip_prefix('/').unwrap_or(&decoded);
    if is_windows_drive_path(trimmed) {
        return trimmed.replace('/', "\\");
    }
    decoded
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_value(bytes[i + 1]);
            let lo = hex_value(bytes[i + 2]);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}
