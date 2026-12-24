//! WorkBuddy 会话记录 / 会话复制 / 跨账号关联（国内版单端）。
//!
//! 只做国内版：数据根固定 `~/.workbuddy`，库固定 `workbuddy.db` 的 `sessions` 表，
//! 正文固定 `~/.workbuddy/projects/<工作区>/<cid>.jsonl`。参考项目里的 CodeBuddy CLI /
//! CodeBuddy IDE / VSCode 插件 / JetBrains 插件 / 国际版分支一律不搬。
//!
//! ## 三条硬规则（照抄参考实现最容易踩的坑）
//!
//! 1. **`edge-sync-mapping*.db` 一个字节都不写。**
//!    它是云端迁移映射（`edge-sync` 用它判断某个会话「是否已迁移到云端」）。
//!    一旦写入，edge-sync 会判定「已迁移」从而**跳过上传**，云端就永久缺这条会话。
//!    本模块所有写路径都过 [`assert_not_edge_sync`] 门禁。
//!
//! 2. **复制 = 新 UUID + INSERT 新行 + 新正文（`cid → new_cid` 文本替换）。**
//!    源账号的数据**一行都不改**：不 UPDATE、不删正文、不改归属。
//!    用 `INSERT` 而非 `INSERT OR REPLACE`——新 UUID 撞库时宁可失败，也不能悄悄覆盖。
//!
//! 3. **删除走软删 + 正文进本工具回收站。**
//!    客户端自己也是 `deleted_at IS NULL` 过滤，所以只置 `deleted_at` 即可让其消失；
//!    正文挪到 `store/trash/wb-sessions/` 而不是直接删，随时可还原。
//!
//! ## 并发门禁
//!
//! 写库只在「目标账号不是当前登录账号」或「客户端已退出」的情况下进行。
//! 目标账号正在被客户端使用时写库，运行中的实例看不到写入，继续对话会让会话状态分叉。

use crate::modules::config::{now_ms, store_dir};
use crate::modules::workspace::workspace_of;
use crate::modules::{
    workbuddy_accounts, workbuddy_auth, workbuddy_source, workbuddy_switch, workbuddy_vault,
};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 关联存储（本工具自己的）结构版本。
pub const LINK_STORE_VERSION: u32 = 1;

/// 目标账号正在被 WorkBuddy 使用时的统一错误文案。
pub const TARGET_IN_USE: &str =
    "目标账号正在 WorkBuddy 中使用，已阻止修改会话数据；请先退出 WorkBuddy 后重试";

// ---------------------------------------------------------------------------
// 数据库基础
// ---------------------------------------------------------------------------

/// 会话库路径（`~/.workbuddy/workbuddy.db`）。
pub fn db_path() -> PathBuf {
    workbuddy_auth::workbuddy_db_path()
}

fn open_ro(path: &Path) -> Option<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    Some(conn)
}

pub(crate) fn open_rw(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| format!("打开会话库失败: {e}"))?;
    conn.busy_timeout(Duration::from_secs(10))
        .map_err(|e| format!("设置数据库超时失败: {e}"))?;
    Ok(conn)
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1")
        .and_then(|mut s| s.exists([name]))
        .unwrap_or(false)
}

/// 硬门禁：任何写操作前调用，确保本次绝不会碰到云端映射库。
///
/// 见模块头「三条硬规则」第 1 条。宁可拒绝也不能写出「云端缺会话」的事故。
pub fn assert_not_edge_sync(path: &Path) -> Result<(), String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.starts_with("edge-sync-mapping") {
        return Err(format!(
            "拒绝写入云端映射库 {name}：写入会让 edge-sync 判定「已迁移」并跳过上传，云端将永久缺会话"
        ));
    }
    Ok(())
}

/// 只读列出数据根下的云端映射库（供界面显示「已跳过，未写入」）。
pub fn edge_sync_databases() -> Vec<Value> {
    let root = workbuddy_auth::data_root();
    let mut out: Vec<Value> = Vec::new();
    if let Ok(dir) = std::fs::read_dir(&root) {
        for entry in dir.flatten() {
            let path = entry.path();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            if name.starts_with("edge-sync-mapping") && name.ends_with(".db") {
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                out.push(json!({ "name": name, "path": path.to_string_lossy(), "size": size }));
            }
        }
    }
    out.sort_by_key(|v| v["name"].as_str().unwrap_or("").to_string());
    out
}

/// 会话行的归属 uid（未删除的行才计数）。
pub(crate) fn row_owner(conn: &Connection, cid: &str) -> Option<String> {
    conn.query_row(
        "SELECT user_id FROM sessions WHERE id = ?1 AND deleted_at IS NULL",
        [cid],
        |row| row.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
}

fn row_deleted_at(conn: &Connection, cid: &str) -> Option<i64> {
    conn.query_row("SELECT deleted_at FROM sessions WHERE id = ?1", [cid], |row| {
        row.get::<_, Option<i64>>(0)
    })
    .ok()
    .flatten()
}

/// 读整行（列名 + 值），供复制时按目标表列取交集。
pub(crate) fn read_source_row(
    conn: &Connection,
    cid: &str,
) -> Result<Option<Vec<(String, SqlValue)>>, String> {
    let mut stmt = conn
        .prepare("SELECT * FROM sessions WHERE id = ?1")
        .map_err(|e| format!("读取会话行失败: {e}"))?;
    let cols: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let mut rows = stmt.query([cid]).map_err(|e| format!("查询会话行失败: {e}"))?;
    let Some(row) = rows.next().map_err(|e| format!("遍历会话行失败: {e}"))? else {
        return Ok(None);
    };
    let values = cols
        .into_iter()
        .enumerate()
        .map(|(i, col)| {
            let v = row.get::<_, SqlValue>(i).unwrap_or(SqlValue::Null);
            (col, v)
        })
        .collect();
    Ok(Some(values))
}

pub(crate) fn target_columns(conn: &Connection) -> Result<Vec<String>, String> {
    let stmt = conn
        .prepare("SELECT * FROM sessions LIMIT 0")
        .map_err(|e| format!("读取 sessions 列失败: {e}"))?;
    Ok(stmt.column_names().iter().map(|s| s.to_string()).collect())
}

/// 复制行的列值改写规则。
///
/// `space_id`：**不能照抄源值**（2026-11-15 修复）。`spaces` 表按 `user_id` 归属，
/// 同一工作区在每个账号下是不同的 space id；照抄会让副本挂在别人账号的空间上，
/// 客户端空间视图按「本账号 spaces 表」过滤 ⇒ 这些行全部隐身
/// （实测：寰宇 6 个 twin-switch 会话同步过去只显示 1 个，其余 5 个全消失）。
///
/// 但直接置空又会让会话**掉出分组**（2026-11-30 用户反馈：分组不同步，只有内容过来了）。
/// 所以现在改成「先按名字映射到目标账号的空间」—— 见 [`map_space_for_target`]：
/// 目标账号有同名空间就复用，没有就复制一份。映射不到（源本来没分组 / 空间已删）
/// 才置空，交给客户端按 `cwd` 自己补挂。
///
/// `group_id` / `group_title`：**原样保留**。早先置空的理由是「怕副本与源混进同一组」，
/// 但分组只在**单个账号的侧栏**里展示，副本和源本来就不同账号、不会同时出现。
/// 置空反而把用户手工分好的组丢掉（同一条 `2026-11-30` 反馈）。
fn override_value(
    col: &str,
    value: &SqlValue,
    new_cid: &str,
    target_uid: &str,
    now: i64,
    space_id: &SqlValue,
) -> SqlValue {
    match col {
        "id" => SqlValue::Text(new_cid.to_string()),
        "user_id" => SqlValue::Text(target_uid.to_string()),
        // 时间字段**继承源值**（2026-12-03）：同一段对话的副本应显示同一个创建/更新时间，
        // 跨机导入时保留源机的绝对时刻（epoch ms 与时区无关）。源值为 0 / NULL（异常数据）
        // 才回退写入时刻 `now`，避免副本沉到列表最底、还永远被判「最旧」。
        "created_at" | "updated_at" | "last_activity_at" => match value {
            SqlValue::Integer(t) if *t > 0 => SqlValue::Integer(*t),
            _ => SqlValue::Integer(now),
        },
        "deleted_at" => SqlValue::Null,
        "space_id" => space_id.clone(),
        _ => value.clone(),
    }
}

/// 把源账号的空间映射到目标账号：同名复用，没有就复制一份。
///
/// 返回 `Ok(None)` 表示「源会话本来就没有分组」或「源空间已删除」——
/// 那种情况下副本该落在「未分组」，而不是硬造一个空组。
///
/// ⚠️ 只在**同名**时复用。用户可能在两个账号下建了同名但不同用途的空间，但那种情况
/// 无法从数据上区分（`spaces` 里只有 name 和文件夹路径）；按名字合并是可预期的最优解，
/// 也是客户端自己的语义（侧栏按名字显示）。
pub(crate) fn map_space_for_target(
    conn: &Connection,
    src_conn: Option<&Connection>,
    src_space: Option<&str>,
    target_uid: &str,
    now: i64,
) -> Result<Option<String>, String> {
    let Some(sid) = src_space.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    // ⚠️ 跨机导入时源空间在**包库**里（`src_conn`），不在目标库里 —— 用错库查必然 None，
    // 副本就会挂着空 space_id 落进「未分组」，客户端再按 cwd 自动建一个以目录名命名的空间
    // （用户看到的 `2026_11_27_14-56-54` 就是这么来的，2026-11-30 实测）。
    let src_db = src_conn.unwrap_or(conn);
    // ⚠️ 旧会话包 / 精简库里可能没有 `spaces` 表（包只导 `sessions`）。
    // 那种情况不是错误，只是「这份数据没有分组信息」—— 当成未分组，别让导入整单失败。
    if !table_exists(src_db, "spaces") || !table_exists(conn, "spaces") {
        return Ok(None);
    }
    // 源空间行。`deleted_at = -1` 才是活的（这张表的删除标记用 -1 表示未删，与
    // sessions 的 NULL 不同 —— 两套语义都实测确认过）。
    let src = src_db
        .query_row(
            "select name, create_folder_path, sort_order, device_id, pinned
             from spaces where id = ?1 and deleted_at = -1",
            [sid],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()
        .map_err(|e| format!("读取源空间失败：{e}"))?;
    let Some((name, folder, sort, device, pinned)) = src else {
        return Ok(None);
    };
    if name.trim().is_empty() {
        return Ok(None);
    }

    let existing: Option<String> = conn
        .query_row(
            "select id from spaces where user_id = ?1 and name = ?2 and deleted_at = -1 limit 1",
            rusqlite::params![target_uid, name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("查询目标账号同名空间失败：{e}"))?;
    if let Some(id) = existing {
        return Ok(Some(id));
    }

    let new_id = uuid::Uuid::new_v4().to_string();
    conn.execute(
        "insert into spaces (
            id, user_id, device_id, name, create_folder_path, pinned, sort_order,
            status, transport, deleted_at, created_at, updated_at, source_kind
         ) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'active', 'local', -1, ?8, ?8, 'copied')",
        rusqlite::params![new_id, target_uid, device, name, folder, pinned, sort, now],
    )
    .map_err(|e| format!("为目标账号创建同名空间失败：{e}"))?;
    Ok(Some(new_id))
}

/// 把源行按「目标表列 ∩ 源行列」写成新行。
///
/// 目标存在而源没有的列不写，交给库的默认值补齐——写 NULL 会破坏 NOT NULL 约束。
///
/// `cwd_override`：跨设备导入时用户指定的本机工作区路径。Some 就替换 `cwd`
/// （正文目录随之按新路径重算，见 [`workspace_dir_name`]）。
pub(crate) fn insert_copy_row(
    conn: &Connection,
    source: &[(String, SqlValue)],
    new_cid: &str,
    target_uid: &str,
    now: i64,
    cwd_override: Option<&str>,
    space_override: Option<&str>,
) -> Result<(), String> {
    let cols = target_columns(conn)?;
    let space_val = match space_override.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => SqlValue::Text(id.to_string()),
        None => SqlValue::Null,
    };
    let mut names: Vec<String> = Vec::with_capacity(cols.len());
    let mut vals: Vec<SqlValue> = Vec::with_capacity(cols.len());
    for col in &cols {
        let Some((_, value)) = source.iter().find(|(name, _)| name == col) else {
            continue;
        };
        names.push(col.clone());
        let mut v = override_value(col, value, new_cid, target_uid, now, &space_val);
        if col == "cwd" {
            if let Some(cwd) = cwd_override.map(str::trim).filter(|s| !s.is_empty()) {
                v = SqlValue::Text(cwd.to_string());
            }
        }
        vals.push(v);
    }
    if names.is_empty() {
        return Err("sessions 表没有任何可复制的列".to_string());
    }
    let placeholders = names.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
    let sql = format!("INSERT INTO sessions ({}) VALUES ({})", names.join(", "), placeholders);
    let params: Vec<&SqlValue> = vals.iter().collect();
    conn.execute(&sql, rusqlite::params_from_iter(params))
        .map_err(|e| format!("写入会话副本失败: {e}"))?;
    Ok(())
}

/// 软删一行（只置 `deleted_at`），返回受影响行数。
fn soft_delete_row(
    conn: &Connection,
    cid: &str,
    uid: &str,
    ts: i64,
) -> Result<usize, String> {
    conn.execute(
        "UPDATE sessions SET deleted_at = ?1 WHERE id = ?2 AND user_id = ?3 AND deleted_at IS NULL",
        rusqlite::params![ts, cid, uid],
    )
    .map_err(|e| format!("删除会话记录失败: {e}"))
}

// ---------------------------------------------------------------------------
// 备份 / 回收站
// ---------------------------------------------------------------------------

/// 备份会话库（含 `-wal` / `-shm`），返回备份目录。
///
/// 任何一步失败都返回 Err：备份不可信时后续写入必须先停下来。
pub(crate) fn backup_db(tag: &str) -> Result<PathBuf, String> {
    let db = db_path();
    assert_not_edge_sync(&db)?;
    if !db.is_file() {
        return Err(format!("会话库不存在，未做任何改动：{}", db.display()));
    }
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let dir = crate::modules::config::data_subdir(crate::modules::config::DataKind::Backups, &["backup"])
        .join(format!("wb_sessions_{tag}_{stamp}"));
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建备份目录失败: {e}"))?;
    for suffix in ["", "-wal", "-shm"] {
        let src = PathBuf::from(format!("{}{}", db.to_string_lossy(), suffix));
        if !src.is_file() {
            continue;
        }
        let dest = dir.join(format!("workbuddy.db{suffix}"));
        std::fs::copy(&src, &dest).map_err(|e| format!("备份 {suffix} 失败: {e}"))?;
        let a = std::fs::metadata(&src).map(|m| m.len()).unwrap_or(0);
        let b = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        if a != b {
            return Err(format!("备份 {suffix} 校验失败：大小不一致，未做任何改动"));
        }
    }
    Ok(dir)
}

fn trash_dir() -> PathBuf {
    crate::modules::config::data_subdir(crate::modules::config::DataKind::Trash, &["trash", "wb-sessions"])
}

/// 把会话正文挪进本工具回收站（可还原）。源不存在时返回 false。
fn move_body_to_trash(cid: &str) -> Result<bool, String> {
    let Some(src) = workbuddy_source::find_jsonl(cid) else {
        return Ok(false);
    };
    let dir = trash_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建回收站目录失败: {e}"))?;
    let dest = dir.join(format!("{cid}.jsonl"));
    if dest.exists() {
        // 同名残留：加时间戳，绝不覆盖已有回收站内容。
        let stamp = chrono::Local::now().format("%Y%m%d%H%M%S");
        let alt = dir.join(format!("{cid}_{stamp}.jsonl"));
        std::fs::rename(&src, &alt).map_err(|e| format!("移动正文到回收站失败: {e}"))?;
        return Ok(true);
    }
    std::fs::rename(&src, &dest).map_err(|e| format!("移动正文到回收站失败: {e}"))?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// 一、会话记录：列出 / 详情 / 导出 / 删除
// ---------------------------------------------------------------------------

/// 工作空间判定统一走 [`crate::modules::workspace`]（三产品同一套规则）。

fn session_item(s: &workbuddy_source::WbSession) -> Value {
    let (workspace_key, workspace) = workspace_of(&s.cwd);
    json!({
        "id": s.id,
        "title": s.title,
        "cwd": s.cwd,
        // 归属工作空间（键 + 展示名 + 原样路径）。前端只按 `workspaceKey` 分组，
        // 展示一律用 `workspace`，两者都来自后端 ⇒ 不会出现「同一空间两个名字」。
        "workspace": workspace,
        "workspaceKey": workspace_key,
        "workspacePath": s.cwd.replace('\\', "/"),
        "model": s.model,
        "createdAt": s.created_at,
        "updatedAt": s.updated_at,
        "hasBody": s.has_body,
        "bodyBytes": s.body_bytes,
        "dupGroup": s.dup_group,
        "isNewest": s.is_newest,
        "dupNote": s.dup_note,
        // 置顶状态来自客户端侧栏快照（见 `workbuddy_source::pinned_snapshot`）
        "pinned": s.pinned,
    })
}

/// 列出某账号名下未删除的会话（`sessions` 表为准，附正文存在性）。
pub fn list_for_account(uid: &str) -> Value {
    if uid.trim().is_empty() {
        return json!({ "ok": false, "error": "账号缺少 uid", "sessions": [] });
    }
    let all = match workbuddy_source::list_sessions() {
        Ok(v) => v,
        Err(e) => return json!({ "ok": false, "error": e, "sessions": [] }),
    };
    let sessions: Vec<Value> = all
        .iter()
        .filter(|s| s.user_id == uid && !s.deleted)
        .map(session_item)
        .collect();
    json!({
        "ok": true,
        "uid": uid,
        "label": workbuddy_accounts::label_for(uid),
        "count": sessions.len(),
        "sessions": sessions,
    })
}

/// 会话正文搜索（用户提问 + 助手回答）。
///
/// 数据面：正文是 `~/.workbuddy/projects/**.jsonl`（本机 86 个文件 / 1.7 GB）。
/// 三级过滤，顺序不能反：
///   1. **文件级**：整份读成字节，`contains_ci_bytes` 做 SIMD 子串匹配，没命中就整个跳过；
///   2. **行级**：命中的文件也只逐行按字节筛，只有含关键词的那一行才解码成字符串；
///   3. **结构级**：只认 `type=message` 的 user/assistant 行，再复核提取后的正文。
///
/// ⚠️ 两个实测教训（都改过一版）：
/// - 对命中文件直接 `parse_body`（整份 JSON 解析）一次搜索要 **27 s**（有的会话 19 MB）；
/// - 串行扫 1.7 GB，release 构建也要 **5.5 s**。现在按文件并行扫（线程数按 CPU 上限 8），
///   同一份数据约 1 s。debug 构建里 memchr 没有 SIMD，数字会难看很多，别拿 debug 判断性能。
///
/// `uid` 为空 = 全部账号（记录页默认单账号，传当前账号能少扫一半）。
/// 正文搜索（可取消 + 可观测进度）。
///
/// `cancel` / `scanned` 由调用方持有：后台任务每读一个文件都会（a）检查取消、
/// （b）累加已扫字节 —— 命令层据此给前端「已扫 N / 共 M」与「停止」。
pub fn search_messages_with(
    uid: Option<&str>,
    query: &str,
    limit: usize,
    cancel: &AtomicBool,
    scanned: &AtomicUsize,
) -> Value {
    let q = query.trim();
    if q.chars().count() < 2 {
        // 单字搜索在 1.7 GB 上既慢又全是噪音，与 Trae / Qoder 两侧的最小长度一致。
        return json!({ "query": q, "sessions": [], "scanned": 0, "elapsedMs": 0 });
    }
    let started = std::time::Instant::now();
    let all = match workbuddy_source::list_sessions() {
        Ok(v) => v,
        Err(e) => return json!({ "ok": false, "error": e, "query": q, "sessions": [] }),
    };
    let q_lower = q.to_lowercase();
    let limit = limit.clamp(1, 500);
    // 进度/取消由调用方持有，这里只读它。

    // 候选：未删除 + 有正文 + 账号匹配。
    let filters_uid = uid.filter(|u| !u.trim().is_empty());
    let targets: Vec<&workbuddy_source::WbSession> = all
        .iter()
        .filter(|s| !s.deleted && s.has_body)
        .filter(|s| match filters_uid {
            Some(u) => s.user_id == u,
            None => true,
        })
        .collect();

    // 一次遍历建「会话 id → 正文路径」索引（`find_jsonl` 每次都要 walk 一遍 projects/）。
    let index = jsonl_index();

    // 并行扫：按文件切块给线程池，合并后再统一排序（结果与线程调度无关）。
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 8);
    let chunk = targets.len().div_ceil(threads).max(1);
    let mut partial: Vec<(Vec<Value>, usize, usize)> = Vec::new();
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for part in targets.chunks(chunk) {
            let index = &index;
            let q_lower = &q_lower;
            handles.push(scope.spawn(move || {
                scan_files(part, index, q, q_lower, cancel, scanned)
            }));
        }
        for h in handles {
            if let Ok(v) = h.join() {
                partial.push(v);
            }
        }
    });

    let mut files = 0usize;
    let mut lines = 0usize;
    let mut hits: Vec<Value> = Vec::new();
    for (mut h, f, l) in partial {
        files += f;
        lines += l;
        hits.append(&mut h);
    }

    hits.sort_by(|a, b| {
        let ap = a.get("pinned").and_then(Value::as_bool).unwrap_or(false);
        let bp = b.get("pinned").and_then(Value::as_bool).unwrap_or(false);
        let au = a.get("updatedAt").and_then(Value::as_i64).unwrap_or(0);
        let bu = b.get("updatedAt").and_then(Value::as_i64).unwrap_or(0);
        bp.cmp(&ap).then_with(|| bu.cmp(&au))
    });
    let total = hits.len();
    hits.truncate(limit);
    json!({
        "query": q,
        "sessions": hits,
        "matchedSessions": total,
        "truncated": total > limit,
        "scanned": files,
        "scannedLines": lines,
        "scannedBytes": scanned.load(Ordering::Relaxed),
        "cancelled": cancel.load(Ordering::Relaxed),
        "elapsedMs": started.elapsed().as_millis() as u64,
    })
}

/// 旧入口（会话页搜索框）：一次性、不可取消。行为与改造前完全一致。
pub fn search_messages(uid: Option<&str>, query: &str, limit: usize) -> Value {
    let cancel = AtomicBool::new(false);
    let scanned = AtomicUsize::new(0);
    search_messages_with(uid, query, limit, &cancel, &scanned)
}

/// 正文搜索的**数据量预估**（只读 metadata，不读内容）。
///
/// 前端用 `bytes` 估「大约要几秒」（本机实测约 250 MB/s），超过阈值就先问用户一句。
/// 顺带把「有几个会话有正文」带回去 —— 0 个会话时搜索必然空跑，界面可以直接说没有。
pub fn search_estimate(uid: Option<&str>) -> Value {
    let all = match workbuddy_source::list_sessions() {
        Ok(v) => v,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let filters_uid = uid.filter(|u| !u.trim().is_empty());
    let index = jsonl_index();
    let mut sessions = 0usize;
    let mut bytes = 0u64;
    for s in all.iter() {
        if s.deleted || !s.has_body {
            continue;
        }
        if let Some(u) = filters_uid {
            if s.user_id != u {
                continue;
            }
        }
        if let Some(p) = index.get(&s.id) {
            if let Ok(m) = std::fs::metadata(p) {
                sessions += 1;
                bytes += m.len();
            }
        }
    }
    json!({ "ok": true, "sessions": sessions, "bytes": bytes })
}

/// 扫一批会话的正文文件，返回（命中会话, 扫了多少文件, 解析了多少条候选行）。
fn scan_files(
    sessions: &[&workbuddy_source::WbSession],
    index: &std::collections::HashMap<String, std::path::PathBuf>,
    q: &str,
    q_lower: &str,
    cancel: &AtomicBool,
    scanned: &AtomicUsize,
) -> (Vec<Value>, usize, usize) {
    const PER_SESSION: usize = 3;
    let mut out: Vec<Value> = Vec::new();
    let mut files = 0usize;
    let mut lines = 0usize;

    for s in sessions {
        // 取消检查放在**每个文件之前**：一次 read 最大 19 MB，粒度足够细，
        // 用户点「停止」后最多再等一个文件的读取时间。
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Some(path) = index.get(&s.id) else { continue };
        let Ok(bytes) = std::fs::read(path) else { continue };
        scanned.fetch_add(bytes.len(), Ordering::Relaxed);
        files += 1;
        if !crate::modules::search_text::contains_ci_bytes(&bytes, q) {
            continue;
        }
        let mut items: Vec<Value> = Vec::new();
        let mut count = 0usize;
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

        // ⚠️ 按**字节**切行，只把命中的行解码成字符串：整份 `from_utf8_lossy` 会为
        //    1.7 GB 再扫一遍，并给每个 19 MB 文件分配一份副本（实测第二大开销）。
        for line_bytes in bytes.split(|b| *b == b'\n') {
            if !crate::modules::search_text::contains_ci_bytes(line_bytes, q) {
                continue;
            }
            let line = String::from_utf8_lossy(line_bytes);
            let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if v.get("type").and_then(Value::as_str) != Some("message") {
                continue;
            }
            let role = v.get("role").and_then(Value::as_str).unwrap_or("");
            if role != "user" && role != "assistant" {
                continue;
            }
            let content = v.get("content").cloned().unwrap_or(Value::Null);
            let body_text = workbuddy_source::join_content_blocks(&content);
            if body_text.is_empty() {
                continue;
            }
            lines += 1;
            // 用户消息里的注入片段（IDE 打开文件提示、todo 提醒）不属于「用户说的话」，
            // 与详情/导出口径一致：提取一次再匹配，免得搜到一堆系统提示。
            let shown = if role == "user" {
                workbuddy_source::extract_user_text(&body_text)
            } else {
                body_text
            };
            let Some(snippet) = crate::modules::search_text::snippet_of(&shown, q_lower, 40) else {
                continue;
            };
            let fingerprint: String = shown.chars().take(80).collect();
            if !seen.insert(format!("{role}|{fingerprint}")) {
                continue;
            }
            count += 1;
            if items.len() < PER_SESSION {
                items.push(json!({
                    "role": role,
                    "snippet": snippet,
                    "at": v.get("timestamp").and_then(Value::as_i64).unwrap_or(0),
                }));
            }
        }
        if count == 0 {
            continue;
        }
        let (workspace_key, workspace) = crate::modules::workspace::workspace_of(&s.cwd);
        out.push(json!({
            "sessionId": s.id,
            "title": s.title,
            "workspace": workspace,
            "workspaceKey": workspace_key,
            "updatedAt": s.updated_at,
            "pinned": s.pinned,
            "ownerUid": s.user_id,
            "ownerLabel": workbuddy_accounts::label_for(&s.user_id),
            "hits": count,
            "items": items,
        }));
    }
    (out, files, lines)
}

/// `projects/` 下全部 `{会话id}.jsonl` 的索引（一次性目录遍历）。
fn jsonl_index() -> std::collections::HashMap<String, std::path::PathBuf> {
    let mut out = std::collections::HashMap::new();
    let projects = workbuddy_source::data_root().join("projects");
    let Ok(dirs) = std::fs::read_dir(&projects) else {
        return out;
    };
    for entry in dirs.flatten() {
        let p = entry.path();
        if p.is_file() {
            if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    out.insert(stem.to_string(), p);
                }
            }
            continue;
        }
        let Ok(files) = std::fs::read_dir(&p) else { continue };
        for f in files.flatten() {
            let fp = f.path();
            if fp.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                if let Some(stem) = fp.file_stem().and_then(|s| s.to_str()) {
                    out.insert(stem.to_string(), fp);
                }
            }
        }
    }
    out
}


/// 列出本机全部会话按 uid 分组（账号选择器和「未归属」排查用）。
///
/// 每个分组带 `label`：**界面上的账号一律用这个名字，不要再用 uid 前缀**。
/// 名字由 `workbuddy_accounts` 从运行日志 / 账号库 / 账号快照三处合并解析，
/// 解不出来时才退化成 `uid …尾号`。
pub fn list_by_account() -> Value {
    let all = match workbuddy_source::list_sessions() {
        Ok(v) => v,
        Err(e) => return json!({ "ok": false, "error": e, "accounts": [] }),
    };
    let mut order: Vec<String> = Vec::new();
    let mut map: std::collections::BTreeMap<String, Vec<Value>> = std::collections::BTreeMap::new();
    for s in all.iter().filter(|s| !s.deleted) {
        if !map.contains_key(&s.user_id) {
            order.push(s.user_id.clone());
        }
        map.entry(s.user_id.clone())
            .or_default()
            .push(session_item(s));
    }
    let accounts: Vec<Value> = order
        .into_iter()
        .map(|uid| {
            let sessions = map.remove(&uid).unwrap_or_default();
            json!({
                "uid": uid,
                "label": workbuddy_accounts::label_for(&uid),
                "count": sessions.len(),
                "sessions": sessions,
            })
        })
        .collect();
    json!({ "ok": true, "accounts": accounts })
}

/// 会话详情：库里的行信息 + 正文解析出的回合。
pub fn detail(uid: &str, cid: &str) -> Value {
    let all = match workbuddy_source::list_sessions() {
        Ok(v) => v,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let Some(row) = all.iter().find(|s| s.id == cid) else {
        return json!({ "ok": false, "error": format!("会话库里找不到会话 {cid}") });
    };
    if row.user_id != uid {
        return json!({
            "ok": false,
            "error": format!("会话 {cid} 属于账号 {}，与指定账号不一致", row.user_id)
        });
    }
    let body = workbuddy_source::load_body(cid);
    let mut out = json!({
        "ok": true,
        "session": session_item(row),
        "bodyPath": workbuddy_source::find_jsonl(cid).map(|p| p.to_string_lossy().to_string()),
    });
    match body {
        Ok(b) => {
            let turns: Vec<Value> = b
                .turns
                .iter()
                .map(|t| {
                    json!({
                        "userText": t.user_text,
                        "assistantText": t.assistant_text,
                        "createdAt": t.created_at,
                        "updatedAt": t.updated_at,
                        "events": t.events.len(),
                        "toolCalls": t.events.iter().filter(|e| e.kind == "function_call").count(),
                    })
                })
                .collect();
            out["aiTitle"] = json!(b.ai_title);
            out["turnCount"] = json!(turns.len());
            out["turns"] = json!(turns);
        }
        Err(e) => {
            out["bodyError"] = json!(e);
            out["turnCount"] = json!(0);
            out["turns"] = json!([]);
        }
    }
    out
}

/// 文件名净化：去掉 Windows 不允许的字符，空标题回落。
pub fn safe_file_name(title: &str) -> String {
    const BAD: [char; 11] = ['\\', '/', ':', '*', '?', '"', '<', '>', '|', '\n', '\r'];
    let s: String = title.chars().filter(|c| !BAD.contains(c)).collect();
    let s = s.trim().to_string();
    if s.is_empty() {
        return "会话".to_string();
    }
    s.chars().take(60).collect()
}

/// 把会话正文渲染成 Markdown（纯函数，便于单测）。
pub fn render_markdown(
    title: &str,
    session_id: &str,
    turns: &[workbuddy_source::WbTurn],
) -> String {
    let mut out = String::new();
    out.push_str(&format!("# {title}\n\n"));
    out.push_str(&format!("- 会话 id：`{session_id}`\n"));
    out.push_str(&format!("- 回合数：{}\n\n", turns.len()));
    for (i, t) in turns.iter().enumerate() {
        out.push_str(&format!("## 回合 {}\n\n", i + 1));
        out.push_str("### 提问\n\n");
        let ask = if t.user_text.trim().is_empty() {
            "(无正文)"
        } else {
            t.user_text.as_str()
        };
        out.push_str(ask);
        out.push_str("\n\n### 回答\n\n");
        let answer = if t.assistant_text.trim().is_empty() {
            "(无正文)"
        } else {
            t.assistant_text.as_str()
        };
        out.push_str(answer);
        out.push_str("\n\n");
        let tools: Vec<&workbuddy_source::WbEvent> = t
            .events
            .iter()
            .filter(|e| e.kind == "function_call")
            .collect();
        if !tools.is_empty() {
            out.push_str(&format!(
                "<details><summary>过程工具调用 {} 次</summary>\n\n",
                tools.len()
            ));
            for e in tools {
                if e.name.is_empty() {
                    out.push_str("- (未命名)\n");
                } else {
                    out.push_str(&format!("- `{}`\n", e.name));
                }
            }
            out.push_str("\n</details>\n\n");
        }
    }
    out
}

/// 导出单个会话为 Markdown，落到 `store/exports/workbuddy/`。
pub fn export_markdown(uid: &str, cid: &str) -> Result<Value, String> {
    let all = workbuddy_source::list_sessions()?;
    let row = all
        .iter()
        .find(|s| s.id == cid)
        .ok_or_else(|| format!("会话库里找不到会话 {cid}"))?;
    if row.user_id != uid {
        return Err(format!(
            "会话 {cid} 属于账号 {}，与指定账号不一致",
            row.user_id
        ));
    }
    if !row.has_body {
        return Err(format!("会话 {cid} 没有正文文件，无法导出"));
    }
    let body = workbuddy_source::load_body(cid)?;
    let title = body.ai_title.clone().unwrap_or_else(|| row.title.clone());
    let text = render_markdown(&title, cid, &body.turns);
    let dir = crate::modules::config::data_dir(crate::modules::config::DataKind::Exports).join("exports").join("workbuddy");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建导出目录失败: {e}"))?;
    let short: String = cid.chars().take(8).collect();
    let path = dir.join(format!("{}-{short}.md", safe_file_name(&title)));
    std::fs::write(&path, text.as_bytes()).map_err(|e| format!("写入导出文件失败: {e}"))?;
    Ok(json!({
        "ok": true,
        "path": path.to_string_lossy(),
        "bytes": text.len(),
        "turns": body.turns.len(),
        "title": title,
    }))
}

/// 批量删除某账号的会话（软删 + 正文进回收站）。
///
/// 安全链：校验归属 → 结束客户端 → 整份备份 → 事务内软删 → 写后校验 → 移动正文 → 重启。
/// 任何一步失败都返回 Err，且已做的数据库改动会在事务内回滚。
pub fn delete_sessions(uid: &str, ids: &[String]) -> Result<Value, String> {
    if uid.trim().is_empty() {
        return Err("账号缺少 uid，无法删除会话".to_string());
    }
    if ids.is_empty() {
        return Err("没有选择任何会话".to_string());
    }
    let db = db_path();
    assert_not_edge_sync(&db)?;

    // 1) 只读校验：全部会话必须属于该账号且未删除，任一不符就整批拒绝。
    let all = workbuddy_source::list_sessions()?;
    let mut targets: Vec<(String, String)> = Vec::new();
    for cid in ids {
        match all.iter().find(|s| s.id == *cid) {
            None => return Err(format!("会话库里找不到会话 {cid}，未做任何改动")),
            Some(s) if s.user_id != uid => {
                return Err(format!("会话 {cid} 不属于该账号，未做任何改动"))
            }
            Some(s) if s.deleted => return Err(format!("会话 {cid} 已删除，未做任何改动")),
            Some(s) => targets.push((s.id.clone(), s.title.clone())),
        }
    }

    // 2) 结束客户端（写库期间不允许客户端同时写入）。
    let was_running = workbuddy_switch::is_running();
    let killed = if was_running {
        let killed = workbuddy_switch::kill_all();
        workbuddy_switch::wait_until_stopped(15_000);
        killed
    } else {
        Vec::new()
    };

    // 3) 整份备份（一次，覆盖整批）。
    let backup = backup_db("delete")?;

    // 4) 事务内软删。
    let ts = now_ms();
    let relaunch = {
        let conn = open_rw(&db)?;
        if !table_exists(&conn, "sessions") {
            return Err("会话库里没有 sessions 表，未做任何改动".to_string());
        }
        let tx = conn.unchecked_transaction().map_err(|e| format!("开启事务失败: {e}"))?;
        for (cid, _) in &targets {
            let n = soft_delete_row(&conn, cid, uid, ts)?;
            if n != 1 {
                return Err(format!("会话 {cid} 删除未生效（影响 {n} 行），已回滚"));
            }
        }
        tx.commit().map_err(|e| format!("提交删除失败: {e}"))?;
        // 5) 写后校验：每行都必须已是 deleted_at 非空。
        for (cid, _) in &targets {
            if row_deleted_at(&conn, cid).is_none() {
                return Err(format!("会话 {cid} 删除后校验失败，请从备份恢复：{}", backup.display()));
            }
        }
        was_running
    };

    // 6) 正文进回收站（可还原），失败只报告不回滚数据库。
    let mut moved: Vec<Value> = Vec::new();
    let mut move_errors: Vec<String> = Vec::new();
    for (cid, title) in &targets {
        match move_body_to_trash(cid) {
            Ok(flag) => moved.push(json!({ "id": cid, "title": title, "bodyMoved": flag })),
            Err(e) => move_errors.push(format!("{cid}: {e}")),
        }
    }

    // 7) 原来在跑就重启。
    let relaunched = if relaunch {
        workbuddy_switch::launch().is_ok()
    } else {
        false
    };

    Ok(json!({
        "ok": true,
        "uid": uid,
        "deleted": moved,
        "count": moved.len(),
        "deletedAt": ts,
        "backup": backup.to_string_lossy(),
        "killed": killed,
        "relaunched": relaunched,
        "trashDir": trash_dir().to_string_lossy(),
        "moveErrors": move_errors,
    }))
}

// ---------------------------------------------------------------------------
// 二、会话复制
// ---------------------------------------------------------------------------

/// 目标正文路径：沿用源正文所在的工作区子目录。
///
/// 客户端按会话行的 `cwd` 推导工作区目录名，而 `cwd` 在复制时原样保留，
/// 所以目录名必须保持一致，否则客户端找不到正文。
pub(crate) fn target_body_path(source_path: &Path, new_cid: &str) -> PathBuf {
    target_body_path_from(source_path, new_cid, &workbuddy_auth::projects_dir())
}

/// 同 [`target_body_path`]，但源正文的「根」可以指定。
///
/// 为什么需要：会话包导入时，正文来自**解压出来的 `chats/<工作区>/` 目录**，
/// 不是本机的 `projects/<工作区>/`。如果仍拿 `projects` 去 `strip_prefix`，
/// 相对路径算不出来 ⇒ 正文全落到 `projects/` 根下，工作区归类丢失。
///
/// 包内目录结构与 `projects/` 保持同形（`chats/<工作区>/<cid>.jsonl`），
/// 所以只要把这里的根换成 `chats/`，其余逻辑原样可用。
pub(crate) fn target_body_path_from(
    source_path: &Path,
    new_cid: &str,
    src_root: &Path,
) -> PathBuf {
    let file_name = format!("{new_cid}.jsonl");
    let projects = workbuddy_auth::projects_dir();
    let relative = source_path
        .parent()
        .and_then(|p| p.strip_prefix(src_root).ok())
        .filter(|r| !r.as_os_str().is_empty());
    match relative {
        Some(r) => projects.join(r).join(file_name),
        None => projects.join(file_name),
    }
}

/// 客户端「工作区 → `projects/` 子目录名」的算法，**逐字复刻**客户端实现。
///
/// 出处：客户端 5.12.1 `resources/app.asar` 里的
/// `normalizeWorkspacePathBase` + `compressWorkspacePathName`：
///
/// ```js
/// p.replace(/[/\\:]/g, '-').replace(/^-+/, '').replace(/-+$/, '').replace(/-+/g, '-')
/// // 超过 255 字节：truncateToByteLimitOnCodePoint(t, 180) + '-' + djb2Base36(t)
/// ```
///
/// ⚠️ 空格与大小写都**保留**（`D:/Program Files/DnnBIM/eicad` → `d-Program Files-DnnBIM-eicad`
/// 之外那条 `d-Program Files-…` 本机实测就是带空格的）。跨设备导入改了 `cwd` 之后，
/// 正文目录必须按新路径用这套算法重算，否则客户端按 cwd 推导目录会找不到正文。
pub fn workspace_dir_name(cwd: &str) -> String {
    let mut dashed = String::with_capacity(cwd.len());
    for ch in cwd.chars() {
        dashed.push(if ch == '/' || ch == '\\' || ch == ':' { '-' } else { ch });
    }
    let body = dashed.trim_start_matches('-').trim_end_matches('-');
    let mut out = String::with_capacity(body.len());
    let mut prev_dash = false;
    for ch in body.chars() {
        if ch == '-' {
            if prev_dash {
                continue;
            }
            prev_dash = true;
        } else {
            prev_dash = false;
        }
        out.push(ch);
    }
    if out.is_empty() {
        return "workspace".to_string();
    }
    if out.len() <= 255 {
        return out;
    }
    format!("{}-{}", truncate_utf8(&out, 180), djb2_base36(&out))
}

/// 按 UTF-8 字节上限截断，且不切在字符中间（对应客户端 `truncateToByteLimitOnCodePoint`）。
fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    let mut n = 0;
    let mut out = String::new();
    for ch in s.chars() {
        let len = ch.len_utf8();
        if n + len > max_bytes {
            break;
        }
        n += len;
        out.push(ch);
    }
    out
}

/// 客户端同名函数：`n = 5381; n = (n*33 ^ byte) | 0`，再取无符号 36 进制。
fn djb2_base36(s: &str) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut n: i32 = 5381;
    for b in s.as_bytes() {
        n = n.wrapping_mul(33) ^ (*b as i32);
    }
    let mut v = n as u32;
    if v == 0 {
        return "0".to_string();
    }
    let mut buf = Vec::new();
    while v > 0 {
        buf.push(DIGITS[(v % 36) as usize]);
        v /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_else(|_| "0".to_string())
}

/// 正文里的会话 id 替换（纯函数）。
///
/// 只替换与源 id 完全相同的字符串。UUID 是 36 位带连字符，正文中出现同形串的概率
/// 为零；但为可测起见单独抽出，单测守住「不替换无关文本」。
pub fn replace_session_id(text: &str, cid: &str, new_cid: &str) -> String {
    text.replace(cid, new_cid)
}

/// 复制预检（只读）：归属、正文、客户端占用、是否已关联。
pub fn copy_preview(source_uid: &str, target_uid: &str, ids: &[String]) -> Value {
    if source_uid.trim().is_empty() || target_uid.trim().is_empty() {
        return json!({ "ok": false, "error": "源账号或目标账号缺少 uid" });
    }
    if source_uid == target_uid {
        return json!({ "ok": false, "error": "源账号与目标账号相同，无需复制" });
    }
    let all = match workbuddy_source::list_sessions() {
        Ok(v) => v,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let store = load_links().unwrap_or_default();
    let app_running = workbuddy_switch::is_running();
    let current_uid = workbuddy_auth::current_uid();
    let blocked = app_running && current_uid.as_deref() == Some(target_uid);

    let mut items: Vec<Value> = Vec::new();
    for cid in ids {
        let Some(row) = all.iter().find(|s| s.id == *cid) else {
            items.push(json!({ "id": cid, "available": false, "reason": "会话库里找不到该会话" }));
            continue;
        };
        if row.user_id != source_uid {
            items.push(json!({ "id": cid, "available": false, "reason": "该会话不属于源账号" }));
            continue;
        }
        if row.deleted {
            items.push(json!({ "id": cid, "available": false, "reason": "该会话已删除" }));
            continue;
        }
        if !row.has_body {
            items.push(json!({ "id": cid, "available": false, "reason": "该会话没有正文文件，无法复制" }));
            continue;
        }
        let linked = find_group_for(&store, source_uid, cid)
            .and_then(|g| member_for(g, target_uid))
            .map(|m| m.session_id.clone());
        items.push(json!({
            "id": cid,
            "title": row.title,
            "available": true,
            "hasBody": row.has_body,
            "bodyBytes": row.body_bytes,
            "alreadyLinked": linked.is_some(),
            "targetSessionId": linked,
        }));
    }
    json!({
        "ok": true,
        "sourceUid": source_uid,
        "targetUid": target_uid,
        "appRunning": app_running,
        "targetIsCurrent": current_uid.as_deref() == Some(target_uid),
        "blocked": blocked,
        "reason": if blocked { Some(TARGET_IN_USE) } else { None },
        "items": items,
    })
}

/// 把勾选的会话从源账号复制到目标账号（源账号数据一行不改）。
///
/// 流程：只读校验 → 占用门禁 → 整份备份 → 逐个（新 UUID → 写正文 → INSERT 行 → 校验）
/// → 登记关联 → 失败回滚本次写入。云端映射库始终不写。
/// 复制计划里的一项：源会话 id / 标题 / 磁盘上的正文路径。
pub struct CopyItem {
    pub cid: String,
    pub title: String,
    pub src_path: PathBuf,
}

/// 把一批「源账号 → 目标账号」的会话副本写进库，并登记关联组。
///
/// ⚠️ **手动复制（[`copy_sessions`]）与一键互通（[`link_all`]）共用这一条路径**：
/// 副本落盘、库行插入、归属校验、关联登记只要分叉，迟早出现「手动复制是对的、
/// 一键互通写出了半截」这种说不清的事故。
///
/// `done_rows` / `done_files` 是**回滚账本**，由调用方持有并跨批次累加 ——
/// 批量（多对账号）中途失败时能一次性撤掉本次全部写入。
fn write_copies(
    conn: &Connection,
    store: &mut LinkStore,
    source_uid: &str,
    target_uid: &str,
    plan: &[CopyItem],
    now: i64,
    alive: &std::collections::HashSet<(String, String)>,
    done_rows: &mut Vec<String>,
    done_files: &mut Vec<PathBuf>,
    // 源正文的根目录。`None` = 本机 `projects/`（手动复制 / 一键互通）；
    // `Some(chats)` = 会话包解压出来的 `chats/`（跨机导入）。
    body_root: Option<&Path>,
    // 源行所在库。`None` = 目标库本身（本机复制：源与副本同库）。
    // `Some(pack)` = 包里的 `pack.db`（跨机导入：包内会话 id 在本机库里**必然不存在**，
    // 从目标库读源行会得到「在库里没有对应行」—— 曾经就是这里把整次导入打回去了）。
    src_conn: Option<&Connection>,
    // 跨设备路径重映射：包内 `cwd`（源机器路径）→ 本机路径。
    // 命中就同时改「会话行的 cwd」和「正文所在的工作区子目录」——
    // 两者必须一起改：客户端是按 cwd 推导正文目录的，只改一个必然找不到正文。
    cwd_map: Option<&std::collections::HashMap<String, String>>,
) -> Result<(Vec<Value>, Vec<Value>), String> {
    let mut copied: Vec<Value> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    for item in plan {
        let cid = &item.cid;
        let row_conn = src_conn.unwrap_or(conn);
        let src_row = read_source_row(row_conn, cid)?.ok_or_else(|| {
            if src_conn.is_some() {
                // 包库与清单不一致：包缺行 / 解包不完整，必须明说是包的问题，
                // 不能复用「库里没有对应行」—— 那句话会让人以为本机会话被人删了。
                format!("会话包内缺少会话 {cid} 的记录（pack.db 不完整，包可能已损坏）")
            } else {
                format!("会话 {cid} 在库里没有对应行")
            }
        })?;
        // 已建立过关联、且那份副本**还在** → 跳过，不制造第二个副本。
        //
        // ⚠️⚠️ 判据是「成员记录 + 会话存活」，不是只看成员记录：
        //    只按记录判的话，副本被客户端清掉之后关联组里永远留着一条死成员，
        //    于是这一组**再也不会被补回来** —— 用户看到的就是「会话关联经常断开」。
        //    反过来，会话行还在、只是被软删（用户自己在客户端删的），仍然算「有成员」，
        //    不复活（否则「删除等于没删」，与自动导入的墓碑是同一个教训）。
        if let Some(existing) = find_group_for(store, source_uid, cid)
            .and_then(|g| member_for(g, target_uid))
            .map(|m| m.session_id.clone())
        {
            if alive.contains(&(target_uid.to_string(), existing.clone())) {
                skipped.push(json!({
                    "id": cid, "title": item.title, "reason": "目标账号已有副本",
                    "targetSessionId": existing,
                }));
                continue;
            }
        }
        let new_cid = uuid::Uuid::new_v4().to_string();
        // 源 cwd（包里的行才有意义）：命中映射就换成用户指定的本机路径。
        let src_cwd = src_row
            .iter()
            .find(|(col, _)| col == "cwd")
            .and_then(|(_, v)| match v {
                SqlValue::Text(t) => Some(t.clone()),
                _ => None,
            });
        let new_cwd = cwd_map
            .and_then(|m| src_cwd.as_ref().and_then(|c| m.get(c)).cloned())
            .map(|s| s.trim().replace('\\', "/"))
            .filter(|s| !s.is_empty());
        let dest = match (&new_cwd, body_root) {
            // 改了工作区：正文必须落到「新 cwd 推导出的目录」，否则客户端找不到。
            (Some(cwd), Some(_)) => workbuddy_auth::projects_dir()
                .join(workspace_dir_name(cwd))
                .join(format!("{new_cid}.jsonl")),
            (_, Some(root)) => target_body_path_from(&item.src_path, &new_cid, root),
            (_, None) => target_body_path(&item.src_path, &new_cid),
        };
        if dest.exists() {
            return Err(format!("目标正文已存在同名文件，已停止复制：{}", dest.display()));
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("目标工作区目录创建失败: {e}"))?;
        }
        let text =
            std::fs::read_to_string(&item.src_path).map_err(|e| format!("读取源正文失败: {e}"))?;
        let text = replace_session_id(&text, cid, &new_cid);
        std::fs::write(&dest, text.as_bytes())
            .map_err(|e| format!("写入副本正文失败: {e}"))?;
        done_files.push(dest.clone());
        // 分组同步（2026-11-30）：算目标账号该挂哪个空间 —— 同名复用 / 没有就建。
        let src_space = src_row
            .iter()
            .find(|(c, _)| c == "space_id")
            .and_then(|(_, v)| match v {
                SqlValue::Text(t) if !t.trim().is_empty() => Some(t.clone()),
                _ => None,
            });
        let space_id = map_space_for_target(
            conn,
            src_conn,
            src_space.as_deref(),
            target_uid,
            now,
        )?;
        insert_copy_row(
            conn,
            &src_row,
            &new_cid,
            target_uid,
            now,
            new_cwd.as_deref(),
            space_id.as_deref(),
        )?;
        done_rows.push(new_cid.clone());
        // 写后校验：新行必须存在、归属目标账号、未删除；改过 cwd 的连 cwd 一起核。
        match row_owner(conn, &new_cid) {
            Some(owner) if owner == target_uid => {}
            Some(owner) => {
                return Err(format!("副本归属校验失败：期望 {target_uid}，实际 {owner}"))
            }
            None => return Err("副本写入后不可见，未按成功处理".to_string()),
        }
        if let Some(cwd) = &new_cwd {
            let written: Option<String> = conn
                .query_row("SELECT cwd FROM sessions WHERE id = ?1", [new_cid.as_str()], |r| {
                    r.get::<_, Option<String>>(0)
                })
                .ok()
                .flatten();
            if written.as_deref() != Some(cwd.as_str()) {
                return Err(format!(
                    "工作区路径没写进去：期望 {cwd}，实际 {}",
                    written.unwrap_or_else(|| "空".to_string())
                ));
            }
        }
        let group_id = upsert_group(store, source_uid, cid, target_uid, &new_cid, now);
        copied.push(json!({
            "sourceId": cid,
            "targetId": new_cid,
            "title": item.title,
            "bodyPath": dest.to_string_lossy(),
            "cwd": new_cwd,
            "groupId": group_id,
        }));
    }
    Ok((copied, skipped))
}

// ---------------------------------------------------------------------------
// 三·三、已关联副本的内容同步（纯追加，零覆盖）
// ---------------------------------------------------------------------------

/// 比对时替代「本副本自己的会话 id」的标记 —— 与内容摘要用的是同一套归一化思路。
const SELF_ID_MARK: &str = "__wb_copy_self_id__";

/// 一份正文相对另一份的关系。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyRelation {
    /// 逐行相同（归一化后）。
    Identical,
    /// 目标正文是源正文的**有序前缀** —— 纯追加，可以安全覆盖成源那份。
    Prefix,
    /// 有分歧（目标有源没有的内容，或中途不同）—— 一律不动。
    Diverge,
}

/// 逐行比对两份正文（把各自的会话 id 归一化后再比），**流式读，不整份进内存**。
fn body_relation(
    src: &Path,
    src_id: &str,
    tgt: &Path,
    tgt_id: &str,
) -> Result<BodyRelation, String> {
    use std::io::{BufRead, BufReader};
    let sf = std::fs::File::open(src).map_err(|e| format!("读源正文失败：{e}"))?;
    let tf = std::fs::File::open(tgt).map_err(|e| format!("读目标正文失败：{e}"))?;
    // 1 MB 缓冲：大文件逐行读时少几倍系统调用。
    let mut s_lines = BufReader::with_capacity(1 << 20, sf).lines();
    let mut t_lines = BufReader::with_capacity(1 << 20, tf).lines();
    loop {
        let s = s_lines.next();
        let t = t_lines.next();
        match (s, t) {
            // 两边同时到底 → 完全一致。
            (None, None) => return Ok(BodyRelation::Identical),
            // 目标还没到底、源先没了 → 目标更长（有多余内容），不能覆盖。
            (None, Some(_)) => return Ok(BodyRelation::Diverge),
            // 目标到底了、源还有 → 目标是被源包含的前缀。
            (Some(_), None) => return Ok(BodyRelation::Prefix),
            (Some(s), Some(t)) => {
                let s = s.map_err(|e| format!("读源正文失败：{e}"))?;
                let t = t.map_err(|e| format!("读目标正文失败：{e}"))?;
                // 绝大多数行不含会话 id：走免分配的字节比较快路径。
                let s_hit = s.contains(src_id);
                let t_hit = t.contains(tgt_id);
                let same = if !s_hit && !t_hit {
                    s == t
                } else {
                    s.replace(src_id, SELF_ID_MARK) == t.replace(tgt_id, SELF_ID_MARK)
                };
                if !same {
                    return Ok(BodyRelation::Diverge);
                }
            }
        }
    }
}

/// 把源正文按「脚本 id 换成目标 id」写到目标位置（先写临时文件再原子替换）。
fn overwrite_body_from(src: &Path, src_id: &str, tgt: &Path, tgt_id: &str) -> Result<u64, String> {
    use std::io::{BufRead, BufReader, BufWriter, Write};
    let tmp = tgt.with_extension("jsonl.wbtmp");
    let mut out =
        BufWriter::new(std::fs::File::create(&tmp).map_err(|e| format!("创建临时正文失败：{e}"))?);
    let mut lines = 0u64;
    for line in BufReader::new(
        std::fs::File::open(src).map_err(|e| format!("读源正文失败：{e}"))?,
    )
    .lines()
    {
        let line = line.map_err(|e| format!("读源正文失败：{e}"))?;
        out.write_all(line.replace(src_id, tgt_id).as_bytes())
            .map_err(|e| format!("写入临时正文失败：{e}"))?;
        out.write_all(b"\n")
            .map_err(|e| format!("写入临时正文失败：{e}"))?;
        lines += 1;
    }
    out.flush().map_err(|e| format!("写入临时正文失败：{e}"))?;
    drop(out);
    std::fs::rename(&tmp, tgt).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("替换目标正文失败：{e}")
    })?;
    Ok(lines)
}

/// 把源行的可变字段刷到目标副本行上（**不动 id / user_id / deleted_at**）。
///
/// 时间字段口径与 [`override_value`] / `unify` 一致：**继承源值**而不是写成本机
/// 同步时刻。`last_activity_at`（客户端按它排「最后活动」）必须一起刷 ——
/// 早先只写了 `updated_at`，副本的最后活动时间一直停在旧值，跨账号排序/筛选会漂。
fn update_copy_row(
    conn: &Connection,
    source: &[(String, SqlValue)],
    target_cid: &str,
    target_uid: &str,
    now: i64,
) -> Result<(), String> {
    let src_time = |col: &str| -> Option<i64> {
        source.iter().find(|(name, _)| name == col).and_then(|(_, v)| match v {
            SqlValue::Integer(t) if *t > 0 => Some(*t),
            _ => None,
        })
    };
    let updated_at = src_time("updated_at").unwrap_or(now);
    let last_activity_at = src_time("last_activity_at").unwrap_or(updated_at);
    let has_last_activity = target_columns(conn)
        .map(|cols| cols.iter().any(|c| c == "last_activity_at"))
        .unwrap_or(false);

    // 只刷「内容相关」的字段：标题跟着内容走，时间跟源副本走。
    // ⚠️ 不刷 cwd —— 目标副本的正文就放在它自己的工作区目录里，改 cwd 会让它找不到正文。
    let mut sets: Vec<String> = vec!["updated_at = ?1".to_string()];
    let mut vals: Vec<SqlValue> = vec![SqlValue::Integer(updated_at)];
    if has_last_activity {
        sets.push(format!("last_activity_at = ?{}", vals.len() + 1));
        vals.push(SqlValue::Integer(last_activity_at));
    }
    for col in ["title", "custom_title", "model"] {
        if let Some((_, v)) = source.iter().find(|(name, _)| name == col) {
            sets.push(format!("{col} = ?{}", vals.len() + 1));
            vals.push(v.clone());
        }
    }
    let id_at = vals.len() + 1;
    let uid_at = vals.len() + 2;
    vals.push(SqlValue::Text(target_cid.to_string()));
    vals.push(SqlValue::Text(target_uid.to_string()));
    let sql = format!(
        "UPDATE sessions SET {} WHERE id = ?{id_at} AND user_id = ?{uid_at}",
        sets.join(", ")
    );
    let params: Vec<&SqlValue> = vals.iter().collect();
    conn.execute(&sql, rusqlite::params_from_iter(params))
        .map_err(|e| format!("更新副本行失败：{e}"))?;
    Ok(())
}

/// 对**已经关联**的副本做内容同步：只在「目标正文是源正文前缀」时整份改写。
///
/// 返回 `(已同步, 跳过)`；跳过项都带 `reason`，界面照实显示「为什么没动」——
/// 分歧、正文缺失、读失败都不许静默咽掉。
#[allow(clippy::type_complexity)]
/// 一对「已关联副本」的内容同步任务。
///
/// 比原来的四元组多了 `src_uid` / `group_key`：分歧时要能告诉界面
/// **这是哪个关联组**，用户才能在弹窗里选「以哪边为准」（走 `session_groups::unify`）。
struct RefreshPair {
    src_cid: String,
    src_title: String,
    src_path: PathBuf,
    tgt_cid: String,
    src_uid: String,
    group_key: String,
}

fn refresh_linked_copies(
    conn: &Connection,
    pairs: &[RefreshPair],
    target_uid: &str,
    now: i64,
    backup_dir: &Path,
    done: &mut Vec<(PathBuf, PathBuf)>,
    progress: Option<&(dyn Fn(usize, usize) + Sync)>,
) -> (Vec<Value>, Vec<Value>, Vec<Value>, usize) {
    let mut refreshed: Vec<Value> = Vec::new();
    // ⚠️ `skipped` 只放**真问题**（分歧 / 正文缺失 / 读失败）。
    // 「两边已经一致」以前也塞在这里，被界面一律读成「未同步（有分歧或缺正文）」——
    // 用户看到「明明没有分歧」正是这个原因（2026-11-02 反馈）。现在单独计数。
    let mut skipped: Vec<Value> = Vec::new();
    let mut diverged: Vec<Value> = Vec::new();
    let mut same = 0usize;
    if pairs.is_empty() {
        return (refreshed, skipped, diverged, same);
    }
    // 读盘比对是切号最重的一环（几份上百 MB 的正文），并行算完再顺序写：
    // 写阶段（备份 / 覆盖 / 改库行）保持单线程，顺序确定、失败回滚语义不变。
    let total = pairs.len();
    let compared_done = std::sync::atomic::AtomicUsize::new(0);
    let checks: Vec<Result<(PathBuf, BodyRelation), (PathBuf, String)>> =
        workbuddy_source::parallel_map(pairs, |p| {
            let tgt_path = target_body_path(&p.src_path, &p.tgt_cid);
            let res = if !tgt_path.is_file() {
                Err((
                    tgt_path.clone(),
                    "目标副本正文不在磁盘上，未做内容同步".to_string(),
                ))
            } else {
                match body_relation(&p.src_path, &p.src_cid, &tgt_path, &p.tgt_cid) {
                    Ok(rel) => Ok((tgt_path.clone(), rel)),
                    Err(e) => Err((tgt_path.clone(), e)),
                }
            };
            if let Some(cb) = progress {
                let n = compared_done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                cb(n, total);
            }
            res
        });
    for (idx, p) in pairs.iter().enumerate() {
        let (src_cid, src_title, src_path, tgt_cid) = (&p.src_cid, &p.src_title, &p.src_path, &p.tgt_cid);
        let (tgt_path, relation) = match &checks[idx] {
            Ok((path, rel)) => (path.clone(), *rel),
            Err((_, e)) => {
                skipped.push(json!({
                    "id": src_cid, "title": src_title, "targetSessionId": tgt_cid, "reason": e,
                }));
                continue;
            }
        };
        match relation {
            BodyRelation::Identical => {
                // 已经一致 = 本来就是我们想要的状态，不是「跳过」，更不是问题。
                same += 1;
            }
            BodyRelation::Diverge => {
                // 两边都往前走了 —— 不能替用户决定谁对。
                // 记下关联组 key，界面据此弹窗让用户选「以哪边为准」（走 session_groups::unify）。
                diverged.push(json!({
                    "id": src_cid,
                    "title": src_title,
                    "targetSessionId": tgt_cid,
                    "sourceUid": p.src_uid,
                    "groupKey": p.group_key,
                    "reason": "两边都有新内容（分歧），未自动覆盖",
                }));
            }
            BodyRelation::Prefix => {
                // 覆盖前先留一份旧正文，回滚时按 (目标, 备份) 还原。
                let backup = backup_dir.join(format!("{tgt_cid}.jsonl"));
                if let Err(e) = std::fs::create_dir_all(backup_dir)
                    .and_then(|_| std::fs::copy(&tgt_path, &backup))
                {
                    skipped.push(json!({
                        "id": src_cid, "title": src_title, "targetSessionId": tgt_cid,
                        "reason": format!("备份目标正文失败，未做同步：{e}"),
                    }));
                    continue;
                }
                match overwrite_body_from(src_path, src_cid, &tgt_path, tgt_cid) {
                    Ok(lines) => {
                        done.push((tgt_path.clone(), backup.clone()));
                        let src_row = read_source_row(conn, src_cid).ok().flatten();
                        if let Some(row) = src_row {
                            if let Err(e) =
                                update_copy_row(conn, &row, tgt_cid, target_uid, now)
                            {
                                skipped.push(json!({
                                    "id": src_cid, "title": src_title, "targetSessionId": tgt_cid,
                                    "reason": e,
                                }));
                                continue;
                            }
                        }
                        refreshed.push(json!({
                            "id": src_cid,
                            "targetSessionId": tgt_cid,
                            "title": src_title,
                            "lines": lines,
                            "backup": backup.to_string_lossy(),
                        }));
                    }
                    Err(e) => skipped.push(json!({
                        "id": src_cid, "title": src_title, "targetSessionId": tgt_cid, "reason": e,
                    })),
                }
            }
        }
    }
    (refreshed, skipped, diverged, same)
}

pub fn copy_sessions(source_uid: &str, target_uid: &str, ids: &[String]) -> Result<Value, String> {
    if source_uid.trim().is_empty() || target_uid.trim().is_empty() {
        return Err("源账号或目标账号缺少 uid，无法复制会话".to_string());
    }
    if source_uid == target_uid {
        return Err("源账号与目标账号相同，无需复制会话".to_string());
    }
    if ids.is_empty() {
        return Err("没有选择任何会话".to_string());
    }
    let db = db_path();
    assert_not_edge_sync(&db)?;

    // 1) 只读校验（用快照，避免与运行中的客户端争 WAL）。
    let all = workbuddy_source::list_sessions()?;
    let snap = workbuddy_source::snapshot_db()?;
    let snap_conn = open_ro(&snap).ok_or_else(|| "会话快照无法打开".to_string())?;
    if !table_exists(&snap_conn, "sessions") {
        return Err("会话库里没有 sessions 表".to_string());
    }
    let mut plan: Vec<CopyItem> = Vec::new();
    for cid in ids {
        let row = all
            .iter()
            .find(|s| s.id == *cid)
            .ok_or_else(|| format!("会话库里找不到会话 {cid}，未做任何改动"))?;
        if row.user_id != source_uid {
            return Err(format!("会话 {cid} 不属于源账号，未做任何改动"));
        }
        if row.deleted {
            return Err(format!("会话 {cid} 已删除，未做任何改动"));
        }
        let path = workbuddy_source::find_jsonl(cid)
            .ok_or_else(|| format!("会话 {cid} 没有正文文件，未做任何改动"))?;
        let src_row = read_source_row(&snap_conn, cid)?
            .ok_or_else(|| format!("会话 {cid} 在库里没有对应行，未做任何改动"))?;
        if src_row
            .iter()
            .find(|(c, _)| c == "user_id")
            .and_then(|(_, v)| match v {
                SqlValue::Text(t) => Some(t.clone()),
                _ => None,
            })
            .as_deref()
            != Some(source_uid)
        {
            return Err(format!("会话 {cid} 的归属与源账号不一致，未做任何改动"));
        }
        plan.push(CopyItem {
            cid: cid.clone(),
            title: row.title.clone(),
            src_path: path,
        });
        let _ = src_row; // 写入时从真实库重读，避免快照与实时库不一致
    }
    drop(snap_conn);

    // 2) 占用门禁：目标账号正被客户端使用时禁止写。
    if workbuddy_switch::is_running() && workbuddy_auth::current_uid().as_deref() == Some(target_uid)
    {
        return Err(TARGET_IN_USE.to_string());
    }

    // 3) 整份备份（一次覆盖整批）。
    let backup = backup_db("copy")?;

    // 4) 逐个复制；任何失败都回滚本次写入。
    let now = now_ms();
    let conn = open_rw(&db)?;
    let mut done_rows: Vec<String> = Vec::new();
    let mut done_files: Vec<PathBuf> = Vec::new();
    // 手动复制沿用老语义：只要目标账号那一行还在（哪怕是软删），就当作「已有副本」跳过。
    // 与 `link_all` 的「死成员允许重建」不同步是故意的 —— 手动点“复制”不该悄悄复活
    // 用户自己删掉的会话。
    let alive_keys: std::collections::HashSet<(String, String)> = all
        .iter()
        .map(|s| (s.user_id.clone(), s.id.clone()))
        .collect();
    let result = (|| -> Result<(Vec<Value>, Vec<Value>), String> {
        let mut store = load_links().unwrap_or_default();
        let out = write_copies(
            &conn,
            &mut store,
            source_uid,
            target_uid,
            &plan,
            now,
            &alive_keys,
            &mut done_rows,
            &mut done_files,
            None, // 本机复制：正文根就是 projects/
            None, // 源行就在本机目标库里
            None, // 本机复制不改工作区路径
        )?;
        save_links(&store)?;
        Ok(out)
    })();

    let (copied, skipped) = match result {
        Ok(v) => v,
        Err(e) => {
            // 回滚：只撤销本次写入（删新行 + 删新正文），备份保留供人工恢复。
            let mut rolled: Vec<String> = Vec::new();
            for cid in &done_rows {
                let _ = conn.execute("DELETE FROM sessions WHERE id = ?1", [cid]);
                rolled.push(cid.clone());
            }
            for f in &done_files {
                let _ = std::fs::remove_file(f);
            }
            return Err(format!(
                "{e}（已回滚本次复制的 {} 条新记录，备份保留在 {}）",
                rolled.len(),
                backup.display()
            ));
        }
    };

    Ok(json!({
        "ok": true,
        "sourceUid": source_uid,
        "targetUid": target_uid,
        "copied": copied,
        "skipped": skipped,
        "count": copied.len(),
        "backup": backup.to_string_lossy(),
        "edgeSyncSkipped": edge_sync_databases(),
        "note": "云端映射库未做任何写入（写入会导致 edge-sync 跳过上传、云端缺会话）",
    }))
}

/// 会话包导入：把包里的一批会话写进**目标账号**。
///
/// 与 [`copy_sessions`] 的差别只有一个：源不是本机某个账号，而是**包**——
/// 所以归属校验（`row.user_id != source_uid`）这里不适用，改成「包里读出来的就是源」。
/// 写入仍然走同一套 [`write_copies`]：新 UUID、新行、正文 cid 替换、失败整体回滚。
///
/// `body_root`：包内正文的根（`chats/`）。传进 `write_copies` 用来算工作区子目录 ——
/// 不传就会把正文全丢到 `projects/` 根下，工作区归类丢失。
///
/// `pack_db`：包内的 `pack.db`。源行必须**从这里读**：包里的会话 id 是另一台机器的，
/// 在本机库里查不到（早期版本从目标库读，导入必然以「在库里没有对应行」失败）。
///
/// `cwd_map`：跨设备路径重映射（源 cwd → 本机 cwd）。命中时行里的 `cwd` 与正文目录同时改。
pub fn import_from_pack(
    plan: &[CopyItem],
    pack_db: &Path,
    body_root: &Path,
    source_uid: &str,
    target_uid: &str,
    cwd_map: Option<&std::collections::HashMap<String, String>>,
    on_log: Option<&dyn Fn(&str)>,
) -> Result<Value, String> {
    let log = |m: &str| {
        if let Some(f) = on_log {
            f(m);
        }
    };
    if plan.is_empty() {
        return Err("没有要导入的会话".to_string());
    }
    if target_uid.trim().is_empty() {
        return Err("缺少目标账号 uid".to_string());
    }
    let db = db_path();
    assert_not_edge_sync(&db)?;

    // 目标账号正被客户端使用时禁止写（运行中的实例看不到写入，继续对话会让会话分叉）。
    if workbuddy_switch::is_running() && workbuddy_auth::current_uid().as_deref() == Some(target_uid) {
        return Err(TARGET_IN_USE.to_string());
    }

    log(&format!("目标账号 {}，准备写入 {} 个会话", target_uid, plan.len()));
    let backup = backup_db("pack-import")?;
    log(&format!("已备份会话库：{}", backup.display()));

    let now = now_ms();
    let conn = open_rw(&db)?;
    // 只读打开包库：源行从这里读（包内会话 id 在本机库里不存在）。
    let pack_conn = Connection::open_with_flags(
        pack_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("打开包数据库失败（{}）: {e}", pack_db.display()))?;
    let mut done_rows: Vec<String> = Vec::new();
    let mut done_files: Vec<PathBuf> = Vec::new();
    // 包里带过来的会话在本机目标账号下**必然没有副本**（跨机），
    // 但仍要传 alive：同机重复导入时，关联表里记着的副本可以避免重复新建。
    let alive_keys: std::collections::HashSet<(String, String)> = workbuddy_source::list_sessions()
        .map(|all| {
            all.iter()
                .map(|s| (s.user_id.clone(), s.id.clone()))
                .collect()
        })
        .unwrap_or_default();

    // 源 uid 由调用方从包里读出（仅用于关联登记；与目标相同时 `write_copies` 不会登记）。
    let src_uid = source_uid.to_string();

    let result = (|| -> Result<(Vec<Value>, Vec<Value>), String> {
        let mut store = load_links().unwrap_or_default();
        write_copies(
            &conn,
            &mut store,
            &src_uid,
            target_uid,
            plan,
            now,
            &alive_keys,
            &mut done_rows,
            &mut done_files,
            Some(body_root),
            Some(&pack_conn),
            cwd_map,
        )?;
        save_links(&store)?;
        Ok((Vec::new(), Vec::new()))
    })();

    match result {
        Ok(_) => {
            // `write_copies` 没回传明细（它的返回被上层各自加工），这里按实际写入数报。
            log(&format!("已写入 {} 个会话", done_rows.len()));
            // 改过工作区的路径登记进 `workspaces`（客户端「最近工作区」读这张表）。
            // 表可能不存在（老版本库）→ 失败不影响导入结论，也不报成功。
            let mut mapped_ws: Vec<String> = Vec::new();
            if let Some(map) = cwd_map {
                for v in map.values() {
                    let p = v.trim();
                    if p.is_empty() || mapped_ws.iter().any(|x| x == p) {
                        continue;
                    }
                    // `sessions.cwd` 用正斜杠（客户端就是这个写法），`workspaces.path`
                    // 本机实测是反斜杠 —— 两张表各按各的写法存，别混。
                    let row_path = if cfg!(windows) {
                        p.replace('/', "\\")
                    } else {
                        p.to_string()
                    };
                    let ok = conn
                        .execute(
                            "INSERT OR IGNORE INTO workspaces (path, last_opened_at) VALUES (?1, ?2)",
                            rusqlite::params![row_path, now],
                        )
                        .is_ok();
                    if ok {
                        mapped_ws.push(p.to_string());
                    }
                }
                if !mapped_ws.is_empty() {
                    log(&format!("已登记 {} 个工作区路径", mapped_ws.len()));
                }
            }
            Ok(json!({
                "ok": true,
                "targetUid": target_uid,
                "copied": done_rows,
                "count": done_rows.len(),
                "mappedWorkspaces": mapped_ws,
                "backup": backup.to_string_lossy(),
                "edgeSyncSkipped": edge_sync_databases(),
                "note": "云端映射库未做任何写入（写入会导致 edge-sync 跳过上传、云端缺会话）",
            }))
        }
        Err(e) => {
            // 回滚：只撤销本次写入（删新行 + 删新正文），备份保留供人工恢复。
            for cid in &done_rows {
                let _ = conn.execute("DELETE FROM sessions WHERE id = ?1", [cid]);
            }
            for f in &done_files {
                let _ = std::fs::remove_file(f);
            }
            Err(format!(
                "{e}（已回滚本次导入的 {} 条新记录，备份保留在 {}）",
                done_rows.len(),
                backup.display()
            ))
        }
    }
}

/// **多目标**复制：一次把源账号的若干会话复制到多个目标账号。///
/// 为什么不让前端循环调 `copy_sessions`：
/// * 每个目标各备份一次整库、各开关一次写连接 —— N 个目标就 N 次，明显慢；
/// * 任一个目标失败时，前端拿不到「哪些成了、哪些没成」的统一结论，只能拼字符串。
///
/// 这里逐个目标跑同一套 `copy_sessions`（它内部已有校验 / 备份 / 回滚），
/// 但**每个目标独立成败**：一个目标失败不中断其余，结果按目标逐条汇总。
/// 所以 `ok` 是「有没有目标成功」，不是「全部成功」—— 界面必须分别显示。
pub fn copy_sessions_multi(
    source_uid: &str,
    target_uids: &[String],
    ids: &[String],
    close_client: bool,
) -> Result<Value, String> {
    if source_uid.trim().is_empty() {
        return Err("缺少源账号 uid".to_string());
    }
    if target_uids.is_empty() {
        return Err("没有选择任何目标账号".to_string());
    }
    if ids.is_empty() {
        return Err("没有选择任何会话".to_string());
    }
    // 去重并剔除源账号自己（源=目标复制没有意义，且 copy_sessions 会直接报错）。
    let mut seen: Vec<String> = Vec::new();
    for u in target_uids {
        let u = u.trim();
        if u.is_empty() || u == source_uid || seen.iter().any(|x| x == u) {
            continue;
        }
        seen.push(u.to_string());
    }
    if seen.is_empty() {
        return Err("目标账号里没有可复制的（不能等于源账号）".to_string());
    }

    // ⚠️ 客户端占用门禁：目标账号正被客户端使用时 `copy_sessions` 会直接拒绝
    // （`TARGET_IN_USE`）。用户在确认框里点过「确定」= 同意我们关它，
    // 所以这里先退出客户端、复制完**再由我们自己开回来**（谁关的谁负责开）。
    // 没关过就不启动 —— 不能因为一次复制就凭空多开一个客户端。
    let stopped = crate::modules::workbuddy_session_groups::ensure_closed(close_client)?;

    let outcome = copy_multi_run(source_uid, &seen, ids);

    let (relaunched, restart_err) = crate::modules::workbuddy_session_groups::restart_client(stopped);
    let mut out = outcome?;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("clientStopped".into(), json!(stopped));
        obj.insert("clientRelaunched".into(), json!(relaunched));
        if let Some(e) = restart_err {
            obj.insert("restartError".into(), json!(e));
        }
    }
    Ok(out)
}

/// [`copy_sessions_multi`] 的纯复制部分（不含客户端开关）。
///
/// 单独拆出来是为了让「关客户端 → 复制 → 开回来」这段收尾**无论成败都执行**：
/// 早期版本把重启写在成功分支里，中途报错就把客户端关在外面没人管。
fn copy_multi_run(source_uid: &str, seen: &[String], ids: &[String]) -> Result<Value, String> {
    let mut results: Vec<Value> = Vec::new();
    let mut ok_count = 0usize;
    let mut total_copied = 0usize;
    for uid in seen {
        match copy_sessions(source_uid, uid, ids) {
            Ok(v) => {
                ok_count += 1;
                total_copied += v.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
                results.push(json!({
                    "targetUid": uid,
                    "ok": true,
                    "count": v.get("count").cloned().unwrap_or(json!(0)),
                    "copied": v.get("copied").cloned().unwrap_or(json!([])),
                    "skipped": v.get("skipped").cloned().unwrap_or(json!([])),
                    "backup": v.get("backup").cloned().unwrap_or(Value::Null),
                }));
            }
            Err(e) => results.push(json!({
                "targetUid": uid,
                "ok": false,
                "error": e,
            })),
        }
    }
    Ok(json!({
        "ok": ok_count > 0,
        // ⚠️ 三个数字必须同源：okCount 是成功的目标数，count 是成功的那些目标里
        //    复制成功的会话条数合计 —— 界面不能自己再算一遍，否则会出现两个数对不上。
        "okCount": ok_count,
        "targetCount": seen.len(),
        "count": total_copied,
        "sourceUid": source_uid,
        "targets": results,
    }))
}

// ---------------------------------------------------------------------------
// 三、跨账号关联
// ---------------------------------------------------------------------------

/// 关联组里的一个成员：某账号上的某一个会话副本。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkMember {
    pub uid: String,
    pub session_id: String,
    pub linked_at: i64,
}

/// 一个逻辑会话的关联组：同一段对话在各账号上的副本归入同一组。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkGroup {
    pub id: String,
    pub created_at: i64,
    #[serde(default)]
    pub members: Vec<LinkMember>,
}

/// 被用户**明确拆开**的成员：这条副本不再参与「同标题副本」的自动聚类。
///
/// ## 为什么需要这个
///
/// 列表里的组有两种来源：正式记录（`link:<id>`），和**没有记录、按标题聚出来的**
/// 副本（`dup:<标题>`）。用户对后者点「取消关联」时，本来就没有记录可删 ——
/// 于是下次刷新，同一个标题又把它们聚回来，界面上表现为
/// 「点了取消关联，它还在，刷新也还在」（2026-11-06 用户报告）。
///
/// 所以「拆开」这件事本身要落盘：记下 (账号, 会话)，聚类时跳过它们。
/// 重新手动关联会清掉对应条目（见 `clear_splits`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkSplit {
    pub uid: String,
    pub session_id: String,
    pub at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LinkStore {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub groups: Vec<LinkGroup>,
    /// 已拆开的成员（见 [`LinkSplit`]）。老文件没有这个字段 ⇒ 空表。
    #[serde(default)]
    pub splits: Vec<LinkSplit>,
}

fn links_file() -> PathBuf {
    store_dir().join("workbuddy-session-links.json")
}

/// 读关联存储；损坏时返回 Err（绝不降级成空表——那样会制造第二个副本）。
pub(crate) fn load_links() -> Result<LinkStore, String> {
    let path = links_file();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(LinkStore::default()),
        Err(e) => return Err(format!("关联记录无法读取: {e}")),
    };
    let mut store: LinkStore =
        serde_json::from_str(&text).map_err(|_| "关联记录已损坏，原文件已保留".to_string())?;
    if store.version != LINK_STORE_VERSION {
        return Err(format!(
            "关联记录版本 {} 不受支持（当前支持 {}），原文件已保留",
            store.version, LINK_STORE_VERSION
        ));
    }
    store.version = LINK_STORE_VERSION;
    Ok(store)
}

pub(crate) fn save_links(store: &LinkStore) -> Result<(), String> {
    let path = links_file();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建关联存储目录失败: {e}"))?;
    }
    // 拆分标记会随「取消关联」一直累积，封顶 200 条（保留最新的）——
    // 这东西只影响自动聚类，丢老的不会让任何关联关系失效。
    let mut trimmed = store.clone();
    if trimmed.splits.len() > 200 {
        trimmed.splits.sort_by_key(|s| s.at);
        let cut = trimmed.splits.len() - 200;
        trimmed.splits.drain(0..cut);
    }
    let text =
        serde_json::to_string_pretty(&trimmed).map_err(|e| format!("序列化关联记录失败: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text.as_bytes()).map_err(|e| format!("写入关联记录失败: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("替换关联记录失败: {e}"))?;
    Ok(())
}

fn find_group_for<'a>(store: &'a LinkStore, uid: &str, cid: &str) -> Option<&'a LinkGroup> {
    store
        .groups
        .iter()
        .find(|g| g.members.iter().any(|m| m.uid == uid && m.session_id == cid))
}

fn member_for<'a>(group: &'a LinkGroup, uid: &str) -> Option<&'a LinkMember> {
    group.members.iter().find(|m| m.uid == uid)
}

/// 登记 / 更新关联组（纯逻辑，便于单测）。
///
/// 源会话已有组 → 复用组并替换目标账号的旧成员；否则新建组。
/// 返回组 id。
pub(crate) fn upsert_group(
    store: &mut LinkStore,
    source_uid: &str,
    source_cid: &str,
    target_uid: &str,
    target_cid: &str,
    now: i64,
) -> String {
    store.version = LINK_STORE_VERSION;
    // 用户主动把这两条关联起来 ⇒ 之前「已拆开」的标记作废，否则它们永远不进自动聚类。
    store
        .splits
        .retain(|s| !(s.uid == target_uid && s.session_id == target_cid));
    store
        .splits
        .retain(|s| !(s.uid == source_uid && s.session_id == source_cid));
    if let Some(group) = store.groups.iter_mut().find(|g| {
        g.members
            .iter()
            .any(|m| m.uid == source_uid && m.session_id == source_cid)
    }) {
        group.members.retain(|m| m.uid != target_uid);
        group.members.push(LinkMember {
            uid: target_uid.to_string(),
            session_id: target_cid.to_string(),
            linked_at: now,
        });
        return group.id.clone();
    }
    let id = uuid::Uuid::new_v4().to_string();
    store.groups.push(LinkGroup {
        id: id.clone(),
        created_at: now,
        members: vec![
            LinkMember {
                uid: source_uid.to_string(),
                session_id: source_cid.to_string(),
                linked_at: now,
            },
            LinkMember {
                uid: target_uid.to_string(),
                session_id: target_cid.to_string(),
                linked_at: now,
            },
        ],
    });
    id
}

/// 关联视图：源账号与目标账号之间已建立的会话副本关系。
///
/// `verdict`：`linked`（两边都在）/ `targetMissing`（目标没有副本，可补复制）/
/// `sourceMissing`（源会话已失效）/ `gone`（两边都不在）。
pub fn links_preview(source_uid: &str, target_uid: &str) -> Value {
    let store = match load_links() {
        Ok(s) => s,
        Err(e) => return json!({ "ok": false, "storeStatus": "unavailable", "error": e }),
    };
    let all = match workbuddy_source::list_sessions() {
        Ok(v) => v,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let info = |cid: &str| -> Value {
        match all.iter().find(|s| s.id == cid) {
            None => json!({ "sessionId": cid, "alive": false, "title": Value::Null, "updatedAt": 0, "hasBody": false }),
            Some(s) => json!({
                "sessionId": cid,
                // 已软删或归属不符都算失效：客户端看不到它，副本也就无从谈起。
                "alive": !s.deleted,
                "ownedBy": s.user_id,
                "title": s.title,
                "updatedAt": s.updated_at,
                "hasBody": s.has_body,
            }),
        }
    };
    let mut groups: Vec<Value> = Vec::new();
    for g in store.groups.iter() {
        let (Some(src), Some(dst)) = (member_for(g, source_uid), member_for(g, target_uid)) else {
            continue;
        };
        let s = info(&src.session_id);
        let t = info(&dst.session_id);
        let src_alive = s["alive"].as_bool().unwrap_or(false)
            && s["ownedBy"].as_str().unwrap_or("") == source_uid;
        let dst_alive = t["alive"].as_bool().unwrap_or(false)
            && t["ownedBy"].as_str().unwrap_or("") == target_uid;
        let verdict = match (src_alive, dst_alive) {
            (true, true) => "linked",
            (true, false) => "targetMissing",
            (false, true) => "sourceMissing",
            (false, false) => "gone",
        };
        groups.push(json!({
            "groupId": g.id,
            "title": if src_alive { s["title"].clone() } else { t["title"].clone() },
            "source": s,
            "target": t,
            "verdict": verdict,
            "canCopy": src_alive && !dst_alive,
            "defaultChecked": src_alive && !dst_alive,
            "linkedAt": dst.linked_at,
        }));
    }
    groups.sort_by(|a, b| {
        b["source"]["updatedAt"]
            .as_i64()
            .unwrap_or(0)
            .cmp(&a["source"]["updatedAt"].as_i64().unwrap_or(0))
    });
    json!({
        "ok": true,
        "storeStatus": "ready",
        "sourceUid": source_uid,
        "targetUid": target_uid,
        "count": groups.len(),
        "groups": groups,
        "storePath": links_file().to_string_lossy(),
    })
}

// ---------------------------------------------------------------------------
// 三·二、切号时的会话勾选（列出当前账号全部会话 + 与目标账号的关联状态）
// ---------------------------------------------------------------------------

/// 一条候选会话在「切到目标账号」时的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchLinkState {
    /// 目标账号有存活副本 → 默认勾选（勾上 = 把内容同步过去）。
    Linked,
    /// 关联组里记着目标成员，但那份副本已经不在了 → 默认勾选（勾上 = 补一份回来）。
    Missing,
    /// 没有关联记录，但目标账号里已有一份同内容副本 → 默认勾选（勾上 = 只登记关联，0 字节）。
    Twin,
    /// 完全没有关联 → 默认不勾（勾上才新建副本 + 关联）。
    Unlinked,
}

impl SwitchLinkState {
    pub fn key(self) -> &'static str {
        match self {
            Self::Linked => "linked",
            Self::Missing => "missing",
            Self::Twin => "twin",
            Self::Unlinked => "unlinked",
        }
    }
    /// 「已有关联」的三种都默认勾上；只有完全没关联的留给用户主动新增。
    pub fn default_checked(self) -> bool {
        !matches!(self, Self::Unlinked)
    }
}

/// 默认勾选的**唯一出口**。
///
/// 三条同时成立才默认勾上：① 状态本身默认勾（已关联）；② 有正文（没正文复制不了）；
/// ③ **不是同标题的较旧副本**。
///
/// 第 ③ 条是「切号后会话重复出现多次」的根因修复：WorkBuddy 的定时任务（「每日 AI 推送」）
/// 每次运行都新建一个同名会话，一个账号里能有 5 份。以前这些全被默认勾上，切一次号就把
/// 5 份副本一起搬过去，目标账号里越积越多。现在只勾最新那份，旧的标出来、想同步可手动勾。
fn default_checked(state: SwitchLinkState, has_body: bool, dup_older: bool) -> bool {
    state.default_checked() && has_body && !dup_older
}

/// 每个重复组里**本账号内**最新的一条（组键 → 会话 id），按 `updated_at` 取最大。
///
/// ⚠️ 不能用 [`workbuddy_source::WbSession::is_newest`]：它是**跨账号的全局标记**
///    （同一段对话在多账号各有一份，全局只有一份最新）。真机实测账号 e925618e /
///    fbd4139a 的「每日 AI 新闻推送」组内全局标记全为 false —— 直接拿它判「较旧」，
///    会导致整组都不默认勾选，用户以为关联失效。这里按本账号时间取代表，保证每组留一条。
///
/// 时间相同时取**先出现**的那条（列表本身已按更新时间倒序，语义稳定、不抖动）。
fn newest_by_group(items: &[(&str, &str, i64)]) -> std::collections::HashMap<String, String> {
    let mut out: std::collections::HashMap<String, (i64, String)> =
        std::collections::HashMap::new();
    for (group, id, at) in items {
        if group.is_empty() {
            continue;
        }
        match out.get(*group) {
            Some((prev, _)) if *at <= *prev => {}
            _ => {
                out.insert((*group).to_string(), (*at, (*id).to_string()));
            }
        }
    }
    out.into_iter().map(|(k, (_, v))| (k, v)).collect()
}

/// 切号前给界面用的会话清单（只读）。
///
/// 每一行是**当前账号**的一个会话，带上「与目标账号的关联状态」。界面据此决定默认勾选：
/// 已关联的默认勾上（可取消 = 这次不同步），没关联的默认空着（勾上 = 新增关联）。
///
/// ⚠️ 关联状态的判据与 [`plan_links`] 完全一致：**成员记录 + 会话存活**。
/// 两边不一致会出现「界面说已关联、实际却补了一份副本」这种自相矛盾。
pub fn switch_plan(target_uid: &str) -> Value {
    let source_uid = workbuddy_auth::current_uid().unwrap_or_default();
    if source_uid.trim().is_empty() {
        return json!({ "ok": false, "error": "读不到当前登录账号，无法列出会话" });
    }
    if target_uid.trim().is_empty() || target_uid == source_uid {
        return json!({ "ok": false, "error": "目标账号无效（为空或与当前账号相同）" });
    }
    let all = match workbuddy_source::list_sessions() {
        Ok(v) => v,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let store = match load_links() {
        Ok(s) => s,
        Err(e) => return json!({ "ok": false, "storeStatus": "unavailable", "error": e }),
    };
    let is_alive = |uid: &str, cid: &str| -> bool {
        all.iter()
            .any(|t| t.id == cid && !t.deleted && t.user_id == uid)
    };

    // 同标题重复组在**源账号范围内**的份数与组内最新。
    //
    // 为什么需要：WorkBuddy 的定时任务每次运行都新建一个会话、标题相同（「每日 AI 推送」），
    // 于是一个号里会出现好几条同名会话。早前这里把每条都平铺出来并默认勾选，
    // 切一次号就把同一段对话的 N 份副本全搬过去 —— 用户看到的就是「复制后重复出现多次」。
    // 现在把重复组信息一并给界面：默认只勾最新那一份，旧的标出来但不勾（想同步可手动勾）。
    //
    // ⚠️ 「最新」必须按**源账号内**的更新时间判断。`WbSession::is_newest` 是全局标记
    //    （同一段对话在多账号各有一份，全局只有一份最新）；真机实测账号 e925618e /
    //    fbd4139a 的「每日 AI 新闻推送」组内 `is_newest` 全为 false —— 直接用它会导致
    //    **整组都不默认勾选**，用户以为关联失效了。
    let source_rows: Vec<&workbuddy_source::WbSession> = all
        .iter()
        .filter(|s| s.user_id == source_uid && !s.deleted)
        .collect();
    let mut group_size: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for s in &source_rows {
        if !s.dup_group.is_empty() {
            *group_size.entry(s.dup_group.as_str()).or_insert(0) += 1;
        }
    }
    let newest_here = newest_by_group(
        &source_rows
            .iter()
            .map(|s| (s.dup_group.as_str(), s.id.as_str(), s.updated_at))
            .collect::<Vec<_>>(),
    );

    let mut rows: Vec<Value> = Vec::new();
    let mut linked = 0usize;
    let mut missing = 0usize;
    let mut twin_n = 0usize;
    let mut unlinked = 0usize;
    let mut dup_olders = 0usize;
    let mut dup_skipped = 0usize;
    for s in all
        .iter()
        .filter(|s| s.user_id == source_uid && !s.deleted)
    {
        let member_cid = find_group_for(&store, &source_uid, &s.id)
            .and_then(|g| member_for(g, target_uid))
            .map(|m| m.session_id.clone());
        let target_alive = member_cid
            .as_deref()
            .map(|cid| is_alive(target_uid, cid))
            .unwrap_or(false);
        // 没有关联记录时，看目标账号里有没有「同一段对话」的副本（摘要 + 标题都相同）。
        let twin_cid = if member_cid.is_none() && !s.content_digest.is_empty() {
            all.iter()
                .find(|t| {
                    t.user_id == target_uid
                        && !t.deleted
                        && t.title == s.title
                        && t.content_digest == s.content_digest
                })
                .map(|t| t.id.clone())
        } else {
            None
        };
        let state = match (member_cid.is_some(), target_alive, twin_cid.is_some()) {
            (true, true, _) => SwitchLinkState::Linked,
            (true, false, _) => SwitchLinkState::Missing,
            (false, _, true) => SwitchLinkState::Twin,
            _ => SwitchLinkState::Unlinked,
        };
        match state {
            SwitchLinkState::Linked => linked += 1,
            SwitchLinkState::Missing => missing += 1,
            SwitchLinkState::Twin => twin_n += 1,
            SwitchLinkState::Unlinked => unlinked += 1,
        }
        let peers = if s.dup_group.is_empty() {
            1
        } else {
            group_size.get(s.dup_group.as_str()).copied().unwrap_or(1)
        };
        // 「本账号内的组内最新」：只有同组确实有多份时才有意义（唯一标题恒 true）。
        let is_newest_here = if peers <= 1 {
            true
        } else {
            newest_here
                .get(s.dup_group.as_str())
                .map(|id| id == &s.id)
                .unwrap_or(true)
        };
        let dup_older = peers > 1 && !is_newest_here;
        if dup_older {
            dup_olders += 1;
        }
        let default_checked_row = default_checked(state, s.has_body, dup_older);
        // 记下「本来会被默认勾上、因为重复被去掉」的条数：界面要能说清少勾了几条，
        // 不能让用户以为是我们算漏了。
        if dup_older && s.has_body && state.default_checked() {
            dup_skipped += 1;
        }
        rows.push(json!({
            "sessionId": s.id,
            "title": s.title,
            "updatedAt": s.updated_at,
            "hasBody": s.has_body,
            "bodyBytes": s.body_bytes,
            "cwd": s.cwd,
            "state": state.key(),
            "defaultChecked": default_checked_row,
            // 没有正文的会话复制不了（复制只搬正文 + 库行），如实告诉界面，别让它勾了没反应。
            "disabled": !s.has_body,
            "targetSessionId": member_cid.clone().or(twin_cid),
            // 同标题重复组（`dupGroup` 为空 = 标题唯一）。`dupRelation`：
            // `latest` 组内最新；`equal` 与最新内容逐行一致；`diverged` 内容不同。
            "dupGroup": s.dup_group,
            "dupGroupSize": peers,
            // 本账号口径的「组内最新」，界面据此折叠/画徽标（不要用全局 is_newest）。
            "isNewest": is_newest_here,
            "dupRelation": s.dup_relation,
            "dupNote": s.dup_note,
        }));
    }

    // `checked` 必须与逐行的 `defaultChecked` 同源（不是 `linked+missing+twin`）：
    // 排除同标题较旧副本之后，这两个数会不一样，写死了就会出现「说 4 条、实际只勾 3 条」。
    let checked = rows
        .iter()
        .filter(|r| r["defaultChecked"].as_bool().unwrap_or(false))
        .count();
    let dup_groups = group_size.values().filter(|&&n| n > 1).count();

    json!({
        "ok": true,
        "storeStatus": "ready",
        "sourceUid": source_uid,
        "targetUid": target_uid,
        "counts": {
            "total": rows.len(),
            "linked": linked,
            "missing": missing,
            "twin": twin_n,
            "unlinked": unlinked,
            "checked": checked,
            // 同标题重复：组数 / 较旧副本条数 / 其中「本来会勾、因重复被跳过」的条数。
            "dupGroups": dup_groups,
            "dupOlders": dup_olders,
            "dupSkipped": dup_skipped,
        },
        "sessions": rows,
        "storePath": links_file().to_string_lossy(),
    })
}

/// 一键互通的参数。
///
/// ⚠️ 不再 `Copy`：勾选同步要带一串会话 id，`Vec` 不是 `Copy`。
#[derive(Debug, Clone)]
pub struct LinkOptions {
    /// 客户端正在运行就拒绝（界面入口 `true`；切号流程 `false`，那时已确认退出）。
    pub require_closed: bool,
    /// 是否**复制**缺失副本。`false` = 只登记已有副本（0 字节、完全不碰会话库）。
    pub copy_missing: bool,
    /// 只复制这个时刻之后**创建**的会话（`0` = 不限制）。切号自动同步用它做增量。
    pub since: i64,
    /// 只处理这些**源会话 id**（切号时用户勾选的那批）。`None` = 不限制。
    ///
    /// 未列出的源会话完全不参与：不复制、不改写、不登记 —— 这就是「取消勾选 = 不同步」。
    pub only_sessions: Option<Vec<String>>,
    /// 只同步到这个账号。`None` = 所有可用账号（一键互通的语义）。
    pub target_uid: Option<String>,
    /// 对**已经关联**的副本做内容同步（切号勾选时为 `true`）。
    ///
    /// 只做「目标正文是源正文的归一化前缀」这一种安全情形（纯追加，零覆盖）；
    /// 有分歧的一律不动，如实回报「内容有分歧，未自动覆盖」。
    pub refresh_linked: bool,
}

impl LinkOptions {
    /// 只带三件必需参数的老用法（其余取默认）。
    pub fn new(require_closed: bool, copy_missing: bool, since: i64) -> Self {
        Self {
            require_closed,
            copy_missing,
            since,
            only_sessions: None,
            target_uid: None,
            refresh_linked: false,
        }
    }
}

/// 关联组成员登记：目标账号**已有同一段对话的副本**，只需登记，不必复制。
pub(crate) struct LinkAdopt {
    pub src_uid: String,
    pub src_cid: String,
    pub tgt_uid: String,
    pub tgt_cid: String,
}

/// 一键互通的目标账号集合 —— [`link_all`] 与 [`link_all_preview`] **同源**。
///
/// 只认账号库里**未禁用**的账号：用户删掉 / 停用的账号不该再被写入数据。
/// 一个可用的都没有时退回「会话库里出现过的 uid」，至少别把功能说成不可用。
fn link_target_uids(all: &[workbuddy_source::WbSession]) -> Vec<String> {
    let mut uids: Vec<String> = Vec::new();
    for acc in workbuddy_vault::load_accounts() {
        if acc.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        if let Some(uid) = workbuddy_auth::get_str(&acc, "uid") {
            if !uid.trim().is_empty() {
                uids.push(uid);
            }
        }
    }
    if uids.len() < 2 {
        uids = all
            .iter()
            .filter(|s| !s.deleted && !s.user_id.is_empty())
            .map(|s| s.user_id.clone())
            .collect();
    }
    uids.sort();
    uids.dedup();
    uids
}

/// 复制计划：`(源账号, 目标账号) → 要复制过去的会话`。
pub(crate) type LinkPlan = std::collections::BTreeMap<(String, String), Vec<CopyItem>>;

/// 算出「谁复制给谁、谁只需登记」—— **纯逻辑**（正文是否存在由 `body_of` 注入），
/// 单测因此不用碰磁盘。
///
/// `alive` 必须是**按 `updated_at` 倒序**的：同一段对话有多份副本时让最新的先当锚点，
/// 由它去 adopt 旧副本。顺序反了，关联组就会挂到旧副本上。
///
/// `only` 非空时只处理这些源会话（切号勾选）；其余源会话既不复制也不登记。
///
/// ⚠️⚠️ **组员是否「还在」按存活判定，不按记录判定**：`session_links` 里还留着的成员，
/// 如果对应的会话行已经没了（客户端清理 / 用户删库 / 换机），就不算「已有副本」，
/// 否则那一组会**永远**停在「关联断开」——没人会再去补，用户只能手动干预。
/// 反过来，会话行还在、只是被软删（用户在客户端删掉），仍然算「有成员」，不复活。
///
/// 返回 `(复制计划, 只登记项, 无正文数, 已有同内容副本而跳过数)`。
fn plan_links(
    alive: &[&workbuddy_source::WbSession],
    uids: &[String],
    store: &LinkStore,
    since: i64,
    only: Option<&std::collections::HashSet<String>>,
    body_of: impl Fn(&str) -> Option<PathBuf>,
) -> (LinkPlan, Vec<LinkAdopt>, usize, usize) {
    let mut handled: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut consumed: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut plan: LinkPlan = std::collections::BTreeMap::new();
    let mut adopts: Vec<LinkAdopt> = Vec::new();
    let mut no_body = 0usize;
    let mut already_there = 0usize;
    // 存活副本的键集合：成员记录 + 这个集合才是「真的还有副本」。
    let alive_keys: std::collections::HashSet<(String, String)> = alive
        .iter()
        .map(|s| (s.user_id.clone(), s.id.clone()))
        .collect();

    for s in alive {
        // 勾选模式下，没勾的源会话一律不碰。
        if let Some(sel) = only {
            if !sel.contains(&s.id) {
                continue;
            }
        }
        // 已经被别的副本 adopt 掉 → 它已经是组员，不再当源（否则会互相复制一轮）。
        if consumed.contains(&(s.user_id.clone(), s.id.clone())) {
            continue;
        }
        let group: Option<(String, std::collections::HashSet<String>)> =
            find_group_for(store, &s.user_id, &s.id).map(|g| {
                (
                    g.id.clone(),
                    g.members
                        .iter()
                        .filter(|m| alive_keys.contains(&(m.uid.clone(), m.session_id.clone())))
                        .map(|m| m.uid.clone())
                        .collect(),
                )
            });
        // 没正文的会话复制不了（复制只搬正文 + 库行）：跳过，但要如实计数。
        let Some(src_path) = body_of(&s.id) else {
            no_body += 1;
            continue;
        };
        // 同一组只处理一次（组里每个成员都会被遍历到）。
        if let Some((gid, _)) = &group {
            if !handled.insert(gid.clone()) {
                continue;
            }
        }
        let existing = group.map(|(_, m)| m).unwrap_or_default();
        // 增量模式（`since > 0`）：更早创建的会话**不复制**，但下面仍会做 0 成本的登记。
        // 用 `created_at` 而不是 `updated_at`：一边聊一边更新的老会话不该每次都被重搬一遍。
        let too_old = since > 0 && s.created_at <= since;
        for u in uids {
            if *u == s.user_id || existing.contains(u) {
                continue;
            }
            // ★ 目标账号里已经有**同一段对话**（同标题 + 同内容摘要）→ 只登记组关系，不复制。
            //
            // 少了这一步，历史上手动复制过的那批会话会被再复制一份：每点一次多一批，
            // 越点越乱。`content_digest` 是项目里既有的「同一段对话」判据
            // （归一化时把副本自己的会话 id 换成固定标记，于是副本之间摘要相同）。
            let twin = alive.iter().find(|o| {
                o.user_id == *u
                    && o.id != s.id
                    && !s.content_digest.is_empty()
                    && o.content_digest == s.content_digest
                    && o.title == s.title
            });
            if let Some(t) = twin {
                // ⚠️ 那个副本若已经属于**别的**关联组，不抢过来（否则同一个会话会挂在两个组里）。
                //    它本来就有这段对话的内容，跳过是安全的。
                if find_group_for(store, &t.user_id, &t.id).is_some() {
                    already_there += 1;
                    continue;
                }
                consumed.insert((t.user_id.clone(), t.id.clone()));
                adopts.push(LinkAdopt {
                    src_uid: s.user_id.clone(),
                    src_cid: s.id.clone(),
                    tgt_uid: u.clone(),
                    tgt_cid: t.id.clone(),
                });
                continue;
            }
            if too_old {
                continue;
            }
            plan.entry((s.user_id.clone(), u.clone()))
                .or_default()
                .push(CopyItem {
                    cid: s.id.clone(),
                    title: s.title.clone(),
                    src_path: src_path.clone(),
                });
        }
    }
    (plan, adopts, no_body, already_there)
}

/// 一键互通：把**每个存活会话补齐到其它所有账号**，并登记成关联组。
///
/// ## 语义（这是「互相关联」的唯一解释）
///
/// 关联组是「同一段对话在各账号上的副本」。所以要把本机所有会话都做成关联，
/// 只能靠**复制**：每个会话在别处不存在副本，就补一份过去。跑完之后任意账号
/// 都能看到本机的全部会话，且每一段对话在各账号上被同一组关系统起来。
///
/// ## 幂等 / 可反复跑
///
/// - 目标账号已是该组员 ⇒ 跳过（`write_copies` 的既有判据），不会造第二个副本。
/// - 副本被用户在目标账号里**删掉**了 ⇒ 仍是组员，**不复活**（否则「删除等于没删」）。
/// - 因此：新会话会被补上、已同步的不会被重复复制，切号后自动跑一次是安全的。
///
/// ## `require_closed`
///
/// 界面入口传 `true`：客户端在跑就**拒绝**写库（正在写的库不能从外面改）。
/// 切号流程传 `false`：调用点已经 `quit_client` 确认进程退出，且马上要重新启动。
///
/// ## 事务边界
///
/// 整批只做**一次**整库备份、一次 `save_links`；任何一步失败按回滚账本
/// （`done_rows` / `done_files`）撤掉本次**全部**写入 —— 不会留下「复制了一半」的
/// 账号组合，也不会留下指向不存在副本的关联成员。
pub fn link_all(opt: LinkOptions) -> Result<Value, String> {
    link_all_with_progress(opt, None)
}

/// [`link_all`] 的带进度版本：`progress(0~100, 中文阶段说明)` 供切换弹窗显示百分比。
pub fn link_all_with_progress(
    opt: LinkOptions,
    progress: Option<&(dyn Fn(u8, &str) + Sync)>,
) -> Result<Value, String> {
    let db = db_path();
    assert_not_edge_sync(&db)?;
    if opt.require_closed && workbuddy_switch::is_running() {
        return Err(
            "WorkBuddy 正在运行，一键互通要写会话库。请先退出 WorkBuddy 再操作\
             （用本工具切换账号时会自动关它，那一步不需要你手动退出）。"
                .to_string(),
        );
    }
    let tick = |pct: u8, label: &str| {
        if let Some(cb) = progress {
            cb(pct, label);
        }
    };
    tick(2, "读取会话库");

    let all = workbuddy_source::list_sessions()?;
    tick(12, "规划同步范围");

    let mut uids = link_target_uids(&all);
    // 指定了目标账号（切号勾选）就只对它一个同步 —— 别的账号一个字节都不碰。
    if let Some(t) = &opt.target_uid {
        uids.retain(|u| u == t);
        if uids.is_empty() {
            tick(100, "没有需要同步的账号");
            return Ok(json!({
                "ok": true,
                "notNeeded": true,
                "reason": "目标账号不在可用账号列表里（可能已禁用）",
                "accounts": uids,
            }));
        }
    }
    if uids.len() < 2 && opt.target_uid.is_none() {
        tick(100, "没有可互通的对方");
        return Ok(json!({
            "ok": true,
            "notNeeded": true,
            "reason": "只有一个账号，没有可互通的对方",
            "accounts": uids,
        }));
    }

    // 计划：按「最新更新的会话优先」当源 —— 同一组里哪个副本内容最新，就用它补给别人。
    let mut alive: Vec<_> = all
        .iter()
        .filter(|s| !s.deleted && !s.user_id.is_empty())
        .collect();
    alive.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    let alive_keys: std::collections::HashSet<(String, String)> = alive
        .iter()
        .map(|s| (s.user_id.clone(), s.id.clone()))
        .collect();

    let only: Option<std::collections::HashSet<String>> = opt
        .only_sessions
        .as_ref()
        .map(|v| v.iter().cloned().collect());

    let mut store = load_links()?;
    let (mut plan, adopts, no_body, already_there) = plan_links(
        &alive,
        &uids,
        &store,
        opt.since,
        only.as_ref(),
        workbuddy_source::find_jsonl,
    );
    // 「只登记已有副本」模式：计划出来的复制项一律丢掉（0 字节、不碰会话库）。
    if !opt.copy_missing {
        plan.clear();
    }
    let mode = if !opt.copy_missing {
        "adoptOnly"
    } else if opt.since > 0 {
        "incremental"
    } else {
        "copy"
    };

    let planned: usize = plan.values().map(|v| v.len()).sum();

    // 已关联副本的内容同步：**只对勾选的会话**做，且必须在此之前算出配对
    // （`store` 后面要在事务里改，新复制出来的副本不需要「刷新」）。
    //
    // 配对条件：源会话在勾选里 + 关联组里有目标成员 + 那份成员**存活**。
    let refresh_pairs: Vec<RefreshPair> = if opt.refresh_linked {
        let mut pairs = Vec::new();
        for s in &alive {
            if let Some(sel) = &only {
                if !sel.contains(&s.id) {
                    continue;
                }
            }
            // ⚠️ 组和成员都从**同一个** `find_group_for` 结果里取：
            //    分歧时要带着 `group_key` 回给界面（用户点「以哪边为准」走 unify），
            //    两次查找容易对不上（中间 `store` 还会被改）。
            let Some(g) = find_group_for(&store, &s.user_id, &s.id) else {
                continue;
            };
            let Some(tgt_cid) = member_for(g, opt.target_uid.as_deref().unwrap_or(""))
                .map(|m| m.session_id.clone())
            else {
                continue;
            };
            if !alive_keys.contains(&(
                opt.target_uid.as_deref().unwrap_or("").to_string(),
                tgt_cid.clone(),
            )) {
                continue;
            }
            let Some(path) = workbuddy_source::find_jsonl(&s.id) else {
                continue;
            };
            pairs.push(RefreshPair {
                src_cid: s.id.clone(),
                src_title: s.title.clone(),
                src_path: path,
                tgt_cid,
                src_uid: s.user_id.clone(),
                // `session_groups` 认的键就是 `link:<组 id>`（见其 `collect`）。
                group_key: format!("link:{}", g.id),
            });
        }
        pairs
    } else {
        Vec::new()
    };

    if planned == 0 && refresh_pairs.is_empty() {
        // 只有「登记组关系」，没有复制 → 完全不碰会话库，也不需要备份。
        if !adopts.is_empty() {
            for a in &adopts {
                upsert_group(
                    &mut store,
                    &a.src_uid,
                    &a.src_cid,
                    &a.tgt_uid,
                    &a.tgt_cid,
                    now_ms(),
                );
            }
            save_links(&store)?;
        }
        return Ok(json!({
            "ok": true,
            "mode": mode,
            "notNeeded": adopts.is_empty(),
            "copied": 0,
            "adopted": adopts.len(),
            "planned": 0,
            "accounts": uids,
            "noBody": no_body,
            "alreadyThere": already_there,
            "reason": if adopts.is_empty() {
                if !opt.copy_missing {
                    "没有发现「同一段对话在两处各有一份」的副本，无需登记".to_string()
                } else if opt.since > 0 {
                    "没有需要同步的新会话（自动同步只搬新产生的会话）".to_string()
                } else {
                    "所有会话都已在各账号之间关联，没有需要补的".to_string()
                }
            } else {
                format!("已登记 {} 组关联，未复制新副本", adopts.len())
            },
            "storePath": links_file().to_string_lossy(),
        }));
    }
    tick(22, "写入会话副本");

    let backup = backup_db("link-all")?;
    let conn = open_rw(&db)?;
    let now = now_ms();
    let mut done_rows: Vec<String> = Vec::new();
    let mut done_files: Vec<PathBuf> = Vec::new();
    let mut copied: Vec<Value> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    // 被内容同步覆盖过的正文 (目标正文, 覆盖前备份)，失败时逐份还原。
    let mut done_bodies: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut refreshed: Vec<Value> = Vec::new();
    let mut refresh_skipped: Vec<Value> = Vec::new();
    // 两边都往前走了、需要用户裁决的；以及「本来就已经一致」的份数（不是问题）。
    let mut diverged: Vec<Value> = Vec::new();
    let mut refresh_same: usize = 0;
    let mut per_target: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    let result = (|| -> Result<(), String> {
        // 先落「只登记」的那批：它们本来就有副本，登记完就不用再复制。
        // 这里只改内存里的 store，`save_links` 失败时连同复制一起整体作废。
        for a in &adopts {
            upsert_group(
                &mut store,
                &a.src_uid,
                &a.src_cid,
                &a.tgt_uid,
                &a.tgt_cid,
                now,
            );
        }
        let mut copied_done = 0usize;
        for ((src, dst), items) in &plan {
            let (c, s) = write_copies(
                &conn,
                &mut store,
                src,
                dst,
                items,
                now,
                &alive_keys,
                &mut done_rows,
                &mut done_files,
                None, // 一键互通：正文根就是 projects/
                None, // 源行就在本机库里
                None, // 一键互通不改工作区路径
            )?;
            // 先计数再 move（`extend` 会把 c 吃掉）。
            *per_target.entry(dst.clone()).or_insert(0) += c.len();
            copied_done += c.len();
            tick(
                (25 + (copied_done * 25 / planned.max(1))) as u8,
                "复制会话副本",
            );
            copied.extend(c);
            skipped.extend(s);
        }
        // 已关联副本的内容同步（纯追加）。
        if !refresh_pairs.is_empty() {
            let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
            let dir = crate::modules::config::data_subdir(
                crate::modules::config::DataKind::Backups,
                &["backup"],
            )
            .join(format!("wb_bodies_link_{stamp}"));
            let target_uid = opt.target_uid.clone().unwrap_or_default();
            let refresh_progress = |done: usize, total: usize| {
                let pct = if total > 0 {
                    52 + (done * 40 / total) as u8
                } else {
                    92
                };
                tick(pct.min(92), "比对并同步已关联会话");
            };
            let (r, rs, dv, sm) = refresh_linked_copies(
                &conn,
                &refresh_pairs,
                &target_uid,
                now,
                &dir,
                &mut done_bodies,
                Some(&refresh_progress),
            );
            refreshed = r;
            refresh_skipped = rs;
            diverged = dv;
            refresh_same = sm;
        }
        tick(96, "保存关联记录");
        save_links(&store)?;
        Ok(())
    })();

    if let Err(e) = result {
        let mut rolled = 0usize;
        for cid in &done_rows {
            let _ = conn.execute("DELETE FROM sessions WHERE id = ?1", [cid]);
            rolled += 1;
        }
        for f in &done_files {
            let _ = std::fs::remove_file(f);
        }
        // 内容同步也要回滚：把覆盖前的正文拷回去，否则「事务回滚了但文件已经变了」。
        let mut restored = 0usize;
        for (target, backup_body) in &done_bodies {
            if std::fs::copy(backup_body, target).is_ok() {
                restored += 1;
            }
        }
        return Err(format!(
            "{e}（已回滚本次互通的 {} 条新记录、{} 份正文，备份保留在 {}）",
            rolled,
            restored,
            backup.display()
        ));
    }

    let by_target: Vec<Value> = per_target
        .iter()
        .map(|(uid, n)| {
            json!({ "uid": uid, "label": workbuddy_accounts::label_for(uid), "count": n })
        })
        .collect();
    tick(100, "会话同步完成");

    Ok(json!({
        "ok": true,
        "mode": mode,
        "copied": copied.len(),
        "adopted": adopts.len(),
        "planned": planned,
        // 内容同步的两个数字：改了几份 / 为什么没改。界面必须分开报，
        // 「0 份已同步」不能同时代表「本来就是最新」和「全都失败了」。
        "refreshed": refreshed.len(),
        "refreshRows": refreshed,
        // 真问题（正文缺失 / 读失败 / 写失败）；**不含**「两边已经一致」。
        "refreshSkipped": refresh_skipped,
        // 已经一致的份数：与 `refreshSkipped` 分开，否则「一致」会被读成「没同步成功」。
        "refreshSame": refresh_same,
        // 分歧：两边都有新内容，需要用户选以哪边为准（界面据此弹窗）。
        "diverged": diverged,
        "accounts": uids,
        "byTarget": by_target,
        "skipped": skipped.len(),
        "skippedRows": skipped,
        "noBody": no_body,
        "alreadyThere": already_there,
        "backup": backup.to_string_lossy(),
        "edgeSyncSkipped": edge_sync_databases(),
        "storePath": links_file().to_string_lossy(),
        "note": "复制的是会话副本，原会话不受影响；云端映射库未做任何写入",
    }))
}

/// 一键互通的**只读预览**：与 [`link_all`] 共用 [`plan_links`] 与 [`link_target_uids`]，
/// 所以「预览说要复制 N 个」和「真跑复制 N 个」不可能对不上（同屏两个数字必须同源）。
///
/// 只读：不写库、不写关联记录、不备份。
pub fn link_all_preview() -> Value {
    let all = match workbuddy_source::list_sessions() {
        Ok(v) => v,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let uids = link_target_uids(&all);
    if uids.len() < 2 {
        return json!({
            "ok": true,
            "accounts": uids,
            "planned": 0,
            "adopted": 0,
            "reason": "只有一个账号，没有可互通的对方",
            "clientRunning": workbuddy_switch::is_running(),
        });
    }
    let mut alive: Vec<_> = all
        .iter()
        .filter(|s| !s.deleted && !s.user_id.is_empty())
        .collect();
    alive.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    let store = match load_links() {
        Ok(s) => s,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    let (plan, adopts, no_body, already_there) =
        plan_links(&alive, &uids, &store, 0, None, workbuddy_source::find_jsonl);

    let mut per_target: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    let mut total_bytes: u64 = 0;
    for ((_src, dst), items) in &plan {
        *per_target.entry(dst.clone()).or_insert(0) += items.len();
        for i in items {
            total_bytes += all
                .iter()
                .find(|s| s.id == i.cid)
                .map(|s| s.body_bytes)
                .unwrap_or(0);
        }
    }
    let by_target: Vec<Value> = per_target
        .iter()
        .map(|(uid, n)| json!({ "uid": uid, "label": workbuddy_accounts::label_for(uid), "count": n }))
        .collect();

    json!({
        "ok": true,
        "accounts": uids,
        "planned": plan.values().map(|v| v.len()).sum::<usize>(),
        "adopted": adopts.len(),
        "noBody": no_body,
        "alreadyThere": already_there,
        "totalBytes": total_bytes,
        "byTarget": by_target,
        // 客户端在跑时按钮要提示「先退出」——这是唯一会被后端直接拒掉的情况。
        "clientRunning": workbuddy_switch::is_running(),
    })
}

/// 删除一个关联组（只删本工具的关联记录，不动任何会话数据）。
pub fn unlink_group(group_id: &str) -> Result<Value, String> {
    let mut store = load_links()?;
    let before = store.groups.len();
    store.groups.retain(|g| g.id != group_id);
    if store.groups.len() == before {
        return Err(format!("没有找到关联组 {group_id}"));
    }
    save_links(&store)?;
    Ok(json!({ "ok": true, "groupId": group_id, "remaining": store.groups.len() }))
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 改 `TWIN_WB_DATA_ROOT` 的测试必须共用这把锁：`set_var` 是进程级的，
    /// 并行跑会互相踩（两个用例同时指到不同临时根 = 写错地方）。
    static WB_ROOT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 真机探针（`#[ignore]`）：对着本机真实数据跑一次正文搜索，只读。
    ///
    /// 跑法：`cargo test -p wb-switch-core --lib wb_search_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn wb_search_probe_reads_real_content() {
        let v = search_messages(None, "签到", 10);
        println!(
            "命中会话 {} 个（扫 {} 个文件，{} ms）",
            v["matchedSessions"], v["scanned"], v["elapsedMs"]
        );
        for s in v["sessions"].as_array().cloned().unwrap_or_default() {
            println!(
                "[{}] hits={} pinned={} {}",
                s["sessionId"].as_str().unwrap_or(""),
                s["hits"],
                s["pinned"],
                s["title"].as_str().unwrap_or("")
            );
            for it in s["items"].as_array().cloned().unwrap_or_default() {
                println!("   {} | {}", it["role"].as_str().unwrap_or(""), it["snippet"].as_str().unwrap_or(""));
            }
        }
        // 置顶快照：本机应至少能读出结构（没有置顶也不该 panic，只回空表）。
        let all = workbuddy_source::list_sessions().expect("读会话列表失败");
        let pinned: Vec<_> = all.iter().filter(|s| s.pinned).map(|s| s.title.clone()).collect();
        println!("置顶会话 {} 条：{:?}", pinned.len(), pinned);
    }
    use rusqlite::Connection;

    /// 从 `marker` 起截 **≤max_bytes 字节** 的源码窗口（对齐到字符边界）。
    ///
    /// ⚠️ 不能直接写 `&src[i..i + 260]`：那是裸字节下标，中文注释一多就会切在
    /// 「走」「的」这种三字节字符中间，直接 `byte index ... is not a char boundary` panic
    /// （2026-11-02 main 上 0.4.9 就是这么红的）。
    /// 这里**保持原来的窗口大小语义**（≤N 字节），只是往回退到合法边界 ——
    /// 换成"按字符数取"会把窗口撑大，断言会看到下一个分支的代码，反而误报。
    fn src_arm<'a>(src: &'a str, marker: &str, max_bytes: usize) -> &'a str {
        let i = src
            .find(marker)
            .unwrap_or_else(|| panic!("找不到分支标记：{marker}"));
        let mut end = (i + max_bytes).min(src.len());
        while end > i && !src.is_char_boundary(end) {
            end -= 1;
        }
        &src[i..end]
    }

    /// 「两边已经一致」**不许**再被报成「未同步」。
    ///
    /// 回归用（2026-11-02 用户报「明明没有分歧，切换时却说有 1 份未同步」）：
    /// 这条文案以前出现在 `BodyRelation::Identical` 分支里，被界面统一读成
    /// 「有分歧或缺正文」，于是在完全一致时也会吓人一跳。
    #[test]
    fn identical_is_not_reported_as_unsynced() {
        // ⚠️ 别用「文件里不含某句话」来断言：测试自身就在同一个文件里，
        //    断言字符串会把自己算进去（第一次就踩了）。
        //    直接检查分支体：已一致只能计数，不能进 skipped。
        let src = include_str!("workbuddy_sessions.rs");
        let arm = src_arm(&src, "BodyRelation::Identical => {", 260);
        assert!(
            !arm.contains("skipped.push"),
            "「已一致」是想要的状态，不是没同步成 —— 不能进 refreshSkipped"
        );
        assert!(arm.contains("same += 1"), "应当只累加「已一致」计数");
    }

    /// 分歧必须带着 `groupKey` 回给界面，否则用户没法选「以哪边为准」。
    #[test]
    fn diverged_rows_carry_group_key() {
        let src = include_str!("workbuddy_sessions.rs");
        let arm = src_arm(&src, "BodyRelation::Diverge => {", 900);
        assert!(arm.contains("diverged.push"), "分歧应进 diverged，而不是 skipped");
        assert!(arm.contains("\"groupKey\": p.group_key"), "分歧行必须带关联组 key");
        assert!(!arm.contains("skipped.push"), "分歧不该再算作普通跳过");
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wb-sessions-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 建一个带 sessions 表的临时库（列集合与本机实测一致的子集）。
    fn make_db(dir: &Path) -> PathBuf {
        let path = dir.join("workbuddy.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                cwd TEXT,
                user_id TEXT,
                title TEXT,
                custom_title TEXT,
                created_at INTEGER,
                updated_at INTEGER,
                deleted_at INTEGER,
                group_id TEXT,
                group_title TEXT,
                space_id TEXT,
                model TEXT
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, cwd, user_id, title, custom_title, created_at, updated_at, deleted_at, group_id, group_title, space_id, model)
             VALUES ('aaa', 'D:/p', 'u1', '标题A', NULL, 100, 200, NULL, 'g1', '组1', 'space-of-u1', 'm')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, cwd, user_id, title, custom_title, created_at, updated_at, deleted_at, group_id, group_title, model)
             VALUES ('bbb', 'D:/p', 'u1', '已删除', NULL, 100, 300, 999, NULL, NULL, 'm')",
            [],
        )
        .unwrap();
        path
    }

    #[test]
    fn edge_sync_writes_are_refused() {
        assert!(assert_not_edge_sync(Path::new("C:/x/workbuddy.db")).is_ok());
        let err = assert_not_edge_sync(Path::new("C:/x/edge-sync-mapping-v4.db")).unwrap_err();
        assert!(err.contains("edge-sync"), "错误文案应点名云端映射库: {err}");
    }

    #[test]
    fn copy_row_rewrites_identity_keeps_group_and_takes_space() {
        let dir = temp_dir("copyrow");
        let db = make_db(&dir);
        let conn = Connection::open(&db).unwrap();
        let src = read_source_row(&conn, "aaa").unwrap().expect("源行应存在");
        // 显式给一个「目标账号的空间」：模拟 map_space_for_target 的结果。
        insert_copy_row(&conn, &src, "new-id", "u2", 12345, None, Some("space-of-u2")).unwrap();

        let owner = row_owner(&conn, "new-id").expect("副本应存在且未删除");
        assert_eq!(owner, "u2");
        let (title, updated, group, space): (String, i64, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT title, updated_at, group_id, space_id FROM sessions WHERE id='new-id'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(title, "标题A", "正文内容列必须原样保留");
        // 时间字段继承源值（aaa.created_at=100 / updated_at=200），不再刷成写入时刻：
        // 同一段对话的副本要显示同一个时间，跨机导入也保留源机绝对时刻。
        assert_eq!(updated, 200, "updated_at 必须继承源值");
        let created: i64 = conn
            .query_row("SELECT created_at FROM sessions WHERE id='new-id'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(created, 100, "created_at 必须继承源值");
        assert_eq!(
            group.as_deref(),
            Some("g1"),
            "group_id 必须保留：分组只在单个账号的侧栏展示，副本与源不同账号、不会同时出现"
        );
        assert_eq!(
            space.as_deref(),
            Some("space-of-u2"),
            "space_id 必须换成目标账号自己的空间 id（不能照抄源值，否则客户端空间视图里隐身）"
        );

        // 源行必须一字未改。
        let src_owner = row_owner(&conn, "aaa").unwrap();
        assert_eq!(src_owner, "u1");
        assert!(row_deleted_at(&conn, "aaa").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 分组同步的三条规则：同名复用 / 没有就建 / 源没分组就不建。
    #[test]
    fn map_space_reuses_or_creates_by_name() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE spaces (
                id TEXT PRIMARY KEY, user_id TEXT NOT NULL, device_id TEXT NOT NULL,
                name TEXT NOT NULL, primary_folder_path TEXT, create_folder_path TEXT,
                pinned INTEGER NOT NULL DEFAULT 0, sort_order INTEGER,
                status TEXT NOT NULL DEFAULT 'active', transport TEXT NOT NULL DEFAULT 'local',
                conversation_origin TEXT, deleted_at INTEGER NOT NULL DEFAULT -1,
                created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                source_kind TEXT, last_activity_at INTEGER
            );",
        )
        .unwrap();
        // 源账号的「cad」空间
        conn.execute(
            "INSERT INTO spaces (id,user_id,device_id,name,create_folder_path,pinned,sort_order,deleted_at,created_at,updated_at,source_kind)
             VALUES ('sp-src','u1','dev','cad','D:/cad',1,3,-1,1,1,'seed')",
            [],
        )
        .unwrap();

        // ① 目标账号没有同名空间 → 新建一份，字段照抄
        let a = map_space_for_target(&conn, None, Some("sp-src"), "u2", 999).unwrap();
        let a = a.expect("应当新建一个空间");
        assert_ne!(a, "sp-src", "不能复用源账号的空间 id");
        let (uid, name, folder, pinned, deleted, kind): (String, String, Option<String>, i64, i64, Option<String>) =
            conn.query_row(
                "SELECT user_id,name,create_folder_path,pinned,deleted_at,source_kind FROM spaces WHERE id=?1",
                [&a],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(uid, "u2");
        assert_eq!(name, "cad", "空间名必须照抄，用户看到的分组名才一致");
        assert_eq!(folder.as_deref(), Some("D:/cad"));
        assert_eq!(pinned, 1, "置顶状态一起带过去");
        assert_eq!(deleted, -1, "新建的空间必须是活的（这张表用 -1 表示未删）");
        assert_eq!(kind.as_deref(), Some("copied"), "来源标成 copied，便于以后区分");

        // ② 再映射一次 → 复用刚才那个（幂等，不会建第二个）
        let b = map_space_for_target(&conn, None, Some("sp-src"), "u2", 1000).unwrap();
        assert_eq!(b.as_deref(), Some(a.as_str()), "同名空间必须复用");
        let n: i64 = conn
            .query_row("SELECT count(*) FROM spaces WHERE user_id='u2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "不该重复建空间");

        // ③ 源会话没有分组 → 不建任何东西
        assert!(map_space_for_target(&conn, None, None, "u2", 1).unwrap().is_none());
        assert!(map_space_for_target(&conn, None, Some("  "), "u2", 1).unwrap().is_none());

        // ④ 源空间已被删除 → 当成没有分组
        assert!(map_space_for_target(&conn, None, Some("not-exist"), "u2", 1).unwrap().is_none());
    }

    /// 跨机导入：源空间在**包库**里，目标库没有 —— 必须从源库读、在目标库建。
    ///
    /// 这是 2026-11-30 那个「分组名变成时间戳」的直接回归测试：
    /// 用错库查源空间会得到 None，副本落进未分组，客户端随后按 cwd 建一个目录名空间。
    #[test]
    fn map_space_reads_source_from_pack_conn() {
        let schema = "CREATE TABLE spaces (
            id TEXT PRIMARY KEY, user_id TEXT NOT NULL, device_id TEXT NOT NULL,
            name TEXT NOT NULL, primary_folder_path TEXT, create_folder_path TEXT,
            pinned INTEGER NOT NULL DEFAULT 0, sort_order INTEGER,
            status TEXT NOT NULL DEFAULT 'active', transport TEXT NOT NULL DEFAULT 'local',
            conversation_origin TEXT, deleted_at INTEGER NOT NULL DEFAULT -1,
            created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
            source_kind TEXT, last_activity_at INTEGER
        );";
        // 目标库（本机实时库）：一开始没有任何空间
        let target = Connection::open_in_memory().unwrap();
        target.execute_batch(schema).unwrap();
        // 包库：只有源账号那个「cad插件组」
        let pack = Connection::open_in_memory().unwrap();
        pack.execute_batch(schema).unwrap();
        pack.execute(
            "INSERT INTO spaces (id,user_id,device_id,name,create_folder_path,deleted_at,created_at,updated_at,source_kind)
             VALUES ('sp-in-pack','src-uid','dev','cad插件组','D:/spaces/x',-1,1,1,'user')",
            [],
        )
        .unwrap();

        let got = map_space_for_target(&target, Some(&pack), Some("sp-in-pack"), "dst-uid", 5000)
            .unwrap()
            .expect("应当为目标账号建一个同名空间");
        let (name, uid): (String, String) = target
            .query_row("SELECT name,user_id FROM spaces WHERE id=?1", [&got], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(name, "cad插件组", "分组名必须照抄源库里的名字，不能变成目录名");
        assert_eq!(uid, "dst-uid");

        // 对照：用错库（只给目标库当源）必然拿不到 —— 防止以后再写回这个 bug
        assert!(
            map_space_for_target(&target, None, Some("sp-in-pack"), "dst-uid", 6000)
                .unwrap()
                .is_none(),
            "目标库里没有这个 space id，不传 src_conn 就应当返回 None"
        );
    }

    /// 源行时间为 0 / NULL 时，时间字段回退写入时刻，不能把 0 原样抄进副本
    /// （否则副本永远排在列表最底、还永远被判「最旧」）。
    #[test]
    fn copy_row_falls_back_to_now_for_zero_timestamps() {
        let dir = temp_dir("copyrow-zero");
        let db = make_db(&dir);
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO sessions (id, cwd, user_id, title, created_at, updated_at, deleted_at)
             VALUES ('zero', 'D:/p', 'u1', '零时间', 0, NULL, NULL)",
            [],
        )
        .unwrap();
        let src = read_source_row(&conn, "zero").unwrap().expect("源行应存在");
        insert_copy_row(&conn, &src, "zero-copy", "u2", 77777, None, None).unwrap();
        let (created, updated): (i64, i64) = conn
            .query_row(
                "SELECT created_at, updated_at FROM sessions WHERE id='zero-copy'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(created, 77777, "源 created_at=0 应回退写入时刻");
        assert_eq!(updated, 77777, "源 updated_at=NULL 应回退写入时刻");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_uuid_insert_fails_instead_of_overwriting() {        let dir = temp_dir("dupid");
        let db = make_db(&dir);
        let conn = Connection::open(&db).unwrap();
        let src = read_source_row(&conn, "aaa").unwrap().unwrap();
        insert_copy_row(&conn, &src, "new-id", "u2", 1, None, None).unwrap();
        let err = insert_copy_row(&conn, &src, "new-id", "u2", 2, None, None).unwrap_err();
        assert!(!err.is_empty(), "同 id 二次插入必须失败，不能悄悄覆盖");
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM sessions WHERE id='new-id'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn soft_delete_only_touches_owned_live_rows() {
        let dir = temp_dir("softdel");
        let db = make_db(&dir);
        let conn = Connection::open(&db).unwrap();
        assert_eq!(soft_delete_row(&conn, "aaa", "u1", 555).unwrap(), 1);
        assert_eq!(row_deleted_at(&conn, "aaa"), Some(555));
        // 归属不符 → 0 行；已删除 → 0 行。
        assert_eq!(soft_delete_row(&conn, "aaa", "u2", 556).unwrap(), 0);
        assert_eq!(soft_delete_row(&conn, "bbb", "u1", 557).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_session_id_only_touches_the_given_id() {
        let cid = "aaa-bbb-ccc";
        let text = format!("会话 {cid} 开始\n另一段无关文本\n又提到 {cid} 一次");
        let out = replace_session_id(&text, cid, "zzz-yyy-xxx");
        assert!(!out.contains(cid), "源 id 必须全部替换掉");
        assert!(out.contains("另一段无关文本"), "无关文本不能被改动");
        assert_eq!(out.matches("zzz-yyy-xxx").count(), 2);
    }

    #[test]
    fn upsert_group_reuses_existing_group_and_replaces_target_member() {
        let mut store = LinkStore::default();
        let g1 = upsert_group(&mut store, "u1", "s1", "u2", "s2", 10);
        assert_eq!(store.groups.len(), 1);
        // 同组换目标副本：组不变，成员被替换而不是新增。
        let g2 = upsert_group(&mut store, "u1", "s1", "u2", "s3", 20);
        assert_eq!(g1, g2, "同一源会话必须复用同一个组");
        assert_eq!(store.groups[0].members.len(), 2);
        let target = member_for(&store.groups[0], "u2").unwrap();
        assert_eq!(target.session_id, "s3");
        // 不同源会话 → 新组。
        let g3 = upsert_group(&mut store, "u1", "s9", "u2", "s4", 30);
        assert_ne!(g1, g3);
        assert_eq!(store.groups.len(), 2);
        assert_eq!(store.version, LINK_STORE_VERSION);
    }

    #[test]
    fn safe_file_name_strips_windows_illegal_chars() {
        assert_eq!(safe_file_name("a/b\\c:d*e?f\"g<h>i|j"), "abcdefghij");
        assert_eq!(safe_file_name("   "), "会话");
        assert_eq!(safe_file_name(""), "会话");
        assert!(safe_file_name(&"长".repeat(200)).chars().count() <= 60);
    }

    #[test]
    fn render_markdown_includes_turns_and_tool_summary() {
        let turns = vec![workbuddy_source::WbTurn {
            user_text: "提问内容".into(),
            assistant_text: "回答内容".into(),
            events: vec![workbuddy_source::WbEvent {
                kind: "function_call".into(),
                name: "Read".into(),
                call_id: "c1".into(),
                status: String::new(),
                text: String::new(),
            }],
            created_at: 1,
            updated_at: 2,
        }];
        let md = render_markdown("标题", "cid-1", &turns);
        assert!(md.contains("# 标题"));
        assert!(md.contains("提问内容") && md.contains("回答内容"));
        assert!(md.contains("回合 1"));
        assert!(md.contains("`Read`"), "工具调用应出现在折叠块里");
    }

    #[test]
    fn link_store_roundtrip_and_unlink_lookup() {
        let tmp = temp_dir("links");
        let file = tmp.join("workbuddy-session-links.json");
        let mut store = LinkStore::default();
        upsert_group(&mut store, "u1", "s1", "u2", "s2", 1);
        let text = serde_json::to_string_pretty(&store).unwrap();
        std::fs::write(&file, text).unwrap();
        let back: LinkStore = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(back.groups.len(), 1);
        assert!(find_group_for(&back, "u1", "s1").is_some());
        assert!(find_group_for(&back, "u1", "nope").is_none());
        assert_eq!(member_for(&back.groups[0], "u2").unwrap().session_id, "s2");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ── 一键互通（全账号互相关联）的计划逻辑 ────────────────────────────────

    fn ws(
        id: &str,
        uid: &str,
        title: &str,
        digest: &str,
        updated: i64,
    ) -> workbuddy_source::WbSession {
        workbuddy_source::WbSession {
            id: id.to_string(),
            title: title.to_string(),
            cwd: "D:/p".to_string(),
            user_id: uid.to_string(),
            created_at: 1,
            updated_at: updated,
            model: "m".to_string(),
            deleted: false,
            has_body: true,
            pinned: false,
            body_bytes: 10,
            body_lines: 1,
            content_digest: digest.to_string(),
            question_count: 0,
            compare_basis: String::new(),
            dup_group: String::new(),
            is_newest: true,
            dup_note: String::new(),
            dup_relation: String::new(),
            space_id: String::new(),
            space_dangling: false,
        }
    }

    /// 核心判据：**已有同内容副本的账号只登记、不复制**，且那个副本不再当源。
    ///
    /// 少了这条，历史手动复制过的那批会话会被一键再复制一轮 —— 点几次多几批。
    #[test]
    fn link_plan_adopts_existing_twin_instead_of_copying_again() {
        let uids: Vec<String> = ["A", "B", "C"].iter().map(|s| s.to_string()).collect();
        // 同一段对话：A 上是最新副本，B 上是旧副本（都没登记过关联）。
        let a1 = ws("s-a1", "A", "方案讨论", "deadbeefdeadbeef", 300);
        let b1 = ws("s-b1", "B", "方案讨论", "deadbeefdeadbeef", 200);
        // 另一段对话，只有 C 有。
        let c1 = ws("s-c1", "C", "别的会话", "cafecafecafecafe", 100);
        let alive = vec![&a1, &b1, &c1]; // 已按 updated_at 倒序

        let store = LinkStore::default();
        let (plan, adopts, no_body, already) =
            plan_links(&alive, &uids, &store, 0, None, |_| Some(PathBuf::from("x.jsonl")));

        assert_eq!(no_body, 0);
        assert_eq!(already, 0);
        assert_eq!(adopts.len(), 1, "B 上的同内容副本应当被登记，而不是复制");
        assert_eq!(adopts[0].tgt_uid, "B");
        assert_eq!(adopts[0].tgt_cid, "s-b1");

        let flat: Vec<String> = plan
            .iter()
            .flat_map(|((s, d), v)| v.iter().map(move |i| format!("{s}->{d}:{}", i.cid)))
            .collect();
        assert!(
            !flat.iter().any(|x| x.starts_with("B->")),
            "被登记掉的副本不该再当源，否则会反向复制一轮：{flat:?}"
        );
        assert!(flat.contains(&"A->C:s-a1".to_string()), "A 的会话要补给 C");
        assert!(flat.contains(&"C->A:s-c1".to_string()), "C 的会话要补给 A");
        assert!(flat.contains(&"C->B:s-c1".to_string()), "C 的会话要补给 B");
        assert_eq!(flat.len(), 3, "只有真正缺副本的三条：{flat:?}");
    }

    /// 已经在同一关联组里的账号不再重复计划（幂等：反复点不会膨胀）。
    #[test]
    fn link_plan_skips_accounts_already_in_the_group() {
        let uids: Vec<String> = ["A", "B"].iter().map(|s| s.to_string()).collect();
        let a1 = ws("s-a1", "A", "t", "", 200);
        let b1 = ws("s-b1", "B", "t", "", 100);
        let store = LinkStore {
            version: LINK_STORE_VERSION,
            splits: Vec::new(),
            groups: vec![LinkGroup {
                id: "g1".to_string(),
                created_at: 1,
                members: vec![
                    LinkMember {
                        uid: "A".to_string(),
                        session_id: "s-a1".to_string(),
                        linked_at: 1,
                    },
                    LinkMember {
                        uid: "B".to_string(),
                        session_id: "s-b1".to_string(),
                        linked_at: 1,
                    },
                ],
            }],
        };
        let (plan, adopts, _, _) =
            plan_links(&[&a1, &b1], &uids, &store, 0, None, |_| Some(PathBuf::from("x.jsonl")));
        assert!(plan.is_empty(), "两个账号都已在组里，不该再复制");
        assert!(adopts.is_empty());
    }

    /// 没有正文文件的会话搬不过去：跳过并如实计数（不许假装成功）。
    #[test]
    fn link_plan_counts_sessions_without_body() {
        let uids: Vec<String> = ["A", "B"].iter().map(|s| s.to_string()).collect();
        let a1 = ws("s-a1", "A", "t", "", 100);
        let (plan, _, no_body, _) = plan_links(&[&a1], &uids, &LinkStore::default(), 0, None, |_| None);
        assert_eq!(no_body, 1);
        assert!(plan.is_empty());
    }

    // ── 切号勾选的默认值：同标题较旧副本不许默认勾 ──────────────────────────

    /// 「组内最新」必须按**本账号**的更新时间判，不能用全局 `is_newest`。
    ///
    /// 真机场景：账号 e925618e / fbd4139a 的「每日 AI 新闻推送」一组 2～6 条，
    /// 全局最新那份在别的账号里 ⇒ 组内全局标记全 false。若拿全局标记判「较旧」，
    /// 整组都不默认勾选，用户会以为关联同步失效。
    #[test]
    fn newest_by_group_uses_local_time_not_global_flag() {
        let rows = [
            ("每日 ai 新闻推送", "a", 100),
            ("每日 ai 新闻推送", "b", 300),
            ("每日 ai 新闻推送", "c", 200),
            ("", "x", 999), // 标题唯一：不参与分组
        ];
        let m = newest_by_group(&rows);
        assert_eq!(m.get("每日 ai 新闻推送").map(String::as_str), Some("b"));
        assert!(!m.contains_key(""), "空组键不是真实分组");
        // 时间相同取先出现的（不抖动）
        let tie = [("t", "first", 5), ("t", "second", 5)];
        assert_eq!(newest_by_group(&tie).get("t").map(String::as_str), Some("first"));
    }

    /// 定时任务每次运行都建同名会话，一个号里能有 5 份「每日 AI 推送」。
    ///
    /// 判据必须落在 `default_checked()` 这一个出口上，否则「界面默认勾了 5 份」与
    /// 「后端只同步 1 份」会各说一套 —— 用户看到的就是「切完号会话重复出现多次」。
    #[test]
    fn dup_older_copy_is_not_checked_by_default() {
        // 已关联 + 有正文 + 最新 → 勾
        assert!(default_checked(SwitchLinkState::Linked, true, false));
        assert!(default_checked(SwitchLinkState::Missing, true, false));
        assert!(default_checked(SwitchLinkState::Twin, true, false));
        // 同组较旧 → 一律不勾（即使已关联），想同步由用户手动勾
        assert!(!default_checked(SwitchLinkState::Linked, true, true));
        assert!(!default_checked(SwitchLinkState::Twin, true, true));
        // 没关联 / 没正文 → 本来就不勾
        assert!(!default_checked(SwitchLinkState::Unlinked, true, false));
        assert!(!default_checked(SwitchLinkState::Linked, false, false));
    }

    // ── 关联「断开」的两条判据 ───────────────────────────────────────────────

    /// 组员的会话已经不在了（客户端清理 / 删库）⇒ 必须允许**重建**，否则这一组
    /// 会永远卡在「关联断开」，谁也不会再去补。
    #[test]
    fn dead_member_allows_rebuild() {
        let uids: Vec<String> = ["A", "B"].iter().map(|s| s.to_string()).collect();
        let a1 = ws("s-a1", "A", "方案讨论", "aaa", 300);
        let alive = vec![&a1];
        // 关联组里记着 A→B，但那份副本 s-gone 已经不在库里了。
        let store = LinkStore {
            version: LINK_STORE_VERSION,
            splits: Vec::new(),
            groups: vec![LinkGroup {
                id: "g1".into(),
                created_at: 1,
                members: vec![
                    LinkMember { uid: "A".into(), session_id: "s-a1".into(), linked_at: 1 },
                    LinkMember { uid: "B".into(), session_id: "s-gone".into(), linked_at: 1 },
                ],
            }],
        };
        let (plan, adopts, _, _) =
            plan_links(&alive, &uids, &store, 0, None, |_| Some(PathBuf::from("x.jsonl")));
        assert!(adopts.is_empty());
        assert_eq!(
            plan.get(&("A".to_string(), "B".to_string())).map(|v| v.len()),
            Some(1),
            "死掉的成员不该挡住重建"
        );
    }

    /// 成员还在（哪怕软删）：不复活，保持老语义「删除等于没删」。
    #[test]
    fn deleted_member_is_not_revived() {
        let uids: Vec<String> = ["A", "B"].iter().map(|s| s.to_string()).collect();
        let a1 = ws("s-a1", "A", "方案讨论", "aaa", 300);
        let b1 = ws("s-b1", "B", "方案讨论", "aaa", 200);
        let alive = vec![&a1, &b1];
        let store = LinkStore {
            version: LINK_STORE_VERSION,
            splits: Vec::new(),
            groups: vec![LinkGroup {
                id: "g1".into(),
                created_at: 1,
                members: vec![
                    LinkMember { uid: "A".into(), session_id: "s-a1".into(), linked_at: 1 },
                    LinkMember { uid: "B".into(), session_id: "s-b1".into(), linked_at: 1 },
                ],
            }],
        };
        let (plan, adopts, _, _) =
            plan_links(&alive, &uids, &store, 0, None, |_| Some(PathBuf::from("x.jsonl")));
        assert!(plan.is_empty() && adopts.is_empty(), "已有关联的组不该再动");
    }

    /// 勾选模式：只有被勾中的源会话参与，其余一个字节都不碰。
    #[test]
    fn only_sessions_limits_sources() {
        let uids: Vec<String> = ["A", "B"].iter().map(|s| s.to_string()).collect();
        let a1 = ws("s-a1", "A", "勾中的", "aaa", 300);
        let a2 = ws("s-a2", "A", "没勾的", "bbb", 200);
        let alive = vec![&a1, &a2];
        let mut sel = std::collections::HashSet::new();
        sel.insert("s-a1".to_string());
        let (plan, _, _, _) = plan_links(
            &alive,
            &uids,
            &LinkStore::default(),
            0,
            Some(&sel),
            |_| Some(PathBuf::from("x.jsonl")),
        );
        let items: Vec<&CopyItem> = plan.values().flatten().collect();
        assert_eq!(items.len(), 1, "只有勾中的那一条");
        assert_eq!(items[0].cid, "s-a1");
    }

    // ── 内容同步：只在「纯追加」时改写 ──────────────────────────────────────

    fn write_lines(path: &Path, lines: &[&str]) {
        std::fs::write(path, lines.join("\n") + "\n").unwrap();
    }

    #[test]
    fn body_relation_tells_identical_prefix_and_diverge() {
        let dir = temp_dir("rel");
        let src = dir.join("src.jsonl");
        let tgt = dir.join("tgt.jsonl");

        // 两份内容相同，但各自带自己的会话 id → 归一化后应当判 Identical。
        write_lines(&src, &["{\"id\":\"SID-SRC\",\"t\":\"a\"}", "{\"t\":\"b\"}"]);
        write_lines(&tgt, &["{\"id\":\"SID-TGT\",\"t\":\"a\"}", "{\"t\":\"b\"}"]);
        assert_eq!(
            body_relation(&src, "SID-SRC", &tgt, "SID-TGT").unwrap(),
            BodyRelation::Identical
        );

        // 源多一行 → 目标是前缀，可安全追加。
        write_lines(&src, &["l1", "l2", "l3"]);
        write_lines(&tgt, &["l1", "l2"]);
        assert_eq!(
            body_relation(&src, "SID-SRC", &tgt, "SID-TGT").unwrap(),
            BodyRelation::Prefix
        );

        // 目标里也有源没有的内容 → 有分歧，绝不能覆盖。
        write_lines(&tgt, &["l1", "l2", "目标独有的"]);
        assert_eq!(
            body_relation(&src, "SID-SRC", &tgt, "SID-TGT").unwrap(),
            BodyRelation::Diverge
        );

        // 中途不同也算分歧。
        write_lines(&tgt, &["l1", "改了"]);
        assert_eq!(
            body_relation(&src, "SID-SRC", &tgt, "SID-TGT").unwrap(),
            BodyRelation::Diverge
        );
    }

    /// 改写后正文里的会话 id 必须换成目标 id（否则目标账号打开会串到源会话）。
    #[test]
    fn overwrite_body_rewrites_session_id() {
        let dir = temp_dir("ovr");
        let src = dir.join("src.jsonl");
        let tgt = dir.join("tgt.jsonl");
        write_lines(&src, &["{\"id\":\"SRC\"}", "{\"t\":\"next\"}"]);
        write_lines(&tgt, &["{\"id\":\"TGT\"}"]);
        let n = overwrite_body_from(&src, "SRC", &tgt, "TGT").unwrap();
        assert_eq!(n, 2);
        let text = std::fs::read_to_string(&tgt).unwrap();
        assert!(text.contains("TGT") && !text.contains("SRC"), "{text}");
        assert!(text.contains("next"));
    }

    /// 回归（2026-11-28 用户实测）：跨机导入会话包必须成功。
    ///
    /// 包里的会话 id 属于**另一台机器**，在本机库里 `SELECT *` 必然查不到；
    /// 早期版本拿目标库去读源行 ⇒ 每次导入都以「会话 <id> 在库里没有对应行」告终
    /// （回滚 0 条，等于一次都没成功）。源行只能从包里的 `pack.db` 读。
    #[test]
    fn pack_import_reads_source_row_from_pack_db() {
        let _g = WB_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = temp_dir("packimport");
        // 本机目标库：只有 aaa / bbb，没有包里的 pack-1。
        let _ = make_db(&root);
        std::fs::create_dir_all(root.join("projects")).unwrap();

        let pack_dir = root.join("pack");
        let chats = pack_dir.join("chats");
        std::fs::create_dir_all(chats.join("ws")).unwrap();
        let pack_db = pack_dir.join("pack.db");
        {
            let c = Connection::open(&pack_db).unwrap();
            c.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY, cwd TEXT, user_id TEXT, title TEXT,
                    created_at INTEGER, updated_at INTEGER, deleted_at INTEGER, space_id TEXT
                );",
            )
            .unwrap();
            c.execute(
                "INSERT INTO sessions (id, cwd, user_id, title, created_at, updated_at, space_id)
                 VALUES ('pack-1', 'D:/ws', 'src-u', '来自包', 10, 20, 'sp-of-src')",
                [],
            )
            .unwrap();
        }
        let body = chats.join("ws").join("pack-1.jsonl");
        std::fs::write(&body, "{\"id\":\"pack-1\"}\n{\"t\":\"hi\"}\n").unwrap();

        // 写入位置随数据根：指到临时目录，绝不碰真实 ~/.workbuddy。
        std::env::set_var("TWIN_WB_DATA_ROOT", &root);
        let outcome = (|| -> Result<(Vec<String>, Vec<PathBuf>), String> {
            let conn = open_rw(&db_path())?;
            let pack_conn = Connection::open_with_flags(
                &pack_db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(|e| e.to_string())?;
            let plan = vec![CopyItem {
                cid: "pack-1".to_string(),
                title: "来自包".to_string(),
                src_path: body.clone(),
            }];
            let mut store = LinkStore::default();
            let mut rows = Vec::new();
            let mut files = Vec::new();
            write_copies(
                &conn,
                &mut store,
                "src-u",
                "dst-u",
                &plan,
                777,
                &Default::default(),
                &mut rows,
                &mut files,
                Some(&chats),
                Some(&pack_conn),
                None,
            )?;
            // 写后核对：新行归属目标账号、标题保留。
            let (owner, title): (String, String) = conn
                .query_row(
                    "SELECT user_id, title FROM sessions WHERE id = ?1",
                    [rows[0].as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| e.to_string())?;
            if owner != "dst-u" || title != "来自包" {
                return Err(format!("副本行不对：owner={owner} title={title}"));
            }
            Ok((rows, files))
        })();
        std::env::remove_var("TWIN_WB_DATA_ROOT");

        let (rows, files) = outcome.expect("从包库读源行不应失败");
        assert_eq!(rows.len(), 1, "应当写入 1 条新会话行");
        assert_eq!(files.len(), 1, "应当落 1 份新正文");
        // 正文按包里 <工作区>/ 归位，且会话 id 已换成新 id。
        assert!(
            files[0].ends_with(Path::new("ws").join(format!("{}.jsonl", rows[0]))),
            "正文应落在 projects/ws/ 下：{}",
            files[0].display()
        );
        let text = std::fs::read_to_string(&files[0]).unwrap();
        assert!(!text.contains("pack-1") && text.contains(&rows[0]), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 工作区目录名必须与客户端逐字一致(客户端 5.12.1 `normalizeWorkspacePathBase`)。
    ///
    /// ⚠️ 这些期望值**不是推导出来的**，是从本机 `~/.workbuddy/projects/` 反查到的实测对应
    /// （按会话 id 找到正文文件所在目录）。空格保留、大小写不动、连续分隔符折成一个。
    #[test]
    fn workspace_dir_name_matches_client() {
        assert_eq!(workspace_dir_name("D:/htw/签到"), "D-htw-签到");
        assert_eq!(workspace_dir_name("D:\\工具包\\rea"), "D-工具包-rea");
        assert_eq!(workspace_dir_name("D:/Glodon/SzDl2023"), "D-Glodon-SzDl2023");
        assert_eq!(
            workspace_dir_name("D:/Program Files/DnnBIM/eicad"),
            "D-Program Files-DnnBIM-eicad",
            "空格必须保留"
        );
        assert_eq!(
            workspace_dir_name("C:/Users/11970/WorkBuddy/2026-10-27-22-07-54"),
            "C-Users-11970-WorkBuddy-2026-10-27-22-07-54"
        );
        // 连续分隔符折成一个 + 首尾 '-' 去掉。
        assert_eq!(workspace_dir_name("D:\\\\a//b"), "D-a-b");
        // 超长路径：截断到 180 字节 + '-' + djb2 base36（客户端兜底）。
        let long = format!("D:/{}/深", "x".repeat(240));
        let name = workspace_dir_name(&long);
        assert!(name.len() < 255, "必须压到 255 字节内：{}", name.len());
        assert!(name.contains('-'), "超长时应带 hash 后缀：{name}");
    }

    /// 跨设备导入：指定本机路径后，行的 `cwd` 与正文目录必须同时改。
    ///
    /// 只改一个会出现「客户端按 cwd 推导目录 → 找不到正文」的空会话。
    #[test]
    fn pack_import_remaps_workspace_path() {
        let _g = WB_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let root = temp_dir("packremap");
        let _ = make_db(&root);
        std::fs::create_dir_all(root.join("projects")).unwrap();

        let pack_dir = root.join("pack");
        let chats = pack_dir.join("chats");
        std::fs::create_dir_all(chats.join("old-ws")).unwrap();
        let pack_db = pack_dir.join("pack.db");
        {
            let c = Connection::open(&pack_db).unwrap();
            c.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY, cwd TEXT, user_id TEXT, title TEXT,
                    created_at INTEGER, updated_at INTEGER, deleted_at INTEGER
                );",
            )
            .unwrap();
            c.execute(
                "INSERT INTO sessions (id, cwd, user_id, title, created_at, updated_at)
                 VALUES ('pack-2', 'D:/old/ws', 'src-u', '跨机会话', 10, 20)",
                [],
            )
            .unwrap();
        }
        let body = chats.join("old-ws").join("pack-2.jsonl");
        std::fs::write(&body, "{\"id\":\"pack-2\"}\n").unwrap();

        std::env::set_var("TWIN_WB_DATA_ROOT", &root);
        let outcome = (|| -> Result<(String, PathBuf), String> {
            let conn = open_rw(&db_path())?;
            let pack_conn = Connection::open_with_flags(
                &pack_db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(|e| e.to_string())?;
            let plan = vec![CopyItem {
                cid: "pack-2".to_string(),
                title: "跨机会话".to_string(),
                src_path: body.clone(),
            }];
            let mut map = std::collections::HashMap::new();
            map.insert("D:/old/ws".to_string(), "D:/本机/新项目".to_string());
            let mut store = LinkStore::default();
            let mut rows = Vec::new();
            let mut files = Vec::new();
            write_copies(
                &conn,
                &mut store,
                "src-u",
                "dst-u",
                &plan,
                777,
                &Default::default(),
                &mut rows,
                &mut files,
                Some(&chats),
                Some(&pack_conn),
                Some(&map),
            )?;
            let cwd: String = conn
                .query_row("SELECT cwd FROM sessions WHERE id = ?1", [rows[0].as_str()], |r| r.get(0))
                .map_err(|e| e.to_string())?;
            Ok((cwd, files[0].clone()))
        })();
        std::env::remove_var("TWIN_WB_DATA_ROOT");

        let (cwd, file) = outcome.expect("改工作区路径不应失败");
        assert_eq!(cwd, "D:/本机/新项目", "行里的 cwd 必须是本机路径");
        assert!(
            file.ends_with(Path::new("D-本机-新项目").join(file.file_name().unwrap())),
            "正文必须落在新路径推导出的目录：{}",
            file.display()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
