//! Trae 会话记录导出（移植自 trae-session-export/trae_web.py）。
//!
//! 输入是解密库（`trae_decrypt` 产出的明文 SQLite），输出对话 Markdown 与批量 zip。
//! 覆盖：会话列表、会话信息、对话解析（user / assistant 交替）、单会话导出、批量打包。

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::Serialize;
use serde_json::{json, Value};

use crate::modules::trae_discover::get_client;

/// 解密库路径：`<工具目录>/trae/decrypted/<clientKey>.db`。
pub fn decrypted_db_path(client_key: &str) -> PathBuf {
    crate::modules::config::data_dir(crate::modules::config::DataKind::Cache).join("trae").join("decrypted").join(format!("{client_key}.db"))
}

/// 解密快照的元信息文件。
pub fn snapshot_meta_path(client_key: &str) -> PathBuf {
    crate::modules::config::data_dir(crate::modules::config::DataKind::Cache)
        .join("trae")
        .join("decrypted")
        .join(format!("{client_key}.db.meta.json"))
}

/// 「读取视图」明文路径：实时库 WAL 有待合并帧时，用快照的**副本**合并 WAL，
/// 保证快照本体始终是「实时库的纯解密结果」（导入流程把它当作差异比对的基准）。
pub fn decrypted_view_path(client_key: &str) -> PathBuf {
    crate::modules::config::data_dir(crate::modules::config::DataKind::Cache)
        .join("trae")
        .join("decrypted")
        .join(format!("{client_key}.view.db"))
}

/// 把**旧位置**的解密副本搬到当前缓存根下（换盘后用）。
///
/// 为什么需要单独一个动作：`data_dir(Cache)` 只决定**新文件写到哪里**，不会搬已有文件
/// （搬几十万文件是另一件事，中途失败会留下半套数据）。但对解密副本来说不搬的代价很实在：
/// 用户改了缓存目录，Trae 会话页仍显示旧的 1 GB 文件，还得重新解密一次才能用新路径。
///
/// 只搬「默认位置 → 当前缓存根」这一个方向，且**目标已存在就跳过**（不覆盖）。
/// 同盘时 `rename` 是毫秒级；跨盘退化成复制 + 删除。
pub fn move_decrypted_to_cache_root(client_key: &str) -> Result<serde_json::Value, String> {
    // ⚠️ 这里要的是**默认位置**（`store_dir`），不是 `data_dir(Cache)` ——
    // 搬的正是「以前写在默认位置、现在该去新缓存根」的那份。
    let old_dir = crate::modules::config::store_dir().join("trae").join("decrypted");
    let new_dir = decrypted_db_path(client_key)
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or("无法解析缓存根目录")?;
    if old_dir == new_dir {
        return Ok(serde_json::json!({
            "ok": true, "moved": 0, "bytes": 0,
            "note": "缓存目录就是默认位置，无需搬移",
        }));
    }
    std::fs::create_dir_all(&new_dir).map_err(|e| format!("创建目标目录失败：{e}"))?;

    let mut moved = 0usize;
    let mut bytes = 0u64;
    let mut skipped: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    // 只搬这个客户端自己的文件（快照 / 元信息 / 读取视图 / 视图来源标记）。
    // 不能整目录搬 —— 目录里还有别的客户端的快照，各自可能指向不同缓存根。
    //
    // ⚠️ `.view.json` 必须一起搬：它现在也落在缓存根下（见 `view_meta_path`），
    // 漏掉就会「数据搬走了、来源标记还留在旧盘」，下次读取要么白判一次、
    // 要么在旧位置留个永不再用的孤儿文件。
    for name in [
        format!("{client_key}.db"),
        format!("{client_key}.db.meta.json"),
        format!("{client_key}.view.db"),
        format!("{client_key}.view.json"),
    ] {
        let src = old_dir.join(&name);
        if !src.is_file() {
            continue;
        }
        let dst = new_dir.join(&name);
        if dst.exists() {
            skipped.push(name);
            continue;
        }
        let size = std::fs::metadata(&src).map(|m| m.len()).unwrap_or(0);
        match std::fs::rename(&src, &dst) {
            Ok(()) => {
                moved += 1;
                bytes += size;
            }
            Err(_) => {
                // 跨盘 rename 会失败（EXDEV）：复制过去再删源。
                match std::fs::copy(&src, &dst) {
                    Ok(n) => {
                        let _ = std::fs::remove_file(&src);
                        moved += 1;
                        bytes += n;
                    }
                    Err(e) => failed.push(format!("{name}: {e}")),
                }
            }
        }
    }

    Ok(serde_json::json!({
        "ok": true,
        "moved": moved,
        "bytes": bytes,
        "skipped": skipped,
        "failed": failed,
        "from": old_dir.to_string_lossy(),
        "to": new_dir.to_string_lossy(),
        "note": "只搬当前客户端的解密副本；别的客户端的快照各自处理",
    }))
}

/// 实时库当前状态的签名。Trae 的库跑在 WAL 模式，**未 checkpoint 前实时库文件字节不变**，
/// 所以「大小 + mtime + 首页 salt + 首页关键字段」一致 ⇒ 解密快照依然等于 `decrypt(实时库)`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrcSignature {
    pub size: u64,
    pub mtime_ns: u64,
    pub salt_hex: String,
    pub change_counter: u32,
    pub page_count: u32,
    pub schema_cookie: u32,
}

/// 解密快照的元信息（持久化在 `decrypted/<key>.db.meta.json`）。
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct SnapshotMeta {
    pub client_key: String,
    pub src_size: u64,
    pub src_mtime_ns: u64,
    pub salt_hex: String,
    pub hdr_change_counter: u32,
    pub hdr_page_count: u32,
    pub hdr_schema_cookie: u32,
    pub pages: u64,
    pub created_ms: i64,
    pub tables: Vec<crate::modules::trae_decrypt::TableStat>,
}

impl SnapshotMeta {
    fn to_signature(&self) -> SrcSignature {
        SrcSignature {
            size: self.src_size,
            mtime_ns: self.src_mtime_ns,
            salt_hex: self.salt_hex.clone(),
            change_counter: self.hdr_change_counter,
            page_count: self.hdr_page_count,
            schema_cookie: self.hdr_schema_cookie,
        }
    }
}

fn mtime_ns(md: &std::fs::Metadata) -> u64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn hex16(b: &[u8; 16]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(32);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

/// 读取实时库的签名（首页 HMAC 校验通过才算有效）。
pub fn src_signature(client_key: &str) -> Option<SrcSignature> {
    let client = get_client(client_key)?;
    let db = crate::modules::trae_discover::database_path(client);
    let md = std::fs::metadata(&db).ok()?;
    let key_hex = crate::modules::trae_memory_scan::load_saved_key(client_key)?;
    let key = crate::modules::trae_decrypt::hex_to_bytes(&key_hex);
    let (salt, plain1, size) = crate::modules::trae_decrypt::read_plain_page1(&db, &key)?;
    let be32 = |o: usize| u32::from_be_bytes([plain1[o], plain1[o + 1], plain1[o + 2], plain1[o + 3]]);
    Some(SrcSignature {
        size,
        mtime_ns: mtime_ns(&md),
        salt_hex: hex16(&salt),
        change_counter: be32(24),
        page_count: {
            let pc = be32(28);
            // 头里的页数为 0 时（旧式写法）以文件大小为准
            if pc == 0 { (size / 4096) as u32 } else { pc }
        },
        schema_cookie: be32(40),
    })
}

pub fn read_snapshot_meta(client_key: &str) -> Option<SnapshotMeta> {
    let text = std::fs::read_to_string(snapshot_meta_path(client_key)).ok()?;
    serde_json::from_str::<SnapshotMeta>(&text).ok()
}

pub fn write_snapshot_meta(client_key: &str, meta: &SnapshotMeta) {
    let p = snapshot_meta_path(client_key);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string(meta) {
        let _ = std::fs::write(p, text);
    }
}

/// 丢弃元信息：快照内容不再可信时调用（下次使用会重新解密）。
pub fn drop_snapshot_meta(client_key: &str) {
    let _ = std::fs::remove_file(snapshot_meta_path(client_key));
}

/// 写库后的**统一失效出口**：按实时库路径认出是哪个 Trae 客户端，丢弃它的解密快照元信息。
///
/// 由 [`crate::modules::trae_backup::swap_in_place`] 在替换成功后调用 ——
/// 那里是**所有**写库操作（同步 / 导入 / 删除 / 会话编辑 / 轨迹）的唯一出口。
///
/// ⚠️⚠️ 为什么必须这么收口：快照元信息记着实时库的 `size / mtime / change-counter`，
/// 库被换掉后元信息就过期了。谁在读之前没重新解密，读到的就是**写入前**的会话。
/// 2026-12-01 实测的坏结果：在关联会话里点「以此为准」同步完、立刻打开切号弹窗，
/// 弹窗里还是旧内容，用户照着又同步一次，把刚写好的新内容盖了回去。
/// 逐个调用点补 `drop_snapshot_meta` 已经漏过（同步这条就漏了），所以按路径统一失效。
///
/// 认不出是哪个客户端（例如 WorkBuddy 的库）时**什么都不做**，不误删别人的快照。
pub fn invalidate_for_live_db(live: &Path) {
    let norm = |p: &Path| p.to_string_lossy().to_lowercase().replace('/', "\\");
    let want = norm(live);
    for c in crate::modules::trae_discover::CLIENTS.iter() {
        if norm(&crate::modules::trae_discover::database_path(c)) == want {
            drop_snapshot_meta(c.key);
            // 读取视图（`.view.db`）是快照的副本，元信息也一并丢掉：
            // 它自己的 provenance 判据能兜住，但留着旧标记只会让人以为还能用。
            let _ = std::fs::remove_file(view_meta_path(c.key));
            return;
        }
    }
}

/// 快照是否仍是「实时库的纯解密结果」。
pub fn snapshot_is_current(client_key: &str, snap: &Path, meta: &SnapshotMeta) -> bool {
    if meta.client_key != client_key {
        return false;
    }
    let Some(sig) = src_signature(client_key) else {
        return false;
    };
    if sig != meta.to_signature() {
        return false;
    }
    match std::fs::metadata(snap) {
        Ok(md) => md.len() == meta.pages * 4096,
        Err(_) => false,
    }
}

/// 确保解密快照可用且与实时库一致。
///
/// - 一致（签名相同）→ **零解密**直接复用，返回 `reused = true`；
/// - 不一致 → 重新解密并写元信息。
///
/// 为避免「解密期间实时库被客户端改写」导致快照与签名不符，最多重试 3 次，
/// 每次都在解密前后各取一次签名，只有前后一致才落盘元信息。
pub fn ensure_decrypted(
    client_key: &str,
    on_progress: Option<&dyn Fn(&str)>,
) -> Result<EnsureOutcome, String> {
    let t0 = std::time::Instant::now();
    let client = get_client(client_key).ok_or("未知客户端")?;
    let db = crate::modules::trae_discover::database_path(client);
    if !db.exists() {
        return Err(format!("未找到实时库：{}", db.display()));
    }
    let out = decrypted_db_path(client_key);

    if out.exists() {
        if let Some(meta) = read_snapshot_meta(client_key) {
            if snapshot_is_current(client_key, &out, &meta) {
                return Ok(EnsureOutcome {
                    reused: true,
                    path: out.to_string_lossy().into_owned(),
                    pages: meta.pages,
                    tables: meta.tables,
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                });
            }
        }
    }

    let key = crate::modules::trae_memory_scan::load_saved_key(client_key)
        .ok_or("没有已存密钥，请先运行「扫描密钥并解密」")?;
    let mut last_err: Option<String> = None;
    for attempt in 1..=3 {
        let before = src_signature(client_key);
        let rep = match crate::modules::trae_decrypt::decrypt_database(&db, &key, &out, on_progress) {
            Ok(r) => r,
            Err(e) => return Err(e),
        };
        let after = src_signature(client_key);
        match (before, after) {
            (Some(b), Some(a)) if b == a => {
                let tables = rep.tables.clone();
                write_snapshot_meta(
                    client_key,
                    &SnapshotMeta {
                        client_key: client_key.to_string(),
                        src_size: a.size,
                        src_mtime_ns: a.mtime_ns,
                        salt_hex: a.salt_hex.clone(),
                        hdr_change_counter: a.change_counter,
                        hdr_page_count: a.page_count,
                        hdr_schema_cookie: a.schema_cookie,
                        pages: rep.pages,
                        created_ms: crate::modules::config::now_ms(),
                        tables: rep.tables,
                    },
                );
                return Ok(EnsureOutcome {
                    reused: false,
                    path: out.to_string_lossy().into_owned(),
                    pages: rep.pages,
                    tables,
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                });
            }
            _ => {
                last_err = Some("实时库在解密期间被客户端改写".into());
                if let Some(cb) = on_progress {
                    cb(&format!("实时库在解密期间发生变化，重试第 {attempt} 次…"));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "解密失败".into()))
}

#[derive(Debug, Clone, Serialize)]
pub struct EnsureOutcome {
    /// 是否直接复用了已有快照（true = 本次没有做整库解密）。
    pub reused: bool,
    pub path: String,
    pub pages: u64,
    pub tables: Vec<crate::modules::trae_decrypt::TableStat>,
    pub elapsed_ms: u64,
}

/// 把一份「刚刚写进实时库的明文」提升为新快照（导入 / 删除成功后调用）。
///
/// 调用前提：实时库已经替换完毕、客户端已退出，且 `plain` 就是新库的完整明文
/// （`write_db_incremental` 保证逐页一致）。提升后元信息立即与新库对齐，
/// 后续读取无需再解密。
pub fn promote_snapshot(client_key: &str, plain: &Path) -> Result<(), String> {
    let snap = decrypted_db_path(client_key);
    if let Some(dir) = snap.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建快照目录失败: {e}"))?;
    }
    if snap.exists() {
        let _ = std::fs::remove_file(&snap);
    }
    std::fs::rename(plain, &snap).map_err(|e| format!("提升快照失败: {e}"))?;
    // 与实时库签名对齐；对不上就丢元信息，下次重新解密（宁可慢，不可错）
    match src_signature(client_key) {
        Some(sig) => {
            let pages = std::fs::metadata(&snap).map(|m| m.len() / 4096).unwrap_or(0);
            let tables = crate::modules::trae_decrypt::list_tables(&snap);
            let meta = SnapshotMeta {
                client_key: client_key.to_string(),
                src_size: sig.size,
                src_mtime_ns: sig.mtime_ns,
                salt_hex: sig.salt_hex,
                hdr_change_counter: sig.change_counter,
                hdr_page_count: sig.page_count,
                hdr_schema_cookie: sig.schema_cookie,
                pages,
                created_ms: crate::modules::config::now_ms(),
                tables,
            };
            write_snapshot_meta(client_key, &meta);
            if !snapshot_is_current(client_key, &snap, &meta) {
                drop_snapshot_meta(client_key);
            }
        }
        None => drop_snapshot_meta(client_key),
    }
    Ok(())
}

/// 导出目录：`<导出根>/trae/export/`（导出根见「设置 → 数据目录」）。
///
/// ⚠️ 必须走 `data_dir(Exports)`：写死 `store_dir()` 时用户在设置里改的导出目录
/// 对这里无效，界面还照样显示 C 盘路径（2026-11-29 issue #26）。
pub fn export_dir() -> PathBuf {
    crate::modules::config::data_subdir(crate::modules::config::DataKind::Exports, &["trae", "export"])
}

/// 整库备份目录（删除会话前）。
pub fn backup_dir() -> PathBuf {
    crate::modules::config::data_subdir(crate::modules::config::DataKind::Backups, &["trae", "backup"])
}

/// 会话回收站目录（删除会话后文件移入，可恢复）。
pub fn deleted_sessions_dir() -> PathBuf {
    crate::modules::config::data_subdir(
        crate::modules::config::DataKind::Trash,
        &["trae", "deleted_sessions"],
    )
}

/// 分批导入（`trae_import`）的整库备份目录。
pub fn import_backup_dir() -> PathBuf {
    crate::modules::config::data_subdir(
        crate::modules::config::DataKind::Backups,
        &["trae", "import_backup"],
    )
}

/// WorkBuddy → Trae 导入的整库备份目录。
pub fn wb_import_backup_dir() -> PathBuf {
    crate::modules::config::data_subdir(
        crate::modules::config::DataKind::Backups,
        &["workbuddy_import_backup"],
    )
}

/// WorkBuddy → WorkBuddy（导入清单）与「导出前整库备份」的目录。
pub fn wb_export_backup_dir() -> PathBuf {
    crate::modules::config::data_subdir(
        crate::modules::config::DataKind::Backups,
        &["workbuddy_export_backup"],
    )
}

/// Trae 的**工作临时目录**（解密副本、回写中间产物）：`<缓存根>/trae/<name>`。
///
/// 这些目录都可随时重建，属于「缓存」那一类。⚠️ 新增临时目录一律走这里，
/// 别再 `store_dir().join("trae").join(..)` —— 那样会绕过用户的缓存目录设置，
/// 把几十 MB 的中间产物继续堆在 C 盘。
pub fn work_dir(name: &str) -> PathBuf {
    crate::modules::config::data_subdir(crate::modules::config::DataKind::Cache, &["trae", name])
}

/// 递归统计一个路径的字节数（文件即自身大小，目录累加）。
pub(crate) fn path_size(p: &Path) -> u64 {
    let Ok(md) = std::fs::metadata(p) else {
        return 0;
    };
    if md.is_file() {
        return md.len();
    }
    let Ok(rd) = std::fs::read_dir(p) else {
        return 0;
    };
    rd.flatten().map(|e| path_size(&e.path())).sum()
}

/// 从备份条目名解析出 `(归属客户端, 时间戳)` 分组键。
///
/// 四类实测命名都能覆盖：
/// 1. `trae-cn_before_delete_20261004_183502.db.bak`（删除会话前的整库备份，含 `-wal`/`-shm` 兄弟文件）
/// 2. `trae-cn_before_edit_20261011_202233.db.bak`（编辑回合前的整库备份，同上）
/// 3. `solo-cn-20261004-194801`（`trae/import_backup`、`workbuddy_import_backup` 的子目录）
/// 4. `20261011-205734`（`workbuddy_export_backup` 的子目录：**不带客户端前缀**）
///
/// ⚠️⚠️ **两个坑（T62 的根因，改这条必须同时想到）**：
///
/// **(a) 动作词不止 `delete_`**：T62 前的实现只认 `_before_delete_`，「编辑前备份」掉进第 3 项
/// 那个 `-` 分支 —— 而它的时间戳用 `_` 分隔、整名里只有客户端 key 里那一个 `-`
/// （`trae-cn_before_edit_20261010_194737.db.bak` 只有 2 段）⇒ 进不了「≥3 段」的判据 ⇒
/// 每份备份自成一个 `(owner, stamp)` 组 ⇒ `prune_backups(dir, 1)` **一批都删不掉**。
/// 实测后果：`~/.twin-switch/trae/backup` 里 `_before_edit_*` 堆到 15 份 × 378 MB ≈ 5.3 GB
/// （同一目录里 `_before_delete_*` 只有 1 份，完全正常 —— 这就是「为什么只有编辑后的备份清不掉」）。
///
/// **(b) 有些条目名里根本没有客户端前缀**：`workbuddy_export_backup` 下就是光秃秃的
/// `20261011-205734`。那时 owner 必须取**整个目录**（用空串表示），不能让「条目名」当 owner ——
/// 否则每一批都自成一组的「最新一批」，永远命中安全网、**永远不被清理**。
///
/// **(c) 认不出来的名字同样要归「整个目录」**（T66 补）：历史遗留的 `heal-1791298713`
/// 曾经「自己当 owner、stamp 留空」，等于每份都自成一个只有 1 批的组 ⇒ 一份都删不掉。
/// 见下面分支 ④ 的注释。
pub(crate) fn backup_owner_and_stamp(entry_name: &str) -> (String, String) {
    // ① 「<客户端>_before_<动作>_<YYYYMMDD_HHMMSS>…」
    if let Some(pos) = entry_name.find("_before_") {
        let owner = entry_name[..pos].to_string();
        let rest = &entry_name[pos + "_before_".len()..];
        // 跳过动作词（`delete_` / `edit_`），后面才是 `YYYYMMDD_HHMMSS`
        let rest = rest.split_once('_').map(|(_, tail)| tail).unwrap_or(rest);
        // `YYYYMMDD_HHMMSS` 共 15 个字符
        let stamp: String = rest.chars().take(15).collect();
        return (owner, stamp);
    }
    // ② 「<客户端>-<YYYYMMDD>-<HHMMSS>」
    let parts: Vec<&str> = entry_name.split('-').collect();
    if parts.len() >= 3 {
        let n = parts.len();
        let stamp = format!("{}-{}", parts[n - 2], parts[n - 1]);
        let owner = parts[..n - 2].join("-");
        return (owner, stamp);
    }
    // ③ 光秃秃的时间戳 ⇒ 归到「整个目录」这一组
    if looks_like_stamp(entry_name) {
        return (String::new(), entry_name.to_string());
    }
    // ④ 认不出来的名字（历史遗留：`heal-1791298713` 这种中间产物目录）
    //    ⇒ **也归到「整个目录」这一组**，并把整名当 stamp。
    //
    // ⚠️⚠️ 这里**绝不能**「自己当 owner、stamp 留空」。老实现就是这么写的，后果是：
    // 每个名字 ⇒ 一个只有 1 批的 owner ⇒ 永远命中「每个 owner 最新一批永不清」的安全网
    // ⇒ `at_ms = 0` 又不参与时间判定 ⇒ **一份都删不掉**。实测 `import_backup/heal-1791298713`
    // 就这么在白占 314 MB。
    //
    // 归到 `owner = ""` 之后它就和同目录其它「无名条目」共用一个组，份数 / 容量 / 时间
    // 三条规则都能落到它头上（时间靠 [`entry_mtime_ms`] 的 mtime 兜底）。
    (String::new(), entry_name.to_string())
}

/// 名字是不是「裸时间戳」：`YYYYMMDD-HHMMSS` / `YYYYMMDD_HHMMSS`。
fn looks_like_stamp(name: &str) -> bool {
    let Some((d, t)) = name.split_once('-').or_else(|| name.split_once('_')) else {
        return false;
    };
    d.len() == 8
        && t.len() == 6
        && d.chars().all(|c| c.is_ascii_digit())
        && t.chars().all(|c| c.is_ascii_digit())
}

/// 时间戳 → 毫秒（UTC）。解不出返回 `0` = 「时间未知」。
///
/// ⚠️ `0` **绝不参与时间判定** —— 否则 `now - 0` 会把每个解析不出的批次直接判死
/// （见 `settings::excess_batches` 里 `b.at_ms > 0` 那个前置条件）。
fn stamp_to_ms(stamp: &str) -> i64 {
    let s = stamp.trim();
    if s.is_empty() {
        return 0;
    }
    let d = chrono::NaiveDateTime::parse_from_str(s, "%Y%m%d_%H%M%S")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(s, "%Y%m%d-%H%M%S"));
    match d {
        Ok(d) => d.and_utc().timestamp_millis(),
        Err(_) => 0,
    }
}

/// 备份目录里的一「批」：同一客户端、同一时间戳落下的若干文件/目录。
///
/// 一次整库备份会产生 3 个兄弟文件（`.db.bak` / `-wal.db.bak` / `-shm.db.bak`），
/// 它们必须**同生同死**——只删其中一个会留下无法使用的残片。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BackupBatch {
    /// 归属客户端 key（`solo-cn` / `trae-cn`）；空串 = 「整个目录一批」（条目名里没有前缀）。
    pub owner: String,
    /// `YYYYMMDD_HHMMSS` / `YYYYMMDD-HHMMSS`。
    pub stamp: String,
    /// 批次时间（毫秒）。`0` = 解不出时间戳。
    pub at_ms: i64,
    pub paths: Vec<PathBuf>,
    pub bytes: u64,
}

/// 条目（文件或目录）的最后修改时间（毫秒）。取不到返回 `0`。
///
/// ⚠️ 只当**兜底**用：名字里能解出时间戳时一律以名字为准 —— 名字是备份内容的属性，
/// mtime 只是「这份文件什么时候落到这个目录里」的旁证（复制、解压、移动都会改 mtime）。
fn entry_mtime_ms(p: &Path) -> i64 {
    std::fs::metadata(p)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 扫描备份目录并按「客户端 + 时间戳」分批（**只读**，不删任何东西）。
///
/// 顺序即时间序（`owner` 升序、`stamp` 字典序），调用方可据此判定「最新 N 批」。
pub fn list_backup_batches(dir: &Path) -> Vec<BackupBatch> {
    if !dir.is_dir() {
        return Vec::new();
    }
    // 键是 (owner, stamp) 的 BTreeMap → 天然按 owner 分组、按 stamp 升序
    let mut groups: BTreeMap<(String, String), Vec<PathBuf>> = BTreeMap::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        let (owner, stamp) = backup_owner_and_stamp(&name);
        groups.entry((owner, stamp)).or_default().push(ent.path());
    }
    groups
        .into_iter()
        .map(|((owner, stamp), mut paths)| {
            paths.sort();
            let bytes = paths.iter().map(|p| path_size(p)).sum();
            let mut at_ms = stamp_to_ms(&stamp);
            if at_ms == 0 {
                // ⚠️ 名字里没有可解的时间（历史遗留目录）⇒ 用 mtime 兜底。
                //    不给兜底的话 `at_ms` 恒为 0，而时间规则的前置条件是 `at_ms > 0`
                //    ⇒ 这份备份**永远不参与时间判定**，只增不减。
                //    取「最新」的那个 mtime：宁可把它当成新的（少删一份），也别误判成旧的。
                at_ms = paths.iter().map(|p| entry_mtime_ms(p)).max().unwrap_or(0);
            }
            BackupBatch { owner, stamp, at_ms, paths, bytes }
        })
        .collect()
}

/// 删掉一批（同生同死）。返回 `(删除的条目数, 回收字节)`。
fn remove_batch(b: &BackupBatch) -> (usize, u64) {
    let mut n = 0usize;
    let mut freed = 0u64;
    for p in &b.paths {
        let sz = path_size(p);
        let ok = if p.is_dir() {
            std::fs::remove_dir_all(p).is_ok()
        } else {
            std::fs::remove_file(p).is_ok()
        };
        if ok {
            n += 1;
            freed += sz;
        }
    }
    (n, freed)
}

/// 清理备份目录：**按客户端分组**，每组只保留最新 `keep` 批，回收磁盘。
///
/// 每批 ≈ 一个整库大小（实测 279 MB 量级）。目录里可能是子目录（导入备份），也可能是
/// 文件组（删除前的整库备份 + `-wal`/`-shm` 兄弟文件），本函数两种形态都支持：分组键
/// 取「客户端 + 时间戳」，时间戳为 `YYYYMMDD_HHMMSS` / `YYYYMMDD-HHMMSS`，字典序即时间序。
///
/// ⚠️ 这是**保底档**（每个 owner 只留最新 N 批），按用户设置来的那一档是
/// [`prune_with_policy`] —— 正常链路一律走它；本函数只留给「策略关掉 / 单测」用。
///
/// 返回 `(删除的条目数, 回收的字节数)`。任何单条删除失败都跳过、不中断。
pub fn prune_backups(dir: &Path, keep: usize) -> (usize, u64) {
    if keep == 0 || !dir.is_dir() {
        return (0, 0);
    }
    let batches = list_backup_batches(dir);
    let mut by_owner: BTreeMap<&str, Vec<&BackupBatch>> = BTreeMap::new();
    for b in &batches {
        by_owner.entry(b.owner.as_str()).or_default().push(b);
    }

    let mut removed = 0usize;
    let mut freed = 0u64;
    for list in by_owner.values() {
        if list.len() <= keep {
            continue;
        }
        // BTreeMap 已按 stamp 升序 → 前 `len - keep` 批是最旧的
        for b in &list[..list.len() - keep] {
            let (n, f) = remove_batch(b);
            removed += n;
            freed += f;
        }
    }
    (removed, freed)
}

/// 把一批的「策略视角」事实抽出来（纯数据，便于与 [`settings::excess_batches`] 对接）。
pub fn batches_with_facts(dir: &Path) -> Vec<(BackupBatch, crate::modules::settings::BatchFacts)> {
    list_backup_batches(dir)
        .into_iter()
        .map(|b| {
            let facts = crate::modules::settings::BatchFacts {
                owner: b.owner.clone(),
                stamp: b.stamp.clone(),
                at_ms: b.at_ms,
                bytes: b.bytes,
            };
            (b, facts)
        })
        .collect()
}

/// **按用户设置里的保留策略清理备份目录** —— 所有「写备份」的链路唯一该调的出口。
///
/// 策略见 [`crate::modules::settings::BackupRetention`]：时间 / 份数 / 容量三重触发，
/// 任一条超限即清；**每个 owner 最新一批永不清**（那是「出事能回滚」的唯一依赖）。
///
/// 返回 `(删除的条目数, 回收的字节数)`。设置文件读坏了 ⇒ `load()` 退回默认值，不会让
/// 删除流程失败（界面要「如实报错」时另走 `settings::load_strict`）。
pub fn prune_with_policy(dir: &Path) -> (usize, u64) {
    let s = crate::modules::settings::load();
    prune_with(dir, &s.backup_retention, crate::modules::config::now_ms())
}

/// 策略版的实现主体（策略当参数传进来 ⇒ 可脱离 settings.json 单测）。
fn prune_with(
    dir: &Path,
    p: &crate::modules::settings::BackupRetention,
    now_ms: i64,
) -> (usize, u64) {
    if !p.enabled || !dir.is_dir() {
        return (0, 0);
    }
    let pairs = batches_with_facts(dir);
    if pairs.is_empty() {
        return (0, 0);
    }
    let facts: Vec<crate::modules::settings::BatchFacts> =
        pairs.iter().map(|(_, f)| f.clone()).collect();
    let picked = crate::modules::settings::excess_batches(&facts, p, now_ms);
    let mut removed = 0usize;
    let mut freed = 0u64;
    for i in picked {
        let (n, f) = remove_batch(&pairs[i].0);
        removed += n;
        freed += f;
    }
    (removed, freed)
}

/// 一键回收工作文件占用：
/// 1. 三处备份目录按**用户设置的保留策略**清一遍（时间 / 份数 / 容量三重触发；
///    不在设置里另立第二套规则 —— 否则「我设了保留 3 份」会被这个按钮悄悄砍成 1 份）；
/// 2. 删除可再生的解密快照（`trae/decrypted/*.db*`，刷新记录页会自动重新解密）。
///
/// 返回 `{ freed_bytes, freed_mb, pruned_entries, details }`。
pub fn cleanup_working_files() -> Value {
    let mut freed = 0u64;
    let mut entries = 0usize;
    let mut details: Vec<Value> = Vec::new();

    let dirs = [
        ("trae/backup（删除会话前的整库备份）", backup_dir()),
        ("trae/import_backup（分批导入备份）", import_backup_dir()),
        ("workbuddy_import_backup（WorkBuddy 导入备份）", wb_import_backup_dir()),
    ];
    for (label, dir) in dirs {
        if !dir.is_dir() {
            continue;
        }
        // 先统计清理前占用，便于把「本来就有多少」如实告诉用户
        let before = path_size(&dir);
        let (n, f) = prune_with_policy(&dir);
        if n > 0 || before > 0 {
            details.push(json!({
                "name": label,
                "removed": n,
                "beforeMb": (before as f64 / 1_048_576.0 * 10.0).round() / 10.0,
                "freedMb": (f as f64 / 1_048_576.0 * 10.0).round() / 10.0,
            }));
        }
        freed += f;
        entries += n;
    }

    // 解密快照：直接删，下次刷新会按存盘密钥重新生成
    let snap_dir = crate::modules::config::data_dir(crate::modules::config::DataKind::Cache).join("trae").join("decrypted");
    let mut snap_freed = 0u64;
    let mut snap_n = 0usize;
    if let Ok(rd) = std::fs::read_dir(&snap_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            let name = ent.file_name().to_string_lossy().into_owned();
            // 只删 db / -wal / -shm / 元信息，别误删目录里其它东西
            if !(name.ends_with(".db")
                || name.ends_with(".db-wal")
                || name.ends_with(".db-shm")
                || name.ends_with(".meta.json"))
            {
                continue;
            }
            let sz = path_size(&p);
            if std::fs::remove_file(&p).is_ok() {
                snap_freed += sz;
                snap_n += 1;
            }
        }
    }
    if snap_n > 0 {
        details.push(json!({
            "name": "trae/decrypted（解密快照，可自动重建）",
            "removed": snap_n,
            "freedMb": (snap_freed as f64 / 1_048_576.0 * 10.0).round() / 10.0,
        }));
    }
    freed += snap_freed;
    entries += snap_n;

    json!({
        "freed_bytes": freed,
        "freed_mb": (freed as f64 / 1_048_576.0 * 10.0).round() / 10.0,
        "removed_entries": entries,
        "details": details,
    })
}

/// 会话 ID 合法性：20~24 位十六进制（不含 `sess_` 前缀）。
pub fn is_session_id(s: &str) -> bool {
    let t = s.trim().to_lowercase();
    (20..=24).contains(&t.len()) && t.chars().all(|c| c.is_ascii_hexdigit())
}

fn prefix_of(client_key: &str) -> &'static str {
    match client_key {
        "trae-cn" => "traecn_session",
        _ => "trae_session",
    }
}

pub fn label_of(client_key: &str) -> String {
    get_client(client_key).map(|c| c.label).unwrap_or(client_key).to_string()
}

fn format_ts(ts: &rusqlite::types::Value) -> String {
    match ts {
        rusqlite::types::Value::Integer(i) => {
            // ⚠️ 库里存的是**真实 UTC 时刻**（秒或毫秒），显示前必须换成本机时区。
            // `from_timestamp` 返回的是 UTC，直接 `format` 出来的就是 UTC 墙钟 ——
            // 东八区会整整早 8 小时（2026-12-01 反馈：21:04 改过的会话显示成 13:04）。
            let secs = if *i > 1_000_000_000_000 { *i / 1000 } else { *i };
            chrono::DateTime::from_timestamp(secs, 0)
                .map(|d| {
                    d.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_else(|| i.to_string())
        }
        rusqlite::types::Value::Text(s) => s.clone(),
        _ => String::new(),
    }
}

/// 文件名安全化（非法字符 → `_`）。
pub fn safe_filename(name: &str) -> String {
    let t: String = name
        .chars()
        .map(|c| if "\\/:*?\"<>|\r\n\t".contains(c) { '_' } else { c })
        .collect();
    let t = t.trim().to_string();
    if t.is_empty() {
        "session".into()
    } else {
        t
    }
}

/// 按字节上限安全截断：不切断多字节 UTF-8 字符，避免 `&s[..n]` 的 char 边界 panic。
pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// 打开解密库（明文 SQLite）。不存在返回错误。
pub(crate) fn open_decrypted(client_key: &str) -> Result<Connection, String> {
    let path = reader_plain_path(client_key)?;
    Connection::open(&path).map_err(|e| format!("打开解密库失败: {e}"))
}

/// 「读取视图」的来源标记：快照与 WAL 都没变时，视图可以直接复用，
/// 不必每次刷新都复制一份 279 MB 的快照。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct ViewProvenance {
    snap_size: u64,
    snap_mtime_ns: u64,
    wal_size: u64,
    wal_mtime_ns: u64,
    frames: usize,
}

fn view_meta_path(client_key: &str) -> PathBuf {
    // 与 `decrypted_db_path` / `decrypted_view_path` 必须同一个根：
    // 元信息落在 C 盘、数据落在 D 盘时，换电脑/清缓存会「数据还在、元信息没了」。
    crate::modules::config::data_subdir(
        crate::modules::config::DataKind::Cache,
        &["trae", "decrypted", &format!("{client_key}.view.json")],
    )
}

fn current_view_provenance(snap: &Path, wal: &Path, frames: usize) -> Option<ViewProvenance> {
    let sm = std::fs::metadata(snap).ok()?;
    let wm = std::fs::metadata(wal).ok()?;
    Some(ViewProvenance {
        snap_size: sm.len(),
        snap_mtime_ns: mtime_ns(&sm),
        wal_size: wm.len(),
        wal_mtime_ns: mtime_ns(&wm),
        frames,
    })
}

/// 供**读取**使用的明文路径。
///
/// 快照本体始终是「实时库的纯解密结果」，绝不就地合并 WAL（导入流程把它当差异比对基准）。
/// 若实时库的 WAL 里还有已提交帧（客户端在运行），就复制一份快照、在**副本**上合并 WAL，
/// 读到的数据仍然是实时的；快照与 WAL 都没变时直接复用上一次的副本。
pub fn reader_plain_path(client_key: &str) -> Result<PathBuf, String> {
    let snap = decrypted_db_path(client_key);
    if !snap.exists() {
        return Err(format!(
            "未找到解密数据库：{}\n请先在「Trae 记录」页运行「扫描密钥并解密」。",
            snap.display()
        ));
    }
    let Some(client) = get_client(client_key) else {
        return Ok(snap);
    };
    let db = crate::modules::trae_discover::database_path(client);
    let wal = PathBuf::from(format!("{}-wal", db.to_string_lossy()));
    let frames = crate::modules::trae_delete::wal_pending_frames(&wal);
    let view = decrypted_view_path(client_key);
    let meta_path = view_meta_path(client_key);
    if frames == 0 {
        // 没有待合并内容：直接用快照，顺手清掉旧副本
        let _ = std::fs::remove_file(&view);
        let _ = std::fs::remove_file(&meta_path);
        return Ok(snap);
    }
    let Some(key) = crate::modules::trae_memory_scan::load_saved_key(client_key) else {
        return Ok(snap);
    };
    let prov = current_view_provenance(&snap, &wal, frames);
    if view.exists() {
        let cached = std::fs::read_to_string(&meta_path)
            .ok()
            .and_then(|t| serde_json::from_str::<ViewProvenance>(&t).ok());
        if cached.is_some() && cached == prov {
            return Ok(view);
        }
    }
    if std::fs::copy(&snap, &view).is_err() {
        return Ok(snap);
    }
    if crate::modules::trae_delete::merge_wal_into_plain(&view, &wal, &key).is_err() {
        // 合并失败就退回快照（略旧但可用），别让整个列表打不开
        let _ = std::fs::remove_file(&view);
        return Ok(snap);
    }
    if let Some(p) = prov {
        if let Ok(text) = serde_json::to_string(&p) {
            let _ = std::fs::write(&meta_path, text);
        }
    }
    Ok(view)
}

// ---------------------------------------------------------------------------
// 会话列表
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub id: String,
    pub title: String,
    pub created: String,
    pub updated: String,
    pub turns: i64,
    /// 消息总条数（chat_message 全部未删行）。列表「正文」列用它当体量指标 ——
    /// Trae 的正文存在 SQLite 里没有独立文件，WorkBuddy 那边的 MB 在这里没有对应物。
    pub messages: i64,
    /// 归属账号 uid（project.user_id；无归属为空串）。
    pub owner_uid: String,
    /// 归属账号显示名（昵称或 uid 尾号；无归属为「（无归属）」）。
    pub owner_label: String,
    /// 归属工作空间（Trae 的 `project.name` 优先，没有名字才退回目录名）。
    ///
    /// 三页（Trae / WorkBuddy / Qoder）共用 `modules::workspace` 的判定，
    /// 保证同一个目录在三个页面上是同一个空间、同一个名字。
    pub workspace: String,
    /// 工作空间的稳定键（`project.absolute_path` 归一化后小写）。分组只认它。
    pub workspace_key: String,
    /// 原样路径（正斜杠），用于提示与定位。
    pub workspace_path: String,
    /// 是否被 Trae 置顶（`chat_session.is_pinned`，客户端里那条「置顶」）。
    ///
    /// 客户端把置顶会话排在列表最前面；我们要跟它一致，否则「只看置顶」筛出来
    /// 的顺序和客户端看到的不是一回事。
    pub pinned: bool,
    /// 置顶时刻（`pinned_at`，秒；0 = 没置顶）。同为客户端的排序依据。
    pub pinned_at: i64,
}

/// 列出全部会话（按最后活动时间倒序），带归属账号信息。
pub fn list_sessions(client_key: &str) -> Result<Vec<SessionInfo>, String> {
    let conn = open_decrypted(client_key)?;
    let mut stmt = conn
        .prepare(
            "SELECT s.session_id, s.session_title, s.created_at, s.updated_at, \
                    COALESCE(p.user_id, '') AS owner_uid, \
                    COALESCE(p.absolute_path, '') AS project_path, \
                    COALESCE(p.name, '') AS project_name, \
                    CASE WHEN COALESCE(s.is_pinned, 0) THEN 1 ELSE 0 END AS pinned, \
                    COALESCE(s.pinned_at, 0) AS pinned_at \
             FROM chat_session s \
             LEFT JOIN project p ON s.project_id = p.project_id \
             ORDER BY pinned DESC, pinned_at DESC, ifnull(s.updated_at, s.created_at) DESC",
        )
        .map_err(|e| format!("会话列表查询失败: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, rusqlite::types::Value>(2)?,
                row.get::<_, rusqlite::types::Value>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
            ))
        })
        .map_err(|e| format!("会话列表查询失败: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("会话列表读取失败: {e}"))?;

    let turns_map: HashMap<String, i64> = conn
        .prepare(
            "SELECT session_id, count(*) FROM chat_message \
             WHERE message_role='user' AND ifnull(deleted_at,0)=0 GROUP BY session_id",
        )
        .map_err(|e| format!("轮数统计失败: {e}"))?
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|e| format!("轮数统计失败: {e}"))?
        .collect::<Result<HashMap<_, _>, _>>()
        .map_err(|e| format!("轮数统计失败: {e}"))?;

    // 消息总条数：与轮数同一张表，只是不过滤 role，顺手一起聚合。
    let messages_map: HashMap<String, i64> = conn
        .prepare(
            "SELECT session_id, count(*) FROM chat_message \
             WHERE ifnull(deleted_at,0)=0 GROUP BY session_id",
        )
        .map_err(|e| format!("消息数统计失败: {e}"))?
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
        .map_err(|e| format!("消息数统计失败: {e}"))?
        .collect::<Result<HashMap<_, _>, _>>()
        .map_err(|e| format!("消息数统计失败: {e}"))?;

    Ok(rows
        .into_iter()
        .map(|(id, title, created, updated, owner_uid, project_path, project_name, pinned, pinned_at)| {
            let owner_label = if owner_uid.is_empty() {
                "（无归属）".into()
            } else {
                crate::modules::trae_vault::account_label(client_key, &owner_uid)
            };
            // 空间名优先用 Trae 自己记的 `project.name`（用户改过名就得以他改的为准）。
            let (workspace_key, workspace) =
                crate::modules::workspace::workspace_with_name(&project_name, &project_path);
            SessionInfo {
                id: id.clone(),
                title: title.trim().to_string(),
                created: format_ts(&created),
                updated: format_ts(&updated),
                turns: turns_map.get(&id).copied().unwrap_or(0),
                messages: messages_map.get(&id).copied().unwrap_or(0),
                owner_uid,
                owner_label,
                workspace,
                workspace_key,
                workspace_path: project_path.replace('\\', "/"),
                pinned: pinned != 0,
                pinned_at,
            }
        })
        .collect())
}

// ---------------------------------------------------------------------------
// 正文搜索（会话记录页的「搜索对话内容」）
// ---------------------------------------------------------------------------
//
// 为什么不能只用前端过滤：正文根本不在列表数据里（列表只回元数据）。
//
// 数据面（只有一处靠得住）：
//   - **用户提问 + 助手回答** → `history_v2.messages`（`raw_messages[].content[].text`，两侧都有）
//
// ⚠️ `chat_message_general` 看着像「用户消息表」，但它的 `message_id` 与 `chat_message`
//    大多对不上（实测 488 行只有 14 行能关联到会话），当来源会大面积漏搜，已弃用。
//
// ⚠️ `history_v2` 是**流式累积**：同一条 message_id 有几十行（每一帧一份快照），
//    直接 LIKE 会一条回答命中几十次（实测「后端」两个字 1328 行 / 474 条消息）。
//    所以先按 message_id 取 `MAX(id)`（最完整那一帧）再匹配，扫描量从 72 MB 降到 1 MB 级。
//
// ⚠️ `server_history_info` 看着更像正文，但它只覆盖少数会话（实测 10 个会话里只有 3 个），
//    拿它当唯一来源会让大部分会话搜不到东西。

/// 一个会话内的一处命中。
#[derive(Debug, Clone, Serialize)]
pub struct MsgHit {
    /// `user` / `assistant`。
    pub role: String,
    /// 命中位置前后各截一段，已压成单行（前端一行显示）。
    pub snippet: String,
    /// 该消息的时间（秒 → 已格式化，可能是空串：库里没这条记录）。
    pub at: String,
}

/// 一个命中会话的汇总。
#[derive(Debug, Clone, Serialize)]
pub struct MsgHitSession {
    pub session_id: String,
    pub title: String,
    pub owner_label: String,
    pub workspace: String,
    pub updated: String,
    pub pinned: bool,
    /// 命中总处数（可能大于 `items.len()`，列表只带前几条用于预览）。
    pub hits: usize,
    pub items: Vec<MsgHit>,
}

// LIKE 转义与片段截取由 `modules::search_text` 统一提供（三端同口径）。
pub(crate) use crate::modules::search_text::{like_pattern, snippet_of};

/// 会话记录页的正文搜索。
///
/// `limit` = 最多返回多少个会话（按列表顺序：置顶优先、其次最近活动）。
pub fn search_messages(client_key: &str, query: &str, limit: usize) -> Result<Value, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(json!({ "query": "", "sessions": [], "scanned": 0, "elapsed_ms": 0 }));
    }
    let started = std::time::Instant::now();
    let conn = open_decrypted(client_key)?;
    let pattern = like_pattern(q);
    let q_lower = q.to_lowercase();
    let limit = limit.clamp(1, 500);

    // 会话元数据（与列表同源：标题 / 归属 / 空间 / 置顶 / 最后活动）。
    let mut meta: HashMap<String, MsgHitSession> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT s.session_id, s.session_title, COALESCE(s.updated_at, s.created_at), \
                        COALESCE(p.user_id, ''), COALESCE(p.name, ''), COALESCE(p.absolute_path, ''), \
                        CASE WHEN COALESCE(s.is_pinned, 0) THEN 1 ELSE 0 END \
                 FROM chat_session s LEFT JOIN project p ON s.project_id = p.project_id",
            )
            .map_err(|e| format!("会话元数据查询失败: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, rusqlite::types::Value>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            })
            .map_err(|e| format!("会话元数据查询失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("会话元数据读取失败: {e}"))?;
        for (id, title, updated, uid, pname, ppath, pinned) in rows {
            let (_, workspace) = crate::modules::workspace::workspace_with_name(&pname, &ppath);
            let owner_label = if uid.is_empty() {
                "（无归属）".to_string()
            } else {
                crate::modules::trae_vault::account_label(client_key, &uid)
            };
            meta.insert(
                id.clone(),
                MsgHitSession {
                    session_id: id,
                    title: title.trim().to_string(),
                    owner_label,
                    workspace,
                    updated: format_ts(&updated),
                    pinned: pinned != 0,
                    hits: 0,
                    items: Vec::new(),
                },
            );
        }
    }

    // 只搜「列表里真实存在」的会话：搜出来的会话若不在列表里，用户点进去一脸问号。
    let mut scanned = 0usize;
    // 每个会话最多留几条预览（列表一行一条，多了没处显示）。
    const PER_SESSION: usize = 3;

    // ---- 正文（用户提问 + 助手回答都在 `history_v2.raw_messages` 里）---------
    //
    // 为什么只查这一张表：
    //   - `chat_message_general` 看着像「用户消息表」，但它的 `message_id` 与
    //     `chat_message` 大多对不上（实测 488 行只有 14 行能关联到会话），
    //     用它当来源会漏掉绝大多数提问；
    //   - `history_v2` 的 `raw_messages` 同时含 user 与 assistant 两侧原文，
    //     实测覆盖 10 个会话里的 9 个，是唯一可靠且完整的正文源。
    //
    // ⚠️ 它是**流式累积**表：一条消息几十帧，先按 message_id 取 MAX(id) 再匹配。
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT h.session_id, h.messages, COALESCE(m.created_at, 0) \
                 FROM history_v2 h \
                 JOIN (SELECT message_id, MAX(id) AS keep_id FROM history_v2 \
                       WHERE ifnull(deleted_at, 0)=0 GROUP BY message_id) k ON k.keep_id = h.id \
                 JOIN chat_session s ON s.session_id = h.session_id \
                 LEFT JOIN chat_message m ON m.message_id = h.message_id \
                 WHERE h.messages LIKE ?1 ESCAPE '\\'",
            )
            .map_err(|e| format!("正文搜索失败: {e}"))?;
        let rows = stmt
            .query_map([&pattern], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, rusqlite::types::Value>(2)?,
                ))
            })
            .map_err(|e| format!("正文搜索失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("正文读取失败: {e}"))?;
        scanned += rows.len();
        for (sid, raw, at) in rows {
            if !meta.contains_key(&sid) {
                continue;
            }
            for (role, text) in history_prose(&raw) {
                let Some(snippet) = snippet_of(&text, &q_lower, 40) else {
                    continue;
                };
                // 同一条提问会出现在下一轮 assistant 的 raw_messages 里，
                // 不去重的话「命中 N 处」会虚高，列表里还会看到三条一样的话。
                let fingerprint: String = text.chars().take(80).collect();
                if !seen.insert(format!("{sid}|{role}|{fingerprint}")) {
                    continue;
                }
                if let Some(m) = meta.get_mut(&sid) {
                    m.hits += 1;
                    if m.items.len() < PER_SESSION {
                        m.items.push(MsgHit { role: role.to_string(), snippet, at: format_ts(&at) });
                    }
                }
            }
        }
    }

    // 只回有命中的会话，排序与列表一致：置顶优先，其次最后活动时间。
    let mut hits: Vec<MsgHitSession> = meta.into_values().filter(|m| m.hits > 0).collect();
    hits.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.updated.cmp(&a.updated))
    });
    let total = hits.len();
    hits.truncate(limit);

    Ok(json!({
        "query": q,
        "sessions": hits,
        "matchedSessions": total,
        "truncated": total > limit,
        "scanned": scanned,
        "elapsedMs": started.elapsed().as_millis() as u64,
    }))
}

// ---------------------------------------------------------------------------
// 对话解析（字段语义与 trae_web.py 一致）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct Turn {
    pub role: String,
    /// 可读正文：**不含**工具调用块，详情弹窗与「查看」用它。
    pub prose: String,
    /// 导出用的完整文本（正文 + 工具调用块），MD 导出保持原样。
    pub text: String,
    /// 该轮出现过的工具名（去重，供记忆交接统计）。
    pub tools: Vec<String>,
}

/// `chat_message_general.content` → 用户输入文本（干净原文）。
fn general_text(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Array(arr)) => {
            let mut parts = Vec::new();
            for p in arr {
                if let Value::Object(m) = p {
                    let t = m
                        .get("text_content")
                        .and_then(|v| v.as_str())
                        .or_else(|| m.get("text").and_then(|v| v.as_str()));
                    if let Some(t) = t {
                        let t = t.trim();
                        if !t.is_empty() {
                            parts.push(t.to_string());
                        }
                    }
                }
            }
            parts.join("\n").trim().to_string()
        }
        _ => raw.trim().to_string(),
    }
}

/// `history_v2.messages` → assistant 过程文本（多段 text 按顺序拼接）。
/// 一行正文（`history_v2.messages`）里 user / assistant 两侧的纯文本。
///
/// 与 [`assistant_text`] 的区别：那个只取 assistant 一侧、且把所有段拼成一整块；
/// 搜索需要**分清这句话是谁说的**（列表里要标「提问」还是「回答」），所以按消息拆开。
pub(crate) fn history_prose(raw: &str) -> Vec<(String, String)> {
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(raw_msgs) = data.get("raw_messages").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for m in raw_msgs {
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let mut parts: Vec<String> = Vec::new();
        match m.get("content") {
            Some(Value::Array(arr)) => {
                for p in arr {
                    if p.get("type").and_then(|v| v.as_str()) != Some("text") {
                        continue;
                    }
                    if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                        let t = t.trim();
                        if !t.is_empty() {
                            parts.push(t.to_string());
                        }
                    }
                }
            }
            Some(Value::String(s)) => {
                let t = s.trim();
                if !t.is_empty() {
                    parts.push(t.to_string());
                }
            }
            _ => {}
        }
        if !parts.is_empty() {
            out.push((role.to_string(), parts.join("\n")));
        }
    }
    out
}

pub(crate) fn assistant_text(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return String::new();
    };
    let Some(raw_msgs) = data.get("raw_messages").and_then(|v| v.as_array()) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for m in raw_msgs {
        if m.get("role").and_then(|v| v.as_str()) != Some("assistant") {
            continue;
        }
        match m.get("content") {
            Some(Value::Array(arr)) => {
                for p in arr {
                    if p.get("type").and_then(|v| v.as_str()) == Some("text") {
                        if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                            let t = t.trim();
                            if !t.is_empty() {
                                parts.push(t.to_string());
                            }
                        }
                    }
                }
            }
            Some(Value::String(s)) => {
                let s = s.trim();
                if !s.is_empty() {
                    parts.push(s.to_string());
                }
            }
            _ => {}
        }
    }
    parts.join("\n\n").trim().to_string()
}

/// `chat_message_task.content` → plan_item.tool_call_info.params.summary（该轮最终完整回答）。
fn task_summary(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return String::new();
    };
    let Some(msgs) = data.get("messages").and_then(|v| v.as_array()) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for m in msgs {
        let s = m
            .get("plan_item")
            .and_then(|p| p.get("tool_call_info"))
            .and_then(|t| t.get("params"))
            .and_then(|p| p.get("summary"))
            .and_then(|v| v.as_str());
        if let Some(s) = s {
            let s = s.trim();
            if !s.is_empty() {
                parts.push(s.to_string());
            }
        }
    }
    parts.join("\n\n").trim().to_string()
}

/// 一次工具调用 → markdown 渲染块（input 全保，防超大）。
fn render_trae_tool(name: &str, params: &Value) -> String {
    let params = if params.is_null() { &json!({}) } else { params };

    let code_block = |s: &str, lang: &str| format!("```{lang}\n{s}\n```");

    let mut lines: Vec<String> = vec![format!("🔧 **[{name}]**")];
    let mut body: Vec<String> = Vec::new();
    let get = |k: &str| params.get(k).and_then(|v| v.as_str()).unwrap_or("");
    match name {
        "Write" => {
            body.push(format!("创建文件：`{}`", get("file_path")));
            body.push(code_block(get("content"), ""));
        }
        "Edit" => {
            body.push(format!("编辑文件：`{}`", get("file_path")));
            let old = get("old_string");
            let new = get("new_string");
            let content = get("content");
            if !old.is_empty() {
                body.push(format!("旧内容：\n{}", code_block(old, "")));
            }
            if !new.is_empty() {
                body.push(format!("新内容：\n{}", code_block(new, "")));
            }
            if !content.is_empty() {
                body.push(code_block(content, ""));
            }
        }
        "RunCommand" | "CheckCommandStatus" | "StopCommand" => {
            let cmd = get("command");
            if !cmd.is_empty() {
                body.push(code_block(cmd, "bash"));
            }
        }
        "Read" => body.push(format!("读取文件：`{}`", get("file_path"))),
        "Grep" => body.push(format!(
            "搜索 `{}`：{}",
            get("path"),
            get("pattern")
        )),
        "LS" => body.push(format!("列目录：`{}`", get("path"))),
        "Glob" => body.push(format!("匹配 `{}`：{}", get("path"), get("pattern"))),
        "DeleteFile" => body.push(format!("删除文件：{}", get("file_paths"))),
        "TodoWrite" => {
            if let Some(todos) = params.get("todos").and_then(|v| v.as_array()) {
                for t in todos {
                    if let Value::Object(m) = t {
                        body.push(format!(
                            "- [{}] {}",
                            m.get("status").and_then(|v| v.as_str()).unwrap_or(""),
                            m.get("content").and_then(|v| v.as_str()).unwrap_or("")
                        ));
                    } else {
                        body.push(format!("- {t}"));
                    }
                }
            }
        }
        "WebSearch" => body.push(format!("搜索：{}", get("query"))),
        "AskUserQuestion" => {
            if let Some(qs) = params.get("questions").and_then(|v| v.as_array()) {
                for q in qs {
                    if let Value::Object(m) = q {
                        body.push(format!(
                            "提问：{}",
                            m.get("question").and_then(|v| v.as_str()).unwrap_or("")
                        ));
                    } else {
                        body.push(format!("提问：{q}"));
                    }
                }
            }
        }
        "finish" | "CompactFake" => return String::new(),
        _ => {
            let s = serde_json::to_string(params).unwrap_or_else(|_| format!("{params}"));
            let s = if s.len() > 1500 {
                format!("{} ...(截断)", truncate_utf8(&s, 1500))
            } else {
                s
            };
            body.push(code_block(&s, "json"));
        }
    }
    lines.extend(body);
    lines.join("\n").trim().to_string()
}

/// `chat_message_task.content` → (渲染块列表, 工具名列表)。
fn task_tool_blocks(raw: &str) -> (Vec<String>, Vec<String>) {
    let mut blocks = Vec::new();
    let mut names = Vec::new();
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return (blocks, names);
    };
    let Some(msgs) = data.get("messages").and_then(|v| v.as_array()) else {
        return (blocks, names);
    };
    for m in msgs {
        let Some(pi) = m.get("plan_item") else {
            continue;
        };
        let Some(ti) = pi.get("tool_call_info") else {
            continue;
        };
        let Some(name) = ti.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if name == "finish" || name == "CompactFake" {
            continue;
        }
        let params = ti.get("params").cloned().unwrap_or_else(|| json!({}));
        if name == "Edit"
            && params.get("old_string").and_then(|v| v.as_str()).unwrap_or("").is_empty()
            && params.get("new_string").and_then(|v| v.as_str()).unwrap_or("").is_empty()
            && params.get("content").and_then(|v| v.as_str()).unwrap_or("").is_empty()
        {
            continue;
        }
        let block = render_trae_tool(name, &params);
        if !block.is_empty() {
            blocks.push(block);
            if !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
    }
    (blocks, names)
}

/// `server_history_info.messages` 增量流重组：以 user 为界分组 assistant 文本。
///
/// 返回 `(分组文本, 每组工具名, 每组纯正文)` 或 None。第三个是 2026-11-04 加的：
/// 前两个是给 **Markdown 导出**用的（要让用户看到「模型调用了什么工具」），
/// 而**会话详情的弹窗只该显示对话本身** —— 工具调用已经由 `toolCalls` 计数体现，
/// 把 `**[Shell]** {"command":…}` 这种块铺在正文里，看起来就是一堆原始 JSON
/// （用户 2026-11-04 截图：Trae 的详情和 WorkBuddy 完全不是一个东西）。
fn server_stream_groups(
    conn: &Connection,
    sid: &str,
) -> Option<(Vec<Vec<String>>, Vec<Vec<String>>, Vec<Vec<String>>)> {
    let mut groups: Vec<Vec<String>> = Vec::new();
    let mut names: Vec<Vec<String>> = Vec::new();
    // 只装 `content[].text`，工具块一律不进。
    let mut prose: Vec<Vec<String>> = Vec::new();
    let mut stmt = conn
        .prepare(
            "SELECT messages FROM server_history_info WHERE conversation_id=? \
             ORDER BY created_at, rowid",
        )
        .ok()?;
    let rows: Vec<String> = stmt
        .query_map([sid], |row| row.get::<_, String>(0))
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if rows.is_empty() {
        return None;
    }
    for raw in rows {
        let Ok(data) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(raw_msgs) = data.get("raw_messages").and_then(|v| v.as_array()) else {
            continue;
        };
        for m in raw_msgs {
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
            if role == "user" {
                groups.push(Vec::new());
                names.push(Vec::new());
                prose.push(Vec::new());
                continue;
            }
            if role != "assistant" {
                continue;
            }
            if groups.is_empty() {
                groups.push(Vec::new());
                names.push(Vec::new());
                prose.push(Vec::new());
            }
            let mut texts: Vec<String> = Vec::new();
            // 同一批正文再喂一份给 `prose`（详情弹窗只认它，工具块不进）。
            let mut prose_texts: Vec<String> = Vec::new();
            match m.get("content") {
                Some(Value::Array(arr)) => {
                    for p in arr {
                        if p.get("type").and_then(|v| v.as_str()) == Some("text") {
                            if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                                let t = t.trim();
                                if !t.is_empty() {
                                    texts.push(t.to_string());
                                    prose_texts.push(t.to_string());
                                }
                            }
                        }
                    }
                }
                Some(Value::String(s)) => {
                    let s = s.trim();
                    if !s.is_empty() {
                        texts.push(s.to_string());
                        prose_texts.push(s.to_string());
                    }
                }
                _ => {}
            }
            if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
                for tc in tcs {
                    let fc = tc.get("function_call").cloned().unwrap_or(Value::Null);
                    let name = fc.get("name").and_then(|v| v.as_str()).unwrap_or("?").to_string();
                    let args = fc.get("arguments").and_then(|v| v.as_str()).unwrap_or("{}");
                    let params: Value = serde_json::from_str(args)
                        .unwrap_or_else(|_| json!({ "raw": args.chars().take(500).collect::<String>() }));
                    let block = render_trae_tool(&name, &params);
                    if !block.is_empty() {
                        texts.push(block);
                        let g = names.last_mut().unwrap();
                        if !g.iter().any(|n| n == &name) {
                            g.push(name);
                        }
                    }
                }
            }
            let g = groups.last_mut().unwrap();
            for t in texts {
                if g.is_empty() || g.last().unwrap() != &t {
                    g.push(t);
                }
            }
            let pg = prose.last_mut().unwrap();
            for t in prose_texts {
                if pg.is_empty() || pg.last().unwrap() != &t {
                    pg.push(t);
                }
            }
        }
    }
    if groups.is_empty() {
        None
    } else {
        Some((groups, names, prose))
    }
}

/// 取一个会话的完整对话（user / assistant 交替，含每轮工具名）。
pub fn fetch_conversation(conn: &Connection, sid: &str) -> Result<Vec<Turn>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT message_id, message_role FROM chat_message \
             WHERE session_id=? AND ifnull(deleted_at,0)=0 ORDER BY message_index",
        )
        .map_err(|e| format!("会话消息查询失败: {e}"))?;
    let rows: Vec<(String, String)> = stmt
        .query_map([sid], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
        .map_err(|e| format!("会话消息查询失败: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("会话消息读取失败: {e}"))?;

    let asst_mids: Vec<String> = rows
        .iter()
        .filter(|(_, role)| role == "assistant")
        .map(|(mid, _)| mid.clone())
        .collect();

    let mut summaries: Vec<String> = Vec::with_capacity(asst_mids.len());
    let mut blocks_list: Vec<Vec<String>> = Vec::with_capacity(asst_mids.len());
    let mut task_names: Vec<Vec<String>> = Vec::with_capacity(asst_mids.len());
    for mid in &asst_mids {
        let raw = conn
            .query_row(
                "SELECT content FROM chat_message_task WHERE message_id=?",
                [mid],
                |row| row.get::<_, String>(0),
            )
            .unwrap_or_default();
        summaries.push(task_summary(&raw));
        let (blocks, names) = task_tool_blocks(&raw);
        blocks_list.push(blocks);
        task_names.push(names);
    }

    let groups = server_stream_groups(conn, sid);
    let asst_texts: Option<Vec<String>> = if let Some((g, _, _)) = &groups {
        if g.len() == asst_mids.len() {
            Some(g.iter().map(|x| x.join("\n\n")).collect())
        } else {
            None
        }
    } else {
        None
    };
    // 同一批分组的「纯正文」（不含工具调用块）—— 只有会话详情用它。
    let asst_prose: Option<Vec<String>> = if let Some((_, _, p)) = &groups {
        if p.len() == asst_mids.len() {
            Some(p.iter().map(|x| x.join("\n\n")).collect())
        } else {
            None
        }
    } else {
        None
    };
    let group_names: Option<Vec<Vec<String>>> = groups.map(|(_, n, _)| n);

    let mut turns: Vec<Turn> = Vec::with_capacity(rows.len());
    let mut asst_i = 0usize;
    for (mid, role) in rows {
        if role == "user" {
            let raw = conn
                .query_row(
                    "SELECT content FROM chat_message_general WHERE message_id=?",
                    [&mid],
                    |row| row.get::<_, String>(0),
                )
                .unwrap_or_default();
            let tm = general_text(&raw);
            turns.push(Turn { role, prose: tm.clone(), text: tm, tools: Vec::new() });
        } else {
            let i = asst_i;
            asst_i += 1;
            let text: String;
            let mut tools: Vec<String> = group_names
                .as_ref()
                .and_then(|n| n.get(i))
                .cloned()
                .unwrap_or_default();
            if let Some(texts) = &asst_texts {
                let mut pieces: Vec<String> = vec![texts[i].clone()];
                pieces.extend(blocks_list[i].iter().cloned().filter(|x| !x.is_empty()));
                let s = &summaries[i];
                if !s.is_empty() && !texts[i].contains(s.as_str()) {
                    pieces.push(s.clone());
                }
                text = pieces.join("\n\n");
            } else {
                let h_rows: Vec<String> = conn
                    .prepare(
                        "SELECT messages FROM history_v2 \
                         WHERE message_id=? AND ifnull(deleted_at,0)=0 ORDER BY id",
                    )
                    .map_err(|e| format!("history_v2 查询失败: {e}"))?
                    .query_map([&mid], |row| row.get::<_, String>(0))
                    .map_err(|e| format!("history_v2 查询失败: {e}"))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("history_v2 读取失败: {e}"))?;
                let joined: Vec<String> = h_rows
                    .iter()
                    .map(|r| assistant_text(r))
                    .filter(|x| !x.is_empty())
                    .collect();
                let mut pieces: Vec<String> = vec![joined.join("\n\n")];
                pieces.extend(blocks_list[i].iter().cloned().filter(|x| !x.is_empty()));
                let s = &summaries[i];
                if !s.is_empty() && !pieces.iter().any(|p| p == s) {
                    pieces.push(s.clone());
                }
                text = pieces.join("\n\n");
            }
            for n in &task_names[i] {
                if !tools.iter().any(|t| t == n) {
                    tools.push(n.clone());
                }
            }
            // 详情弹窗只显示 `prose`：对话正文 + 该轮最终回答摘要，
            // **不含** `**[Shell]** {json}` 这类工具块（它们已由 `toolCalls` 计数体现）。
            // 老库没有 server 事件流时 `assistant_text` 本身是干净的，直接用 text。
            let mut prose = match &asst_prose {
                Some(ps) => ps[i].clone(),
                None => text.clone(),
            };
            let sm = &summaries[i];
            if !sm.is_empty() && !prose.contains(sm.as_str()) {
                if !prose.is_empty() {
                    prose.push_str("\n\n");
                }
                prose.push_str(sm);
            }
            turns.push(Turn {
                role,
                prose: prose.trim().to_string(),
                text: text.trim().to_string(),
                tools,
            });
        }
    }
    Ok(turns)
}

// ---------------------------------------------------------------------------
// MD 生成与导出
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct ExportMeta {
    pub title: String,
    pub turns: usize,
    pub messages: usize,
    pub empty_user: usize,
    pub empty_assistant: usize,
    pub chars: usize,
}

/// 只读预览：按会话 id 取「角色 + 正文」的回合列表（**不写库、不改任何东西**）。
///
/// 用途是「关联会话」页的「查看内容」—— 用户要确认某个账号的副本到底聊了什么，
/// 才好决定「以此为准」拿哪一份。
///
/// 为什么按会话 id 就够、不需要先切到那个账号：**Trae 的多账号共用一个库**，
/// 归属只体现在 `project.user_id` 上。所以只要这个库能解密，任何账号（包括当前
/// 没登录的）的副本都能读出来 —— 这正是用户 2026-10-31 要求的「没登录的账号也应当
/// 可以后台尝试解密」。
///
/// ⚠️ 读之前先 `ensure_decrypted`：刚复制完的会话如果快照还是旧的，这里会读到
/// 空列表，界面就会误报「没有内容」（与关联页那个「内容缺失」是同一个根因）。
pub fn session_turns(client_key: &str, session_id: &str) -> Result<Value, String> {
    if !is_session_id(session_id) {
        return Err("会话 ID 格式不正确，应为 20~24 位十六进制".into());
    }
    // 快照过期时先刷新（失败不阻断：没存密钥/库被占用时照旧读旧快照，
    // 读不到就是空列表，由界面照实说「读不到」，不猜）。
    let _ = ensure_decrypted(client_key, None);
    let conn = open_decrypted(client_key)?;
    let meta = conn
        .query_row(
            "SELECT session_title, ifnull(updated_at, created_at) FROM chat_session \
             WHERE session_id=?",
            [session_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, rusqlite::types::Value>(1)?,
                ))
            },
        )
        .ok();
    let turns = fetch_conversation(&conn, session_id)?;
    let (title, updated) = match meta {
        Some((t, u)) => (t, format_ts(&u)),
        None => (String::new(), String::new()),
    };
    Ok(serde_json::json!({
        "ok": true,
        "sessionId": session_id,
        "title": title,
        "updated": updated,
        "count": turns.len(),
        "turns": turns
            .iter()
            .map(|t| serde_json::json!({
                "role": t.role,
                "text": t.text,
                "tools": t.tools,
            }))
            .collect::<Vec<_>>(),
    }))
}

/// 生成对话记录 MD，返回 (md 文本, 统计)。
pub fn build_chat_md(client_key: &str, session_id: &str) -> Result<(String, ExportMeta), String> {
    if !is_session_id(session_id) {
        return Err("会话 ID 格式不正确，应为 20~24 位十六进制".into());
    }
    let conn = open_decrypted(client_key)?;
    let row = conn
        .query_row(
            "SELECT session_title, created_at, updated_at FROM chat_session WHERE session_id=?",
            [session_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, rusqlite::types::Value>(1)?,
                    row.get::<_, rusqlite::types::Value>(2)?,
                ))
            },
        )
        .map_err(|_| format!("会话 {session_id} 不在当前数据源中"))?;
    let (title, created, updated) = row;
    let turns = fetch_conversation(&conn, session_id)?;

    let label = label_of(client_key);
    let display = if title.trim().is_empty() {
        session_id.to_string()
    } else {
        title.trim().to_string()
    };
    let user_turns = turns.iter().filter(|t| t.role == "user").count();

    let mut l: Vec<String> = Vec::new();
    l.push(format!("# {display}"));
    l.push(String::new());
    l.push(format!("> 来源: {label}  |  Session: `{session_id}`"));
    l.push(format!(
        "> 创建: {}  |  更新: {}  |  轮数: {user_turns}",
        format_ts(&created),
        format_ts(&updated)
    ));
    l.push(String::new());
    l.push("---".into());
    l.push(String::new());

    let mut empty_user = 0usize;
    let mut empty_asst = 0usize;
    for t in &turns {
        let role_name = if t.role == "user" { "user" } else { "assistant" };
        if t.role == "user" && t.text.is_empty() {
            empty_user += 1;
        }
        if t.role == "assistant" && t.text.is_empty() {
            empty_asst += 1;
        }
        l.push(format!("## {role_name}"));
        l.push(String::new());
        l.push(if t.text.is_empty() { "（无记录）".into() } else { t.text.clone() });
        l.push(String::new());
        l.push("---".into());
        l.push(String::new());
    }

    let meta = ExportMeta {
        title: display,
        turns: user_turns,
        messages: turns.len(),
        empty_user,
        empty_assistant: empty_asst,
        chars: turns.iter().map(|t| t.text.len()).sum(),
    };
    Ok((l.join("\n"), meta))
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportedFile {
    pub session_id: String,
    pub filename: String,
    pub path: String,
    pub size_kb: f64,
    pub stats: ExportMeta,
}

/// 导出单个会话为 MD 文件（导出目录内自动去重命名）。
pub fn export_session(client_key: &str, session_id: &str) -> Result<ExportedFile, String> {
    let (md, meta) = build_chat_md(client_key, session_id)?;
    let dir = export_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建导出目录失败: {e}"))?;
    let base = format!(
        "{}_{}_{}.md",
        prefix_of(client_key),
        safe_filename(&meta.title),
        &session_id[..session_id.len().min(8)]
    );
    let mut path = dir.join(&base);
    let mut n = 1usize;
    while path.exists() {
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        path = dir.join(format!("{stem}_{n}.md"));
        n += 1;
    }
    std::fs::write(&path, md).map_err(|e| format!("写导出文件失败: {e}"))?;
    let size_kb = std::fs::metadata(&path)
        .map(|m| m.len() as f64 / 1024.0)
        .unwrap_or(0.0);
    Ok(ExportedFile {
        session_id: session_id.to_string(),
        filename: path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        path: path.to_string_lossy().into_owned(),
        size_kb: (size_kb * 10.0).round() / 10.0,
        stats: meta,
    })
}

/// 会话信息（详情弹窗用）。
///
/// 除计数外还返回**逐回合正文**（`turns[]`），形态对齐 WorkBuddy 的 `WbSessionDetail`，
/// 让两端详情弹窗能共用同一套渲染。Trae 库里的消息是**扁平的 user/assistant 交错序列**，
/// 这里按「一个 user 起头、其后连续 assistant 归并」配对成回合；配不上的 assistant
/// 归到前一个回合（或单独成回合），与 MD 导出的并列顺序保持一致。
pub fn session_detail(client_key: &str, session_id: &str) -> Result<Value, String> {
    if !is_session_id(session_id) {
        return Err("会话 ID 格式不正确，应为 20~24 位十六进制".into());
    }
    let conn = open_decrypted(client_key)?;
    let row = conn
        .query_row(
            "SELECT s.session_title, s.created_at, s.updated_at, COALESCE(p.user_id, '') \
             FROM chat_session s LEFT JOIN project p ON s.project_id = p.project_id \
             WHERE s.session_id=?",
            [session_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, rusqlite::types::Value>(1)?,
                    row.get::<_, rusqlite::types::Value>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .map_err(|_| format!("会话 {session_id} 不在当前数据源中"))?;
    let (title, created, updated, owner_uid) = row;
    let turns = fetch_conversation(&conn, session_id)?;
    let title = if title.trim().is_empty() {
        session_id.to_string()
    } else {
        title.trim().to_string()
    };
    let owner_label = if owner_uid.is_empty() {
        "（无归属）".to_string()
    } else {
        crate::modules::trae_vault::account_label(client_key, &owner_uid)
    };
    let created_s = format_ts(&created);
    let updated_s = format_ts(&updated);

    let rounds = pair_rounds(&turns);
    Ok(json!({
        "session_id": session_id,
        "title": title,
        "source": label_of(client_key),
        "turns": turns.iter().filter(|t| t.role == "user").count(),
        "messages": turns.len(),
        "created": created_s,
        "updated": updated_s,
        // 归属账号（原列表列，本次挪进详情）
        "owner_uid": owner_uid,
        "owner_label": owner_label,
        // 逐回合正文（对齐 WorkBuddy 的 turns[] 形态）
        "rounds": rounds,
    }))
}

/// 把扁平的 user/assistant 消息序列配对成「提问 + 回答」回合。
///
/// ⚠️ 取的是 `Turn.prose`（纯对话正文），不是 `text` —— 后者带着工具调用块，
/// 那是给 Markdown 导出看的；塞进详情弹窗就是一堆 `**[Shell]** {json}` 原始串
/// （用户 2026-11-04：Trae 的详情和 WorkBuddy 完全不是一个东西）。
///
/// 规则（与 MD 导出的并列顺序一致，不丢消息）：
/// - `user` 起一个新回合；
/// - `assistant` 追加到当前回合的回答里，多条用空行连接；
/// - 开头就是 `assistant`（没有前导 user）时单开一个只有回答的回合，不丢弃。
fn pair_rounds(turns: &[Turn]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut cur_user: Option<String> = None;
    let mut cur_asst: Vec<String> = Vec::new();
    let mut cur_tools: usize = 0;

    for t in turns {
        if t.role == "user" {
            // 遇到新的 user：先把上一回合收口
            flush_round(&mut out, &mut cur_user, &mut cur_asst, &mut cur_tools);
            cur_user = Some(t.prose.clone());
        } else {
            if !t.prose.is_empty() {
                cur_asst.push(t.prose.clone());
            }
            cur_tools += t.tools.len();
        }
    }
    flush_round(&mut out, &mut cur_user, &mut cur_asst, &mut cur_tools);
    out
}

/// 把「工具调用块」从正文里剔掉（详情弹窗专用）。
///
/// `render_trae_tool` 产出的每个块都以 `🔧 **[工具名]**` 起头，而对话正文本身
/// 不会凭空出现这个标记 —— 按空行分段、丢掉这种段即可。
///
/// 为什么还要这一道：`Turn.prose` 已经拿不到工具块了，但有的会话
/// （例如会调「回复用户」这类自定义工具的）**上游把工具调用写进了该轮的
/// 最终摘要**，那部分是正文的一部分，只能在最后这一层挡。
fn strip_tool_blocks(s: &str) -> String {
    if !s.contains("🔧 **[") {
        return s.trim().to_string();
    }
    let mut kept: Vec<String> = Vec::new();
    for seg in s.split("\n\n") {
        let t = seg.trim_start();
        let Some(rest) = t.strip_prefix("🔧 **[") else {
            kept.push(seg.to_string());
            continue;
        };
        // 唯一例外：「回复用户」这个工具的入参就是给人看的那句话，捞出来当正文。
        // 其余工具块一律丢弃 —— 它们只是“模型调用了什么”，已经由 `toolCalls` 计数体现。
        if rest.starts_with("ReplyUser]**") {
            if let Some(msg) = tool_message(seg) {
                kept.push(msg);
            }
        }
    }
    kept.join("\n\n").trim().to_string()
}

/// 从工具块里取出 `{"message": "…"}` 的正文（只对 `ReplyUser` 有意义）。
fn tool_message(seg: &str) -> Option<String> {
    let start = seg.find('{')?;
    let end = seg.rfind('}')?;
    let v: Value = serde_json::from_str(&seg[start..=end]).ok()?;
    v.get("message")
        .and_then(|m| m.as_str())
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
}

/// 把当前累积的回合推进 `out`；尚未开始任何内容时是空操作。
fn flush_round(
    out: &mut Vec<Value>,
    user: &mut Option<String>,
    asst: &mut Vec<String>,
    tools: &mut usize,
) {
    if user.is_none() && asst.is_empty() {
        return;
    }
    out.push(json!({
        "userText": strip_tool_blocks(&user.take().unwrap_or_default()),
        "assistantText": strip_tool_blocks(&asst.join("\n\n")),
        "toolCalls": *tools,
    }));
    asst.clear();
    *tools = 0;
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportAllReport {
    pub path: String,
    pub filename: String,
    pub ok: usize,
    pub failed: Vec<String>,
    pub total: usize,
}

/// 一键导出全部会话为 zip（可跨数据源）。
pub fn export_all(sources: &[String]) -> Result<ExportAllReport, String> {
    if sources.is_empty() {
        return Err("未指定数据源".into());
    }
    let dir = export_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建导出目录失败: {e}"))?;
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let tag = sources
        .iter()
        .map(|s| if s == "trae-cn" { "traecn" } else { "solo" })
        .collect::<Vec<_>>()
        .join("_");
    let fname = format!("trae_chats_{tag}_{stamp}.zip");
    let path = dir.join(&fname);

    let file = std::fs::File::create(&path).map_err(|e| format!("创建 zip 失败: {e}"))?;
    let mut zw = zip::ZipWriter::new(file);
    let opts = zip::write::FileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);

    let mut ok = 0usize;
    let mut total = 0usize;
    let mut failed: Vec<String> = Vec::new();
    let mut any_found = false;

    for src in sources {
        let sessions = list_sessions(src);
        match sessions {
            Err(e) => failed.push(format!("{}: {e}", label_of(src))),
            Ok(list) => {
                if !list.is_empty() {
                    any_found = true;
                }
                total += list.len();
                for s in &list {
                    match build_chat_md(src, &s.id) {
                        Ok((md, meta)) => {
                            let name = format!(
                                "{}_{}_{}.md",
                                prefix_of(src),
                                safe_filename(&meta.title),
                                &s.id[..s.id.len().min(8)]
                            );
                            let _ = zw.start_file(name, opts);
                            let _ = zw.write_all(md.as_bytes());
                            ok += 1;
                        }
                        Err(e) => failed.push(format!("{}: {e}", s.id)),
                    }
                }
            }
        }
    }

    if !any_found {
        let _ = zw.finish();
        let _ = std::fs::remove_file(&path);
        let msg = if failed.is_empty() {
            "未找到任何会话".to_string()
        } else {
            format!("未找到任何会话；{}", failed.join("；"))
        };
        return Err(msg);
    }

    if !failed.is_empty() {
        let note = format!(
            "以下会话导出失败（数据异常，不影响其余文件）：\n\n{}",
            failed.join("\n")
        );
        let _ = zw.start_file("_导出失败清单.txt", opts);
        let _ = zw.write_all(note.as_bytes());
    }

    zw.finish().map_err(|e| format!("完成 zip 失败: {e}"))?;
    Ok(ExportAllReport {
        path: path.to_string_lossy().into_owned(),
        filename: fname,
        ok,
        failed,
        total,
    })
}

/// 便捷：删除文件（供前端清理过期 zip 等）。
pub fn remove_file_quiet(path: &Path) {
    let _ = std::fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真机探针（`#[ignore]`）：确认「查看内容」能读到真实会话的正文。
    ///
    /// 只读，不改任何数据。跑法：
    /// `cargo test -p wb-switch-core --lib turns_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn turns_probe_reads_real_conversation() {
        let key = "trae-cn";
        let list = list_sessions(key).expect("读会话列表失败");
        println!("会话总数 {}", list.len());
        let s = list
            .iter()
            .find(|s| s.messages > 0)
            .expect("没有带正文的会话");
        println!("取会话 {} | owner={} | msgs={}", s.id, s.owner_uid, s.messages);
        let v = session_turns(key, &s.id).expect("读回合失败");
        println!("title = {}", v["title"]);
        println!("count = {}", v["count"]);
        if let Some(t) = v["turns"].as_array().and_then(|a| a.first()) {
            let text = t["text"].as_str().unwrap_or("");
            println!(
                "第一轮 role={} text[:120]={}",
                t["role"],
                text.chars().take(120).collect::<String>()
            );
        }
        assert!(
            v["count"].as_u64().unwrap_or(0) > 0,
            "能读到的会话必须至少有 1 轮"
        );
    }

    fn turn(role: &str, text: &str, tools: &[&str]) -> Turn {
        Turn {
            role: role.to_string(),
            prose: text.to_string(),
            text: text.to_string(),
            tools: tools.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// 正常的 user/assistant 交错：逐条配对成回合。
    /// 详情里的正文必须是「人话」：工具块丢掉，「回复用户」的内容留下。
    #[test]
    fn strip_tool_blocks_keeps_prose_and_reply() {
        let raw = "先说结论。\n\n🔧 **[Shell]**\n```json\n{\"command\":\"ls\"}\n```\n\n🔧 **[ReplyUser]**\n```json\n{\"message\":\"嗨，我在。\"}\n```";
        assert_eq!(strip_tool_blocks(raw), "先说结论。\n\n嗨，我在。");
        // 没有工具块的正文原样返回（只裁掉首尾空白）
        assert_eq!(strip_tool_blocks("  一段普通正文  "), "一段普通正文");
        // 全是工具块时给空串，前端会显示「(无正文)」，而不是一堆 JSON
        assert_eq!(strip_tool_blocks("🔧 **[Shell]**\n```json\n{}\n```"), "");
    }

    #[test]
    fn pair_rounds_matches_user_with_following_assistant() {
        let turns = vec![
            turn("user", "问题一", &[]),
            turn("assistant", "回答一", &["Read"]),
            turn("user", "问题二", &[]),
            turn("assistant", "回答二", &[]),
        ];
        let r = pair_rounds(&turns);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0]["userText"], "问题一");
        assert_eq!(r[0]["assistantText"], "回答一");
        assert_eq!(r[0]["toolCalls"], 1);
        assert_eq!(r[1]["userText"], "问题二");
        assert_eq!(r[1]["assistantText"], "回答二");
    }

    /// 同一个 user 后跟多条 assistant（工具调用拆成多段）时，回答要合并而不是丢掉。
    #[test]
    fn pair_rounds_merges_multiple_assistant_messages_into_one_round() {
        let turns = vec![
            turn("user", "问", &[]),
            turn("assistant", "第一段", &["Bash"]),
            turn("assistant", "第二段", &["Read", "Write"]),
        ];
        let r = pair_rounds(&turns);
        assert_eq!(r.len(), 1, "多条 assistant 应归并进同一回合");
        assert_eq!(r[0]["assistantText"], "第一段\n\n第二段");
        assert_eq!(r[0]["toolCalls"], 3, "工具调用数应累加");
    }

    /// 开头就是 assistant（没有前导 user）不能丢，要单开一个只有回答的回合。
    #[test]
    fn pair_rounds_keeps_leading_assistant_without_user() {
        let turns = vec![turn("assistant", "开场白", &[]), turn("user", "问", &[])];
        let r = pair_rounds(&turns);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0]["userText"], "");
        assert_eq!(r[0]["assistantText"], "开场白");
        assert_eq!(r[1]["userText"], "问");
        assert_eq!(r[1]["assistantText"], "", "该回合没有回答，答案为空串而不是被省略");
    }

    /// 结尾悬空的 user（有问无答）也要保留，否则列表里会少一轮。
    #[test]
    fn pair_rounds_keeps_trailing_user_without_assistant() {
        let turns = vec![turn("user", "有问无答", &[])];
        let r = pair_rounds(&turns);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["userText"], "有问无答");
        assert_eq!(r[0]["assistantText"], "");
    }

    /// 空序列不产生任何回合（也不能因为 flush 判空逻辑漏判而多出一个空回合）。
    #[test]
    fn pair_rounds_of_empty_input_is_empty() {
        assert!(pair_rounds(&[]).is_empty());
    }

    /// 角色大小写/其余取值一律当 assistant 处理（库里的 role 不只是 user/assistant）。
    #[test]
    fn pair_rounds_treats_non_user_roles_as_assistant() {
        let turns = vec![turn("user", "问", &[]), turn("system", "系统提示", &[])];
        let r = pair_rounds(&turns);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["assistantText"], "系统提示");
    }

    #[test]
    fn backup_group_key_parses_all_four_naming_schemes() {
        // ① trae/backup 的「删除前」整库备份（含 -wal / -shm 兄弟文件）
        assert_eq!(
            backup_owner_and_stamp("solo-cn_before_delete_20261004_183502.db.bak"),
            ("solo-cn".to_string(), "20261004_183502".to_string())
        );
        assert_eq!(
            backup_owner_and_stamp("solo-cn_before_delete_20261004_183502-wal.db.bak"),
            ("solo-cn".to_string(), "20261004_183502".to_string())
        );
        // ② ★ T62 根因：**「编辑前」也必须归到同一个 owner**。
        //    老实现只认 `_before_delete_` ⇒ 这一步会掉进 `-` 分支 ⇒ 15 份备份各自成组、
        //    `prune_backups(dir, 1)` 一批都删不掉（实测堆了 5.3 GB）。
        assert_eq!(
            backup_owner_and_stamp("trae-cn_before_edit_20261010_194737.db.bak"),
            ("trae-cn".to_string(), "20261010_194737".to_string())
        );
        assert_eq!(
            backup_owner_and_stamp("solo-cn_before_edit_20261011_205723-wal.db.bak"),
            ("solo-cn".to_string(), "20261011_205723".to_string())
        );
        // ③ trae/import_backup 与 workbuddy_import_backup 的子目录
        assert_eq!(
            backup_owner_and_stamp("solo-cn-20261003-200952"),
            ("solo-cn".to_string(), "20261003-200952".to_string())
        );
        assert_eq!(
            backup_owner_and_stamp("trae-cn-20261004-194801"),
            ("trae-cn".to_string(), "20261004-194801".to_string())
        );
        // ④ ★ 不带客户端前缀的裸时间戳（`workbuddy_export_backup`）：
        //    owner 必须是**空串**（= 整个目录一组），不能是条目名自己 ——
        //    否则每一批都自成一组的「最新一批」，永远命中安全网、永远清不掉。
        assert_eq!(
            backup_owner_and_stamp("20261011-205734"),
            (String::new(), "20261011-205734".to_string())
        );
        // ④ ★ 认不出的名字（历史遗留的中间产物目录）也归「整个目录」一组，
        //    **不能**「自己当 owner、stamp 留空」—— 那样每份都自成一个只有 1 批的组，
        //    永远命中「最新一批永不清」的安全网 ⇒ **一份都删不掉**（T66 修的 T62 残留）。
        //    整名当 stamp ⇒ 组内仍是各自独立的一批，份数 / 容量规则照样能落到它头上。
        assert_eq!(
            backup_owner_and_stamp("heal-1791298713"),
            (String::new(), "heal-1791298713".to_string())
        );
    }

    #[test]
    fn legacy_unrecognized_backups_still_get_pruned() {
        // 复刻真机：`trae/import_backup` 里 `heal-1791298713` 白占 314 MB 却删不掉。
        //
        // ⚠️ 判据**刻意不依赖目录 mtime 的先后**：NTFS 上目录时间戳是**延迟刷新**的
        //    （同一批内新建的几个目录 mtime 常常一模一样），拿它排顺序的断言必然时好时坏。
        //    真正的回归点只有一个：**旧实现下这里判定出的「该清」是 0 条，新实现是 2 条**。
        //    —— 旧实现给每个认不出的名字单独一个 owner，每组只有 1 批 ⇒ 永远被安全网保护。
        use crate::modules::settings::{excess_batches, BackupRetention};

        let root = std::env::temp_dir().join(format!("wb_prune_heal_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mk = |name: &str, kb: usize| {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("database.db"), vec![0u8; kb * 1024]).unwrap();
        };
        mk("heal-1791298713", 100);
        mk("20261011-205734", 10);
        mk("20261012-101010", 10);

        let batches = list_backup_batches(&root);
        assert_eq!(batches.len(), 3, "三份各自成一批");
        for b in &batches {
            assert_eq!(b.owner, "", "无名条目（含 heal-*）必须都归到「整个目录」这一组");
            assert!(b.at_ms > 0, "时间必须由 mtime 兜底（stamp 解不出时），否则永远不参与时间判定");
        }

        let facts: Vec<_> = batches_with_facts(&root).into_iter().map(|(_, f)| f).collect();
        // 不按时间 / 容量判，只按份数：owner="" 下 3 批只留 1 批 ⇒ 该清 2 批。
        // 旧实现下这里会是 **0**（三份分属三个 owner，谁都是自己那组的最新一批）。
        let p = BackupRetention { enabled: true, keep_days: 0, keep_count: 1, max_total_mb: 0 };
        let excess = excess_batches(&facts, &p, crate::modules::config::now_ms());
        assert_eq!(
            excess.len(),
            2,
            "owner 归组修好后 3 批该清 2 批；若为 0 说明又变回「每份自成一 owner」了"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn before_edit_backups_now_get_pruned_like_delete_ones() {
        // 直接复刻真机形态：`trae-cn` 1 份「删除前」+ 5 份「编辑前」。
        // 老实现里那 5 份各自成组 ⇒ keep=1 时一份都删不掉；修好后它们同属 `trae-cn`。
        let root = std::env::temp_dir().join(format!("wb_prune_edit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("trae-cn_before_delete_20261010_201624.db.bak"), vec![0u8; 50]).unwrap();
        for (i, stamp) in ["20261010_194737", "20261010_194917", "20261010_200613", "20261010_200635", "20261010_200646"]
            .iter()
            .enumerate()
        {
            let _ = i;
            std::fs::write(
                root.join(format!("trae-cn_before_edit_{stamp}.db.bak")),
                vec![0u8; 10],
            )
            .unwrap();
        }

        let batches = list_backup_batches(&root);
        assert_eq!(batches.len(), 6, "1 份删除前 + 5 份编辑前，应合成 6 批");
        assert!(
            batches.iter().all(|b| b.owner == "trae-cn"),
            "编辑前备份必须与删除前备份同属一个 owner，实际 owner：{:?}",
            batches.iter().map(|b| b.owner.clone()).collect::<Vec<_>>()
        );

        // keep=1 ⇒ 只留最新一批（`20261010_201624` 字典序最大），其余 5 份「编辑前」全删
        let (removed, freed) = prune_backups(&root, 1);
        assert_eq!(removed, 5);
        assert_eq!(freed, 50);
        assert!(!root.join("trae-cn_before_edit_20261010_194737.db.bak").exists());
        assert!(root.join("trae-cn_before_delete_20261010_201624.db.bak").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bare_timestamp_backups_share_one_group_and_get_pruned() {
        // `workbuddy_export_backup` 的真实形态：只有裸时间戳，没有客户端前缀。
        let root = std::env::temp_dir().join(format!("wb_prune_bare_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for stamp in ["20261001-100000", "20261005-100000", "20261011-205734"] {
            let d = root.join(stamp);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("database.db"), vec![0u8; 7]).unwrap();
        }

        let batches = list_backup_batches(&root);
        assert_eq!(batches.len(), 3);
        assert!(
            batches.iter().all(|b| b.owner.is_empty()),
            "裸时间戳条目应归到「整个目录」一组（owner 为空串）"
        );

        let (removed, freed) = prune_backups(&root, 1);
        assert_eq!(removed, 2, "应删掉最旧的 2 个子目录");
        assert_eq!(freed, 14);
        assert!(root.join("20261011-205734").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stamp_to_ms_parses_both_formats_and_gives_zero_on_garbage() {
        // 两种分隔符都要认；解不出必须是 0（= 时间未知），不是「很旧」
        assert!(stamp_to_ms("20261011_205734") > 0);
        assert_eq!(stamp_to_ms("20261011_205734"), stamp_to_ms("20261011-205734"));
        assert_eq!(stamp_to_ms(""), 0);
        assert_eq!(stamp_to_ms("20261011"), 0);
        assert_eq!(stamp_to_ms("heal-1791298713"), 0);
        assert_eq!(stamp_to_ms("not-a-stamp"), 0);
    }

    /// **策略版**：份数触发 + 「最新一批永不清」的安全网。
    #[test]
    fn prune_with_policy_honours_count_and_never_drops_newest() {
        use crate::modules::settings::BackupRetention;
        let root = std::env::temp_dir().join(format!("wb_prune_policy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // trae-cn 4 批、solo-cn 1 批
        for stamp in ["20260101_100000", "20260102_100000", "20260103_100000", "20260104_100000"] {
            std::fs::write(root.join(format!("trae-cn_before_edit_{stamp}.db.bak")), vec![0u8; 10]).unwrap();
        }
        std::fs::write(root.join("solo-cn_before_delete_20260101_100000.db.bak"), vec![0u8; 10]).unwrap();

        // 只按份数判：每个 owner 留 2 批；时间/容量都关掉（默认 30 天 / 4 GB 会把
        // 2026-01 那批按时间判掉，那会掩盖「份数」这条规则本身）
        let p = BackupRetention { enabled: true, keep_days: 0, keep_count: 2, max_total_mb: 0 };
        let (removed, _) = prune_with(&root, &p, 1_800_000_000_000);
        assert_eq!(removed, 2, "trae-cn 应删最旧 2 批；solo-cn 只有 1 批不动");

        let left: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(left.iter().any(|n| n.contains("20260104_100000")), "最新一批必须留着：{left:?}");
        assert!(left.iter().any(|n| n.contains("solo-cn")), "solo-cn 唯一一批必须留着：{left:?}");
        assert_eq!(left.len(), 3);

        // 再把两份都留成「只剩最新一批」的极端设置，最新那一批依然不能动
        let p2 = BackupRetention { enabled: true, keep_days: 0, keep_count: 1, max_total_mb: 1 };
        let _ = prune_with(&root, &p2, 1_800_000_000_000);
        let left2: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(left2.iter().any(|n| n.contains("20260104_100000")));
        assert!(left2.iter().any(|n| n.contains("solo-cn")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_with_policy_disabled_touches_nothing() {
        use crate::modules::settings::BackupRetention;
        let root = std::env::temp_dir().join(format!("wb_prune_off_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for stamp in ["20260101_100000", "20260102_100000", "20260103_100000"] {
            std::fs::write(root.join(format!("trae-cn_before_edit_{stamp}.db.bak")), vec![0u8; 10]).unwrap();
        }
        let p = BackupRetention { enabled: false, keep_days: 1, keep_count: 1, max_total_mb: 1 };
        assert_eq!(prune_with(&root, &p, 1_800_000_000_000), (0, 0));
        assert_eq!(std::fs::read_dir(&root).unwrap().flatten().count(), 3);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 关键行为：**每个客户端各自保留最新 `keep` 批**，且同批的 `-wal`/`-shm`
    /// 兄弟文件必须整组删除（只删主库会留下无主的 wal）。
    #[test]
    fn prune_keeps_newest_per_client_and_removes_sibling_files() {
        let root = std::env::temp_dir().join(format!("wb_prune_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // solo-cn 三批（每批 3 个文件），trae-cn 两批
        let mk = |name: &str, bytes: usize| {
            let p = root.join(name);
            std::fs::write(&p, vec![0u8; bytes]).unwrap();
        };
        for stamp in ["20261001_100000", "20261002_100000", "20261003_100000"] {
            mk(&format!("solo-cn_before_delete_{stamp}.db.bak"), 100);
            mk(&format!("solo-cn_before_delete_{stamp}-wal.db.bak"), 10);
            mk(&format!("solo-cn_before_delete_{stamp}-shm.db.bak"), 5);
        }
        for stamp in ["20261001_090000", "20261002_090000"] {
            mk(&format!("trae-cn_before_delete_{stamp}.db.bak"), 50);
        }

        let (removed, freed) = prune_backups(&root, 2);
        // solo-cn: 删最旧 1 批 = 3 个文件；trae-cn: 2 批 ≤ keep，不动
        assert_eq!(removed, 3);
        assert_eq!(freed, 115);

        let left: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !left.iter().any(|n| n.contains("20261001_100000")),
            "最旧的 solo-cn 批次（含 wal/shm 兄弟文件）应被整组删除，实际残留：{left:?}"
        );
        assert_eq!(left.len(), 8, "应剩 solo-cn 2 批 × 3 文件 + trae-cn 2 批 × 1 文件");

        // keep 大于批次数时不动任何东西
        let (removed2, freed2) = prune_backups(&root, 99);
        assert_eq!((removed2, freed2), (0, 0));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_recurses_into_backup_subdirs_and_counts_bytes() {
        let root = std::env::temp_dir().join(format!("wb_prune_dir_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        for (name, n) in [("solo-cn-20261001-100000", 3), ("solo-cn-20261002-100000", 3), ("solo-cn-20261003-100000", 3)] {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("database.db"), vec![0u8; n]).unwrap();
        }

        let (removed, freed) = prune_backups(&root, 2);
        assert_eq!(removed, 1, "应删掉最旧的 1 个子目录");
        assert_eq!(freed, 3, "回收字节数应包含子目录内的文件");
        assert!(!root.join("solo-cn-20261001-100000").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_on_missing_dir_is_noop() {
        let root = std::env::temp_dir().join("wb_prune_missing_dir");
        assert_eq!(prune_backups(&root, 1), (0, 0));
    }

    // ---- 正文搜索的两个易错点：LIKE 转义 与 多字节截断 --------------------

    /// 用户输入里的 `%` / `_` 必须按字面匹配，否则一个 `%` 就变成「搜全部」。
    #[test]
    fn like_pattern_escapes_wildcards() {
        assert_eq!(like_pattern("abc"), "%abc%");
        assert_eq!(like_pattern("100%_x"), "%100\\%\\_x%");
        // 反斜杠自己也要转义，否则 ESCAPE 把后面的字符吃掉。
        assert_eq!(like_pattern("a\\b"), "%a\\\\b%");
    }

    /// 中文按**字符**截断：按字节切会把汉字切成乱码（这句是回归测试）。
    #[test]
    fn snippet_cuts_by_chars_not_bytes() {
        let text = "前面很长的一段中文用来测试截断位置是否安全助手回答在这里后面还有很多内容也要截掉一些才对";
        let s = snippet_of(text, "助手回答", 4).expect("应命中");
        assert!(s.contains("助手回答"), "命中词必须留在片段里：{s}");
        // 每边最多 4 个字符 + 命中 4 字 + 两侧省略号。
        assert_eq!(s.chars().count(), 4 + 4 + 4 + 2, "实际片段：{s}");
        assert!(s.starts_with('…') && s.ends_with('…'));
    }

    /// 命中在开头/结尾时不该多出省略号。
    #[test]
    fn snippet_omits_ellipsis_at_edges() {
        assert_eq!(snippet_of("hello world", "hello", 10).unwrap(), "hello world");
        assert_eq!(snippet_of("hello world", "world", 10).unwrap(), "hello world");
        assert!(snippet_of("hello", "absent", 10).is_none());
    }

    /// 真机探针（`#[ignore]`）：对着本机真实库跑一次正文搜索，只读。
    ///
    /// 跑法：`cargo test -p wb-switch-core --lib search_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn search_probe_finds_real_content() {
        let v = search_messages("trae-cn", "Moonshot", 10).expect("搜索失败");
        println!(
            "命中会话 {} 个（扫描 {} 行，{} ms）truncated={}",
            v["matchedSessions"], v["scanned"], v["elapsedMs"], v["truncated"]
        );
        for s in v["sessions"].as_array().cloned().unwrap_or_default() {
            println!(
                "[{}] hits={} pinned={} {}",
                s["session_id"].as_str().unwrap_or(""),
                s["hits"],
                s["pinned"],
                s["title"].as_str().unwrap_or("")
            );
            for it in s["items"].as_array().cloned().unwrap_or_default() {
                println!("   {} | {}", it["role"].as_str().unwrap_or(""), it["snippet"].as_str().unwrap_or(""));
            }
        }
    }

    /// 回归（2026-12-01 用户反馈）：Trae 会话的「更新时间」整整早 8 小时。
    ///
    /// 根因：库里存的是真实 UTC 时刻（秒/毫秒），`DateTime::from_timestamp` 返回 UTC，
    /// 直接 `format` 出来就是 UTC 墙钟 —— 东八区看着像「差 8 个时区」。
    ///
    /// 判据用**回环**：显示串按本机时区解析回去，必须等于原始时间戳。
    /// 这样不依赖测试机时区；而一旦又退回 UTC 格式化，在非 UTC 机器上会差一个偏移量。
    #[test]
    fn format_ts_renders_in_local_time() {
        use chrono::TimeZone;

        let ms: i64 = 1_796_000_000_000;
        let text = format_ts(&rusqlite::types::Value::Integer(ms));
        let naive = chrono::NaiveDateTime::parse_from_str(&text, "%Y-%m-%d %H:%M:%S")
            .unwrap_or_else(|e| panic!("显示串 {text} 不是预期格式: {e}"));
        let back = chrono::Local
            .from_local_datetime(&naive)
            .single()
            .expect("本地时间应唯一")
            .timestamp_millis();
        assert!(
            (back - ms).abs() <= 1000,
            "显示串 {text} 还原后与原始时间戳差 {} ms（多半是把 UTC 直接格式化了）",
            back - ms
        );

        // 秒级入参走同一条路（Trae 的 `updated_at` 是秒）
        assert_eq!(format_ts(&rusqlite::types::Value::Integer(ms / 1000)), text);

        // 文本原样返回：有些表存的就是本地时间字符串，不能二次解释
        assert_eq!(
            format_ts(&rusqlite::types::Value::Text("2026-12-01 21:04:47".into())),
            "2026-12-01 21:04:47"
        );
    }
}
