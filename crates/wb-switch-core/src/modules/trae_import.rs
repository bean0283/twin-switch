//! 跨账号会话导入：把「本账号解密出的会话记录」写入另一个账号的本地加密库。
//!
//! 目标按**账号**（client@account）而不是客户端划分：同一客户端（如 TRAE SOLO CN）
//! 下的多个账号共享同一个本地库，跨账号导入 = 在明文副本里**复制会话并改写归属**
//! （新 session_id / message_id + project 指向目标 uid），源账号记录保留。
//!
//! 原理（与 `trae_decrypt` 严格对称的页面级实现，零新增依赖）：
//!   1. 目标库先整体解密为明文副本（复用 `decrypt_database`，按页分块多线程）；
//!   2. 在明文副本上插入源会话数据（rusqlite 动态列复制，列交集保真）；
//!   3. 把明文副本加密回写为 SQLCipher 库；
//!   4. 校验 + 原子替换（先备份原库与 wal/shm，失败回滚）。
//!
//! 第 3 步用 **`write_db_incremental`**（v0.0.6 起）：整库密文照抄一份，逐页把明文与
//! 原库比对，**只对变动的页**重新加密回写，其余页直接沿用原密文。依据是 SQLCipher
//! 逐页独立加密（每页自带随机 IV + HMAC、页号参与 HMAC、页长恒 4096），
//! 因此**首页 salt 必须沿用原值**——mac key 由 `key + salt` 派生，换 salt 会让所有
//! 未变动页的 HMAC 失效。实测 279 MB / 71477 页的库只改 3 行时，重写量 5 页（0.02 MB）。
//! `encrypt_db_file` / `encrypt_db_file_in_place`（整库重写）保留给 CLI 与回归测试使用。
//!
//! 前置约束：
//!   · 目标账号必须在本机登录过（有 database.db，且密钥可得：存盘密钥优先，
//!     无存盘密钥时需该账号进程运行中做内存扫描）；
//!   · 导入时目标客户端必须退出（避免文件占用与 WAL 不一致），会自动杀进程。
//!
//! 已知边界：写进目标库的会话是「本地新增」行，与云端任务列表的双向同步行为
//! 未定义——若该账号云端同步会清理本地孤儿行，导入的会话可能被覆盖。

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::modules::trae_decrypt::{
    decrypt_database, decrypt_page, derive_mac_key, hex_to_bytes, verify_page1_hmac,
};
use crate::modules::trae_discover::{database_path, get_client, list_installed_clients, storage_json_path};
use crate::modules::trae_export::{decrypted_db_path, open_decrypted};
use crate::modules::trae_km::aes_cbc_encrypt;
use crate::modules::trae_memory_scan::{load_saved_key, save_key, scan_for_key};
use crate::modules::trae_switch::{
    is_running_own, launch, stop_for_maintenance, MaintenanceStop,
};
use crate::modules::trae_vault::{list_vault_accounts, read_meta, uid_of_account, uid_from_storage_text};
use aes::Aes256;

const PAGE_SZ: usize = 4096;
const KEY_SZ: usize = 32;
const SALT_SZ: usize = 16;
const IV_SZ: usize = 16;
const HMAC_SZ: usize = 64;
const RESERVE_SZ: usize = 80;
/// 页 1 加密载荷起始（跳过 salt）。
const AUTH_DATA_START: usize = SALT_SZ;
/// 加密载荷 / 可用数据长度（4096 - 80）。
const USABLE_SZ: usize = PAGE_SZ - RESERVE_SZ;
/// HMAC 起始偏移（IV 之后）。
const HMAC_START: usize = PAGE_SZ - HMAC_SZ;

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut out = [0u8; N];
    getrandom::getrandom(&mut out).map_err(|e| format!("随机数生成失败: {e}"))?;
    Ok(out)
}

/// 生成与客户端原生一致的 24 位十六进制 id（12 随机字节）。
/// 客户端原生 session_id / message_id / project_id 均为 24 位 hex；
/// 32 位 UUID 会触发工具内 `is_session_id`（20~24 位）校验失败，导致详情/MD/删除不可用。
pub(crate) fn native_hex_id() -> String {
    let b = random_bytes::<12>().unwrap_or([0u8; 12]);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 把 `chat_session.context`（JSON 字符串）里的 `last_real_project_id` 换成 `new_pid`。
///
/// 为什么必须改：同库复制时副本照抄源行的 `context`，其中 `last_real_project_id` 仍指向
/// **源账号的旧项目**。Trae 用它定位会话的「真实工程」，指向不存在的项目会触发客户端
/// 自身的修复/重建逻辑，配合 `session_project` 归属不一致，就出现「在客户端里删不掉、
/// 重启后记录复活」。
///
/// 返回 `None` 表示「无需改写」（不是 JSON 对象、本来就没有该键、或值已等于 `new_pid`），
/// 调用方保持原值。解析失败同样返回 `None` —— 宁可不动也不能把客户的 context 写坏。
pub(crate) fn rewrite_last_real_project_id(context: &str, new_pid: &str) -> Option<String> {
    let mut v: Value = serde_json::from_str(context).ok()?;
    let obj = v.as_object_mut()?;
    let cur = obj.get("last_real_project_id")?.as_str()?;
    if cur == new_pid {
        return None;
    }
    obj.insert(
        "last_real_project_id".into(),
        Value::String(new_pid.to_string()),
    );
    serde_json::to_string(&v).ok()
}

/// 把一页明文（标准 SQLite 页，usable=4016）加密成 SQLCipher 页。
fn encrypt_sqlcipher_page(
    enc_key: &[u8; KEY_SZ],
    mac_key: &[u8; KEY_SZ],
    salt: [u8; SALT_SZ],
    pgno: u64,
    plain: &[u8; PAGE_SZ],
) -> Result<[u8; PAGE_SZ], String> {
    let mut out = [0u8; PAGE_SZ];
    let iv = random_bytes::<IV_SZ>()?;
    let (cipher_start, content) = if pgno == 1 {
        out[..SALT_SZ].copy_from_slice(&salt);
        (SALT_SZ, &plain[SALT_SZ..USABLE_SZ])
    } else {
        (0usize, &plain[..USABLE_SZ])
    };
    let cipher = aes_cbc_encrypt::<Aes256>(enc_key, &iv, content);
    if cipher.len() != USABLE_SZ - cipher_start {
        return Err(format!("页面加密长度不符：{}-{}", cipher.len(), cipher_start));
    }
    out[cipher_start..USABLE_SZ].copy_from_slice(&cipher);
    out[USABLE_SZ..USABLE_SZ + IV_SZ].copy_from_slice(&iv);

    // HMAC 覆盖密文+IV：页 1 从 salt 之后起，其余页从页首起；页号按 SQLCipher 约定取 4 字节
    use hmac::{Hmac, Mac};
    let hmac_start = if pgno == 1 { AUTH_DATA_START } else { 0 };
    let mut mac = Hmac::<sha2::Sha512>::new_from_slice(mac_key).map_err(|e| e.to_string())?;
    mac.update(&out[hmac_start..HMAC_START]);
    mac.update(&(pgno as u32).to_le_bytes());
    let digest = mac.finalize().into_bytes();
    out[HMAC_START..].copy_from_slice(&digest[..HMAC_SZ]);
    Ok(out)
}

/// 加密整库：明文副本 → SQLCipher 文件。返回写入页数。
/// 明文副本的页 1 头 reserved 字段必须已是 80（见 `prepare_plain_copy`），
/// 保证 SQLite 写入时不会越过 [..4016] 区域，页尾 80 字节保持清零。
pub fn encrypt_db_file(
    enc_key_hex: &str,
    plain_path: &Path,
    out_path: &Path,
    on_progress: Option<&dyn Fn(&str)>,
) -> Result<u64, String> {
    let enc_key_vec = hex_to_bytes(enc_key_hex.trim());
    if enc_key_vec.len() != KEY_SZ {
        return Err("密钥必须是 64 位十六进制字符串".into());
    }
    let mut enc_key = [0u8; KEY_SZ];
    enc_key.copy_from_slice(&enc_key_vec);
    let mut fin = std::fs::File::open(plain_path).map_err(|e| format!("打开明文副本失败: {e}"))?;
    use std::io::{Read, Seek, Write};
    let size = fin
        .seek(std::io::SeekFrom::End(0))
        .map_err(|e| format!("读取明文副本大小失败: {e}"))?;
    fin.seek(std::io::SeekFrom::Start(0))
        .map_err(|e| format!("定位失败: {e}"))?;
    if size % PAGE_SZ as u64 != 0 {
        return Err(format!("明文副本大小 {size} 不是页大小整数倍，结构异常"));
    }
    let pages = size / PAGE_SZ as u64;
    if pages == 0 {
        return Err("明文副本为空".into());
    }
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建输出目录失败: {e}"))?;
    }
    let mut fout = std::fs::File::create(out_path).map_err(|e| format!("创建加密库失败: {e}"))?;

    let salt = random_bytes::<SALT_SZ>()?;
    let mac_key = derive_mac_key(&enc_key, &salt);
    let mut buf = [0u8; PAGE_SZ];
    let t0 = std::time::Instant::now();
    for pgno in 1..=pages {
        fin.read_exact(&mut buf).map_err(|e| format!("读取明文页 {pgno} 失败: {e}"))?;
        // 明文库 reserve 区（[4016..4096]）必须全零，否则加密会丢字节
        if buf[USABLE_SZ..].iter().any(|b| *b != 0) {
            return Err(format!(
                "明文页 {pgno} 的尾部保留区非零（客户端版本不兼容？），中止回写以防数据损坏"
            ));
        }
        let enc = encrypt_sqlcipher_page(&enc_key, &mac_key, salt, pgno, &buf)?;
        fout.write_all(&enc).map_err(|e| format!("写加密页 {pgno} 失败: {e}"))?;
        if let Some(cb) = on_progress {
            if pgno % 256 == 0 || pgno == pages {
                cb(&format!(
                    "加密回写 {pgno}/{pages} 页（{:.0}%）",
                    pgno as f64 * 100.0 / pages as f64
                ));
            }
        }
    }
    let _ = t0;

    // 自检：首页 HMAC 必须通过，否则拒绝替换
    let mut page1 = [0u8; PAGE_SZ];
    {
        let mut chk = std::fs::File::open(out_path).map_err(|e| e.to_string())?;
        chk.read_exact(&mut page1).map_err(|e| format!("自检读首页失败: {e}"))?;
    }
    if !verify_page1_hmac(&enc_key, &page1) {
        return Err("加密回写自检失败：首页 HMAC 校验不通过，已中止替换".into());
    }
    Ok(pages)
}

/// 加密整库：明文副本 **原地** 改写为 SQLCipher 文件。返回页数。
///
/// 与 `encrypt_db_file` 的唯一区别是输出覆盖输入本身，省掉一份与明文等大的新库文件。
/// Trae 的目标库实测 279 MB（71477 页），一次导入的**峰值占用因此少 279 MB**。
///
/// 为什么原地安全：SQLCipher 的页加密是**逐页独立**的——每页自带随机 IV 与 HMAC，页号参与
/// HMAC，页与页之间没有依赖；加解密前后页大小恒为 4096。所以「读第 N 页 → 立即写回第 N 页
/// 的同一偏移」不会破坏尚未处理的其他页。
pub fn encrypt_db_file_in_place(
    enc_key_hex: &str,
    path: &Path,
    on_progress: Option<&dyn Fn(&str)>,
) -> Result<u64, String> {
    use std::io::{Read, Seek, SeekFrom, Write};

    let enc_key_vec = hex_to_bytes(enc_key_hex.trim());
    if enc_key_vec.len() != KEY_SZ {
        return Err("密钥必须是 64 位十六进制字符串".into());
    }
    let mut enc_key = [0u8; KEY_SZ];
    enc_key.copy_from_slice(&enc_key_vec);

    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("打开明文副本失败: {e}"))?;
    let size = f.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    if size % PAGE_SZ as u64 != 0 {
        return Err(format!("明文副本大小 {size} 不是页大小整数倍，结构异常"));
    }
    let pages = size / PAGE_SZ as u64;
    if pages == 0 {
        return Err("明文副本为空".into());
    }

    let salt = random_bytes::<SALT_SZ>()?;
    let mac_key = derive_mac_key(&enc_key, &salt);
    let mut buf = [0u8; PAGE_SZ];
    for pgno in 1..=pages {
        let off = (pgno - 1) * PAGE_SZ as u64;
        f.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
        f.read_exact(&mut buf)
            .map_err(|e| format!("读取明文页 {pgno} 失败: {e}"))?;
        // 明文库 reserve 区（[4016..4096]）必须全零，否则加密会丢字节
        if buf[USABLE_SZ..].iter().any(|b| *b != 0) {
            return Err(format!(
                "明文页 {pgno} 的尾部保留区非零（客户端版本不兼容？），中止回写以防数据损坏"
            ));
        }
        let enc = encrypt_sqlcipher_page(&enc_key, &mac_key, salt, pgno, &buf)?;
        f.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
        f.write_all(&enc)
            .map_err(|e| format!("写加密页 {pgno} 失败: {e}"))?;
        if let Some(cb) = on_progress {
            if pgno % 256 == 0 || pgno == pages {
                cb(&format!(
                    "加密回写 {pgno}/{pages} 页（{:.0}%）",
                    pgno as f64 * 100.0 / pages as f64
                ));
            }
        }
    }
    f.flush().map_err(|e| format!("刷新加密库失败: {e}"))?;
    drop(f);

    // 自检：首页 HMAC 必须通过，否则拒绝替换
    let mut page1 = [0u8; PAGE_SZ];
    {
        let mut chk = std::fs::File::open(path).map_err(|e| e.to_string())?;
        chk.read_exact(&mut page1)
            .map_err(|e| format!("自检读首页失败: {e}"))?;
    }
    if !verify_page1_hmac(&enc_key, &page1) {
        return Err("加密回写自检失败：首页 HMAC 校验不通过，已中止替换".into());
    }
    Ok(pages)
}

/// 增量加密回写的统计。
#[derive(Debug, Clone, serde::Serialize)]
pub struct IncrementalWriteStats {
    /// 新库页数。
    pub pages: u64,
    /// 原库页数。
    pub src_pages: u64,
    /// 真正被重新加密的页数（其余页直接沿用原密文）。
    pub changed_pages: u64,
    /// 因库增长而新增的页数（含在 changed_pages 内）。
    pub appended_pages: u64,
    /// 重写字节数（changed_pages × 4096）。
    pub changed_bytes: u64,
    pub elapsed_ms: u64,
}

/// **只重写变动页**的加密回写：把 `src_enc` 的整库密文复制到 `out_path`，逐页把
/// `new_plain` 与原库明文比对，仅对真正变动的页做页加密并覆盖回写。
///
/// 为什么可行：SQLCipher 逐页独立加密（每页自带随机 IV + HMAC、页号参与 HMAC、
/// 页长恒 4096），所以未变动的页沿用原密文天然合法。**首页的 salt 必须沿用原值**——
/// mac key 由 `key + salt` 派生，换 salt 会让所有未变动页的 HMAC 失效。
///
/// 效果：一次导入只加密几百页（几百 KB ~ 几 MB），而不是整库 71477 页（279 MB）。
/// 每页写完立即回读解密比对，做到「写多少验多少」。
pub fn write_db_incremental(
    enc_key_hex: &str,
    src_enc: &Path,
    new_plain: &Path,
    out_path: &Path,
    on_progress: Option<&dyn Fn(&str)>,
) -> Result<IncrementalWriteStats, String> {
    write_db_incremental_with(enc_key_hex, src_enc, None, new_plain, out_path, on_progress)
}

/// 同 `write_db_incremental`，但允许传入**原库的明文副本**（`old_plain`）作为比对基准。
///
/// 为什么值得多这个参数：不传时函数必须逐页 `decrypt_page` 才能知道「这一页有没有变」，
/// 那是又一次整库解密。调用方（`import_sessions`）为了改数据本来就已经解出过一份原库明文，
/// 把它留下来直接做字节比对，就能省掉这一整轮解密（8 万页量级）。
/// `old_plain` 必须与 `src_enc` 逐页一一对应，否则比对结果无效。
/// 任何一次写库前的统一「可加载性」修补：清掉旧版 SOLO 遗留的
/// `chat_turn.context.context_usage`（值形如 `{"contexts":[]}`）。
///
/// 新版 Trae 的 lite 引擎按**固定结构**反序列化 `chat_turn.context`，多出这个键就让整条
/// 会话的 `chat.getMessages` 返回 995001「failed to load messages」——用户看到的是
/// 「会话加载失败」。2026-10-29 用克隆二分验证到这一个键。
///
/// 放在统一写库出口，导入 / 覆盖 / 自愈 / 删改 / 手工 SQL 全部覆盖；
/// 目标库没有这张表（例如 WorkBuddy 库）时静默跳过。返回清掉的行数。
/// 返回 `(清掉的 context_usage 轮次数, 归一 work_mode 的工程数)`。
fn sanitize_loadable(plain: &Path) -> (usize, usize) {
    let Ok(conn) = Connection::open(plain) else {
        return (0, 0);
    };
    let has: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='chat_turn'",
            [],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if has.is_none() {
        return (0, 0);
    }
    let turns = conn
        .execute(
            "UPDATE chat_turn SET context=json_remove(context,'$.context_usage') \
             WHERE json_valid(context) AND json_extract(context,'$.context_usage') IS NOT NULL",
            [],
        )
        .unwrap_or(0);
    // `work_mode='work'` 的工程必须是 Trae 托管的目录（`…\work-mode-projects\<id>`）。
    // 普通目录被标成 Work 模式工程时，客户端启动校验会连工程带**名下的会话**一起清掉。
    // 实测 2026-10-29：25 个 `work_mode='work'` 的工程全部 0 会话，有会话的工程一律 NULL。
    let has_proj: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='project'",
            [],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let projects = if has_proj.is_some() {
        conn.execute(
            "UPDATE project SET work_mode=NULL \
             WHERE work_mode IS NOT NULL AND work_mode <> '' \
               AND ifnull(absolute_path,'') NOT LIKE '%work-mode-projects%'",
            [],
        )
        .unwrap_or(0)
    } else {
        0
    };
    (turns, projects)
}

pub fn write_db_incremental_with(
    enc_key_hex: &str,
    src_enc: &Path,
    old_plain: Option<&Path>,
    new_plain: &Path,
    out_path: &Path,
    on_progress: Option<&dyn Fn(&str)>,
) -> Result<IncrementalWriteStats, String> {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    let t0 = std::time::Instant::now();
    let key_vec = hex_to_bytes(enc_key_hex.trim());
    if key_vec.len() != KEY_SZ {
        return Err("密钥必须是 64 位十六进制字符串".into());
    }
    let mut enc_key = [0u8; KEY_SZ];
    enc_key.copy_from_slice(&key_vec);

    // 1) 读原密文首页：校验密钥 + 取 salt（沿用，不换）
    let mut src = std::fs::File::open(src_enc).map_err(|e| format!("打开原加密库失败: {e}"))?;
    let mut page1 = [0u8; PAGE_SZ];
    src.read_exact(&mut page1)
        .map_err(|e| format!("读取原库首页失败: {e}"))?;
    if !verify_page1_hmac(&enc_key, &page1) {
        return Err("原库首页 HMAC 校验失败（密钥不匹配），已中止".into());
    }
    let salt = {
        let mut s = [0u8; SALT_SZ];
        s.copy_from_slice(&page1[..SALT_SZ]);
        s
    };
    let mac_key = derive_mac_key(&enc_key, &salt);
    let src_size = src
        .seek(SeekFrom::End(0))
        .map_err(|e| format!("读取原库大小失败: {e}"))?;
    if src_size % PAGE_SZ as u64 != 0 {
        return Err(format!("原加密库大小 {src_size} 不是页大小整数倍，结构异常"));
    }
    let src_pages = src_size / PAGE_SZ as u64;

    // 写库前的统一修补（见 sanitize_loadable）：必须在读页数之前做，否则页数对不上。
    let (sanitized, proj_fixed) = sanitize_loadable(new_plain);
    if let Some(p) = on_progress {
        if sanitized > 0 {
            p(&format!(
                "已清理 {sanitized} 条轮次里旧版遗留的 context_usage（不清理会让会话打不开）"
            ));
        }
        if proj_fixed > 0 {
            p(&format!(
                "已把 {proj_fixed} 个「普通目录却被标成 Work 模式」的工程改回普通工程\
                 （这类工程名下的会话会被客户端清掉）"
            ));
        }
    }

    let new_size = std::fs::metadata(new_plain)
        .map_err(|e| format!("读取明文副本大小失败: {e}"))?
        .len();
    if new_size % PAGE_SZ as u64 != 0 {
        return Err(format!("明文副本大小 {new_size} 不是页大小整数倍，结构异常"));
    }
    let new_pages = new_size / PAGE_SZ as u64;
    if new_pages == 0 {
        return Err("明文副本为空".into());
    }
    drop(src);

    // 2) 整库密文照抄一份（纯字节复制，零加解密），再按新页数截断/扩展
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建输出目录失败: {e}"))?;
    }
    std::fs::copy(src_enc, out_path).map_err(|e| format!("复制原加密库失败: {e}"))?;
    {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(out_path)
            .map_err(|e| format!("打开输出库失败: {e}"))?;
        f.set_len(new_pages * PAGE_SZ as u64)
            .map_err(|e| format!("调整输出库大小失败: {e}"))?;
    }

    // 3) 分块并行：比对 + 仅对变动页加密回写 + 逐页回读校验
    let threads = crate::modules::trae_decrypt::crypto_threads()
        .min(new_pages.max(1) as usize)
        .max(1);
    let chunk = new_pages.div_ceil(threads as u64).max(1);
    let done = AtomicU64::new(0);
    let changed: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let appended = AtomicU64::new(0);
    let fail: Mutex<Option<String>> = Mutex::new(None);

    std::thread::scope(|scope| {
        for t in 0..threads as u64 {
            let start = t * chunk + 1;
            let end = ((t + 1) * chunk).min(new_pages);
            if start > end {
                continue;
            }
            let done = &done;
            let changed = &changed;
            let appended = &appended;
            let fail = &fail;
            scope.spawn(move || {
                let run = || -> Result<(), String> {
                    let mut fnew = std::fs::File::open(new_plain).map_err(|e| e.to_string())?;
                    // 有 old_plain 就只读它（纯字节比对，零解密）；否则退回读原密文并逐页解密。
                    let mut fold = Some(match old_plain {
                        Some(p) => std::fs::File::open(p).map_err(|e| e.to_string())?,
                        None => std::fs::File::open(src_enc).map_err(|e| e.to_string())?,
                    });
                    let mut fout_w = std::fs::OpenOptions::new()
                        .write(true)
                        .open(out_path)
                        .map_err(|e| e.to_string())?;
                    let mut fout_r = std::fs::File::open(out_path).map_err(|e| e.to_string())?;
                    let mut nb = [0u8; PAGE_SZ];
                    let mut sb = [0u8; PAGE_SZ];
                    let mut rb = [0u8; PAGE_SZ];
                    for pgno in start..=end {
                        let off = (pgno - 1) * PAGE_SZ as u64;
                        fnew.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
                        fnew.read_exact(&mut nb).map_err(|e| e.to_string())?;
                        if pgno <= src_pages {
                            let f = fold.as_mut().expect("fold 已在上面初始化");
                            f.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
                            f.read_exact(&mut sb).map_err(|e| e.to_string())?;
                            // 比对基准必须是原库的**明文**。有 old_plain 时直接比对
                            // （省掉整库解密）；没有才在这一页上真解一次（只读，不写字节）。
                            let same = if old_plain.is_some() {
                                sb == nb
                            } else {
                                decrypt_page(&enc_key, &sb, pgno).as_slice() == &nb[..]
                            };
                            if same {
                                done.fetch_add(1, Ordering::Relaxed);
                                continue; // 未变动：原密文直接沿用
                            }
                        } else {
                            appended.fetch_add(1, Ordering::Relaxed);
                        }
                        // 变动页：保留区必须全零，否则加密会丢字节
                        if nb[USABLE_SZ..].iter().any(|b| *b != 0) {
                            return Err(format!(
                                "明文页 {pgno} 的尾部保留区非零（客户端版本不兼容？），中止回写以防数据损坏"
                            ));
                        }
                        let enc = encrypt_sqlcipher_page(&enc_key, &mac_key, salt, pgno, &nb)?;
                        fout_w.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
                        fout_w.write_all(&enc).map_err(|e| e.to_string())?;
                        // 写完立刻回读解密比对（只验变动页，代价极小）
                        fout_r.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
                        fout_r.read_exact(&mut rb).map_err(|e| e.to_string())?;
                        if decrypt_page(&enc_key, &rb, pgno) != nb {
                            return Err(format!("页 {pgno} 回读校验不一致，已中止替换"));
                        }
                        changed.lock().unwrap_or_else(|p| p.into_inner()).push(pgno);
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(())
                };
                if let Err(e) = run() {
                    let mut g = fail.lock().unwrap_or_else(|p| p.into_inner());
                    if g.is_none() {
                        *g = Some(e);
                    }
                }
            });
        }
        let mut last = 0u64;
        loop {
            if fail.lock().map(|g| g.is_some()).unwrap_or(true) {
                break;
            }
            let d = done.load(Ordering::Relaxed);
            if d >= new_pages {
                break;
            }
            if d / 2000 != last / 2000 {
                last = d;
                if let Some(cb) = on_progress {
                    cb(&format!(
                        "比对并回写 {d}/{new_pages} 页（变动 {} 页）",
                        changed.lock().map(|c| c.len()).unwrap_or(0)
                    ));
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    });

    if let Some(e) = fail.into_inner().unwrap_or_else(|p| p.into_inner()) {
        let _ = std::fs::remove_file(out_path);
        return Err(e);
    }

    // 4) 收尾自检：首页 HMAC 必须通过（首页几乎必然变动，但无论是否变动都成立）
    let mut chk1 = [0u8; PAGE_SZ];
    {
        let mut chk = std::fs::File::open(out_path).map_err(|e| e.to_string())?;
        chk.read_exact(&mut chk1)
            .map_err(|e| format!("自检读首页失败: {e}"))?;
    }
    if !verify_page1_hmac(&enc_key, &chk1) {
        let _ = std::fs::remove_file(out_path);
        return Err("增量回写自检失败：首页 HMAC 校验不通过，已中止替换".into());
    }
    let out_size = std::fs::metadata(out_path).map_err(|e| e.to_string())?.len();
    if out_size != new_pages * PAGE_SZ as u64 {
        let _ = std::fs::remove_file(out_path);
        return Err(format!("增量回写结果大小异常（{out_size} ≠ {}），已中止替换", new_pages * PAGE_SZ as u64));
    }
    let changed_pages = changed.into_inner().unwrap_or_else(|p| p.into_inner()).len() as u64;
    Ok(IncrementalWriteStats {
        pages: new_pages,
        src_pages,
        changed_pages,
        appended_pages: appended.load(Ordering::Relaxed),
        changed_bytes: changed_pages * PAGE_SZ as u64,
        elapsed_ms: t0.elapsed().as_millis() as u64,
    })
}

/// 把明文副本页 1 头部的 reserved-per-page 字段（offset 20）改为 80，
/// 使 SQLite 打开副本时认为 usable=4016，写入不会越过页尾保留区。
pub fn patch_reserved_field(path: &Path) -> Result<(), String> {
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("打开明文副本补丁失败: {e}"))?;
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut head = [0u8; 100];
    f.read_exact(&mut head).map_err(|e| format!("读明文副本页头失败: {e}"))?;
    if &head[..16] != b"SQLite format 3\x00" {
        return Err("明文副本不是有效 SQLite 文件".into());
    }
    f.seek(SeekFrom::Start(20)).map_err(|e| e.to_string())?;
    f.write_all(&[RESERVE_SZ as u8])
        .map_err(|e| format!("写 reserved 字段失败: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 会话复制（动态列交集，按行整表保真）
// ---------------------------------------------------------------------------

fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| format!("查询表结构 {table} 失败: {e}"))?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| format!("读取表结构 {table} 失败: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("解析表结构 {table} 失败: {e}"))?;
    if cols.is_empty() {
        return Err(format!("目标库没有表 {table}（客户端版本差异？）"));
    }
    Ok(cols)
}

/// 同 [`table_columns`]，但**表不存在时返回空**而不是报错。
///
/// 用途：可选辅助表（`agent_run` / `history_v2` 等）。它们可能因为
/// 客户端版本差异、或会话包裁剪而缺失，缺了只是「这部分没有数据」，
/// 不该让整条会话复制失败。
fn optional_table_columns(conn: &Connection, table: &str) -> Vec<String> {
    table_columns(conn, table).unwrap_or_default()
}

/// 公共列交集，排除自增主键 `id`：源行的整型主键会与目标库已有行冲突，
/// 复制时跳过该列，由 SQLite 自动分配新值。
fn common_cols(src_cols: &[String], dst_cols: &[String]) -> Vec<String> {
    src_cols
        .iter()
        .filter(|c| dst_cols.contains(c) && c.as_str() != "id")
        .cloned()
        .collect()
}

/// 复制一张表中满足 `where_sql` 的行（源列 ∩ 目标列），返回复制行数。
fn copy_rows(
    src: &Connection,
    dst: &Connection,
    table: &str,
    where_sql: &str,
    param: &str,
) -> Result<usize, String> {
    let cols = common_cols(&table_columns(src, table)?, &table_columns(dst, table)?);
    if cols.is_empty() {
        return Err(format!("表 {table} 无公共列，无法复制"));
    }
    let col_list = cols
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let select_sql = format!("SELECT {col_list} FROM {table} WHERE {where_sql}");
    let mut stmt = src
        .prepare(&select_sql)
        .map_err(|e| format!("源表 {table} 查询失败: {e}"))?;
    let rows = stmt
        .query_map(params![param], |row| {
            let mut vals = Vec::new();
            for i in 0..cols.len() {
                vals.push(row.get::<_, rusqlite::types::Value>(i)?);
            }
            Ok(vals)
        })
        .map_err(|e| format!("源表 {table} 读取失败: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("源表 {table} 行读取失败: {e}"))?;
    if rows.is_empty() {
        return Ok(0);
    }
    let placeholders = (0..cols.len())
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(", ");
    let insert_sql = format!("INSERT INTO {table} ({col_list}) VALUES ({placeholders})");
    let mut ins = dst
        .prepare(&insert_sql)
        .map_err(|e| format!("目标表 {table} 插入准备失败: {e}"))?;
    for vals in &rows {
        let args: Vec<&dyn rusqlite::types::ToSql> = vals
            .iter()
            .map(|v| v as &dyn rusqlite::types::ToSql)
            .collect();
        ins.execute(rusqlite::params_from_iter(args))
            .map_err(|e| format!("目标表 {table} 插入失败: {e}"))?;
    }
    Ok(rows.len())
}

/// 会话复制参数：
/// - `dst_uid`：目标账号 uid（project 归属必须指向它）；
/// - `same_db`：源目标是否同一客户端库。同库复制时**每个会话必须各自生成全新 id**
///   （见 `new_sid` 的说明），跨客户端复制保留原 session_id（不同库唯一约束不冲突）。
#[derive(Default)]
struct CopyOpts {
    dst_uid: Option<String>,
    same_db: bool,
    /// 已确定的新 session_id。仅用于**单个**会话的复制路径（测试 / 单条调用）。
    /// 批量复制**不要**用它——那会让整批共用一个 id，见 [`CopyOpts::same_db`]。
    new_sid: Option<String>,
}

impl CopyOpts {
    /// 同库复制：每个会话独立生成新 id。
    fn same_db_for(dst_uid: Option<&str>) -> Self {
        Self {
            dst_uid: dst_uid.map(String::from),
            same_db: true,
            new_sid: None,
        }
    }

    /// 跨客户端复制：保留原 id。
    fn cross_db_for(dst_uid: Option<&str>) -> Self {
        Self {
            dst_uid: dst_uid.map(String::from),
            same_db: false,
            new_sid: None,
        }
    }
}

/// 目标库 `table.col` 里已经占用的非空值（`chat_turn` 那两列 UNIQUE 冲突的来源）。
///
/// 读不出来就当空集合：这是**防御性**探测，不该因为一次读失败就让复制停下 ——
/// 真有问题下一步的 INSERT 会如实报错。
fn taken_ref_ids(conn: &Connection, table: &str, col: &str) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let sql = format!("SELECT DISTINCT \"{col}\" FROM \"{table}\" WHERE \"{col}\" IS NOT NULL");
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for v in rows.flatten() {
                let v = v.trim().to_string();
                if !v.is_empty() {
                    out.insert(v);
                }
            }
        }
    }
    out
}

/// 目标表某列是否带 NOT NULL 约束（PRAGMA table_info 第 4 列 notnull）。
/// 查不到 / 列不存在一律按「可为空」处理 —— 保持旧的置空口径。
fn column_is_notnull(conn: &Connection, table: &str, col: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info(\"{table}\")")) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(3)?))) else {
        return false;
    };
    let hit = rows
        .flatten()
        .find(|(name, _)| name == col)
        .map(|(_, notnull)| notnull != 0);
    hit.unwrap_or(false)
}

/// 复制单个会话（chat_session 一行 + project 归属 + 全部关联表行）。
/// 返回 (插入行数, 跳过原因)。目标库已有该 session_id 且非同库复制时返回跳过。
fn copy_session(
    src: &Connection,
    dst: &Connection,
    sid: &str,
    opts: &CopyOpts,
    on_log: Option<&dyn Fn(&str)>,
) -> Result<Option<(usize, String)>, String> {
    // ⚠️ 新 id 必须在这里按会话生成，**不能**由调用方在循环外传一个共用值进来。
    // 早先的写法是 `new_sid: Some(native_hex_id())` 在循环外调一次、整批共用，
    // 于是第二个会话插入时撞上第一个刚写进去的同一个 id，冲突检查判定「已存在」，
    // 返回 Ok(None) 被上层当成「跳过」——**同库多选复制只有第一个会成功，其余静默丢失**。
    let out_sid: String = match &opts.new_sid {
        Some(fixed) => fixed.clone(),
        None if opts.same_db => native_hex_id(),
        None => sid.to_string(),
    };
    let same_db = opts.same_db;
    let exists: Option<i64> = dst
        .query_row(
            "SELECT 1 FROM chat_session WHERE session_id=? LIMIT 1",
            params![out_sid],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("目标库冲突检查失败: {e}"))?;
    if exists.is_some() {
        return Ok(None);
    }

    // project 归属：为目标 uid 查找/新建 project，新会话指向它
    let dst_uid = opts.dst_uid.as_deref();
    let dst_project_id = if let Some(uid) = dst_uid {
        Some(ensure_project_for(src, dst, sid, uid)?)
    } else {
        None
    };

    let mut n = 0usize;
    // 主表：chat_session 行（列交集复制，改写 project_id）
    {
        let cols = common_cols(&table_columns(src, "chat_session")?, &table_columns(dst, "chat_session")?);
        if cols.is_empty() {
            return Err("chat_session 无公共列，无法复制".into());
        }
        let col_list = cols
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let mut stmt = src
            .prepare(&format!("SELECT {col_list} FROM chat_session WHERE session_id=?"))
            .map_err(|e| format!("源 chat_session 查询失败: {e}"))?;
        let mut row = stmt
            .query_map(params![sid], |r| {
                let mut vals = Vec::new();
                for i in 0..cols.len() {
                    vals.push(r.get::<_, rusqlite::types::Value>(i)?);
                }
                Ok(vals)
            })
            .map_err(|e| format!("源 chat_session 读取失败: {e}"))?
            .next()
            .ok_or_else(|| format!("源会话 {sid} 不存在"))?
            .map_err(|e| format!("源 chat_session 行解析失败: {e}"))?;
        if same_db {
            row[cols
                .iter()
                .position(|c| *c == "session_id")
                .ok_or("chat_session 缺 session_id 列")?] = rusqlite::types::Value::Text(out_sid.clone());
        }
        if let (Some(pid), Some(idx)) = (
            dst_project_id.as_deref(),
            cols.iter().position(|c| *c == "project_id"),
        ) {
            row[idx] = rusqlite::types::Value::Text(pid.to_string());
            // 同库复制时，`context` 里的 `last_real_project_id` 也必须跟着换。
            // 它原本指向源账号的旧项目（副本照抄源行 ⇒ 指向旧项目，甚至指向一条
            // 已被删除的项目记录）。Trae 用它定位/重建会话的「真实工程」，指向不存在
            // 的项目时会触发客户端自身的修复逻辑 —— 与 `session_project` 不一致叠加，
            // 就表现为「客户端里删不掉、重启后记录复活」。
            if same_db {
                if let Some(ci) = cols.iter().position(|c| *c == "context") {
                    if let rusqlite::types::Value::Text(ctx) = &row[ci] {
                        if let Some(fixed) = rewrite_last_real_project_id(ctx, pid) {
                            row[ci] = rusqlite::types::Value::Text(fixed);
                        }
                    }
                }
            }
        }
        let placeholders = (0..cols.len()).map(|_| "?").collect::<Vec<_>>().join(", ");
        let mut ins = dst
            .prepare(&format!("INSERT INTO chat_session ({col_list}) VALUES ({placeholders})"))
            .map_err(|e| format!("目标 chat_session 插入准备失败: {e}"))?;
        let args: Vec<&dyn rusqlite::types::ToSql> = row
            .iter()
            .map(|v| v as &dyn rusqlite::types::ToSql)
            .collect();
        ins.execute(rusqlite::params_from_iter(args))
            .map_err(|e| format!("目标 chat_session 插入失败: {e}"))?;
        n += 1;
    }

    // 消息表：chat_message（id 映射）+ general/task 关联
    let mids: Vec<String> = {
        let mut stmt = src
            .prepare("SELECT message_id FROM chat_message WHERE session_id=?")
            .map_err(|e| format!("源消息 id 查询失败: {e}"))?;
        let rows = stmt
            .query_map(params![sid], |r| r.get::<_, String>(0))
            .map_err(|e| format!("源消息 id 读取失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("源消息 id 解析失败: {e}"))?;
        rows
    };
    let mut mid_map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if !mids.is_empty() {
        let cols = common_cols(&table_columns(src, "chat_message")?, &table_columns(dst, "chat_message")?);
        let col_list = cols
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let in_sql = format!(
            "message_id IN ({})",
            (0..mids.len()).map(|_| "?").collect::<Vec<_>>().join(",")
        );
        let mut stmt = src
            .prepare(&format!("SELECT {col_list} FROM chat_message WHERE {in_sql}"))
            .map_err(|e| format!("源 chat_message 查询失败: {e}"))?;
        let rows: Vec<Vec<rusqlite::types::Value>> = {
            let mapped = stmt
                .query_map(rusqlite::params_from_iter(mids.iter().map(|s| s.as_str())), |r| {
                    let mut vals = Vec::new();
                    for i in 0..cols.len() {
                        vals.push(r.get::<_, rusqlite::types::Value>(i)?);
                    }
                    Ok(vals)
                })
                .map_err(|e| format!("源 chat_message 读取失败: {e}"))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("源 chat_message 行读取失败: {e}"))?
        };
        let mid_idx = cols
            .iter()
            .position(|c| *c == "message_id")
            .ok_or("chat_message 缺 message_id 列")?;
        let sid_idx = cols
            .iter()
            .position(|c| *c == "session_id")
            .ok_or("chat_message 缺 session_id 列")?;
        let reply_idx = cols.iter().position(|c| *c == "reply_to_message_id");
        // ⚠️⚠️ **不要把 `mids` 与 `rows` 按位置 zip**（曾经的重大缺陷，用户实测
        // 「同步到另一账号后客户端只剩一句」）：
        // `SELECT … WHERE message_id IN (…)` 由 SQLite 查询计划决定顺序 —— 这里走
        // `message_id` 索引，**按字母序**返回；而 `mids` 是 `session_id` 索引的 rowid 序。
        // 两者一对不上，每条消息被写上的新 id 就属于**另一条**源消息，`chat_turn` 的
        // reply/response（经 `mid_map` 改写）随之全部指向错人。
        //
        // 正解：新 id **只由「行自带的 `message_id`」推导**（行怎么排都不影响映射），
        // 且**先建齐全量映射、再改写会话内引用** —— 消息可能引用后面的消息，边遍历
        // 边查 `mid_map` 会漏掉那时还没生成的目标 id。
        let mut out: Vec<Vec<rusqlite::types::Value>> = Vec::with_capacity(rows.len());
        for mut vals in rows {
            let old = match &vals[mid_idx] {
                rusqlite::types::Value::Text(t) => t.clone(),
                _ => return Err("chat_message 行的 message_id 不是文本".into()),
            };
            let new_mid = if same_db {
                let m = native_hex_id();
                mid_map.insert(old, m.clone());
                m
            } else {
                old
            };
            vals[mid_idx] = rusqlite::types::Value::Text(new_mid);
            vals[sid_idx] = rusqlite::types::Value::Text(out_sid.clone());
            out.push(vals);
        }
        if same_db {
            if let Some(ri) = reply_idx {
                for vals in out.iter_mut() {
                    let key = match &vals[ri] {
                        rusqlite::types::Value::Text(t) => t.clone(),
                        _ => continue,
                    };
                    if let Some(nm) = mid_map.get(&key) {
                        vals[ri] = rusqlite::types::Value::Text(nm.clone());
                    }
                }
            }
        }
        if !out.is_empty() {
            let placeholders = (0..cols.len()).map(|_| "?").collect::<Vec<_>>().join(", ");
            let mut ins = dst
                .prepare(&format!("INSERT INTO chat_message ({col_list}) VALUES ({placeholders})"))
                .map_err(|e| format!("目标 chat_message 插入准备失败: {e}"))?;
            for vals in &out {
                let args: Vec<&dyn rusqlite::types::ToSql> = vals
                    .iter()
                    .map(|v| v as &dyn rusqlite::types::ToSql)
                    .collect();
                ins.execute(rusqlite::params_from_iter(args))
                    .map_err(|e| format!("目标 chat_message 插入失败: {e}"))?;
            }
            n += out.len();
        }

        // chat_message_general / chat_message_task：message_id 映射后复制
        for table in ["chat_message_general", "chat_message_task"] {
            let t_cols = common_cols(&table_columns(src, table)?, &table_columns(dst, table)?);
            if t_cols.is_empty() {
                continue;
            }
            let t_col_list = t_cols
                .iter()
                .map(|c| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let mut stmt = src
                .prepare(&format!(
                    "SELECT {t_col_list} FROM {table} WHERE {in_sql}"
                ))
                .map_err(|e| format!("源表 {table} 查询失败: {e}"))?;
            let rows: Vec<Vec<rusqlite::types::Value>> = {
                let mapped = stmt
                    .query_map(rusqlite::params_from_iter(mids.iter().map(|s| s.as_str())), |row| {
                        let mut vals = Vec::new();
                        for i in 0..t_cols.len() {
                            vals.push(row.get::<_, rusqlite::types::Value>(i)?);
                        }
                        Ok(vals)
                    })
                    .map_err(|e| format!("源表 {table} 读取失败: {e}"))?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("源表 {table} 行读取失败: {e}"))?
            };
            if rows.is_empty() {
                continue;
            }
            let t_mid_idx = t_cols
                .iter()
                .position(|c| *c == "message_id")
                .ok_or(format!("{table} 缺 message_id 列"))?;
            let mut out: Vec<Vec<rusqlite::types::Value>> = Vec::new();
            for mut vals in rows {
                if let rusqlite::types::Value::Text(old) = &vals[t_mid_idx] {
                    if let Some(nm) = mid_map.get(old) {
                        vals[t_mid_idx] = rusqlite::types::Value::Text(nm.clone());
                    }
                }
                out.push(vals);
            }
            let placeholders = (0..t_cols.len()).map(|_| "?").collect::<Vec<_>>().join(", ");
            let mut ins = dst
                .prepare(&format!("INSERT INTO {table} ({t_col_list}) VALUES ({placeholders})"))
                .map_err(|e| format!("目标表 {table} 插入准备失败: {e}"))?;
            for vals in &out {
                let args: Vec<&dyn rusqlite::types::ToSql> = vals
                    .iter()
                    .map(|v| v as &dyn rusqlite::types::ToSql)
                    .collect();
                ins.execute(rusqlite::params_from_iter(args))
                    .map_err(|e| format!("目标表 {table} 插入失败: {e}"))?;
            }
            n += out.len();
        }
        // 检索镜像（`fts_message_content` / `fts_session_title`）：**按源行整份重建**。
        //
        // ⚠️ 为什么不能指望客户端触发器：`trg_message_content_ai` 只在插入
        //    `chat_message_general` 时生成词条，且只认 `$.type == "text"` 的片段 ——
        //    源库里 `[{"text_content":…}]` 这种**没有 `type`** 的消息它就取不到文本，
        //    写出一条空词条；再加上它按 `chat_message.message_id` 反查会话，
        //    只要消息 id 配对稍有偏差就会把词条挂到别的会话名下。
        //    源库里这两张表是客户端自己写好的、内容完整 ⇒ 照抄才能保证
        //    「同步过来了也搜得到」。缺了它的症状很隐蔽：会话看着正常，**搜不到**。
        //
        // ⚠️ 顺序：先按目标会话清一遍（触发器在我们插 general 行时刚生成的半成品
        //    + 上一轮残留），再整份写入，否则会重复。
        if same_db {
            for table in ["fts_message_content", "fts_session_title"] {
                let (Ok(src_cols), Ok(dst_cols)) =
                    (table_columns(src, table), table_columns(dst, table))
                else {
                    continue; // 客户端版本差异，没有这张表就跳过
                };
                let cols = common_cols(&src_cols, &dst_cols);
                if cols.is_empty() {
                    continue;
                }
                dst.execute(
                    &format!("DELETE FROM \"{table}\" WHERE session_id=?"),
                    params![out_sid],
                )
                .map_err(|e| format!("清除旧词条 {table} 失败: {e}"))?;
                let col_list = cols
                    .iter()
                    .map(|c| format!("\"{c}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut stmt = src
                    .prepare(&format!(
                        "SELECT {col_list} FROM \"{table}\" WHERE session_id=?"
                    ))
                    .map_err(|e| format!("源表 {table} 查询失败: {e}"))?;
                let rows: Vec<Vec<rusqlite::types::Value>> = stmt
                    .query_map(params![sid], |row| {
                        let mut vals = Vec::new();
                        for i in 0..cols.len() {
                            vals.push(row.get::<_, rusqlite::types::Value>(i)?);
                        }
                        Ok(vals)
                    })
                    .map_err(|e| format!("源表 {table} 读取失败: {e}"))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("源表 {table} 行读取失败: {e}"))?;
                if rows.is_empty() {
                    continue;
                }
                let sid_i = cols.iter().position(|c| c == "session_id");
                let mid_i = cols.iter().position(|c| c == "message_id");
                let mut out: Vec<Vec<rusqlite::types::Value>> = Vec::with_capacity(rows.len());
                for mut vals in rows {
                    if let Some(i) = sid_i {
                        vals[i] = rusqlite::types::Value::Text(out_sid.clone());
                    }
                    if let Some(i) = mid_i {
                        if let rusqlite::types::Value::Text(old) = &vals[i] {
                            if let Some(nm) = mid_map.get(old) {
                                vals[i] = rusqlite::types::Value::Text(nm.clone());
                            }
                        }
                    }
                    out.push(vals);
                }
                let placeholders = (0..cols.len()).map(|_| "?").collect::<Vec<_>>().join(", ");
                let mut ins = dst
                    .prepare(&format!(
                        "INSERT INTO \"{table}\" ({col_list}) VALUES ({placeholders})"
                    ))
                    .map_err(|e| format!("目标表 {table} 插入准备失败: {e}"))?;
                for vals in &out {
                    let args: Vec<&dyn rusqlite::types::ToSql> = vals
                        .iter()
                        .map(|v| v as &dyn rusqlite::types::ToSql)
                        .collect();
                    ins.execute(rusqlite::params_from_iter(args))
                        .map_err(|e| format!("目标表 {table} 插入失败: {e}"))?;
                }
                n += out.len();
            }
        }

        // server_history_info / history_v2：历史/用量镜像行（同库复制时改写唯一键）
        for (table, col) in [("server_history_info", "conversation_id"), ("history_v2", "session_id")] {
            if same_db {
                if let Ok(v) = copy_history_aux(src, dst, table, col, sid, &out_sid, Some(&mid_map)) {
                    n += v;
                }
            } else if let Ok(added) = copy_rows(src, dst, table, &format!("{col} = ?"), sid) {
                n += added;
            }
        }
    }

    // session_project：会话-工程关联，客户端据此恢复会话的工程上下文（缺行会导致
    // 打开会话后无法继续对话）。同库复制时 session_id 改写为新会话。
    //
    // ⚠️ **同库复制时 project_id 必须一起改写**（踩过的坑）：`chat_session.project_id`
    // 上面已被改成 `dst_project_id`（目标账号的项目），而本表原本照抄源行 ⇒ 副本的
    // `session_project.project_id` 仍指向**源账号的旧项目**，两表打架。
    // 后果不是「显示不对」这么轻：Trae 客户端按 `session_project` 组织项目下的会话，
    // 于是这条副本挂在**旧项目**下；用户在客户端里删它时按当前项目归属校验，删除不生效，
    // **重启 Trae 后记录原地复活**（用户实测反馈）。所以这里必须与 `chat_session` 对齐。
    {
        let table = "session_project";
        let cols = common_cols(&table_columns(src, table)?, &table_columns(dst, table)?);
        if !cols.is_empty() {
            let col_list = cols
                .iter()
                .map(|c| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let mut stmt = src
                .prepare(&format!("SELECT {col_list} FROM {table} WHERE session_id=?"))
                .map_err(|e| format!("源表 {table} 查询失败: {e}"))?;
            let rows: Vec<Vec<rusqlite::types::Value>> = stmt
                .query_map(params![sid], |row| {
                    let mut vals = Vec::new();
                    for i in 0..cols.len() {
                        vals.push(row.get::<_, rusqlite::types::Value>(i)?);
                    }
                    Ok(vals)
                })
                .map_err(|e| format!("源表 {table} 读取失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("源表 {table} 行读取失败: {e}"))?;
            if !rows.is_empty() {
                let sid_idx = cols
                    .iter()
                    .position(|c| *c == "session_id")
                    .ok_or_else(|| format!("{table} 缺 session_id 列"))?;
                let pid_idx = cols.iter().position(|c| *c == "project_id");
                // 仅在「同库复制且拿到了目标项目 id」时改写 project_id；跨库复制
                // （同 client 不同路径）时 project_id 沿用源行，与 chat_session 的行为一致。
                let new_pid = if same_db {
                    dst_project_id.clone()
                } else {
                    None
                };
                let mut out: Vec<Vec<rusqlite::types::Value>> = Vec::new();
                for mut vals in rows {
                    if same_db {
                        vals[sid_idx] = rusqlite::types::Value::Text(out_sid.clone());
                    }
                    if let (Some(pid), Some(pi)) = (new_pid.as_deref(), pid_idx) {
                        vals[pi] = rusqlite::types::Value::Text(pid.to_string());
                    }
                    out.push(vals);
                }
                let placeholders = (0..cols.len()).map(|_| "?").collect::<Vec<_>>().join(", ");
                let mut ins = dst
                    .prepare(&format!("INSERT INTO {table} ({col_list}) VALUES ({placeholders})"))
                    .map_err(|e| format!("目标表 {table} 插入准备失败: {e}"))?;
                for vals in &out {
                    let args: Vec<&dyn rusqlite::types::ToSql> = vals
                        .iter()
                        .map(|v| v as &dyn rusqlite::types::ToSql)
                        .collect();
                    ins.execute(rusqlite::params_from_iter(args))
                        .map_err(|e| format!("目标表 {table} 插入失败: {e}"))?;
                }
                n += out.len();
            }
        }
    }

    // chat_turn：对话轮次（继续对话的语义结构）。同库复制时重生成 turn_id，
    // 消息引用（reply/response）经 mid_map 改写，并回写 chat_session.last_unread_turn_id。
    {
        let table = "chat_turn";
        let cols = common_cols(&table_columns(src, table)?, &table_columns(dst, table)?);
        if !cols.is_empty() {
            let col_list = cols
                .iter()
                .map(|c| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let mut stmt = src
                .prepare(&format!("SELECT {col_list} FROM {table} WHERE session_id=?"))
                .map_err(|e| format!("源表 {table} 查询失败: {e}"))?;
            let rows: Vec<Vec<rusqlite::types::Value>> = stmt
                .query_map(params![sid], |row| {
                    let mut vals = Vec::new();
                    for i in 0..cols.len() {
                        vals.push(row.get::<_, rusqlite::types::Value>(i)?);
                    }
                    Ok(vals)
                })
                .map_err(|e| format!("源表 {table} 读取失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("源表 {table} 行读取失败: {e}"))?;
            if !rows.is_empty() {
                let sid_idx = cols
                    .iter()
                    .position(|c| *c == "session_id")
                    .ok_or_else(|| format!("{table} 缺 session_id 列"))?;
                let tid_idx = cols
                    .iter()
                    .position(|c| *c == "turn_id")
                    .ok_or_else(|| format!("{table} 缺 turn_id 列"))?;
                let mut turn_map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
                let mut out: Vec<Vec<rusqlite::types::Value>> = Vec::new();
                for mut vals in rows {
                    if same_db {
                        let old_tid = match &vals[tid_idx] {
                            rusqlite::types::Value::Text(t) => t.clone(),
                            _ => String::new(),
                        };
                        let new_tid = native_hex_id();
                        turn_map.insert(old_tid, new_tid.clone());
                        vals[tid_idx] = rusqlite::types::Value::Text(new_tid);
                        vals[sid_idx] = rusqlite::types::Value::Text(out_sid.clone());
                        for c in ["reply_to_message_id", "response_message_id"] {
                            if let Some(ri) = cols.iter().position(|x| *x == c) {
                                if let rusqlite::types::Value::Text(rep) = &vals[ri] {
                                    if let Some(nm) = mid_map.get(rep) {
                                        vals[ri] = rusqlite::types::Value::Text(nm.clone());
                                    }
                                }
                            }
                        }
                    }
                    out.push(vals);
                }
                let placeholders = (0..cols.len()).map(|_| "?").collect::<Vec<_>>().join(", ");
                // ⚠️⚠️ 目标库里 `chat_turn.reply_to_message_id` / `response_message_id` 带
                // UNIQUE 约束，而**源库不一定带**（客户端版本不同，schema 也不同）。
                // 于是当两条会话引用了同一条消息、或源库自己就有重复引用时，第一条能插进去、
                // 第二条撞 UNIQUE，整批复制就断在这里 —— 用户侧看到的就是
                // 「复制失败：目标表 chat_turn 插入失败: UNIQUE constraint failed:
                //   chat_turn.response_message_id」（2026-10-24 用户实测，本机复现不出来，
                //   因为本机源库恰好没有这种重复引用）。
                //
                // 处理原则：**别为了一个坏引用丢掉整条会话**。冲突的那一列：目标列可空
                // 就置 NULL（=「这一轮没有对应的消息」），NOT NULL 就换全新占位 id ——
                // 都比留一个指向别人消息的假引用安全，也比整条会话复制失败强。
                let reply_pos = cols.iter().position(|c| *c == "reply_to_message_id");
                let resp_pos = cols.iter().position(|c| *c == "response_message_id");
                // ⚠️ 2026-12-31 用户实测：一键互通复制会话时整条失败，报
                // `NOT NULL constraint failed: chat_turn.reply_to_message_id`。
                // 新版客户端的目标 schema 里这两列是 NOT NULL —— 旧的「冲突置 NULL」
                // 护栏在这种库里等于把整条会话炸掉。目标列 NOT NULL 时改发一个
                // 全新占位 id（指向不存在的消息，客户端按 reply_to 查消息落空 = 没有对应
                // 消息，语义与置空一致），既满足 NOT NULL 也天然不撞 UNIQUE。
                let notnull_reply = column_is_notnull(dst, table, "reply_to_message_id");
                let notnull_resp = column_is_notnull(dst, table, "response_message_id");
                let mut taken_reply = taken_ref_ids(dst, table, "reply_to_message_id");
                let mut taken_resp = taken_ref_ids(dst, table, "response_message_id");
                let mut dropped_refs = 0usize;
                let mut ins = dst
                    .prepare(&format!("INSERT INTO {table} ({col_list}) VALUES ({placeholders})"))
                    .map_err(|e| format!("目标表 {table} 插入准备失败: {e}"))?;
                for vals in out.iter_mut() {
                    for (pos, taken, notnull) in [
                        (reply_pos, &mut taken_reply, notnull_reply),
                        (resp_pos, &mut taken_resp, notnull_resp),
                    ] {
                        let Some(pi) = pos else { continue };
                        // 源值本身就是 NULL / 空串、而目标列 NOT NULL：补占位 id，否则必炸。
                        match vals[pi] {
                            rusqlite::types::Value::Null => {
                                if notnull {
                                    vals[pi] = rusqlite::types::Value::Text(native_hex_id());
                                    dropped_refs += 1;
                                }
                                continue;
                            }
                            rusqlite::types::Value::Text(ref t) if t.trim().is_empty() => {
                                if notnull {
                                    vals[pi] = rusqlite::types::Value::Text(native_hex_id());
                                    dropped_refs += 1;
                                }
                                continue;
                            }
                            _ => {}
                        }
                        let rusqlite::types::Value::Text(t) = vals[pi].clone() else {
                            continue;
                        };
                        let t = t.trim().to_string();
                        if t.is_empty() {
                            continue;
                        }
                        if !taken.insert(t) {
                            dropped_refs += 1;
                            vals[pi] = if notnull {
                                rusqlite::types::Value::Text(native_hex_id())
                            } else {
                                rusqlite::types::Value::Null
                            };
                        }
                    }
                    let args: Vec<&dyn rusqlite::types::ToSql> = vals
                        .iter()
                        .map(|v| v as &dyn rusqlite::types::ToSql)
                        .collect();
                    ins.execute(rusqlite::params_from_iter(args))
                        .map_err(|e| format!("目标表 {table} 插入失败: {e}"))?;
                }
                if dropped_refs > 0 {
                    if let Some(log) = on_log {
                        log(&format!(
                            "   注意：{sid} 有 {dropped_refs} 处轮次引用已被别处占用或为空（NOT NULL 列改用占位 id，其余置空），会话本身完整复制"
                        ));
                    }
                }
                n += out.len();
                // 新版 lite 引擎按固定结构反序列化 `chat_turn.context`，旧版 SOLO 写进去的
                // `context_usage`（值形如 `{"contexts":[]}`）会让整条会话在 `chat.getMessages`
                // 里返回 995001「failed to load messages」。复制过来的行必须就地清掉这个键，
                // 否则「导入成功但点开就报错」。
                if let Ok(k) = dst.execute(
                    "UPDATE chat_turn SET context=json_remove(context,'$.context_usage') \
                     WHERE session_id=?1 AND json_valid(context) \
                       AND json_extract(context,'$.context_usage') IS NOT NULL",
                    params![out_sid],
                ) {
                    if k > 0 {
                        if let Some(log) = on_log {
                            log(&format!("   已清理 {k} 条轮次里旧版遗留的 context_usage（会导致会话打不开）"));
                        }
                    }
                }
                if !turn_map.is_empty() {
                    let mut up = dst
                        .prepare("UPDATE chat_session SET last_unread_turn_id=? WHERE session_id=? AND last_unread_turn_id=?")
                        .map_err(|e| format!("回写 last_unread_turn_id 准备失败: {e}"))?;
                    for (old_tid, new_tid) in &turn_map {
                        up.execute(params![new_tid, out_sid, old_tid])
                            .map_err(|e| format!("回写 last_unread_turn_id 失败: {e}"))?;
                    }
                }
            }
        }
    }

    // agent_run：agent 执行记录。同库复制时重生成唯一键 agent_run_id，
    // 会话内 parent_run_id 同步映射，否则父子关系指向源会话的运行。
    //
    // ⚠️ 源库缺这张表时**跳过**（`optional_table_columns` 返回空），不当作错误：
    // 会话包只带会话相关的表，老版本包可能干脆没带 `agent_run`；
    // 用 `table_columns(...)?` 会直接把整条会话复制判失败
    // （2026-11-01 实测：导入报「目标库没有表 agent_run」，一条都进不去）。
    {
        let table = "agent_run";
        let src_cols = optional_table_columns(src, table);
        let dst_cols = optional_table_columns(dst, table);
        let cols = common_cols(&src_cols, &dst_cols);
        if !cols.is_empty() {
            let col_list = cols
                .iter()
                .map(|c| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let mut stmt = src
                .prepare(&format!("SELECT {col_list} FROM {table} WHERE session_id=?"))
                .map_err(|e| format!("源表 {table} 查询失败: {e}"))?;
            let rows: Vec<Vec<rusqlite::types::Value>> = stmt
                .query_map(params![sid], |row| {
                    let mut vals = Vec::new();
                    for i in 0..cols.len() {
                        vals.push(row.get::<_, rusqlite::types::Value>(i)?);
                    }
                    Ok(vals)
                })
                .map_err(|e| format!("源表 {table} 读取失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("源表 {table} 行读取失败: {e}"))?;
            if !rows.is_empty() {
                let sid_idx = cols
                    .iter()
                    .position(|c| *c == "session_id")
                    .ok_or_else(|| format!("{table} 缺 session_id 列"))?;
                let rid_idx = cols
                    .iter()
                    .position(|c| *c == "agent_run_id")
                    .ok_or_else(|| format!("{table} 缺 agent_run_id 列"))?;
                let parent_idx = cols.iter().position(|c| *c == "parent_run_id");
                let mut run_map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
                let mut out: Vec<Vec<rusqlite::types::Value>> = Vec::new();
                for mut vals in rows {
                    if same_db {
                        let old_rid = match &vals[rid_idx] {
                            rusqlite::types::Value::Text(t) => t.clone(),
                            _ => String::new(),
                        };
                        let new_rid = native_hex_id();
                        run_map.insert(old_rid, new_rid.clone());
                        vals[rid_idx] = rusqlite::types::Value::Text(new_rid);
                        vals[sid_idx] = rusqlite::types::Value::Text(out_sid.clone());
                        if let Some(pi) = parent_idx {
                            if let rusqlite::types::Value::Text(p) = &vals[pi] {
                                if let Some(np) = run_map.get(p) {
                                    vals[pi] = rusqlite::types::Value::Text(np.clone());
                                }
                            }
                        }
                    }
                    out.push(vals);
                }
                let placeholders = (0..cols.len()).map(|_| "?").collect::<Vec<_>>().join(", ");
                let mut ins = dst
                    .prepare(&format!("INSERT INTO {table} ({col_list}) VALUES ({placeholders})"))
                    .map_err(|e| format!("目标表 {table} 插入准备失败: {e}"))?;
                for vals in &out {
                    let args: Vec<&dyn rusqlite::types::ToSql> = vals
                        .iter()
                        .map(|v| v as &dyn rusqlite::types::ToSql)
                        .collect();
                    ins.execute(rusqlite::params_from_iter(args))
                        .map_err(|e| format!("目标表 {table} 插入失败: {e}"))?;
                }
                n += out.len();
            }
        }
    }
    if let Some(cb) = on_log {
        cb(&format!("会话 {sid}：已复制 {n} 行{}", if same_db { "（新 id）" } else { "" }));
    }
    // 回传实际写入的目标 session_id：同库复制时它是个新值，调用方（登记关联）
    // 必须用这个值，而不是源 id。
    Ok(Some((n, out_sid)))
}

/// 复制历史/用量镜像表（server_history_info / history_v2）供同库复制使用：
/// 改写会话关联列并重新生成唯一键（history_id / client_history_id / history_v2_id），
/// 避免与库内已有行冲突；整型自增 `id` 跳过，由 SQLite 分配。
/// `mid_map`（旧 message_id → 新 message_id）用于改写 history_v2.message_id，
/// 否则历史行会指向源会话的消息（数据串库）。
fn copy_history_aux(
    src: &Connection,
    dst: &Connection,
    table: &str,
    link_col: &str,
    old_sid: &str,
    new_sid: &str,
    mid_map: Option<&std::collections::HashMap<String, String>>,
) -> Result<usize, String> {
    let cols = common_cols(&table_columns(src, table)?, &table_columns(dst, table)?);
    if cols.is_empty() {
        return Ok(0);
    }
    let col_list = cols
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let select_sql = format!("SELECT {col_list} FROM {table} WHERE {link_col} = ?");
    let mut stmt = src
        .prepare(&select_sql)
        .map_err(|e| format!("源表 {table} 查询失败: {e}"))?;
    let rows = stmt
        .query_map(params![old_sid], |row| {
            let mut vals = Vec::new();
            for i in 0..cols.len() {
                vals.push(row.get::<_, rusqlite::types::Value>(i)?);
            }
            Ok(vals)
        })
        .map_err(|e| format!("源表 {table} 读取失败: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("源表 {table} 行读取失败: {e}"))?;
    if rows.is_empty() {
        return Ok(0);
    }
    let link_idx = cols
        .iter()
        .position(|c| *c == link_col)
        .ok_or_else(|| format!("{table} 缺 {link_col} 列"))?;
    let mut out = rows;
    for v in out.iter_mut() {
        v[link_idx] = rusqlite::types::Value::Text(new_sid.to_string());
        if let Some(idx) = cols.iter().position(|c| c.as_str() == "history_id") {
            v[idx] = rusqlite::types::Value::Text(Uuid::new_v4().simple().to_string());
        }
        if let Some(idx) = cols.iter().position(|c| c.as_str() == "client_history_id") {
            v[idx] = rusqlite::types::Value::Text(Uuid::new_v4().simple().to_string());
        }
        if let Some(idx) = cols.iter().position(|c| c.as_str() == "history_v2_id") {
            v[idx] = rusqlite::types::Value::Text(Uuid::new_v4().simple().to_string());
        }
        // history_v2.message_id：随消息复制改写为新 message_id（避免指向源会话消息）
        if let Some(map) = mid_map {
            if let Some(idx) = cols.iter().position(|c| c.as_str() == "message_id") {
                if let rusqlite::types::Value::Text(old) = &v[idx] {
                    if let Some(nm) = map.get(old) {
                        v[idx] = rusqlite::types::Value::Text(nm.clone());
                    }
                }
            }
        }
    }
    let placeholders = (0..cols.len()).map(|_| "?").collect::<Vec<_>>().join(", ");
    let insert_sql = format!("INSERT INTO {table} ({col_list}) VALUES ({placeholders})");
    let mut ins = dst
        .prepare(&insert_sql)
        .map_err(|e| format!("目标表 {table} 插入准备失败: {e}"))?;
    for vals in &out {
        let args: Vec<&dyn rusqlite::types::ToSql> = vals
            .iter()
            .map(|v| v as &dyn rusqlite::types::ToSql)
            .collect();
        ins.execute(rusqlite::params_from_iter(args))
            .map_err(|e| format!("目标表 {table} 插入失败: {e}"))?;
    }
    Ok(out.len())
}

/// 为目标 uid 在目标库查找或新建 project（会话归属改写）。
/// 取一行里某列的值（列名不在 cols 中返回 None）。
fn col_value<'a>(
    row: &'a [rusqlite::types::Value],
    cols: &[&String],
    name: &str,
) -> Option<&'a rusqlite::types::Value> {
    let idx = cols.iter().position(|c| *c == name)?;
    row.get(idx)
}

/// 按主键取一行（列交集），None 表示行不存在。
fn read_row(
    conn: &Connection,
    table: &str,
    cols: &[&String],
    pk_col: &str,
    pk: &str,
) -> Result<Option<Vec<rusqlite::types::Value>>, String> {
    let col_list = cols
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let mut stmt = conn
        .prepare(&format!("SELECT {col_list} FROM {table} WHERE {pk_col}=?"))
        .map_err(|e| format!("读取 {table} 失败: {e}"))?;
    let mut rows = stmt
        .query_map(params![pk], |r| {
            let mut vals = Vec::new();
            for i in 0..cols.len() {
                vals.push(r.get::<_, rusqlite::types::Value>(i)?);
            }
            Ok(vals)
        })
        .map_err(|e| format!("读取 {table} 失败: {e}"))?;
    match rows.next() {
        Some(Ok(v)) => Ok(Some(v)),
        Some(Err(e)) => Err(format!("读取 {table} 行失败: {e}")),
        None => Ok(None),
    }
}

/// 源 project 行缺失时的兜底行（最小列集 + 默认值）。
fn minimal_project_row(cols: &[&String], pid: &str) -> Vec<rusqlite::types::Value> {
    cols.iter()
        .map(|c| match c.as_str() {
            "project_id" => rusqlite::types::Value::Text(pid.to_string()),
            "source" => rusqlite::types::Value::Text("native-ide".into()),
            "workspace_status" => rusqlite::types::Value::Text("single_root".into()),
            "created_at" | "updated_at" => rusqlite::types::Value::Integer(chrono::Utc::now().timestamp()),
            _ => rusqlite::types::Value::Null,
        })
        .collect()
}

/// 为目标 uid 在目标库查找或新建 project（会话归属改写）。
/// 查找规则：同 absolute_path 且未删除的 project 优先；找不到则复制源 project 行并换新 id。
///
/// `pub(crate)`：T46「跨账号写入」直接复用（`trae_session_edit::edit_save`）。
pub(crate) fn ensure_project_for(
    src: &Connection,
    dst: &Connection,
    sid: &str,
    dst_uid: &str,
) -> Result<String, String> {
    let src_pid: String = src
        .query_row("SELECT project_id FROM chat_session WHERE session_id=?", params![sid], |r| r.get(0))
        .map_err(|e| format!("读取源会话 project 失败: {e}"))?;
    // 源 project 行（列交集保真；缺行时用最小兜底集）
    let src_cols = table_columns(src, "project")?;
    let dst_cols = table_columns(dst, "project")?;
    let cols: Vec<&String> = src_cols
        .iter()
        .filter(|c| dst_cols.contains(c) && c.as_str() != "id")
        .collect();
    if cols.is_empty() {
        return Err("源/目标库 project 表无公共列，无法建立归属".into());
    }
    let mut row = read_row(src, "project", &cols, "project_id", &src_pid)?
        .unwrap_or_else(|| minimal_project_row(&cols, &src_pid));
    // 查找目标库中归属 dst_uid 的同路径 project
    if let Some(rusqlite::types::Value::Text(path)) = col_value(&row, &cols, "absolute_path") {
        if !path.is_empty() {
            if let Ok(existing) = dst.query_row(
                "SELECT project_id FROM project WHERE user_id=? AND absolute_path=? AND (deleted_at IS NULL OR deleted_at=0) LIMIT 1",
                params![dst_uid, path],
                |r| r.get::<_, String>(0),
            ) {
                return Ok(existing);
            }
        }
    }
    // 新建：复制源 project 行，project_id / biz_project_id 换新，user_id = dst_uid
    //
    // ⚠️⚠️ `work_mode` **绝不许照抄**（第十处根因，2026-10-29）。
    // `work_mode='work'` 意味着「Work 模式项目」——这类项目的 workspace 必须由 Trae
    // 自己托管在 `…\ModularData\ai-agent\work-mode-projects\<id>` 下。把普通目录标成
    // work 模式，客户端启动校验时不认这条工程，**连带把它名下的会话一起清掉**。
    //
    // 实测（2026-10-29，用户实时库）：25 个 `work_mode='work'` 的工程**全部 0 会话**；
    // 有会话的 4 个工程 work_mode 一律 NULL。用户「全选 4 条复制到另一个账号」，
    // 只有 1 条活下来 —— 正是复用了原生工程（NULL）的那条；另外 3 条各自新建了
    // 继承 `work_mode='work'` 的工程，几分钟后连会话带工程一起被清空（关联表里
    // 4 条记录都在，库里只剩 1 条）。
    let new_pid = native_hex_id();
    let new_biz = native_hex_id();
    for (name, v) in [
        ("project_id", rusqlite::types::Value::Text(new_pid.clone())),
        ("user_id", rusqlite::types::Value::Text(dst_uid.to_string())),
        ("work_mode", rusqlite::types::Value::Null),
    ] {
        if let Some(idx) = cols.iter().position(|c| *c == name) {
            row[idx] = v;
        }
    }
    if let Some(idx) = cols.iter().position(|c| *c == "biz_project_id") {
        row[idx] = rusqlite::types::Value::Text(new_biz.clone());
    }
    let col_list = cols
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let placeholders = (0..cols.len()).map(|_| "?").collect::<Vec<_>>().join(", ");
    let inserted = dst.execute(
        &format!("INSERT INTO project ({col_list}) VALUES ({placeholders})"),
        rusqlite::params_from_iter(row.iter().map(|v| v as &dyn rusqlite::types::ToSql)),
    );
    match inserted {
        Ok(_) => Ok(new_pid),
        Err(e) => {
            // 并发/重复：退回按 (user_id, absolute_path) 查找一次
            if let Some(rusqlite::types::Value::Text(path)) = col_value(&row, &cols, "absolute_path") {
                if !path.is_empty() {
                    if let Ok(existing) = dst.query_row(
                        "SELECT project_id FROM project WHERE user_id=? AND absolute_path=? LIMIT 1",
                        params![dst_uid, path],
                        |r| r.get::<_, String>(0),
                    ) {
                        return Ok(existing);
                    }
                }
            }
            Err(format!("为目标账号创建 project 失败: {e}"))
        }
    }
}

// ---------------------------------------------------------------------------
// 对外命令
// ---------------------------------------------------------------------------

/// 从 storage 文本解析 uid 的便捷入口。
fn storage_uid_of(client_key: &str) -> Option<String> {
    let path = storage_json_path(get_client(client_key)?);
    uid_from_storage_text(&std::fs::read_to_string(path).ok()?)
}

fn uid_suffix(uid: &str) -> String {
    uid[uid.len().saturating_sub(6)..].to_string()
}

/// 账号标识 → uid：`live-<uid>` / `local-<uid>` 直取；否则查 vault 账号档案。
fn account_uid(client_key: &str, account_id: &str) -> Result<String, String> {
    for prefix in ["live-", "local-"] {
        if let Some(rest) = account_id.strip_prefix(prefix) {
            if !rest.is_empty() {
                return Ok(rest.to_string());
            }
        }
    }
    uid_of_account(client_key, account_id)
        .ok_or_else(|| format!("未知账号：{account_id}（该账号未建档或无法解析 uid）"))
}

/// 目标账号导入就绪状态（不写库）。
pub fn inspect_account(client_key: &str, account_id: &str) -> Result<Value, String> {
    let Some(client) = get_client(client_key) else {
        return Err(format!("未知客户端: {client_key}"));
    };
    let uid = account_uid(client_key, account_id)?;
    let db = database_path(client);
    let exists = db.is_file();
    let running = is_running_own(client);
    let key_ready = load_saved_key(client_key)
        .map(|k| {
            let mut page1 = [0u8; PAGE_SZ];
            std::fs::File::open(&db)
                .and_then(|mut f| {
                    use std::io::Read;
                    f.read_exact(&mut page1)
                })
                .map(|_| {
                    let key = crate::modules::trae_decrypt::hex_to_bytes(&k);
                    verify_page1_hmac(&key, &page1)
                })
                .unwrap_or(false)
        })
        .unwrap_or(false);
    let mut sessions_now = 0i64;
    if exists {
        if let Ok(conn) = Connection::open(&db) {
            if let Ok(v) = conn.query_row("SELECT count(*) FROM chat_session", [], |r| r.get(0)) {
                sessions_now = v;
            }
        }
    }
    Ok(json!({
        "client_key": client_key,
        "client_label": client.label,
        "account_id": account_id,
        "uid": uid,
        "db_exists": exists,
        "running": running,
        "key_ready": key_ready,
        "key_source": if key_ready { "saved" } else if running { "scan_available" } else { "missing" },
        "sessions_now": sessions_now,
    }))
}

/// oauth.json 里的账号显示名（displayName / userName），无则 None。
fn oauth_display(client_key: &str, id: &str) -> Option<String> {
    let p = crate::modules::trae_vault::account_dir(client_key, id).join("oauth.json");
    let text = std::fs::read_to_string(p).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    for k in ["displayName", "userName"] {
        if let Some(s) = v.get(k).and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
    }
    None
}

/// 账号维度候选：**全部本机账号**——vault 账号 + 解密库出现的账号（local）+
/// 当前登录态，按 (客户端, uid) 去重，可自由切换目标账号。
/// 不排除所选会话的归属账号，而是用 `is_source` 标记它（前端禁用同客户端同归属的候选）。
#[allow(clippy::too_many_arguments)]
fn push_candidate(
    out: &mut Vec<Value>,
    client_label: &str,
    ck: &str,
    account_id: &str,
    label: &str,
    display: Option<String>,
    uid: &str,
    kind: &str,
    db_exists: bool,
    is_current: bool,
    is_source: bool,
    as_target: bool,
) {
    out.push(json!({
        "client_key": ck,
        "client_label": client_label,
        "account_id": account_id,
        "label": label,
        "display": display,
        "uid": uid,
        "kind": kind,
        "db_exists": db_exists,
        "is_current": is_current,
        "is_source": is_source,
        // ⚠️ 「这个客户端能不能当导入**目标**」与 `db_exists`（有没有库）是两件事：
        //    2026-10 官方把 TRAE SOLO 并进 Trae CN 之后，SOLO 的库还在、账号也还在
        //    （`db_exists` / `is_current` 都成立），但它已经没有自己的程序了 ——
        //    会话写进去**不会报错**，只是客户端永远不读，用户看到的是「导进去但找不到」。
        "as_target": as_target,
    }));
}

/// `src_client_key` 为源（浏览会话的）客户端；`owner_uid` 为所选会话归属账号 uid。
pub fn list_account_candidates(src_client_key: &str, owner_uid: Option<&str>) -> Vec<Value> {
    let mut seen: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for c in list_installed_clients() {
        if !c.installed {
            continue;
        }
        let ck = c.key.to_string();
        let db_exists = database_path(get_client(&ck).expect("客户端 key")).is_file();
        let live_uid = storage_uid_of(&ck);
        // 1) vault 账号（carrier / oauth，信息最全）
        for id in list_vault_accounts(&ck) {
            let Some(uid) = uid_of_account(&ck, &id) else {
                continue;
            };
            if !seen.insert((ck.clone(), uid.clone())) {
                continue;
            }
            let kind = read_meta(&ck, &id).map(|m| m.kind).unwrap_or_else(|| "carrier".into());
            // 与账号库首页一致：优先 profile 昵称（GetUserInfo）→ 载体 storage.json 用户名 → oauth displayName
            let display = crate::modules::trae_vault::display_name(&ck, &id).or_else(|| oauth_display(&ck, &id));
            let label = match &display {
                Some(d) => format!("{d}（uid …{}）", uid_suffix(&uid)),
                None => format!("{}（uid …{}）", id, uid_suffix(&uid)),
            };
            push_candidate(
                &mut out,
                &c.label,
                &ck,
                &id,
                &label,
                display,
                &uid,
                &kind,
                db_exists,
                live_uid.as_deref() == Some(uid.as_str()),
                ck == src_client_key && owner_uid == Some(uid.as_str()),
                c.runnable,
            );
        }
        // 2) 解密库账号（local：库内 chat_session 归属的全部 user_id，
        //    覆盖「登录过但没备份凭证」的账号）
        let dec = decrypted_db_path(&ck);
        if dec.is_file() {
            if let Ok(conn) = Connection::open(&dec) {
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT DISTINCT p.user_id FROM chat_session s \
                     JOIN project p ON s.project_id = p.project_id \
                     WHERE p.user_id IS NOT NULL AND p.user_id != ''",
                ) {
                    if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                        for uid in rows.flatten() {
                            if !seen.insert((ck.clone(), uid.clone())) {
                                continue;
                            }
                            let label = crate::modules::trae_vault::account_label(&ck, &uid);
                            push_candidate(
                                &mut out,
                                &c.label,
                                &ck,
                                &format!("local-{uid}"),
                                &label,
                                None,
                                &uid,
                                "local",
                                true,
                                live_uid.as_deref() == Some(uid.as_str()),
                                ck == src_client_key && owner_uid == Some(uid.as_str()),
                                c.runnable,
                            );
                        }
                    }
                }
            }
        }
        // 3) 当前 live 登录态（与上面去重）
        if let Some(uid) = storage_uid_of(&ck) {
            if seen.insert((ck.clone(), uid.clone())) {
                push_candidate(
                    &mut out,
                    &c.label,
                    &ck,
                    &format!("live-{uid}"),
                    &format!("当前登录（uid …{}）", uid_suffix(&uid)),
                    None,
                    &uid,
                    "live",
                    db_exists,
                    true,
                    ck == src_client_key && owner_uid == Some(uid.as_str()),
                    c.runnable,
                );
            }
        }
    }
    out
}

/// 有会话库但未列入候选的客户端提示（无解密副本且拿不到密钥时给出引导）。
pub fn client_hints() -> Vec<String> {
    let mut out = Vec::new();
    for c in list_installed_clients() {
        if !c.installed {
            continue;
        }
        let ck = c.key.to_string();
        if decrypted_db_path(&ck).is_file() {
            continue;
        }
        let Some(client) = get_client(&ck) else { continue };
        if !database_path(client).is_file() {
            continue;
        }
        if load_saved_key(&ck).is_some() || is_running_own(client) {
            continue;
        }
        out.push(format!(
            "客户端「{}」有本地会话库但未解密（无已保存密钥且未运行），其账号暂未列入候选；请先启动该客户端并对其执行『解密会话库』后再试。",
            c.label
        ));
    }
    out
}

/// 所选会话的归属账号 uid（解密库 chat_session → project.user_id）。
pub fn session_owner_uid(client_key: &str, sid: &str) -> Option<String> {
    let conn = open_decrypted(client_key).ok()?;
    let v: rusqlite::types::Value = conn
        .query_row(
            "SELECT p.user_id FROM chat_session s JOIN project p ON s.project_id = p.project_id \
             WHERE s.session_id = ?",
            params![sid],
            |r| r.get(0),
        )
        .ok()?;
    match v {
        rusqlite::types::Value::Text(s) => Some(s),
        rusqlite::types::Value::Integer(i) => Some(i.to_string()),
        _ => None,
    }
}

/// 扫描目标库里「`session_project.project_id` 与 `chat_session.project_id` 不一致」的会话，
/// 返回 `(session_id, 当前关联的 project_id, 会话自身的 project_id)`。
///
/// 这是**诊断 + 自愈**的共用查询：诊断用它列清单，自愈用它算待修行数。
/// 只读，不改任何数据。
pub fn find_misaligned_session_projects(client_key: &str) -> Result<Vec<(String, String, String)>, String> {
    let conn = open_decrypted(client_key)?;
    let mut stmt = conn
        .prepare(
            "SELECT sp.session_id, ifnull(sp.project_id,''), ifnull(s.project_id,'') \
             FROM session_project sp JOIN chat_session s ON s.session_id = sp.session_id \
             WHERE ifnull(s.project_id,'') <> ifnull(sp.project_id,'')",
        )
        .map_err(|e| format!("查询工程归属不一致失败: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| format!("查询工程归属不一致失败: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("读取工程归属不一致失败: {e}"))?;
    Ok(rows)}

/// **自愈存量脏数据**：把目标库里所有 `session_project.project_id` 对齐到
/// `chat_session.project_id`，并同步改写这些会话 `context` 里的 `last_real_project_id`。
///
/// 为什么需要它：早前版本的同库复制**只改 `session_id`、照抄源行的 `project_id`**，
/// 于是副本的 `session_project` 仍指向**源账号的旧项目**。用户在 Trae 客户端里点删除
/// **删不掉**（客户端按项目归属校验），**重启 Trae 后记录复活**（用户实测反馈）。
/// 复制逻辑已修，但**历史副本的脏数据还在库里** —— 本命令负责一次性清干净。
///
/// 走与删除/导入**完全一致**的安全链路：结束客户端 → 解密（含合并 WAL）→ 改明文 →
/// 增量加密回写 → 备份 + 原子替换 → 重启客户端。整库只重写变动的那几页。
///
/// 把实时库 WAL 里**已提交但未 checkpoint** 的帧合并进「工作副本」`plain`。
///
/// ⚠️ 任何「解密主库 → 改 → 回写 → 删 WAL」的路径**都必须先做这一步**，否则一定丢数据：
/// Trae 客户端是 WAL 模式，刚写下的内容很可能**还只在 `database.db-wal` 里**，
/// 只解密主库等于拿到一份陈旧内容，而回写完成后紧接着就会删掉 WAL ⇒ 这些改动被**永久抹掉**。
/// （删除路径 `delete_sessions_core`、同步路径 `sync_groups_inner` 都有这一步；
/// 复制 `import_sessions` 与自愈 `heal_session_projects` 曾经漏掉。）
///
/// ⚠️ 基准副本 `orig_plain`（增量回写的逐页比对基准）**必须保持「纯解密」、绝不合并** ——
/// 它要与加密库的真实内容一一对应；只有 `plain` 带上 WAL 的新内容，
/// 那些页才会被判为「已变动」而被重写进新库。
fn merge_live_wal_into(plain: &Path, live: &Path, enc_key_hex: &str, log: &dyn Fn(&str)) -> Result<usize, String> {
    let wal = PathBuf::from(format!("{}-wal", live.to_string_lossy()));
    let merged = crate::modules::trae_delete::merge_wal_into_plain(plain, &wal, enc_key_hex)
        .map_err(|e| format!("合并 WAL 失败: {e}"))?;
    if merged > 0 {
        log(&format!(
            "已合并 WAL 中 {merged} 个已提交页面帧（防止丢失未落盘的最新改动）"
        ));
        // 合并可能覆盖首页，reserved 字段要重新补一次。
        patch_reserved_field(plain)?;
    }
    Ok(merged)
}

/// ⚠️ 只对**同一客户端**做：跨客户端（Trae ↔ WorkBuddy）的 project 语义不同，
/// 不该拿这套规则去改对方的数据。
pub fn heal_session_projects(client_key: &str, on_log: Option<&dyn Fn(&str)>) -> Result<Value, String> {
    let log = |m: &str| {
        if let Some(f) = on_log {
            f(m);
        }
    };
    let Some(client) = get_client(client_key) else {
        return Err(format!("未知客户端: {client_key}"));
    };
    let live = database_path(client);

    // 1) 密钥 + 结束客户端（文件替换前提）
    let enc_key_hex = resolve_live_key_for_heal(client_key, &live)?;
    log("结束客户端进程（文件替换前提）…");
    // ⚠️⚠️ T61：走 `stop_for_maintenance`（只碰它自己的程序）。直接 `kill_all` 对「已并入且
    //    本机已无自己程序」的 SOLO 会回退成承载方 `Trae CN` 的映像名 ⇒ 杀掉用户正在用的 IDE。
    let was_running;
    match stop_for_maintenance(client, 20_000) {
        Ok(MaintenanceStop::NotRunning) => was_running = false,
        Ok(MaintenanceStop::NoOwnProgram) => {
            was_running = false;
            log(&format!(
                "{} 已并入其他客户端、本机没有它自己的程序：不结束任何进程。",
                client.label
            ));
        }
        Ok(MaintenanceStop::Stopped(n)) => {
            was_running = true;
            if n > 0 {
                log(&format!("已结束 {n} 个进程"));
            }
        }
        Err(e) => return Err(e),
    }

    // 2) 实时库 → 明文副本（合并 WAL，保证看到客户端刚写入的状态）
    let work = crate::modules::trae_export::work_dir("heal_tmp")
        .join(format!("{client_key}-{}", chrono::Local::now().timestamp()));
    std::fs::create_dir_all(&work).map_err(|e| format!("创建工作目录失败: {e}"))?;
    let orig_plain = work.join("live-orig.db");
    log("解密实时库为明文副本…");
    let rep = decrypt_database(&live, &enc_key_hex, &orig_plain, Some(&|m| log(&format!("   {m}"))))?;
    log(&format!("实时库 {} 页", rep.pages));
    patch_reserved_field(&orig_plain)?;
    let plain = work.join("live-plain.db");
    std::fs::copy(&orig_plain, &plain).map_err(|e| format!("复制明文副本失败: {e}"))?;
    patch_reserved_field(&plain)?;

    // 2b) 合并 WAL 中已提交但未 checkpoint 的帧。
    // ⚠️ 不做这一步，第 4 步回写后会删掉 WAL ⇒ 客户端刚写下、还没落盘的内容被永久抹掉。
    merge_live_wal_into(&plain, &live, &enc_key_hex, &|m| log(m))?;

    // 3) 改明文：对齐 session_project.project_id + 修 context.last_real_project_id
    let (fixed_sp, fixed_ctx, targets) = {
        let conn = Connection::open(&plain).map_err(|e| format!("打开明文副本失败: {e}"))?;
        let pairs: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT sp.session_id, s.project_id \
                     FROM session_project sp JOIN chat_session s ON s.session_id = sp.session_id \
                     WHERE ifnull(s.project_id,'') <> ifnull(sp.project_id,'')",
                )
                .map_err(|e| format!("查询不一致失败: {e}"))?;
            let mapped = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| format!("查询不一致失败: {e}"))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("读取不一致失败: {e}"))?
        };
        let n_sp = conn
            .execute(
                "UPDATE session_project SET project_id = (\
                     SELECT s.project_id FROM chat_session s \
                     WHERE s.session_id = session_project.session_id\
                 ) \
                 WHERE EXISTS (\
                     SELECT 1 FROM chat_session s \
                     WHERE s.session_id = session_project.session_id \
                       AND ifnull(s.project_id, '') <> ifnull(session_project.project_id, '')\
                 )",
                [],
            )
            .map_err(|e| format!("对齐 session_project 失败: {e}"))?;

        // context.last_real_project_id 也一并修正（只碰有该列的库）
        let has_ctx = conn
            .prepare("SELECT context FROM chat_session LIMIT 1")
            .is_ok();
        let mut n_ctx = 0usize;
        if has_ctx {
            // 先收集需要改的行（值可能与新项目不同），再逐行改写 —— 逐行做是为了能用
            // 纯函数 `rewrite_last_real_project_id`，避免在 SQL 里拼 JSON。
            let items: Vec<(String, String, String)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT s.session_id, s.project_id, ifnull(s.context,'') \
                         FROM chat_session s \
                         WHERE s.session_id IN (SELECT session_id FROM session_project) \
                           AND ifnull(s.context,'') <> ''",
                    )
                    .map_err(|e| format!("查询 context 失败: {e}"))?;
                let mapped = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(|e| format!("查询 context 失败: {e}"))?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("读取 context 失败: {e}"))?
            };
            for (sid, pid, ctx) in items {
                if let Some(next) = rewrite_last_real_project_id(&ctx, &pid) {
                    let n = conn
                        .execute(
                            "UPDATE chat_session SET context = ?1 WHERE session_id = ?2",
                            params![next, sid],
                        )
                        .map_err(|e| format!("改写 context 失败: {e}"))?;
                    n_ctx += n;
                }
            }
        }
        let targets: Vec<String> = pairs.into_iter().map(|(sid, _)| sid).collect();
        conn.close().map_err(|(_, e)| format!("关闭明文副本失败: {e}"))?;
        (n_sp, n_ctx, targets)
    };

    if fixed_sp == 0 && fixed_ctx == 0 {
        let _ = std::fs::remove_dir_all(&work);
        log("没有需要修正的工程归属，库未改动");
        if was_running {
            let _ = launch(client_key);
        }
        return Ok(json!({
            "checked": true,
            "fixed_sessions": 0,
            "fixed_contexts": 0,
            "sessions": [],
            "relaunched": was_running,
            "note": "所有会话的工程归属都一致，无需修正",
        }));
    }

    // 4) 增量加密回写 → 备份原库（统一出口）→ 原子替换
    //
    // ⚠️ 顺序是「先算出新库、再备份、最后替换」。旧写法是「先整份复制备份、再回写」，
    //    那要白复制 609 MB；现在备份只要「原库 vs 新库的变动页」，所以必须先把新库算出来。
    let new_db = work.join("live-new.db");
    log("增量加密回写（只重写变动页）…");
    let stats = write_db_incremental_with(
        &enc_key_hex,
        &live,
        Some(&orig_plain),
        &plain,
        &new_db,
        Some(&|m| log(&format!("   {m}"))),
    )?;
    log(&format!(
        "回写完成：全库 {} 页，仅重写 {} 页（{:.2} MB）",
        stats.pages,
        stats.changed_pages,
        stats.changed_bytes as f64 / 1_048_576.0
    ));

    // 备份走统一出口（可在设置里关掉）：目录名必须由 `entry_name` 生成，保留策略才认得出归属。
    // ⚠️ 旧名 `heal-<ts>` 里的 `stamp` 解不出来 ⇒ 每份自成一 owner ⇒ **一份都清不掉**（T62 的坑）。
    let bdir = crate::modules::trae_export::import_backup_dir();
    let backup = bdir.join(crate::modules::trae_backup::entry_name(
        client_key,
        "heal",
        &crate::modules::trae_backup::new_stamp(),
    ));
    let backup_mode = {
        let out = match crate::modules::trae_backup::snapshot_before_write(
            &live,
            &new_db,
            &backup,
            client_key,
            "heal",
            "修正工程归属前的整库备份",
        ) {
            Ok(out) => out,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&work);
                return Err(format!("备份原库失败，已中止写入：{e}"));
            }
        };
        log(&format!("   {}", crate::modules::trae_backup::describe(&out)));
        out.get("mode").and_then(Value::as_str).unwrap_or("?").to_string()
    };
    {
        let (n, freed) = crate::modules::trae_export::prune_with_policy(&bdir);
        if n > 0 {
            log(&format!(
                "已清理 {n} 个旧备份，回收 {:.1} MB（按设置里的整库备份保留策略）",
                freed as f64 / 1_048_576.0
            ));
        }
    }

    // WAL 是旧页的残留，替换主库后必须清掉，否则会把旧内容又合并回来。
    // ⚠️ 不在这里手动删 —— `swap_in_place` 已把 `-wal` / `-shm` 连同旧库一起移走清掉了。
    if let Err(e) = crate::modules::trae_backup::swap_in_place(&new_db, &live) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!("替换实时库失败（原库未被改动）：{e}"));
    }
    let _ = std::fs::remove_file(format!("{}-shm", live.to_string_lossy()));
    let _ = std::fs::remove_dir_all(&work);

    // 5) 同步刷新解密快照（否则列表还显示旧数据）
    let _ = std::fs::remove_file(decrypted_db_path(client_key));
    let _ = std::fs::remove_file(crate::modules::trae_export::snapshot_meta_path(client_key));

    // 6) 重启客户端
    let mut relaunched = false;
    if was_running {
        match launch(client_key) {
            Ok(_) => relaunched = true,
            Err(e) => log(&format!("重启客户端失败（请手动启动）：{e}")),
        }
    }

    // ⚠️ 备份被关掉时不能写「备份在 …」——那是在说一个不存在的目录（「空」与「失败」不许长得一样）。
    match backup_mode.as_str() {
        "skipped" => log(&format!(
            "已修正 {fixed_sp} 条工程归属、{fixed_ctx} 条会话上下文（未备份：设置里已关闭「写库前整库备份」）"
        )),
        _ => log(&format!(
            "已修正 {fixed_sp} 条工程归属、{fixed_ctx} 条会话上下文（备份在 {}）",
            backup.display()
        )),
    }
    Ok(json!({
        "checked": true,
        "fixed_sessions": fixed_sp,
        "fixed_contexts": fixed_ctx,
        "sessions": targets,
        "backup": if backup_mode == "skipped" { Value::Null } else { json!(backup.to_string_lossy()) },
        "backup_mode": backup_mode,
        "relaunched": relaunched,
        "note": "已把副本的工程归属对齐到其真实账号的项目；客户端里现在应当能正常删除了",
    }))
}

/// 修复「`project.user_id` 写成了本工具账号库的内部 id」的错位。
///
/// ## 这个 bug 是怎么来的
///
/// 账号库里的条目 id 是 `oauth_882023`（本工具内部标识），而 Trae 客户端在
/// `project.user_id` 里认的是**真实 uid** `925158341882023`。两者不是一回事。
///
/// 2026-10-31：切号顺带复制会话时，`dst_uid` 误用了 `account_id`（内部 id），
/// 于是新 project 的 `user_id` 写成 `oauth_882023`。后果很直观：
/// **会话在库里明明存在，客户端里一条都看不到** —— 客户端按真实 uid 取会话，
/// `oauth_882023` 这个"账号"在它眼里根本不存在。
///
/// ## 修复口径
///
/// 只改 `project.user_id`（把内部 id 换成该账号的真实 uid），**不动任何会话内容**。
/// 真实 uid 的唯一出口是 `trae_vault::uid_of_account`（优先载体 storage.json）。
///
/// ⚠️ 认不出来的账号**一律不改**：宁可留着错位（用户能看见「归属不对」这个事实），
/// 也不要猜一个 uid 上去 —— 猜错就是把会话挂到别人名下。
pub fn heal_project_uid(client_key: &str, on_log: Option<&dyn Fn(&str)>) -> Result<Value, String> {
    let log = |m: &str| {
        if let Some(f) = on_log {
            f(m);
        }
    };
    let Some(client) = get_client(client_key) else {
        return Err(format!("未知客户端: {client_key}"));
    };
    let live = database_path(client);

    // 1) 先算出「哪些内部 id 能映射到真实 uid」。这一步纯读账号库，不碰客户端。
    let mut mapping: Vec<(String, String)> = Vec::new();
    for id in crate::modules::trae_vault::list_vault_accounts(client_key) {
        if let Some(uid) = crate::modules::trae_vault::uid_of_account(client_key, &id) {
            let uid = uid.trim().to_string();
            // 只有「内部 id 与真实 uid 不同」才需要映射；相同就没有错位可言。
            if !uid.is_empty() && uid != id {
                mapping.push((id, uid));
            }
        }
    }
    if mapping.is_empty() {
        return Ok(json!({
            "checked": true,
            "fixed": 0,
            "sessions": Vec::<String>::new(),
            "note": "没有发现需要修复的工程归属",
        }));
    }

    // 2) 密钥 + 结束客户端（文件替换前提）
    let enc_key_hex = resolve_live_key_for_heal(client_key, &live)?;
    log("结束客户端进程（文件替换前提）…");
    let was_running;
    match stop_for_maintenance(client, 20_000) {
        Ok(MaintenanceStop::NotRunning) => was_running = false,
        Ok(MaintenanceStop::NoOwnProgram) => {
            was_running = false;
            log(&format!(
                "{} 已并入其他客户端、本机没有它自己的程序：不结束任何进程。",
                client.label
            ));
        }
        Ok(MaintenanceStop::Stopped(n)) => {
            was_running = true;
            if n > 0 {
                log(&format!("已结束 {n} 个进程"));
            }
        }
        Err(e) => return Err(e),
    }

    // 3) 实时库 → 明文副本（合并 WAL，别丢掉客户端刚写的内容）
    let work = crate::modules::trae_export::work_dir("heal_uid_tmp")
        .join(format!("{client_key}-{}", chrono::Local::now().timestamp()));
    std::fs::create_dir_all(&work).map_err(|e| format!("创建工作目录失败: {e}"))?;
    let orig_plain = work.join("live-orig.db");
    log("解密实时库为明文副本…");
    let rep = decrypt_database(&live, &enc_key_hex, &orig_plain, Some(&|m| log(&format!("   {m}"))))?;
    log(&format!("实时库 {} 页", rep.pages));
    patch_reserved_field(&orig_plain)?;
    let plain = work.join("live-plain.db");
    std::fs::copy(&orig_plain, &plain).map_err(|e| format!("复制明文副本失败: {e}"))?;
    patch_reserved_field(&plain)?;
    merge_live_wal_into(&plain, &live, &enc_key_hex, &|m| log(m))?;

    // 4) 改明文：只动 project.user_id
    let (fixed, sessions) = {
        let conn = Connection::open(&plain).map_err(|e| format!("打开明文副本失败: {e}"))?;
        let mut fixed = 0usize;
        let mut sids: Vec<String> = Vec::new();
        for (internal_id, real_uid) in &mapping {
            // 先把受影响的会话 id 记下来（给界面展示「修了哪几条」）
            if let Ok(mut stmt) = conn.prepare(
                "SELECT s.session_id FROM chat_session s JOIN project p ON s.project_id=p.project_id \
                 WHERE p.user_id=?",
            ) {
                if let Ok(rows) = stmt.query_map([internal_id], |r| r.get::<_, String>(0)) {
                    for r in rows.flatten() {
                        sids.push(r);
                    }
                }
            }
            let n = conn
                .execute("UPDATE project SET user_id=? WHERE user_id=?", params![real_uid, internal_id])
                .map_err(|e| format!("改写 project.user_id 失败: {e}"))?;
            if n > 0 {
                fixed += n;
                log(&format!("   {internal_id} → {real_uid}：{n} 个工程"));
            }
        }
        conn.close().map_err(|(_, e)| format!("关闭明文副本失败: {e}"))?;
        (fixed, sids)
    };
    if fixed == 0 {
        let _ = std::fs::remove_dir_all(&work);
        if was_running {
            let _ = launch(client_key);
        }
        return Ok(json!({
            "checked": true,
            "fixed": 0,
            "sessions": Vec::<String>::new(),
            "note": "库里没有写成内部 id 的工程归属（无需修复）",
        }));
    }

    // 5) 备份 → 增量加密回写 → 自检 → 原子替换
    let bdir = crate::modules::trae_export::import_backup_dir();
    let backup_dir = bdir.join(crate::modules::trae_backup::entry_name(
        client_key,
        "heal-uid",
        &crate::modules::trae_backup::new_stamp(),
    ));
    let backup_mode = {
        let out = match crate::modules::trae_backup::snapshot_before_write(
            &live,
            &plain,
            &backup_dir,
            client_key,
            "heal-uid",
            "修复工程归属前的整库备份",
        ) {
            Ok(o) => o,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&work);
                return Err(format!("备份原库失败，已中止：{e}"));
            }
        };
        log(&format!("   {}", crate::modules::trae_backup::describe(&out)));
        out.get("mode").and_then(Value::as_str).unwrap_or("?").to_string()
    };
    let new_db = work.join("target-new.db");
    log("增量加密回写…");
    let stats = write_db_incremental_with(
        &enc_key_hex,
        &live,
        Some(&orig_plain),
        &plain,
        &new_db,
        Some(&|m| log(&format!("   {m}"))),
    )?;
    log(&format!(
        "增量回写完成：全库 {} 页，重写 {} 页",
        stats.pages, stats.changed_pages
    ));
    if let Err(e) = crate::modules::trae_backup::swap_in_place(&new_db, &live) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!("替换实时库失败（原库未被改动）：{e}"));
    }
    let _ = std::fs::remove_file(format!("{}-shm", live.to_string_lossy()));
    let _ = std::fs::remove_dir_all(&work);

    // 6) 让解密快照跟上（否则列表还显示旧归属）
    match crate::modules::trae_export::promote_snapshot(client_key, &plain) {
        Ok(()) => {}
        Err(_) => {
            crate::modules::trae_export::drop_snapshot_meta(client_key);
        }
    }

    // 7) 重启客户端
    let mut relaunched = false;
    if was_running {
        match launch(client_key) {
            Ok(_) => relaunched = true,
            Err(e) => log(&format!("重启客户端失败（请手动启动）：{e}")),
        }
    }

    match backup_mode.as_str() {
        "skipped" => log(&format!(
            "已修复 {fixed} 个工程的账号归属、涉及 {} 条会话（未备份：设置里已关闭「写库前整库备份」）",
            sessions.len()
        )),
        _ => log(&format!(
            "已修复 {fixed} 个工程的账号归属、涉及 {} 条会话（备份在 {}）",
            sessions.len(),
            backup_dir.display()
        )),
    }
    Ok(json!({
        "checked": true,
        "fixed": fixed,
        "sessions": sessions,
        "backup": if backup_mode == "skipped" { Value::Null } else { json!(backup_dir.to_string_lossy()) },
        "backup_mode": backup_mode,
        "relaunched": relaunched,
        "note": "已把写成内部 id 的工程归属改回真实 uid，客户端里现在应当能看到这些会话了",
    }))
}

/// 用模板补齐 `ours` 里缺失的键（递归）。
///
/// 用途：lite 把这些 JSON 解析成**固定结构体**，缺字段会整条反序列化失败。
/// 我们的 `model_info` 只有 12 个字段，原生有 29 个（`prompt_set` / `application_config` /
/// `context_window_sizes` …），因此按原生模板把缺的补成「类型正确的空值」。
fn fill_missing(ours: &mut Value, tmpl: &Value) {
    match (ours, tmpl) {
        (Value::Object(o), Value::Object(t)) => {
            for (k, tv) in t.iter() {
                match o.get_mut(k) {
                    Some(ov) => fill_missing(ov, tv),
                    None => {
                        o.insert(k.clone(), default_like(tv));
                    }
                }
            }
        }
        (Value::Array(a), Value::Array(t)) => {
            if let Some(t0) = t.first() {
                for it in a.iter_mut() {
                    fill_missing(it, t0);
                }
            }
        }
        _ => {}
    }
}

/// 按模板值的类型造一个空值（bool→false，number→0，string→""，array→[]，
/// object→递归造空对象）。**不复制模板的业务值**，避免把别的会话的路径/ID 带进来。
fn default_like(t: &Value) -> Value {
    match t {
        Value::Object(_) => {
            let mut v = json!({});
            fill_missing(&mut v, t);
            v
        }
        Value::Array(_) => json!([]),
        Value::Bool(_) => json!(false),
        Value::Number(n) => {
            if n.is_f64() {
                json!(0.0)
            } else {
                json!(0)
            }
        }
        Value::String(_) => json!(""),
        Value::Null => Value::Null,
    }
}

/// 估算一行历史要占多少 token —— 只用于把「导入时写成 0」的列填成合理值。
///
/// 取 JSON 里所有字符串的字符数 × 0.75（中文约 1 字 1 token、英文约 4 字符 1 token 的折中），
/// 下限 8，保证不会又写成 0。**这是估算，不是真实用量**：WorkBuddy 的 `WbTurn` 里没有 usage，
/// 真实值在源数据里就不存在。
fn estimate_row_tokens(messages_json: &str) -> i64 {
    fn walk(v: &Value, acc: &mut usize) {
        match v {
            Value::String(s) => *acc += s.chars().count(),
            Value::Array(a) => a.iter().for_each(|x| walk(x, acc)),
            Value::Object(o) => o.values().for_each(|x| walk(x, acc)),
            _ => {}
        }
    }
    let mut chars = 0usize;
    if let Ok(v) = serde_json::from_str::<Value>(messages_json) {
        walk(&v, &mut chars);
    }
    (((chars as f64) * 0.75) as i64).max(8)
}

/// 修复「导入时漏写必需字段」的会话（当前两项：`token_usage` 与
/// `important_user_message_prompt_section`）。
///
/// ## 为什么需要
/// 这类会话在客户端点开只有「由于网络原因，会话加载失败，请刷新页面」——但那是**误导文案**：
/// 本地 lite 服务的 `lite.get_messages` 传输成功（`executeRequest success`），返回的是业务错误
/// `bizCode=995001 / message=failed to load messages`，即服务端读库/构造响应失败。
///
/// ## 实测证据（本机 135 个会话，2026-10-29）
/// - `token_usage` 全为 0 的会话：**2 个**
/// - 打不开的会话：**同样这 2 个**（零误报、零漏报）
/// - 对照：`打包飞牛应用FPK文件` 同样用过 WebSearch，但有真实用量 ⇒ 能正常打开，
///   因此排除「工具调用形态」「mode 缺键」这两条此前的假设
/// - 这 2 个会话的 `chat_message.id` 是全库最大 ⇒ 最近一次导入写进去的
///
/// 根因在导入器：写 `history_v2` 时 `token_usage` 被硬编码成 `0`。
///
/// ## 写什么值
/// 见 [`estimate_row_tokens`] —— 估算值，不是真实用量。
pub fn heal_zero_token_usage(
    client_key: &str,
    on_log: Option<&dyn Fn(&str)>,
) -> Result<Value, String> {
    let log = |m: &str| {
        if let Some(f) = on_log {
            f(m);
        }
    };
    let Some(client) = get_client(client_key) else {
        return Err(format!("未知客户端: {client_key}"));
    };
    let live = database_path(client);

    // 1) 密钥 + 结束客户端（文件替换前提，且避免它在替换期间把旧页写回 WAL）
    let enc_key_hex = resolve_live_key_for_heal(client_key, &live)?;
    log("结束客户端进程（文件替换前提）…");
    let was_running;
    match stop_for_maintenance(client, 20_000) {
        Ok(MaintenanceStop::NotRunning) => was_running = false,
        Ok(MaintenanceStop::NoOwnProgram) => {
            was_running = false;
            log(&format!(
                "{} 已并入其他客户端、本机没有它自己的程序：不结束任何进程。",
                client.label
            ));
        }
        Ok(MaintenanceStop::Stopped(n)) => {
            was_running = true;
            if n > 0 {
                log(&format!("已结束 {n} 个进程"));
            }
        }
        Err(e) => return Err(e),
    }

    // 2) 实时库 → 明文副本（含 WAL 合并；否则回写后会丢掉客户端刚写入的内容）
    let work = crate::modules::trae_export::work_dir("usage_heal_tmp")
        .join(format!("{client_key}-{}", chrono::Local::now().timestamp()));
    std::fs::create_dir_all(&work).map_err(|e| format!("创建工作目录失败：{e}"))?;
    let orig_plain = work.join("live-orig.db");
    log("解密实时库为明文副本…");
    let rep = decrypt_database(&live, &enc_key_hex, &orig_plain, Some(&|m| log(&format!("   {m}"))))?;
    log(&format!("实时库 {} 页", rep.pages));
    patch_reserved_field(&orig_plain)?;
    let plain = work.join("live-plain.db");
    std::fs::copy(&orig_plain, &plain).map_err(|e| format!("复制明文副本失败：{e}"))?;
    patch_reserved_field(&plain)?;
    merge_live_wal_into(&plain, &live, &enc_key_hex, &|m| log(m))?;

    // 3) 把 token_usage=0 的行填成估算值
    let (fixed_hist, fixed_srv, fixed_others, sessions) = {
        let conn = Connection::open(&plain).map_err(|e| format!("打开明文副本失败：{e}"))?;
        let rows: Vec<(String, String, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT history_v2_id, session_id, ifnull(messages,'') FROM history_v2 \
                     WHERE ifnull(token_usage, 0) = 0",
                )
                .map_err(|e| format!("查询零用量行失败：{e}"))?;
            let mapped = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| format!("查询零用量行失败：{e}"))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("读取零用量行失败：{e}"))?
        };
        log(&format!("待修的零用量历史行：{} 行", rows.len()));

        let mut fixed_hist = 0usize;
        let mut fixed_srv = 0usize;
        let mut sessions: Vec<String> = Vec::new();
        for (hid, sid, msgs) in &rows {
            let est = estimate_row_tokens(msgs);
            conn.execute(
                "UPDATE history_v2 SET token_usage = ?1 WHERE history_v2_id = ?2",
                params![est, hid],
            )
            .map_err(|e| format!("更新 history_v2 失败：{e}"))?;
            fixed_hist += 1;
            if !sessions.contains(sid) {
                sessions.push(sid.clone());
            }
            // 镜像表同步（老库可能没这两列，失败不影响主修复）
            if conn
                .execute(
                    "UPDATE server_history_info SET token_usage = ?1, item_token_usage = ?1 \
                     WHERE history_id = ?2",
                    params![est, hid],
                )
                .is_ok()
            {
                fixed_srv += 1;
            }
        }
        // 2b) 补 `important_user_message_prompt_section`。
        //
        // 只对「整条会话一条都没有」的会话补：实测 133 个能打开的会话里 119 个是
        // 「部分行有」，说明它按行可选；但整会话一条都没有时 lite 会直接失败。
        let mut fixed_ps = 0usize;
        let bare: Vec<String> = {
            let mut stmt = conn
                .prepare(
                    "SELECT session_id FROM history_v2 GROUP BY session_id                      HAVING SUM(CASE WHEN messages LIKE '%important_user_message_prompt_section%' \
                                     THEN 1 ELSE 0 END) = 0",
                )
                .map_err(|e| format!("查询缺段会话失败：{e}"))?;
            let mapped = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| format!("查询缺段会话失败：{e}"))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("读取缺段会话失败：{e}"))?
        };
        for sid in &bare {
            let targets: Vec<(String, String)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT history_v2_id, ifnull(messages,'') FROM history_v2                          WHERE session_id = ?1 AND ifnull(content_source,'') = 'user_input'",
                    )
                    .map_err(|e| format!("查询用户行失败：{e}"))?;
                let mapped = stmt
                    .query_map(params![sid], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(|e| format!("查询用户行失败：{e}"))?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("读取用户行失败：{e}"))?
            };
            for (hid, msgs) in targets {
                let Ok(mut v) = serde_json::from_str::<Value>(&msgs) else { continue };
                if v.get("important_user_message_prompt_section").is_some() {
                    continue;
                }
                v["important_user_message_prompt_section"] = json!({
                    "original_user_input": "",
                    "must_keep_rules": Value::Null,
                    "response_rules": Value::Null,
                    "parent_agent_instruction": Value::Null
                });
                conn.execute(
                    "UPDATE history_v2 SET messages = ?1 WHERE history_v2_id = ?2",
                    params![v.to_string(), hid],
                )
                .map_err(|e| format!("补 prompt_section 失败：{e}"))?;
                fixed_ps += 1;
            }
            if !sessions.contains(sid) {
                sessions.push(sid.clone());
            }
        }
        log(&format!("补 important_user_message_prompt_section：{fixed_ps} 行 / {} 个会话", bare.len()));

        // 2c) 补 `content[]` 的三个可选键（image_url / video_url / cache_control）。
        //
        // 原生行 100% 都带这三个（值 null）；我们的行只有 type/text ⇒ `LiteMessagePart`
        // 解码失败 ⇒ 整条会话「加载失败」。用 SQL 先筛掉已经带的行，避免全表反序列化。
        let mut fixed_parts = 0usize;
        let rows: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT history_v2_id, ifnull(messages,'') FROM history_v2 \
                     WHERE messages NOT LIKE '%image_url%' AND messages LIKE '%raw_messages%'",
                )
                .map_err(|e| format!("查询缺键行失败：{e}"))?;
            let mapped = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| format!("查询缺键行失败：{e}"))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("读取缺键行失败：{e}"))?
        };
        for (hid, msgs) in rows {
            let Ok(mut v) = serde_json::from_str::<Value>(&msgs) else { continue };
            let mut changed = false;
            if let Some(arr) = v.get_mut("raw_messages").and_then(Value::as_array_mut) {
                for m in arr.iter_mut() {
                    let Some(mo) = m.as_object_mut() else { continue };
                    for k in ["content", "extra_info", "name", "role", "tool_call_id", "tool_calls"] {
                        if !mo.contains_key(k) {
                            mo.insert(k.into(), Value::Null);
                            changed = true;
                        }
                    }
                    if let Some(parts) = mo.get_mut("content").and_then(Value::as_array_mut) {
                        for c in parts.iter_mut() {
                            let Some(co) = c.as_object_mut() else { continue };
                            for k in ["image_url", "video_url", "cache_control"] {
                                if !co.contains_key(k) {
                                    co.insert(k.into(), Value::Null);
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
            if changed {
                conn.execute(
                    "UPDATE history_v2 SET messages = ?1 WHERE history_v2_id = ?2",
                    params![v.to_string(), hid],
                )
                .map_err(|e| format!("补 content 键失败：{e}"))?;
                fixed_parts += 1;
            }
        }
        log(&format!("补 content 三键：{fixed_parts} 行"));

        // 2d) 给 `chat_message_task.content` 补 `user_message_id`。
        //
        // 原生 task.content 顶层有 `{task_id, user_message_id, messages}`；我们只写了
        // `task_id + messages`。取该助手消息的 `reply_to_message_id` 即本回合的用户消息。
        let mut fixed_task = 0usize;
        let tasks: Vec<(String, String, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT t.message_id, ifnull(t.content,''), ifnull(m.reply_to_message_id,'') \
                     FROM chat_message_task t JOIN chat_message m ON m.message_id = t.message_id \
                     WHERE ifnull(t.content,'') NOT LIKE '%user_message_id%'",
                )
                .map_err(|e| format!("查询 task 失败：{e}"))?;
            let mapped = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| format!("查询 task 失败：{e}"))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("读取 task 失败：{e}"))?
        };
        for (mid, content, user_mid) in tasks {
            let Ok(mut v) = serde_json::from_str::<Value>(&content) else { continue };
            if v.get("user_message_id").is_some() || user_mid.is_empty() {
                continue;
            }
            v["user_message_id"] = json!(user_mid);
            conn.execute(
                "UPDATE chat_message_task SET content = ?1 WHERE message_id = ?2",
                params![v.to_string(), mid],
            )
            .map_err(|e| format!("补 user_message_id 失败：{e}"))?;
            fixed_task += 1;
        }
        log(&format!("补 task.user_message_id：{fixed_task} 行"));

        // 2e) 用原生模板补齐 `user_message_context.model_info` 的缺失字段。
        //
        // 我们的导入行是「自定义 OpenAI 兼容 + 本机网关地址」，只有 12 个字段；
        // 原生是预置模型，有 29 个（prompt_set / application_config / context_window_sizes …）。
        // lite 把这个 JSON 解析成固定结构体，缺字段 ⇒ 整条会话加载失败。
        let tmpl_model_info: Option<Value> = {
            let sql = "SELECT user_message_context FROM chat_message \
                       WHERE message_type='general' \
                         AND user_message_context LIKE '%application_config%' LIMIT 1";
            let raw: Option<String> = conn.query_row(sql, [], |r| r.get::<_, String>(0)).ok();
            raw.and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v.get("model_info").cloned())
        };

        let mut fixed_mi = 0usize;
        if let Some(tmpl) = tmpl_model_info {
            // a) chat_message.user_message_context
            let rows: Vec<(String, String)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT message_id, user_message_context FROM chat_message                          WHERE ifnull(user_message_context,'') <> ''                            AND user_message_context NOT LIKE '%application_config%'",
                    )
                    .map_err(|e| format!("查询 umc 失败：{e}"))?;
                let mapped = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(|e| format!("查询 umc 失败：{e}"))?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("读取 umc 失败：{e}"))?
            };
            for (mid, umc) in rows {
                let Ok(mut v) = serde_json::from_str::<Value>(&umc) else { continue };
                let Some(mi) = v.get_mut("model_info") else { continue };
                fill_missing(mi, &tmpl);
                conn.execute(
                    "UPDATE chat_message SET user_message_context = ?1 WHERE message_id = ?2",
                    params![v.to_string(), mid],
                )
                .map_err(|e| format!("补 model_info 失败：{e}"))?;
                fixed_mi += 1;
            }

            // b) chat_turn.context.persist_user_message_context.model_info
            let turns: Vec<(String, String)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT turn_id, context FROM chat_turn                          WHERE ifnull(context,'') LIKE '%persist_user_message_context%'                            AND context NOT LIKE '%application_config%'",
                    )
                    .map_err(|e| format!("查询 turn context 失败：{e}"))?;
                let mapped = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(|e| format!("查询 turn context 失败：{e}"))?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("读取 turn context 失败：{e}"))?
            };
            for (tid, ctx) in turns {
                let Ok(mut v) = serde_json::from_str::<Value>(&ctx) else { continue };
                let mut changed = false;
                if let Some(mi) = v
                    .get_mut("persist_user_message_context")
                    .and_then(|p| p.get_mut("model_info"))
                {
                    fill_missing(mi, &tmpl);
                    changed = true;
                }
                if changed {
                    conn.execute(
                        "UPDATE chat_turn SET context = ?1 WHERE turn_id = ?2",
                        params![v.to_string(), tid],
                    )
                    .map_err(|e| format!("补 turn model_info 失败：{e}"))?;
                    fixed_mi += 1;
                }
            }
        }
        log(&format!("补 model_info 缺失字段：{fixed_mi} 行"));

        // 2f) 用原生模板补齐 `chat_message_task.content` 的结构（plan_item.confirm_info 等）。
        let mut fixed_task_struct = 0usize;
        let tmpl_task: Option<Value> = {
            let sql = "SELECT c.content FROM chat_message_task c \
                       JOIN chat_message m ON m.message_id = c.message_id \
                       WHERE c.content LIKE '%plan_item%' \
                       ORDER BY length(c.content) DESC LIMIT 1";
            let raw: Option<String> = conn.query_row(sql, [], |r| r.get::<_, String>(0)).ok();
            raw.and_then(|t| serde_json::from_str::<Value>(&t).ok())
        };
        if let Some(tmpl) = tmpl_task {
            let rows: Vec<(String, String)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT message_id, ifnull(content,'') FROM chat_message_task \
                         WHERE ifnull(content,'') LIKE '%plan_item%' \
                           AND content NOT LIKE '%already_emitted_run_event%'",
                    )
                    .map_err(|e| format!("查询 task.content 失败：{e}"))?;
                let mapped = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(|e| format!("查询 task.content 失败：{e}"))?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("读取 task.content 失败：{e}"))?
            };
            for (mid, content) in rows {
                let Ok(mut v) = serde_json::from_str::<Value>(&content) else { continue };
                fill_missing(&mut v, &tmpl);
                conn.execute(
                    "UPDATE chat_message_task SET content = ?1 WHERE message_id = ?2",
                    params![v.to_string(), mid],
                )
                .map_err(|e| format!("补 task 结构失败：{e}"))?;
                fixed_task_struct += 1;
            }
        }
        log(&format!("补 task.content 结构：{fixed_task_struct} 行"));

        // 2g) 用原生模板补齐 `chat_turn.context` 的结构（render_context / metadata 等）。
        let mut fixed_ctx_struct = 0usize;
        let tmpl_ctx: Option<Value> = {
            let sql = "SELECT context FROM chat_turn \
                       WHERE context LIKE '%persist_user_message_context%' \
                       ORDER BY length(context) DESC LIMIT 1";
            let raw: Option<String> = conn.query_row(sql, [], |r| r.get::<_, String>(0)).ok();
            raw.and_then(|t| serde_json::from_str::<Value>(&t).ok())
        };
        if let Some(tmpl) = tmpl_ctx {
            let rows: Vec<(String, String)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT turn_id, ifnull(context,'') FROM chat_turn \
                         WHERE ifnull(context,'') <> '' \
                           AND context NOT LIKE '%hash_code_browser_selections%'",
                    )
                    .map_err(|e| format!("查询 turn 失败：{e}"))?;
                let mapped = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(|e| format!("查询 turn 失败：{e}"))?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("读取 turn 失败：{e}"))?
            };
            for (tid, ctx) in rows {
                let Ok(mut v) = serde_json::from_str::<Value>(&ctx) else { continue };
                fill_missing(&mut v, &tmpl);
                conn.execute(
                    "UPDATE chat_turn SET context = ?1 WHERE turn_id = ?2",
                    params![v.to_string(), tid],
                )
                .map_err(|e| format!("补 turn 结构失败：{e}"))?;
                fixed_ctx_struct += 1;
            }
        }
        log(&format!("补 turn.context 结构：{fixed_ctx_struct} 行"));

        // 2h) 用「已知能打开的导入会话」做模板，按 content_source 分组强制补结构。
        //
        // 教训：上一版模板取的是「含 confirm_info 的第一条」，但那条的 messages[0]
        // 往往不是 plan_item，递归补不进去，等于白跑。这里改成：
        //   - 模板候选只从**能打开的会话**里选（排除 `{"mode"` 开头的、我们写的行）
        //   - 每个 content_source 取**路径最多**的那条当模板（最富的一条）
        let mut fixed_rich = 0usize;
        let groups: Vec<String> = {
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT content_source FROM history_v2 \
                     WHERE messages LIKE '{\"mode\"%' AND ifnull(content_source,'') <> ''",
                )
                .map_err(|e| format!("查询分组失败：{e}"))?;
            let mapped = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| format!("查询分组失败：{e}"))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("读取分组失败：{e}"))?
        };
        for cs in groups {
            // 选模板：同 content_source、不是我们写的行、JSON 最长（最富）
            let tmpl_sql = "SELECT messages FROM history_v2 \
                            WHERE content_source = ?1 \
                              AND messages NOT LIKE '{\"mode\"%' \
                            ORDER BY length(messages) DESC LIMIT 1";
            let tmpl: Option<Value> = conn
                .query_row(tmpl_sql, params![cs], |r| r.get::<_, String>(0))
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok());
            let Some(tmpl) = tmpl else { continue };

            let rows: Vec<(String, String)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT history_v2_id, messages FROM history_v2 \
                         WHERE content_source = ?1 AND messages LIKE '{\"mode\"%'",
                    )
                    .map_err(|e| format!("查询行失败：{e}"))?;
                let mapped = stmt
                    .query_map(params![cs], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(|e| format!("查询行失败：{e}"))?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("读取行失败：{e}"))?
            };
            for (hid, msgs) in rows {
                let Ok(mut v) = serde_json::from_str::<Value>(&msgs) else { continue };
                let before = v.to_string().len();
                fill_missing(&mut v, &tmpl);
                if v.to_string().len() != before {
                    conn.execute(
                        "UPDATE history_v2 SET messages = ?1 WHERE history_v2_id = ?2",
                        params![v.to_string(), hid],
                    )
                    .map_err(|e| format!("补富结构失败：{e}"))?;
                    fixed_rich += 1;
                }
            }
        }
        log(&format!("按 content_source 补富结构：{fixed_rich} 行"));

        // 2i) 诊断开关：把指定会话的 history_v2.messages 重写成「我们导入器的格式」。
        //
        // 用法：先克隆一条能打开的原生会话，再对它设置 TWIN_MUTATE_SID=该会话id 跑一次。
        // 如果克隆体因此打不开 ⇒ 问题就在 messages 的格式上；仍能打开 ⇒ 格式没问题，
        // 该去查 chat_message / chat_message_task / chat_turn 三张表。
        let mut mutated = 0usize;
        if let Ok(target) = std::env::var("TWIN_MUTATE_SID") {
            let target = target.trim().to_string();
            if !target.is_empty() {
                let rows: Vec<(String, String)> = {
                    let mut stmt = conn
                        .prepare("SELECT history_v2_id, ifnull(messages,'') FROM history_v2 WHERE session_id = ?1")
                        .map_err(|e| format!("查询待改行失败：{e}"))?;
                    let mapped = stmt
                        .query_map(params![target], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .map_err(|e| format!("查询待改行失败：{e}"))?;
                    mapped
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| format!("读取待改行失败：{e}"))?
                };
                for (hid, msgs) in rows {
                    let Ok(v) = serde_json::from_str::<Value>(&msgs) else { continue };
                    let mut rebuilt = Vec::new();
                    for m in v.get("raw_messages").and_then(Value::as_array).cloned().unwrap_or_default() {
                        let role = m.get("role").and_then(Value::as_str).unwrap_or("assistant");
                        let text = m
                            .get("content")
                            .and_then(Value::as_array)
                            .and_then(|a| a.first())
                            .and_then(|c| c.get("text"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let mut one = serde_json::json!({
                            "role": role,
                            "content": [{
                                "type": "text",
                                "text": text,
                                "image_url": Value::Null,
                                "video_url": Value::Null,
                                "cache_control": Value::Null
                            }],
                            "name": m.get("name").cloned().unwrap_or(Value::Null),
                            "tool_call_id": m.get("tool_call_id").cloned().unwrap_or(Value::Null),
                            "tool_calls": m.get("tool_calls").cloned().unwrap_or(Value::Null),
                            "extra_info": Value::Null
                        });
                        if role == "user" {
                            // 保持我们导入器的写法：用户的 content 只有 type/text
                            one["content"] = serde_json::json!([{ "type": "text", "text": text }]);
                        }
                        rebuilt.push(one);
                    }
                    let mut out = serde_json::json!({
                        "mode": "FunctionCall",
                        "raw_messages": rebuilt
                    });
                    if let Some(arr) = out["raw_messages"].as_array() {
                        if arr.iter().any(|x| x.get("role").and_then(Value::as_str) == Some("user")) {
                            out["important_user_message_prompt_section"] = serde_json::json!({
                                "original_user_input": "",
                                "must_keep_rules": Value::Null,
                                "response_rules": Value::Null,
                                "parent_agent_instruction": Value::Null
                            });
                        }
                    }
                    conn.execute(
                        "UPDATE history_v2 SET messages = ?1 WHERE history_v2_id = ?2",
                        params![out.to_string(), hid],
                    )
                    .map_err(|e| format!("改写 messages 失败：{e}"))?;
                    mutated += 1;
                }
                log(&format!("诊断：已把 {target} 的 {mutated} 行 messages 改写为导入器格式"));
            }
        }

        // 2j) 清掉 `chat_turn.context.context_usage`（会话「打不开」的真正元凶）。
        //
        // 新版 lite 引擎按固定结构反序列化 turn.context；旧版 SOLO 时代写进去的
        // `context_usage`（`{"contexts":[]}`）多出来就会让整个 `chat.getMessages` 返回
        // 995001「failed to load messages」。2026-10-29 用克隆二分验证：只删这一个键，
        // 原本打不开的会话立刻恢复。这条修复与导入无关，是升级后的兼容性清理。
        let mut fixed_ctxu = 0usize;
        if let Ok(k) = conn.execute(
            "UPDATE chat_turn SET context=json_remove(context,'$.context_usage') \
             WHERE json_valid(context) AND json_extract(context,'$.context_usage') IS NOT NULL",
            [],
        ) {
            fixed_ctxu = k;
            if k > 0 {
                log(&format!("清理旧版遗留 context_usage：{k} 条轮次"));
            }
        }

        conn.close().map_err(|(_, e)| format!("关闭明文副本失败：{e}"))?;
        (
            fixed_hist,
            fixed_srv,
            fixed_ps
                + fixed_parts
                + fixed_task
                + fixed_mi
                + fixed_task_struct
                + fixed_ctx_struct
                + fixed_rich
                + fixed_ctxu,
            sessions,
        )
    };

    if fixed_hist == 0 && fixed_others == 0 {
        let _ = std::fs::remove_dir_all(&work);
        log("没有需要补的历史行，库未改动");
        if was_running {
            let _ = launch(client_key);
        }
        return Ok(json!({
            "checked": true,
            "fixed_rows": 0,
            "fixed_server_rows": 0,
            "fixed_others": 0,
            "sessions": [],
            "relaunched": was_running,
            "note": "所有历史行都已有 token_usage 与 prompt_section，无需修复",
        }));
    }

    // 4) 增量加密回写 → 备份 → 原子替换（与其它写路径同一出口）
    let new_db = work.join("live-new.db");
    log("增量加密回写（只重写变动页）…");
    let stats = write_db_incremental_with(
        &enc_key_hex,
        &live,
        Some(&orig_plain),
        &plain,
        &new_db,
        Some(&|m| log(&format!("   {m}"))),
    )?;
    log(&format!(
        "回写完成：全库 {} 页，仅重写 {} 页（{:.2} MB）",
        stats.pages,
        stats.changed_pages,
        stats.changed_bytes as f64 / 1_048_576.0
    ));

    let bdir = crate::modules::trae_export::import_backup_dir();
    let backup = bdir.join(crate::modules::trae_backup::entry_name(
        client_key,
        "heal",
        &crate::modules::trae_backup::new_stamp(),
    ));
    let backup_mode = {
        let out = match crate::modules::trae_backup::snapshot_before_write(
            &live,
            &new_db,
            &backup,
            client_key,
            "heal",
            "补 token 用量前的整库备份",
        ) {
            Ok(out) => out,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&work);
                return Err(format!("备份原库失败，已中止写入：{e}"));
            }
        };
        log(&format!("   {}", crate::modules::trae_backup::describe(&out)));
        out.get("mode").and_then(Value::as_str).unwrap_or("?").to_string()
    };
    {
        let (n, freed) = crate::modules::trae_export::prune_with_policy(&bdir);
        if n > 0 {
            log(&format!(
                "已清理 {n} 个旧备份，回收 {:.1} MB（按设置里的整库备份保留策略）",
                freed as f64 / 1_048_576.0
            ));
        }
    }

    if let Err(e) = crate::modules::trae_backup::swap_in_place(&new_db, &live) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!("替换实时库失败（原库未被改动）：{e}"));
    }
    let _ = std::fs::remove_file(format!("{}-shm", live.to_string_lossy()));
    let _ = std::fs::remove_dir_all(&work);

    // 5) 刷新解密快照
    let _ = std::fs::remove_file(decrypted_db_path(client_key));
    let _ = std::fs::remove_file(crate::modules::trae_export::snapshot_meta_path(client_key));

    // 6) 重启客户端
    let mut relaunched = false;
    if was_running {
        match launch(client_key) {
            Ok(_) => relaunched = true,
            Err(e) => log(&format!("重启客户端失败（请手动启动）：{e}")),
        }
    }

    match backup_mode.as_str() {
        "skipped" => log(&format!(
            "已补 {fixed_hist} 行 token_usage（未备份：设置里已关闭「写库前整库备份」）"
        )),
        _ => log(&format!(
            "已补 {fixed_hist} 行 token_usage（备份在 {}）",
            backup.display()
        )),
    }
    Ok(json!({
        "checked": true,
        "fixed_rows": fixed_hist,
        "fixed_server_rows": fixed_srv,
        "fixed_others": fixed_others,
        "sessions": sessions,
        "backup": if backup_mode == "skipped" { Value::Null } else { json!(backup.to_string_lossy()) },
        "backup_mode": backup_mode,
        "relaunched": relaunched,
        "note": "已补 token_usage 与 prompt_section；客户端里那几条会话应当能打开了",
    }))
}

/// 维护通道：对实时库执行一批 SQL（解密 → 执行 → 增量加密回写）。
///
/// 与 `heal_zero_token_usage` 走同一出口：结束客户端 → 解密合并 WAL → 执行 SQL →
/// 备份 → 增量回写 → 原子替换 → 重启客户端。用于归属修正、批量清理等一次性运维，
/// 避免为了改一行数据再发一版 GUI。
pub fn apply_sql(
    client_key: &str,
    statements: &[String],
    on_log: Option<&dyn Fn(&str)>,
) -> Result<Value, String> {
    let log = |m: &str| {
        if let Some(f) = on_log {
            f(m);
        }
    };
    if statements.is_empty() {
        return Err("没有要执行的 SQL".into());
    }
    let Some(client) = get_client(client_key) else {
        return Err(format!("未知客户端: {client_key}"));
    };
    let live = database_path(client);
    let enc_key_hex = resolve_live_key_for_heal(client_key, &live)?;

    log("结束客户端进程…");
    let was_running = match stop_for_maintenance(client, 20_000) {
        Ok(MaintenanceStop::Stopped(n)) => {
            if n > 0 {
                log(&format!("已结束 {n} 个进程"));
            }
            true
        }
        Ok(MaintenanceStop::NotRunning) => false,
        Ok(MaintenanceStop::NoOwnProgram) => false,
        Err(e) => return Err(e),
    };

    let work = crate::modules::trae_export::work_dir("sql_tmp")
        .join(format!("{client_key}-{}", chrono::Local::now().timestamp()));
    std::fs::create_dir_all(&work).map_err(|e| format!("创建工作目录失败：{e}"))?;
    let orig_plain = work.join("live-orig.db");
    log("解密实时库…");
    let rep = decrypt_database(&live, &enc_key_hex, &orig_plain, None)?;
    patch_reserved_field(&orig_plain)?;
    let plain = work.join("live-plain.db");
    std::fs::copy(&orig_plain, &plain).map_err(|e| format!("复制明文副本失败：{e}"))?;
    patch_reserved_field(&plain)?;
    merge_live_wal_into(&plain, &live, &enc_key_hex, &|m| log(m))?;

    let mut affected = Vec::new();
    {
        let conn = Connection::open(&plain).map_err(|e| format!("打开明文副本失败：{e}"))?;
        for (i, sql) in statements.iter().enumerate() {
            match conn.execute(sql, []) {
                Ok(n) => {
                    log(&format!("[{}/{}] 影响 {n} 行：{}", i + 1, statements.len(), sql));
                    affected.push(json!({"sql": sql, "rows": n}));
                }
                Err(e) => {
                    conn.close().ok();
                    let _ = std::fs::remove_dir_all(&work);
                    if was_running {
                        let _ = launch(client_key);
                    }
                    return Err(format!("执行失败（第 {} 条）：{e}", i + 1));
                }
            }
        }
        conn.close().map_err(|(_, e)| format!("关闭明文副本失败：{e}"))?;
    }

    let new_db = work.join("live-new.db");
    log("增量加密回写…");
    let stats = write_db_incremental_with(
        &enc_key_hex,
        &live,
        Some(&orig_plain),
        &plain,
        &new_db,
        None,
    )?;
    log(&format!(
        "回写完成：全库 {} 页，重写 {} 页（{:.2} MB）",
        stats.pages,
        stats.changed_pages,
        stats.changed_bytes as f64 / 1_048_576.0
    ));

    let bdir = crate::modules::trae_export::import_backup_dir();
    let backup = bdir.join(crate::modules::trae_backup::entry_name(
        client_key,
        "sql",
        &crate::modules::trae_backup::new_stamp(),
    ));
    crate::modules::trae_backup::snapshot_before_write(
        &live,
        &new_db,
        &backup,
        client_key,
        "sql",
        "执行维护 SQL 前的整库备份",
    )?;
    if let Err(e) = crate::modules::trae_backup::swap_in_place(&new_db, &live) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!("替换实时库失败（原库未被改动）：{e}"));
    }
    let _ = std::fs::remove_file(format!("{}-shm", live.to_string_lossy()));
    let _ = std::fs::remove_dir_all(&work);
    let _ = std::fs::remove_file(decrypted_db_path(client_key));
    let _ = std::fs::remove_file(crate::modules::trae_export::snapshot_meta_path(client_key));

    let mut relaunched = false;
    if was_running {
        match launch(client_key) {
            Ok(_) => relaunched = true,
            Err(e) => log(&format!("重启客户端失败（请手动启动）：{e}")),
        }
    }
    Ok(json!({
        "pages": rep.pages,
        "affected": affected,
        "backup": backup.to_string_lossy(),
        "relaunched": relaunched,
    }))
}

/// 诊断用：把某个**能打开的原生会话**整份复制成一个新会话（只换 session_id 与标题）。
///
/// 目的：验证「行内容」是不是加载失败的根因。
/// - 复制体如果能打开 ⇒ 说明表结构与行内容本身没问题，坏的是我们写入的内容；
///   之后可以逐步把复制体的行替换成我们写的行，替换到哪一步坏就是哪一步的问题。
/// - 复制体也打不开 ⇒ 说明问题在 session 级标识（与行内容无关）。
///
/// ⚠️ 只复制**带 session_id 的表**；`chat_message_general` / `chat_message_task` 按
/// `message_id` 关联，复制体与被复制体共用（本就按 message_id 唯一）。
/// FTS 表跳过：它们是索引，重复插入易失败，且不参与加载。
pub fn clone_session_diag(
    client_key: &str,
    src_sid: &str,
    title: &str,
    on_log: Option<&dyn Fn(&str)>,
) -> Result<Value, String> {
    let log = |m: &str| {
        if let Some(f) = on_log {
            f(m);
        }
    };
    let Some(client) = get_client(client_key) else {
        return Err(format!("未知客户端: {client_key}"));
    };
    let live = database_path(client);
    let enc_key_hex = resolve_live_key_for_heal(client_key, &live)?;

    log("结束客户端进程（文件替换前提）…");
    let was_running = match stop_for_maintenance(client, 20_000) {
        Ok(MaintenanceStop::NotRunning) => false,
        Ok(MaintenanceStop::NoOwnProgram) => false,
        Ok(MaintenanceStop::Stopped(n)) => {
            if n > 0 {
                log(&format!("已结束 {n} 个进程"));
            }
            true
        }
        Err(e) => return Err(e),
    };

    let work = crate::modules::trae_export::work_dir("clone_diag")
        .join(format!("{client_key}-{}", chrono::Local::now().timestamp()));
    std::fs::create_dir_all(&work).map_err(|e| format!("创建工作目录失败：{e}"))?;
    let orig_plain = work.join("live-orig.db");
    let rep = decrypt_database(&live, &enc_key_hex, &orig_plain, None)?;
    patch_reserved_field(&orig_plain)?;
    let plain = work.join("live-plain.db");
    std::fs::copy(&orig_plain, &plain).map_err(|e| format!("复制明文副本失败：{e}"))?;
    patch_reserved_field(&plain)?;
    merge_live_wal_into(&plain, &live, &enc_key_hex, &|m| log(m))?;
    log(&format!("实时库 {} 页", rep.pages));

    // 新 session_id：与客户端一致的 24 位 hex（前 8 位是秒级时间戳）
    let now_s = chrono::Utc::now().timestamp() as u64;
    let rnd: u128 = (chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) as u128)
        ^ (std::process::id() as u128) << 32;
    let new_sid = format!("{:08x}{:016x}", now_s & 0xffff_ffff, (rnd as u64));

    let (copied, tables) = {
        let conn = Connection::open(&plain).map_err(|e| format!("打开明文副本失败：{e}"))?;
        let exists: i64 = conn
            .query_row(
                "SELECT count(*) FROM chat_session WHERE session_id = ?1",
                params![src_sid],
                |r| r.get(0),
            )
            .map_err(|e| format!("查询源会话失败：{e}"))?;
        if exists == 0 {
            let _ = std::fs::remove_dir_all(&work);
            return Err("源会话不存在".into());
        }

        let tbls: Vec<String> = {
            let mut stmt = conn
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type='table' \
                     AND name NOT LIKE 'fts_%' AND name NOT LIKE 'sqlite_%'",
                )
                .map_err(|e| format!("列表失败：{e}"))?;
            let mapped = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| format!("列表失败：{e}"))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("读列表失败：{e}"))?
        };

        // 1) 先把源会话的各类 id 收集起来，生成新 id 映射。
        //
        // ⚠️ 这些列都有 UNIQUE 约束（实测直接复制会撞 `UNIQUE constraint failed:
        //    chat_message.message_id` 等），所以「复制会话」必须换 id 并改写所有引用 ——
        //    Trae 自己的 fork 也是这么做的。
        let id_tables: [(&str, &str); 5] = [
            ("chat_message", "message_id"),
            ("task", "task_id"),
            ("chat_turn", "turn_id"),
            ("history_v2", "history_v2_id"),
            ("agent_run", "agent_run_id"),
        ];
        let mut idmap: Vec<(String, String)> = Vec::new();
        let mut seq: u64 = 0;
        for (t, c) in id_tables {
            let sql = format!("SELECT {c} FROM \"{t}\" WHERE session_id = ?1");
            let olds: Vec<String> = {
                let mut stmt = conn.prepare(&sql).map_err(|e| format!("查询 {t}.{c} 失败：{e}"))?;
                let mapped = stmt
                    .query_map(params![src_sid], |r| r.get::<_, String>(0))
                    .map_err(|e| format!("查询 {t}.{c} 失败：{e}"))?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("读取 {t}.{c} 失败：{e}"))?
            };
            for old in olds {
                seq += 1;
                let neu = if c == "agent_run_id" {
                    // UUID 形态：8-4-4-4-12
                    let h = format!("{:032x}", (now_s as u128) << 64 | (seq as u128) * 0x9e3779b97f4a7c15);
                    format!("{}-{}-4{}-8{}-{}", &h[0..8], &h[8..12], &h[13..16], &h[17..20], &h[20..32])
                } else {
                    format!("{:08x}{:016x}", (now_s & 0xffff_ffff) as u32, seq.wrapping_mul(0x9e3779b97f4a7c15))
                };
                idmap.push((old, neu));
            }
        }
        // 2) server_history_info.history_id 与 history_v2_id 同一映射
        let shi: Vec<String> = {
            match conn.prepare("SELECT history_id FROM server_history_info WHERE session_id = ?1") {
                Ok(mut stmt) => {
                    let mapped = stmt.query_map(params![src_sid], |r| r.get::<_, String>(0));
                    match mapped {
                        Ok(it) => it.filter_map(|x| x.ok()).collect(),
                        Err(_) => Vec::new(),
                    }
                }
                Err(_) => Vec::new(),
            }
        };
        for old in shi {
            if let Some((_, neu)) = idmap.iter().find(|(o, _)| *o == old) {
                // 已映射（与 history_v2_id 同名时跳过）
                let _ = neu;
            }
        }

        let remap = |val: &str| -> String {
            let mut out = val.to_string();
            for (old, neu) in &idmap {
                if out == *old {
                    return neu.clone();
                }
                if out.contains(old.as_str()) {
                    out = out.replace(old.as_str(), neu);
                }
            }
            out
        };

        let mut copied = 0usize;
        let mut done: Vec<String> = Vec::new();

        // 3) 按 session_id 复制（自增 id 交给 SQLite，文本列做 id 重映射）
        for t in &tbls {
            let cols: Vec<String> = {
                let mut stmt = conn
                    .prepare(&format!("PRAGMA table_info(\"{t}\")"))
                    .map_err(|e| format!("pragma 失败：{e}"))?;
                let mapped = stmt
                    .query_map([], |r| r.get::<_, String>(1))
                    .map_err(|e| format!("pragma 失败：{e}"))?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("读列失败：{e}"))?
            };
            if !cols.iter().any(|c| c == "session_id") {
                continue;
            }
            let cols: Vec<String> = cols.into_iter().filter(|c| c != "id").collect();
            let select_list: Vec<String> = cols
                .iter()
                .map(|c| {
                    if c == "session_id" {
                        "'__NEWSID__'".to_string()
                    } else if c == "session_title" {
                        // 标题在 SELECT 里直接给字面量：原先用 UPDATE 改，实测会被静默丢掉，
                        // 结果克隆体和源会话同名，用户根本分不清点哪个。
                        format!("'{}'", title.replace('\'', "''"))
                    } else {
                        format!("\"{c}\"")
                    }
                })
                .collect();
            let sql = format!(
                "SELECT {} FROM \"{t}\" WHERE session_id = ?1",
                select_list.join(",")
            );
            let rows: Vec<Vec<rusqlite::types::Value>> = {
                let mut stmt = conn.prepare(&sql).map_err(|e| format!("查询 {t} 失败：{e}"))?;
                let ncol = cols.len();
                let mapped = stmt
                    .query_map(params![src_sid], |r| {
                        let mut v = Vec::with_capacity(ncol);
                        for i in 0..ncol {
                            v.push(r.get::<_, rusqlite::types::Value>(i)?);
                        }
                        Ok(v)
                    })
                    .map_err(|e| format!("查询 {t} 失败：{e}"))?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("读取 {t} 失败：{e}"))?
            };
            let ins_cols: Vec<String> = cols.iter().map(|c| format!("\"{c}\"")).collect();
            let ph: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
            let ins_sql = format!(
                "INSERT INTO \"{t}\" ({}) VALUES ({})",
                ins_cols.join(","),
                ph.join(",")
            );
            for mut row in rows {
                for (i, c) in cols.iter().enumerate() {
                    match &row[i] {
                        rusqlite::types::Value::Text(sv) => {
                            let newv = if c == "session_id" {
                                new_sid.clone()
                            } else {
                                remap(sv)
                            };
                            row[i] = rusqlite::types::Value::Text(newv);
                        }
                        _ => {}
                    }
                }
                match conn.execute(&ins_sql, rusqlite::params_from_iter(row.iter())) {
                    Ok(_) => copied += 1,
                    Err(e) => log(&format!("插入 {t} 失败：{e}")),
                }
            }
            if copied > 0 {
                done.push(t.clone());
            }
        }

        // 4) 复制按 message_id 关联的两张子表（它们没有 session_id）
        for t in ["chat_message_general", "chat_message_task"] {
            let sql = format!(
                "SELECT message_id FROM \"{t}\" WHERE message_id IN \
                 (SELECT message_id FROM chat_message WHERE session_id = ?1)"
            );
            let mids: Vec<String> = match conn.prepare(&sql) {
                Ok(mut stmt) => {
                    let mapped = stmt.query_map(params![src_sid], |r| r.get::<_, String>(0));
                    match mapped {
                        Ok(it) => it.filter_map(|x| x.ok()).collect(),
                        Err(_) => Vec::new(),
                    }
                }
                Err(_) => Vec::new(),
            };
            for old_mid in mids {
                let Some(new_mid) = idmap.iter().find(|(o, _)| *o == old_mid).map(|(_, n)| n.clone())
                else {
                    continue;
                };
                let cols: Vec<String> = {
                    let mut stmt = conn
                        .prepare(&format!("PRAGMA table_info(\"{t}\")"))
                        .map_err(|e| format!("pragma 失败：{e}"))?;
                    let mapped = stmt
                        .query_map([], |r| r.get::<_, String>(1))
                        .map_err(|e| format!("pragma 失败：{e}"))?;
                    mapped
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| format!("读列失败：{e}"))?
                };
                let cols: Vec<String> = cols.into_iter().filter(|c| c != "id").collect();
                let sel: Vec<String> = cols
                    .iter()
                    .map(|c| if c == "message_id" { "'__MID__'".to_string() } else { format!("\"{c}\"") })
                    .collect();
                let sel_sql = format!("SELECT {} FROM \"{t}\" WHERE message_id = ?1", sel.join(","));
                let ncol = cols.len();
                let rows: Vec<Vec<rusqlite::types::Value>> = match conn.prepare(&sel_sql) {
                    Ok(mut stmt) => {
                        let mapped = stmt.query_map(params![old_mid], |r| {
                            let mut v = Vec::with_capacity(ncol);
                            for i in 0..ncol {
                                v.push(r.get::<_, rusqlite::types::Value>(i)?);
                            }
                            Ok(v)
                        });
                        match mapped {
                            Ok(it) => it.filter_map(|x| x.ok()).collect(),
                            Err(_) => Vec::new(),
                        }
                    }
                    Err(_) => Vec::new(),
                };
                let ins_cols: Vec<String> = cols.iter().map(|c| format!("\"{c}\"")).collect();
                let ph: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
                let ins_sql = format!(
                    "INSERT INTO \"{t}\" ({}) VALUES ({})",
                    ins_cols.join(","),
                    ph.join(",")
                );
                for mut row in rows {
                    for (i, c) in cols.iter().enumerate() {
                        if let rusqlite::types::Value::Text(sv) = &row[i] {
                            let newv = if c == "message_id" {
                                new_mid.clone()
                            } else {
                                remap(sv)
                            };
                            row[i] = rusqlite::types::Value::Text(newv);
                        }
                    }
                    if conn
                        .execute(&ins_sql, rusqlite::params_from_iter(row.iter()))
                        .is_ok()
                    {
                        copied += 1;
                    }
                }
            }
        }
        conn.close().map_err(|(_, e)| format!("关闭失败：{e}"))?;
        (copied, done)
    };

    if copied == 0 {
        let _ = std::fs::remove_dir_all(&work);
        return Err("没有复制到任何行".into());
    }

    let new_db = work.join("live-new.db");
    let stats = write_db_incremental_with(
        &enc_key_hex,
        &live,
        Some(&orig_plain),
        &plain,
        &new_db,
        None,
    )?;
    log(&format!(
        "回写：全库 {} 页，重写 {} 页",
        stats.pages, stats.changed_pages
    ));
    crate::modules::trae_backup::swap_in_place(&new_db, &live)
        .map_err(|e| format!("替换实时库失败：{e}"))?;
    let _ = std::fs::remove_file(format!("{}-shm", live.to_string_lossy()));
    let _ = std::fs::remove_dir_all(&work);
    let _ = std::fs::remove_file(decrypted_db_path(client_key));
    let _ = std::fs::remove_file(crate::modules::trae_export::snapshot_meta_path(client_key));

    if was_running {
        let _ = launch(client_key);
    }
    Ok(json!({
        "new_session_id": new_sid,
        "title": title,
        "rows_copied": copied,
        "tables": tables,
    }))
}

/// 把实时库解密成一份**只读分析快照**（不写线上库、不结束客户端）。
///
/// 用途：排查「会话打不开」这类问题时，需要看客户端真实库的最新内容（含 WAL），
/// 而 GUI 的列表页不一定触发解密。产物写到 `<store>/trae/decrypted/<client>.db`。
pub fn write_analysis_snapshot(client_key: &str) -> Result<Value, String> {
    let Some(client) = get_client(client_key) else {
        return Err(format!("未知客户端: {client_key}"));
    };
    let live = database_path(client);
    if !live.exists() {
        return Err(format!("实时库不存在：{}", live.display()));
    }
    let enc_key_hex = resolve_live_key_for_heal(client_key, &live)?;

    let out = decrypted_db_path(client_key);
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("建目录失败：{e}"))?;
    }
    let rep = decrypt_database(&live, &enc_key_hex, &out, None)?;
    patch_reserved_field(&out)?;
    // 合并 WAL：否则看不到客户端刚写入、还没 checkpoint 的会话
    let wal = PathBuf::from(format!("{}-wal", live.to_string_lossy()));
    let merged = crate::modules::trae_delete::merge_wal_into_plain(&out, &wal, &enc_key_hex)
        .map_err(|e| format!("合并 WAL 失败：{e}"))?;
    if merged > 0 {
        patch_reserved_field(&out)?;
    }
    Ok(json!({
        "path": out.to_string_lossy(),
        "pages": rep.pages,
        "wal_frames_merged": merged,
    }))
}

/// 自愈链路用的密钥解析：存盘密钥优先（首页 HMAC 校验），过期则从进程内存重扫。
fn resolve_live_key_for_heal(client_key: &str, live: &Path) -> Result<String, String> {
    if let Some(k) = load_saved_key(client_key) {
        if k.trim().len() == 64 {
            if let Ok(page1) = read_first_page(live) {
                if verify_page1_hmac(&hex_to_bytes(&k), &page1) {
                    return Ok(k);
                }
            }
        }
    }
    let Some(client) = get_client(client_key) else {
        return Err("未知客户端".into());
    };
    if is_running_own(client) {
        let scan = scan_for_key(client_key, live, None).map_err(|e| format!("重新扫描密钥失败：{e}"))?;
        if let Some(k) = scan.key {
            let _ = save_key(client_key, &k);
            return Ok(k);
        }
    }
    Err("实时库密钥不匹配且无法自动恢复：请先启动该客户端并登录对应账号后重试。".into())
}

/// 读文件首页（4096 字节）。
fn read_first_page(path: &Path) -> Result<[u8; PAGE_SZ], String> {
    use std::io::Read;
    let mut buf = [0u8; PAGE_SZ];
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    f.read_exact(&mut buf).map_err(|e| e.to_string())?;
    Ok(buf)
}

/// 执行导入：源账号（已解密）→ 目标账号本地库。
/// `dst_uid` 为目标账号 uid（归属改写依据）；源目标同一客户端时为同库复制（新 id）。
pub fn import_sessions(
    src_client_key: &str,
    dst_client_key: &str,
    dst_uid: Option<&str>,
    session_ids: &[String],
    on_log: Option<&dyn Fn(&str)>,
) -> Result<Value, String> {
    import_sessions_from(
        src_client_key,
        dst_client_key,
        dst_uid,
        session_ids,
        on_log,
        false,
        None,
    )
}

/// 会话包导入的源：一个**解压出来的明文 SQLite**（不是本机某个客户端的解密快照）。
///
/// 与「本机客户端」的差别有三处，都体现在 [`import_sessions_from`] 里：
/// 1. 源库路径由调用方给（包里那份），不走 `decrypted_db_path(client_key)`；
/// 2. **不剔除「已属于目标账号」的会话** —— 跨机迁移时同一个账号在两台机器上
///    uid 相同，如果沿用同库复制的剔除逻辑，结果会是一条都导不进去；
/// 3. 仍然**生成新 session_id**（目标机可能已有同 id，用户已确认「新建一份副本」）。
pub struct PackSrc<'a> {
    /// 包里 `pack.db` 的路径（已解压、明文）。
    pub db: &'a Path,
}

/// [`import_sessions`] 的可控版本：`already_stopped` = **调用方已经结束了客户端**，
/// 并且**由调用方负责重新拉起**。
///
/// 为什么需要它：切号流程（`trae_switch::switch_to`）在写登录态之前本来就要结束客户端，
/// 那正是写会话库的最佳时机 —— 进程已退、库空闲。如果这时还让 `import_sessions`
/// 自己再 `stop` 一遍、写完再 `launch` 一遍，用户就会看到「切个号重启两次客户端」
/// （而且第二次拉起用的还是旧登录态，直接把刚写好的登录态盖掉）。
///
/// 所以切号里走 `already_stopped = true`：本函数只负责**写库**，不碰进程。
pub fn import_sessions_ex(
    src_client_key: &str,
    dst_client_key: &str,
    dst_uid: Option<&str>,
    session_ids: &[String],
    on_log: Option<&dyn Fn(&str)>,
    already_stopped: bool,
) -> Result<Value, String> {
    import_sessions_from(
        src_client_key,
        dst_client_key,
        dst_uid,
        session_ids,
        on_log,
        already_stopped,
        None,
    )
}

/// 多目标批量导入（同客户端、同库）：把会话补齐到**多个**目标账号，
/// 全部目标共享**一次**写库周期 —— 一次整库解密 / 一次 WAL 合并 / 一次复制 /
/// 一次增量回写 / 一次整库备份 / 一次替换。
///
/// ## 为什么要有这个函数
///
/// Trae 同一客户端的**所有账号共用同一个 `database.db`**（会话按 project/user_id
/// 归属）。早前一键互通按目标账号循环调 [`import_sessions_ex`]，每个目标账号都把
/// 同一个库完整重做一遍「解密 8 万页（300 MB 级）→ 增量回写 → 整库备份 → 替换」——
/// N 个账号就是 N 次全库重活，互通速度随账号数线性膨胀，而这些重活只跟库有关、
/// 与目标是几个账号无关。
///
/// 合并后只做一次；任一组的复制失败即整体中止（此时**尚未回写**，原库未动，无半成品）。
///
/// `targets`：`[(目标 uid, 源会话 id 列表)]`，至少 1 组；`already_stopped` 语义与
/// [`import_sessions_ex`] 相同。返回值含逐目标明细（`targets[]`：count / requested /
/// linked），供一键互通的进度与结果展示。
pub fn import_sessions_multi_targets(
    src_client_key: &str,
    dst_client_key: &str,
    targets: &[(String, Vec<String>)],
    on_log: Option<&dyn Fn(&str)>,
    already_stopped: bool,
) -> Result<Value, String> {
    let Some(dst_client) = get_client(dst_client_key) else {
        return Err(format!("未知目标客户端: {dst_client_key}"));
    };
    let log = |m: &str| {
        if let Some(cb) = on_log {
            cb(m);
        }
    };
    if let Some(c) = list_installed_clients().iter().find(|c| c.key == dst_client_key) {
        if !c.runnable {
            let host = c
                .merged_into
                .and_then(get_client)
                .map(|x| x.label)
                .unwrap_or("承载它的客户端");
            return Err(format!(
                "「{}」已并入「{host}」：本机没有它自己的程序，写进去的会话它永远不会读。\n\
                 请改选「{host}」作为目标 —— 两边用的是同一批账号，导入过去一样用。",
                c.label
            ));
        }
    }
    if targets.is_empty() {
        return Err("没有要导入的目标账号".into());
    }

    // 0) 源库必须是可读的明文
    let src_db = decrypted_db_path(src_client_key);
    if !src_db.is_file() {
        return Err(format!(
            "未找到源账号解密库：{}\n请先在「Trae 记录」页对源账号运行「扫描密钥并解密」。",
            src_db.display()
        ));
    }
    let src_conn = open_decrypted(src_client_key)?;
    // 源会话的归属账号（同库场景直接查本机会话库）
    let src_owner_of = |sid: &str| -> Option<String> { session_owner_uid(src_client_key, sid) };

    // 0b) 逐目标剔除「已属于该目标账号」的会话（与单目标路径同口径）
    let mut per_target: Vec<(String, Vec<String>)> = Vec::new();
    for (uid, sids) in targets {
        let mut kept: Vec<String> = Vec::new();
        for sid in sids {
            match src_owner_of(sid) {
                Some(o) if &o == uid => {
                    log(&format!(
                        "会话 {sid} 已属于目标账号（uid …{}），跳过（无需复制）",
                        uid_suffix(uid)
                    ));
                }
                _ => kept.push(sid.clone()),
            }
        }
        if !kept.is_empty() {
            per_target.push((uid.clone(), kept));
        }
    }
    if per_target.is_empty() {
        return Err("所有所选会话均已属于各自的目标账号，无需导入".into());
    }

    // 1) 目标库与密钥（与单目标路径同口径：20 秒停机超时 + 3 秒收尾等待）
    let dst_db = database_path(&dst_client);
    if !dst_db.is_file() {
        return Err(format!("目标账号 {} 在本机没有会话库，请先用它登录一次 Trae", dst_client.label));
    }
    if already_stopped {
        log("客户端已由调用方结束（切号流程），本次只写库、不碰进程");
    } else {
        match stop_for_maintenance(&dst_client, 20_000) {
            Ok(MaintenanceStop::NotRunning) => {}
            Ok(MaintenanceStop::NoOwnProgram) => log(&format!(
                "{} 已并入其他客户端、本机没有它自己的程序：不结束任何进程。",
                dst_client.label
            )),
            Ok(MaintenanceStop::Stopped(n)) => {
                log(&format!("目标客户端 {} 正在运行，已结束 {n} 个进程，等待退出…", dst_client.label));
            }
            Err(_) => return Err("目标客户端未能退出，无法写入数据库".into()),
        }
        {
            use std::time::{Duration, Instant};
            let deadline = Instant::now() + Duration::from_millis(3000);
            while Instant::now() < deadline && crate::modules::trae_switch::is_running_own(&dst_client) {
                std::thread::sleep(Duration::from_millis(150));
            }
            if crate::modules::trae_switch::is_running_own(&dst_client) {
                log("警告：目标客户端仍有进程在收尾，重启后可能出现两个窗口（不影响写入结果）");
            }
        }
    }
    let enc_key_hex = match load_saved_key(dst_client_key) {
        Some(k) => k,
        None => {
            log("目标账号没有存盘密钥，需要从进程内存扫描（请确保该账号客户端已启动并登录）…");
            let scan = scan_for_key(dst_client_key, &dst_db, None)
                .map_err(|e| format!("扫描目标密钥失败：{e}"))?;
            let k = scan.key.ok_or("未在目标客户端进程中找到有效密钥")?;
            save_key(dst_client_key, &k)?;
            log("已扫描到目标密钥并保存");
            k
        }
    };
    {
        let mut page1 = [0u8; PAGE_SZ];
        use std::io::Read;
        std::fs::File::open(&dst_db)
            .map_err(|e| format!("打开目标库失败: {e}"))?
            .read_exact(&mut page1)
            .map_err(|e| format!("读目标库首页失败: {e}"))?;
        let key = crate::modules::trae_decrypt::hex_to_bytes(&enc_key_hex);
        if !verify_page1_hmac(&key, &page1) {
            return Err("目标库密钥不匹配（密钥过期或目标账号已重新登录），请重新扫描密钥".into());
        }
    }

    // 2) 目标库 → 明文副本（一次），补 reserved 字段 + 合并 WAL
    let work = crate::modules::trae_export::work_dir("import_tmp")
        .join(format!("{dst_client_key}-multi-{}.db", chrono::Local::now().timestamp()));
    std::fs::create_dir_all(work.parent().unwrap_or(Path::new(".")))
        .map_err(|e| format!("创建工作目录失败: {e}"))?;
    let orig_plain = work.join("target-orig.db");
    let plain = work.join("target-plain.db");
    log("解密目标库为明文副本…");
    let rep = decrypt_database(&dst_db, &enc_key_hex, &orig_plain, Some(&|m| log(&format!("   {m}"))))?;
    log(&format!("目标库 {} 页 / {} 表", rep.pages, rep.tables.len()));
    patch_reserved_field(&orig_plain)?;
    std::fs::copy(&orig_plain, &plain).map_err(|e| format!("复制明文副本失败: {e}"))?;
    patch_reserved_field(&plain)?;
    merge_live_wal_into(&plain, &dst_db, &enc_key_hex, &|m| log(m))?;

    // 3) 逐目标复制（同一个明文副本上依次进行；每个会话独立生成新 id、按目标 uid 归属 project）
    let dst_conn = Connection::open(&plain).map_err(|e| format!("打开目标明文副本失败: {e}"))?;
    let mut copied = 0usize;
    let mut skipped: Vec<String> = Vec::new();
    // (目标 uid, 源会话 id, 目标新 id)：登记关联要按 (源归属 uid → 目标 uid) 全维度做
    let mut sid_pairs: Vec<(String, String, String)> = Vec::new();
    for (uid, sids) in &per_target {
        let label = crate::modules::trae_vault::account_label(dst_client_key, uid);
        log(&format!("把 {} 个会话复制到 {label}…", sids.len()));
        let opts = CopyOpts::same_db_for(Some(uid));
        for sid in sids {
            match copy_session(&src_conn, &dst_conn, sid.as_str(), &opts, Some(&log)) {
                Ok(Some((n, out_sid))) => {
                    copied += n;
                    sid_pairs.push((uid.clone(), sid.clone(), out_sid));
                }
                Ok(None) => skipped.push(sid.clone()),
                Err(e) => {
                    // 复制阶段失败 = 明文副本不完整，整体中止（尚未回写，原库未动）。
                    let _ = std::fs::remove_dir_all(&work);
                    return Err(format!("复制会话 {sid} 到 {label} 失败：{e}"));
                }
            }
        }
    }
    let plain_sessions: i64 = dst_conn
        .query_row("SELECT count(*) FROM chat_session", [], |r| r.get(0))
        .unwrap_or(0);

    // 3b) 工程归属自愈（与单目标同口径：只扫 session_project，零成本）
    let fixed = dst_conn
        .execute(
            "UPDATE session_project SET project_id = (\
                 SELECT s.project_id FROM chat_session s \
                 WHERE s.session_id = session_project.session_id\
             ) \
             WHERE EXISTS (\
                 SELECT 1 FROM chat_session s \
                 WHERE s.session_id = session_project.session_id \
                   AND ifnull(s.project_id, '') <> ifnull(session_project.project_id, '')\
             )",
            [],
        )
        .unwrap_or(0);
    if fixed > 0 {
        log(&format!(
            "已修正 {fixed} 条工程归属不一致的会话关联（历史副本遗留，修掉后客户端才能正常删除）"
        ));
    }

    // 3c) 兜底清理旧版 context_usage（与单目标同口径）
    let stripped_ctxu = dst_conn
        .execute(
            "UPDATE chat_turn SET context=json_remove(context,'$.context_usage') \
             WHERE json_valid(context) AND json_extract(context,'$.context_usage') IS NOT NULL",
            [],
        )
        .unwrap_or(0);
    if stripped_ctxu > 0 {
        log(&format!(
            "已清理 {stripped_ctxu} 条轮次里旧版遗留的 context_usage（不清理会导致会话打不开）"
        ));
    }
    dst_conn.close().map_err(|(_, e)| format!("关闭明文副本失败: {e}"))?;
    if copied == 0 && skipped.is_empty() {
        let _ = std::fs::remove_dir_all(&work);
        return Err("没有会话被复制（请检查会话 ID）".into());
    }

    // 4) 增量加密回写（一次，只重写变动页）
    let new_db = work.join("target-new.db");
    log("增量加密回写（只重写变动页，其余沿用原密文）…");
    let stats = write_db_incremental_with(
        &enc_key_hex,
        &dst_db,
        Some(&orig_plain),
        &plain,
        &new_db,
        Some(&|m| log(&format!("   {m}"))),
    )?;
    log(&format!(
        "增量回写完成：全库 {} 页，仅重写 {} 页（{:.2} MB，追加 {} 页），耗时 {:.2} s",
        stats.pages,
        stats.changed_pages,
        stats.changed_bytes as f64 / 1_048_576.0,
        stats.appended_pages,
        stats.elapsed_ms as f64 / 1000.0
    ));
    let pages = stats.pages;

    // 5) 备份原库（一次）→ 原子替换
    let bdir = crate::modules::trae_export::import_backup_dir();
    let backup_dir = bdir.join(crate::modules::trae_backup::entry_name(
        dst_client_key,
        "import",
        &crate::modules::trae_backup::new_stamp(),
    ));
    let backup_mode = {
        let out = match crate::modules::trae_backup::snapshot_before_write(
            &dst_db,
            &new_db,
            &backup_dir,
            dst_client_key,
            "import",
            "导入会话前的整库备份",
        ) {
            Ok(out) => out,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&work);
                return Err(format!("备份原库失败，已中止导入：{e}"));
            }
        };
        log(&format!("   {}", crate::modules::trae_backup::describe(&out)));
        out.get("mode").and_then(Value::as_str).unwrap_or("?").to_string()
    };
    if let Err(e) = crate::modules::trae_backup::swap_in_place(&new_db, &dst_db) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!("替换数据库失败（原库未被改动）：{e}"));
    }
    // 6) 轻量自检（首页 HMAC + 大小）
    let new_size = std::fs::metadata(&dst_db).map_err(|e| format!("读新库大小失败: {e}"))?.len();
    if new_size != pages * PAGE_SZ as u64 {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!(
            "自检失败：新库大小 {new_size} ≠ {pages} 页 × {PAGE_SZ}（已保留备份）"
        ));
    }
    {
        use std::io::Read;
        let mut h = [0u8; PAGE_SZ];
        let mut f = std::fs::File::open(&dst_db).map_err(|e| format!("打开新库失败: {e}"))?;
        f.read_exact(&mut h).map_err(|e| format!("打开新库首页失败: {e}"))?;
        let key = crate::modules::trae_decrypt::hex_to_bytes(&enc_key_hex);
        if !verify_page1_hmac(&key, &h) {
            let _ = std::fs::remove_dir_all(&work);
            return Err("自检失败：新库首页 HMAC 校验不通过（已保留备份）".into());
        }
    }
    // 6a) 提升解密快照（与单目标同口径）
    match crate::modules::trae_export::promote_snapshot(dst_client_key, &plain) {
        Ok(()) => log("解密快照已更新到新库（关联页立即可见新副本）"),
        Err(e) => {
            log(&format!("导入成功，但快照提升失败（下次读取会重新解密）：{e}"));
            crate::modules::trae_export::drop_snapshot_meta(dst_client_key);
        }
    }
    let _ = std::fs::remove_dir_all(&work);
    log(&format!(
        "自检通过：新库 {pages} 页 / {:.1} MB，会话 {plain_sessions} 个",
        new_size as f64 / 1_048_576.0
    ));

    // 6b) 按保留策略清理旧导入备份（一次）
    let (pruned, pruned_bytes) =
        crate::modules::trae_export::prune_with_policy(&crate::modules::trae_export::import_backup_dir());

    // 6c) 登记跨账号关联：按 (源归属 uid → 目标 uid) 全维度登记，比单目标路径
    //     （只取组内第一个会话的归属当源 uid）覆盖更全 —— 一键互通里一个目标组的
    //     会话可能来自多个源账号。
    let mut linked_total = 0usize;
    let mut pair_groups: std::collections::BTreeMap<(String, String), Vec<(String, String)>> =
        std::collections::BTreeMap::new();
    for (tgt_uid, src_sid, new_sid) in &sid_pairs {
        if let Some(src_uid) = src_owner_of(src_sid) {
            if &src_uid == tgt_uid {
                continue; // 同账号自己 → 自己，不登记（见单目标路径注释）
            }
            pair_groups
                .entry((src_uid, tgt_uid.clone()))
                .or_default()
                .push((src_sid.clone(), new_sid.clone()));
        }
    }
    for ((src_uid, tgt_uid), pairs) in &pair_groups {
        let label = crate::modules::trae_vault::account_label(dst_client_key, tgt_uid);
        match crate::modules::trae_session_links::register_batch(dst_client_key, src_uid, tgt_uid, pairs) {
            Ok(n) => {
                linked_total += n;
                log(&format!("已登记 {n} 组跨账号关联（{src_uid} → {label}）"));
            }
            Err(e) => log(&format!("导入成功，但登记关联（{src_uid} → {label}）失败：{e}")),
        }
    }
    if pair_groups.is_empty() {
        log("导入成功，但源会话归属账号未知，未登记关联");
    }

    // 逐目标明细：requested = 组内请求数；count = 真正落库（拿到新 id）的会话数
    let mut targets_out: Vec<Value> = Vec::new();
    for (uid, sids) in &per_target {
        let label = crate::modules::trae_vault::account_label(dst_client_key, uid);
        let count = sid_pairs.iter().filter(|(u, _, _)| u == uid).count();
        let linked = pair_groups
            .iter()
            .filter(|((_, t), _)| t == uid)
            .map(|(_, p)| p.len())
            .sum::<usize>();
        targets_out.push(json!({
            "targetUid": uid,
            "label": label,
            "ok": true,
            "count": count,
            "requested": sids.len(),
            "linked": linked,
        }));
    }

    Ok(json!({
        "copied_rows": copied,
        "sessions_requested": sid_pairs.len(),
        "skipped": skipped,
        "target_client": dst_client_key,
        "target_label": dst_client.label,
        "same_db": true,
        "linked": linked_total,
        "pages": pages,
        "verified_sessions": sid_pairs.len(),
        "targets": targets_out,
        "backup_dir": if backup_mode == "skipped" { Value::Null } else { json!(backup_dir.to_string_lossy()) },
        "backup_mode": backup_mode,
        "pruned_backups": pruned,
        "pruned_bytes": pruned_bytes,
        "relaunched": false, // 多目标场景由调用方（一键互通/切号流程）统一拉起
    }))
}

/// 会话包导入入口：源是**包里的库**，目标是本机目标账号。
///
/// `src_client_key` 与 `dst_client_key` 传同一个值（同一个客户端），
/// 但内部 `same_db` 会因 `pack.is_some()` 判为 false —— 于是不会执行
/// 「剔除已属目标账号的会话」那段（跨机迁移时源 uid 常与目标 uid 相同，
/// 剔除的话一条都导不进去）。
pub fn import_pack_source(
    dst_client_key: &str,
    dst_uid: &str,
    session_ids: &[String],
    on_log: Option<&dyn Fn(&str)>,
    pack: Option<&PackSrc<'_>>,
) -> Result<Value, String> {
    import_sessions_from(
        dst_client_key,
        dst_client_key,
        Some(dst_uid),
        session_ids,
        on_log,
        false,
        pack,
    )
}

/// 通用实现。`pack` 有值时源库来自会话包，此时 `src_client_key` 只用于日志与关联登记。
fn import_sessions_from(
    src_client_key: &str,
    dst_client_key: &str,
    dst_uid: Option<&str>,
    session_ids: &[String],
    on_log: Option<&dyn Fn(&str)>,
    already_stopped: bool,
    pack: Option<&PackSrc<'_>>,
) -> Result<Value, String> {
    // 「源与目标是同一个库」——只在本机客户端之间成立；包导入永远算「非同库」。
    let same_db = pack.is_none() && src_client_key == dst_client_key;
    // 「要不要生成新 session_id」——同库复制与包导入都要新 id，跨客户端才保留原 id。
    let fresh_ids = same_db || pack.is_some();
    let Some(dst_client) = get_client(dst_client_key) else {
        return Err(format!("未知目标客户端: {dst_client_key}"));
    };
    let log = |m: &str| {
        if let Some(cb) = on_log {
            cb(m);
        }
    };

    // ⚠️ 目标客户端必须「本机自己能跑起来」。
    //
    // 2026-10 官方把 TRAE SOLO 并进 Trae 之后（`solo-cn → trae-cn` / `solo-intl → trae-intl`），
    // SOLO 的数据目录与登录态**都还在**（列表里照常显示、照常有账号候选、`database_path`
    // 也检查得到库），但它已经没有自己的程序了 —— 会话写进那个库**不会报任何错**，
    // 只是客户端永远不会去读它。用户看到的是「导入成功，但在客户端里找不到」，比直接拒绝难排查得多。
    //
    // 判据用的是 `runnable`（= 数据目录在 **且** 自己的主程序在），**不是** `merged_into`：
    // 老机器上 SOLO 还独立装着，那时它是正常目标，拦掉就是砍功能。
    //
    // 没被列出（本机没装 / 没找到）的客户端**不拦**：那种情况下紧跟其后的
    // `database_path` 检查会先给出更准确的提示（「请先用它登录一次」）。
    if let Some(c) = list_installed_clients().iter().find(|c| c.key == dst_client_key) {
        if !c.runnable {
            let host = c
                .merged_into
                .and_then(get_client)
                .map(|x| x.label)
                .unwrap_or("承载它的客户端");
            return Err(format!(
                "「{}」已并入「{host}」：本机没有它自己的程序，写进去的会话它永远不会读。\n\
                 请改选「{host}」作为目标 —— 两边用的是同一批账号，导入过去一样用。",
                c.label
            ));
        }
    }

    // 0) 源库必须是可读的明文
    //
    // `pack.is_some()` 时源是会话包里的 `pack.db`（调用方已解压、已校验），
    // 不再是本机某个客户端的解密快照 —— 所以不能拿 `decrypted_db_path` 去判断存在性。
    let src_db = match pack {
        Some(p) => p.db.to_path_buf(),
        None => decrypted_db_path(src_client_key),
    };
    if !src_db.is_file() {
        return Err(match pack {
            Some(p) => format!("会话包里的数据库不存在：{}", p.db.display()),
            None => format!(
                "未找到源账号解密库：{}\n请先在「Trae 记录」页对源账号运行「扫描密钥并解密」。",
                src_db.display()
            ),
        });
    }
    let src_conn = match pack {
        Some(p) => Connection::open(p.db).map_err(|e| format!("打开会话包数据库失败: {e}"))?,
        None => open_decrypted(src_client_key)?,
    };
    // 源会话的归属账号：包导入时**必须**从包里查（包里是另一台机器的库，
    // 用本机的 `session_owner_uid(client_key, sid)` 会查错人）。
    let src_owner_of = |sid: &str| -> Option<String> {
        if pack.is_none() {
            return session_owner_uid(src_client_key, sid);
        }
        let v: rusqlite::types::Value = src_conn
            .query_row(
                "SELECT p.user_id FROM chat_session s JOIN project p ON s.project_id = p.project_id \
                 WHERE s.session_id = ?",
                params![sid],
                |r| r.get(0),
            )
            .ok()?;
        match v {
            rusqlite::types::Value::Text(s) => Some(s),
            rusqlite::types::Value::Integer(i) => Some(i.to_string()),
            _ => None,
        }
    };

    // 同客户端跨账号：必须给出目标 uid。源账号按「所选会话的归属账号」判定
    // （而非解密库中出现最多的账号），已属于目标账号的会话直接跳过。
    //
    // ⚠️ 包导入**不走这段剔除**：跨机迁移时同一个账号在两台机器上 uid 相同，
    // 按「已属目标账号」剔掉的话一条都导不进去（见 `PackSrc` 的注释）。
    let session_ids: Vec<String> = if same_db {
        let uid = dst_uid.ok_or("同客户端导入必须指定目标账号 uid")?;
        let mut kept: Vec<String> = Vec::new();
        for sid in session_ids {
            match src_owner_of(sid) {
                Some(o) if o == uid => {
                    log(&format!("会话 {sid} 已属于目标账号（uid …{}），跳过（无需复制）", uid_suffix(&uid)));
                }
                _ => kept.push(sid.clone()),
            }
        }
        if kept.is_empty() {
            return Err("目标账号就是源账号（所选会话均已属于该账号），无需导入".into());
        }
        log(&format!("同客户端（{}）跨账号复制：源记录保留，会话归属改写为目标账号", dst_client.label));
        kept
    } else {
        session_ids.to_vec()
    };

    // 源账号 uid：登记关联时要用它作为「源」一侧。取所选会话的归属账号——
    // 同库跨账号场景下它们必然同属一个账号（上面已把属于目标账号的剔掉）。
    //
    // ⚠️ 包导入也要取（跨机迁到**另一个**账号时，登记关联才有意义）：
    // 但源 uid 与目标 uid 相同时**不能**登记 —— `register_batch` 的 upsert 会
    // 按 uid 把「目标成员」换成新的，同 uid 就会把源成员自己替换掉，组里只剩一条。
    let src_owner_uid: Option<String> = if same_db || pack.is_some() {
        session_ids.iter().find_map(|sid| src_owner_of(sid))
    } else {
        None
    };

    // 1) 目标库与密钥
    let dst_db = database_path(&dst_client);
    if !dst_db.is_file() {
        return Err(format!("目标账号 {} 在本机没有会话库，请先用它登录一次 Trae", dst_client.label));
    }
    // ⚠️⚠️ T61：走 `stop_for_maintenance`（只碰目标客户端自己的程序），别用 `kill_all`。
    //
    // 超时给 20 秒（原 10 秒）：Trae 光主程序就有十几个进程（实测 15+），
    // 10 秒经常不够 —— 关不干净就 `launch`，结果是**旧窗口残留 + 新窗口**，
    // 用户看到「复制会话时自动重启了两个客户端」（2026-10-31 反馈）。
    //
    // `already_stopped` 时整段跳过：切号流程已经结束过客户端了，由它负责拉起。
    if already_stopped {
        log("客户端已由调用方结束（切号流程），本次只写库、不碰进程");
    } else {
        match stop_for_maintenance(&dst_client, 20_000) {
            Ok(MaintenanceStop::NotRunning) => {}
            Ok(MaintenanceStop::NoOwnProgram) => log(&format!(
                "{} 已并入其他客户端、本机没有它自己的程序：不结束任何进程。",
                dst_client.label
            )),
            Ok(MaintenanceStop::Stopped(n)) => {
                log(&format!("目标客户端 {} 正在运行，已结束 {n} 个进程，等待退出…", dst_client.label));
            }
            Err(_) => return Err("目标客户端未能退出，无法写入数据库".into()),
        }
        // ⚠️ 关完再确认一次：`stop_for_maintenance` 返回 Stopped 也可能还有子进程在收尾。
        // 这里留一个短暂等待，让「退出中」的进程真正消失 —— 否则下面 launch 会撞上
        // 单实例锁、或让用户看到两个窗口。
        {
            use std::time::{Duration, Instant};
            let deadline = Instant::now() + Duration::from_millis(3000);
            while Instant::now() < deadline && crate::modules::trae_switch::is_running_own(&dst_client) {
                std::thread::sleep(Duration::from_millis(150));
            }
            if crate::modules::trae_switch::is_running_own(&dst_client) {
                log("警告：目标客户端仍有进程在收尾，重启后可能出现两个窗口（不影响写入结果）");
            }
        }
    }
    let enc_key_hex = match load_saved_key(dst_client_key) {
        Some(k) => k,
        None => {
            log("目标账号没有存盘密钥，需要从进程内存扫描（请确保该账号客户端已启动并登录）…");
            let scan = scan_for_key(dst_client_key, &dst_db, None)
                .map_err(|e| format!("扫描目标密钥失败：{e}"))?;
            let k = scan.key.ok_or("未在目标客户端进程中找到有效密钥")?;
            save_key(dst_client_key, &k)?;
            log("已扫描到目标密钥并保存");
            k
        }
    };
    // 用目标库自己的盐验证密钥
    {
        let mut page1 = [0u8; PAGE_SZ];
        use std::io::Read;
        std::fs::File::open(&dst_db)
            .map_err(|e| format!("打开目标库失败: {e}"))?
            .read_exact(&mut page1)
            .map_err(|e| format!("读目标库首页失败: {e}"))?;
        let key = crate::modules::trae_decrypt::hex_to_bytes(&enc_key_hex);
        if !verify_page1_hmac(&key, &page1) {
            return Err("目标库密钥不匹配（密钥过期或目标账号已重新登录），请重新扫描密钥".into());
        }
    }

    // 2) 目标库 → 明文副本（tmp），补 reserved 字段
    //
    // ⚠️ 这里解出的是**原库明文**（orig），要原样保留到第 4 步：增量回写靠它做字节比对，
    // 才能免掉「再解密一遍原密文」这一整轮开销。真正用来改数据的是它的**副本** plain。
    let work = crate::modules::trae_export::work_dir("import_tmp")
        .join(format!("{dst_client_key}-{}.db", chrono::Local::now().timestamp()));
    std::fs::create_dir_all(work.parent().unwrap_or(Path::new(".")))
        .map_err(|e| format!("创建工作目录失败: {e}"))?;
    let orig_plain = work.join("target-orig.db");
    let plain = work.join("target-plain.db");
    log("解密目标库为明文副本…");
    let rep = decrypt_database(&dst_db, &enc_key_hex, &orig_plain, Some(&|m| log(&format!("   {m}"))))?;
    log(&format!("目标库 {} 页 / {} 表", rep.pages, rep.tables.len()));
    patch_reserved_field(&orig_plain)?;
    // 复制一份给 SQLite 改（原明文留作比对基准）。纯字节复制，比重新解密便宜一个数量级。
    std::fs::copy(&orig_plain, &plain).map_err(|e| format!("复制明文副本失败: {e}"))?;
    patch_reserved_field(&plain)?;

    // 2b) 合并 WAL 中已提交但未 checkpoint 的帧。
    //
    // ⚠️ 不做这一步，第 4 步回写后会删掉 WAL/SHM ⇒ **客户端刚写下、还没落盘的消息被永久抹掉**。
    //    这正是「复制/导入之后客户端里刚聊的内容凭空消失」的成因：客户端是 WAL 模式，
    //    写入几乎全在 `database.db-wal` 里，主库文件字节往往纹丝不动。
    //    `orig_plain` 保持纯解密（增量回写的逐页比对基准），只有 `plain` 带上 WAL 的新内容。
    merge_live_wal_into(&plain, &dst_db, &enc_key_hex, &|m| log(m))?;

    // 3) 复制会话（先复制无冲突的）
    let dst_conn = Connection::open(&plain).map_err(|e| format!("打开目标明文副本失败: {e}"))?;
    // `fresh_ids` 而不是 `same_db`：包导入也要**生成新 id**（目标机可能已有同 id），
    // 但它不属于「同库」——那个变量只用于剔除逻辑。
    let opts = if fresh_ids {
        CopyOpts::same_db_for(dst_uid)
    } else {
        CopyOpts::cross_db_for(dst_uid)
    };
    let mut copied = 0usize;
    let mut skipped: Vec<String> = Vec::new();
    // (源会话 id, 目标会话 id)：同库复制会生成全新 id，必须由 copy_session 回传，
    // 否则登记关联时会把「源 id」误当成「目标 id」，关联表直接指错。
    let mut sid_pairs: Vec<(String, String)> = Vec::new();
    for sid in &session_ids {
        match copy_session(&src_conn, &dst_conn, sid.as_str(), &opts, Some(&log)) {
            Ok(Some((n, out_sid))) => {
                copied += n;
                sid_pairs.push((sid.clone(), out_sid));
            }
            Ok(None) => skipped.push(sid.clone()),
            Err(e) => return Err(format!("复制会话 {sid} 失败：{e}")),
        }
    }
    // 会话总数在 close 之前取好，供第 6 步轻量自检使用（那时明文副本已关闭）。
    let plain_sessions: i64 = dst_conn
        .query_row("SELECT count(*) FROM chat_session", [], |r| r.get(0))
        .unwrap_or(0);

    // 5b) 目标库自愈：把 `session_project.project_id` 对齐到 `chat_session.project_id`。
    //
    // 为什么要有这一步：早前版本的同库复制**只改 `session_id`、照抄源行的 `project_id`**，
    // 于是历史副本的 `session_project` 仍指向源账号的旧项目。用户在 Trae 客户端里点删除
    // **删不掉**（客户端按项目归属校验），**重启 Trae 后记录复活**（用户实测反馈）。
    // 现版本已修掉复制逻辑，但**已经产生的脏数据还在库里** —— 这里顺手全量对齐一次：
    // 只扫 `session_project`（几十行量级），不是 8 万页，零成本。
    //
    // ⚠️ 只在**同库**导入时做：跨客户端（Trae → WorkBuddy）的 project 语义不同，
    // 不该拿这套规则去改对方的数据。
    if same_db {
        let fixed = dst_conn
            .execute(
                "UPDATE session_project SET project_id = (\
                     SELECT s.project_id FROM chat_session s \
                     WHERE s.session_id = session_project.session_id\
                 ) \
                 WHERE EXISTS (\
                     SELECT 1 FROM chat_session s \
                     WHERE s.session_id = session_project.session_id \
                       AND ifnull(s.project_id, '') <> ifnull(session_project.project_id, '')\
                 )",
                [],
            )
            .unwrap_or(0);
        if fixed > 0 {
            log(&format!(
                "已修正 {fixed} 条工程归属不一致的会话关联（历史副本遗留，修掉后客户端才能正常删除）"
            ));
        }
    }

    // 兜底清理：旧版 SOLO 写进 `chat_turn.context` 的 `context_usage`（`{"contexts":[]}`）
    // 会让新版 lite 引擎按固定结构反序列化失败 —— 症状就是「会话加载失败 / 995001」。
    // 导入是把源行原样搬过来，所以在这条统一出口上清一遍，不管走哪个复制分支都不会漏。
    // 跨客户端目标（例如写 WorkBuddy 库）没有这张表，execute 失败按 0 处理。
    let stripped_ctxu = dst_conn
        .execute(
            "UPDATE chat_turn SET context=json_remove(context,'$.context_usage') \
             WHERE json_valid(context) AND json_extract(context,'$.context_usage') IS NOT NULL",
            [],
        )
        .unwrap_or(0);
    if stripped_ctxu > 0 {
        log(&format!(
            "已清理 {stripped_ctxu} 条轮次里旧版遗留的 context_usage（不清理会导致会话打不开）"
        ));
    }

    dst_conn.close().map_err(|(_, e)| format!("关闭明文副本失败: {e}"))?;
    if copied == 0 && skipped.is_empty() {
        let _ = std::fs::remove_dir_all(&work);
        return Err("没有会话被复制（请检查会话 ID）".into());
    }

    // 4) 增量加密回写 + 自检
    //
    // ⚠️ 性能关键：这里**必须**走增量路径。SQLCipher 逐页独立加密（每页自带 IV + HMAC、
    // 页号参与 HMAC），未变动的页沿用原密文天然合法，所以只重写真正变动的页即可。
    // 早前误用 `encrypt_db_file`（整库重写）⇒ 一次复制要重新加密并写盘 8 万页 / 300+ MB，
    // 用户体感「慢得离谱」（进度条里那串 `加密回写 N/80041 页` 就是它）。
    // 现在改成 `write_db_incremental`：整库密文照抄，只有几百页被重写。
    let new_db = work.join("target-new.db");
    log("增量加密回写（只重写变动页，其余沿用原密文）…");
    let stats = write_db_incremental_with(
        &enc_key_hex,
        &dst_db,
        Some(&orig_plain),
        &plain,
        &new_db,
        Some(&|m| log(&format!("   {m}"))),
    )?;
    log(&format!(
        "增量回写完成：全库 {} 页，仅重写 {} 页（{:.2} MB，追加 {} 页），耗时 {:.2} s",
        stats.pages,
        stats.changed_pages,
        stats.changed_bytes as f64 / 1_048_576.0,
        stats.appended_pages,
        stats.elapsed_ms as f64 / 1000.0
    ));
    let pages = stats.pages;

    // 5) 备份原库（统一出口，可在设置里关掉）→ 原子替换
    let bdir = crate::modules::trae_export::import_backup_dir();
    let backup_dir = bdir.join(crate::modules::trae_backup::entry_name(
        dst_client_key,
        "import",
        &crate::modules::trae_backup::new_stamp(),
    ));
    let backup_mode = {
        let out = match crate::modules::trae_backup::snapshot_before_write(
            &dst_db,
            &new_db,
            &backup_dir,
            dst_client_key,
            "import",
            "导入会话前的整库备份",
        ) {
            Ok(out) => out,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&work);
                return Err(format!("备份原库失败，已中止导入：{e}"));
            }
        };
        log(&format!("   {}", crate::modules::trae_backup::describe(&out)));
        out.get("mode").and_then(Value::as_str).unwrap_or("?").to_string()
    };
    // ⚠️ `-wal` / `-shm` 不在这里手动删 —— `swap_in_place` 会把它们连同旧库一起移走清掉，
    //    手动删反而可能与替换过程抢文件。
    if let Err(e) = crate::modules::trae_backup::swap_in_place(&new_db, &dst_db) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!("替换数据库失败（原库未被改动）：{e}"));
    }
    // 6) 轻量自检
    //
    // ⚠️ 早前这里是「把替换后的新库**整库再解密一遍**，只为查一个 count(*)」——
    // 又是 8 万页 / 300+ MB 的白工。而正确性其实已经被三层覆盖：
    //   ① `write_db_incremental` 内**逐页回读解密比对**（写多少验多少）；
    //   ② 其收尾校验首页 HMAC + 输出大小 = 页数 × 4096；
    //   ③ 加密前我们会用明文副本（就是回写的源头）核对会话数。
    // 所以这里只做「新库首页 HMAC + 文件大小」两项廉价核对即可。
    let new_size = std::fs::metadata(&dst_db).map_err(|e| format!("读新库大小失败: {e}"))?.len();
    if new_size != pages * PAGE_SZ as u64 {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!(
            "自检失败：新库大小 {new_size} ≠ {pages} 页 × {PAGE_SZ}（已保留备份）"
        ));
    }
    {
        use std::io::Read;
        let mut h = [0u8; PAGE_SZ];
        let mut f = std::fs::File::open(&dst_db).map_err(|e| format!("打开新库失败: {e}"))?;
        f.read_exact(&mut h).map_err(|e| format!("读新库首页失败: {e}"))?;
        let key = crate::modules::trae_decrypt::hex_to_bytes(&enc_key_hex);
        if !verify_page1_hmac(&key, &h) {
            let _ = std::fs::remove_dir_all(&work);
            return Err("自检失败：新库首页 HMAC 校验不通过（已保留备份）".into());
        }
    }
    // 6a) ⚠️⚠️ **让解密快照跟上新库** —— 否则刚复制完的会话在「关联会话」里会显示
    //     「内容缺失 / 这个账号里已经没有这条会话」（2026-10-31 用户实测）。
    //
    // 根因：关联总览读的是**解密快照**（`decrypted_db_path`），而快照还是写入前的旧版本，
    // 里面当然没有新副本 ⇒ 判成「已失效」。
    //
    // 这里用 `promote_snapshot`（把刚写好的明文直接提升为新快照）而不是重新解密一遍：
    // `plain` 就是新库的完整明文（`write_db_incremental` 保证逐页一致），
    // 提升后元信息立即与新库对齐，后续读取无需再解密。**必须在删 work 目录之前调用。**
    //
    // 提升失败**不影响导入结果**（库已经替换成功），只丢元信息让下次重新解密 ——
    // 反过来把成功的导入判成失败，会让用户以为白干了。
    match crate::modules::trae_export::promote_snapshot(dst_client_key, &plain) {
        Ok(()) => log("解密快照已更新到新库（关联页立即可见新副本）"),
        Err(e) => {
            log(&format!("导入成功，但快照提升失败（下次读取会重新解密）：{e}"));
            crate::modules::trae_export::drop_snapshot_meta(dst_client_key);
        }
    }
    let _ = std::fs::remove_dir_all(&work);
    log(&format!(
        "自检通过：新库 {pages} 页 / {:.1} MB，会话 {plain_sessions} 个",
        new_size as f64 / 1_048_576.0
    ));

    // 6b) 按**用户设置里的保留策略**清理旧导入备份：每批 ≈ 一个整库大小，留着会越攒越多。
    //     策略自带「每个客户端最新一批永不清」的安全网。
    let (pruned, pruned_bytes) =
        crate::modules::trae_export::prune_with_policy(&crate::modules::trae_export::import_backup_dir());
    if pruned > 0 {
        log(&format!(
            "已清理 {pruned} 个旧备份，回收 {:.1} MB（按设置里的整库备份保留策略）",
            pruned_bytes as f64 / 1_048_576.0
        ));
    }

    // 6c) 登记跨账号关联：把「源会话 → 目标副本」记进关联表，供「关联」页签展示。
    //
    // 只有**跨账号**才有意义：跨客户端（Trae ↔ WorkBuddy）的两条记录分属不同产品线，
    // 会话 id 语义都不同，谈不上「同一段对话的两个副本」。
    // 登记失败**不影响导入结果**（库已经替换成功），只记一条日志——
    // 反过来把已经成功的导入判成失败，会让用户以为白干了。
    let mut linked = 0usize;
    // ⚠️ 源 uid 与目标 uid 相同时**不登记**：那是「同一个账号换台机器」，
    // 两条本就是同一份身份，登记只会产生「自己跟自己关联」的脏组
    // （`register_batch` 的 upsert 按 uid 替换目标成员，同 uid 会把源成员挤掉）。
    let need_link = src_owner_uid.as_deref() != dst_uid;
    if (same_db || pack.is_some()) && need_link {
        if let (Some(src_uid), Some(tgt_uid)) = (src_owner_uid, dst_uid) {
            match crate::modules::trae_session_links::register_batch(
                dst_client_key,
                src_uid.as_str(),
                tgt_uid,
                &sid_pairs,
            ) {
                Ok(n) => {
                    linked = n;
                    log(&format!("已登记 {n} 组跨账号关联"));
                }
                Err(e) => log(&format!("导入成功，但登记关联失败：{e}")),
            }
        } else {
            log("导入成功，但源会话归属账号未知，未登记关联");
        }
    }

    let in_list = session_ids
        .iter()
        .map(|s| format!("'{}'", s.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(",");
    let src_total: i64 = src_conn
        .query_row(
            &format!("SELECT count(*) FROM chat_session WHERE session_id IN ({in_list})"),
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("源会话统计失败: {e}"))?;

    // 「已校验会话数」：真正落进目标库的会话数 = 成功返回了目标 id 的会话数。
    // （早前是整库重解密后数一遍，代价是 8 万页白工；现在直接取复制阶段的结果，等价且免费。）
    let verified_sessions = sid_pairs.len();

    // 7) 导入期间结束过目标客户端进程，成功后自动重启，保证导入的会话立即可用
    //
    // ⚠️ `already_stopped` 时**不重启**：切号流程在写登录态之后才拉起客户端，
    // 这里若抢先 `launch`，会用**旧登录态**启动一个实例，把刚写好的登录态盖掉 ——
    // 那才是「切了号又变回去」的真正原因。
    let relaunched = if already_stopped {
        log("已写入会话；客户端由切号流程统一拉起（本次不重启）");
        false
    } else {
        match launch(dst_client_key) {
            Ok(_) => {
                log("导入成功，已自动重启目标客户端");
                true
            }
            Err(e) => {
                log(&format!("导入成功，但自动重启目标客户端失败：{e}"));
                false
            }
        }
    };

    Ok(json!({
        "copied_rows": copied,
        "sessions_requested": session_ids.len(),
        "sessions_src": src_total,
        "skipped": skipped,
        "target_client": dst_client_key,
        "target_label": dst_client.label,
        "target_uid": dst_uid,
        "same_db": same_db,
        "linked": linked,
        "pages": pages,
        // 轻量自检后不再整库重解密，这里的「已校验会话数」= 目标库中该批源会话
        // 对应的副本在明文副本里确实存在的个数（即真正落库成功的数量）。
        "verified_sessions": verified_sessions,
        "relaunched": relaunched,
        "backup_dir": if backup_mode == "skipped" { Value::Null } else { json!(backup_dir.to_string_lossy()) },
        "backup_mode": backup_mode,
        "pruned_backups": pruned,
    }))
}

/// 「同步差异」：把关联组里较新一端的会话内容，覆盖到较旧一端。
///
/// ## 为什么不是「再复制一次」
///
/// 普通复制（[`import_sessions`]）永远**新建一个会话 id**，于是每次同步都会多出一条记录，
/// 关联组里堆出一串副本。而「同步差异」的语义是**就地更新**：把陈旧那份的正文换成新的，
/// **会话 id 保持不变**，于是它在 Trae 客户端里的位置、归属、关联登记全都不用动。
///
/// 实现 = **删掉旧的那条的全部行 + 以旧 id 重新写入新的内容**。两步放在**同一次**
/// 解密 / 回写里完成，所以不会出现「删掉了但没写上」的中间态。
///
/// ## 批量入口
///
/// [`sync_group`] 是单组便捷封装；[`sync_groups`] 一次收多个组。批量版共享**同一个**
/// 写库周期（一次退客户端 / 一次备份 / 一次重启），「切号后把这几组差异一起同步」
/// 不至于把客户端重启 N 次。
///
/// ## 安全约束（与删除 / 导入严格一致）
/// 结束客户端 → 整份备份 → 写 → 校验 → 重启。任一步失败都中止，**不会留下半成品**。
/// 多组时**先把所有组校验完**再动写，任何一组不合规则整体放弃 ——
/// 绝不做「前两组成功、第三组失败」的局部产物。
///
/// `group_id`：关联组 id；`direction`：`"sourceToTarget"` / `"targetToSource"`，
/// 表示**把哪一端当作最新**去覆盖另一端；也接受 `"from:<uid>"` =
/// 「以这个账号的副本为准，覆盖组内其它**全部**成员」（多账号关联组用这条，
/// 见 [`plan_pairs`]——两端写法表达不出第三份）。
pub fn sync_group(
    client_key: &str,
    group_id: &str,
    direction: &str,
    on_log: Option<&dyn Fn(&str)>,
) -> Result<Value, String> {
    let r = sync_groups_inner(
        client_key,
        &[(group_id.to_string(), direction.to_string())],
        on_log,
    )?;
    // ⚠️ 一组可能写出多对（`from:<uid>` 覆盖组内全部其它副本），
    // 所以 keptSid / removedRows / writtenRows 都是**合计口径**，并附逐份 `groups[]`。
    // 界面文案据 `count` 说「覆盖 N 份」，别把第一份的数字当成全部。
    let g = &r.outcomes[0];
    let kept_sid = if r.outcomes.len() == 1 {
        json!(g.kept_sid)
    } else {
        Value::Null
    };
    Ok(json!({
        "ok": true,
        "groupId": g.group_id,
        "direction": g.direction,
        "keptSid": kept_sid,
        "fromSid": g.from_sid,
        "count": r.outcomes.len(),
        // 部分失败必须带出去：`count` 是**成功**的组数，`failed` 才是没写成的。
        "failedCount": r.failures.len(),
        "failed": r.failures.iter().map(|(g, e)| json!({ "groupId": g, "error": e })).collect::<Vec<_>>(),
        "removedRows": r.outcomes.iter().map(|o| o.removed_rows).sum::<usize>(),
        "writtenRows": r.outcomes.iter().map(|o| o.written_rows).sum::<usize>(),
        "groups": r.outcomes.iter().map(|o| json!({
            "keptSid": o.kept_sid,
            "fromSid": o.from_sid,
            "removedRows": o.removed_rows,
            "writtenRows": o.written_rows,
        })).collect::<Vec<_>>(),
        "pages": r.pages,
        "relaunched": r.relaunched,
        "backupDir": if r.backup_mode == "skipped" { Value::Null } else { json!(r.backup_dir.to_string_lossy()) },
        "backupMode": r.backup_mode,
        "note": "已在原会话 id 上就地更新，客户端里的位置与归属不变",
    }))
}

/// **批量**同步：`requests` 每项为 `(group_id, direction)`，`direction` 同 [`sync_group`]。
///
/// 所有组合用一个写库周期（一次退客户端 / 一次备份 / 一次重启），返回 `groups[]` 逐组结果。
/// 切号流程专用：在**进程已停**的前提下同步若干关联组（不 stop、不 launch）。
///
/// 与 [`sync_groups`] 的差别只有进程管理：这里假定调用方已经结束了客户端，
/// 且由调用方在写完登录态之后统一拉起（否则会用旧登录态起实例、盖掉新登录态）。
pub fn sync_groups_after_stop(
    client_key: &str,
    requests: &[(String, String)],
    on_log: Option<&dyn Fn(&str)>,
) -> Result<Value, String> {
    let r = sync_groups_inner_ex(client_key, requests, on_log, true)?;
    Ok(json!({
        "ok": true,
        "count": r.outcomes.len(),
        // 部分失败：`count` 只算成功的组；这里把没写成的逐条带出去，
        // 界面才能说「N 组成功、M 组失败」而不是一句「已完成」。
        "failedCount": r.failures.len(),
        "failed": r.failures.iter().map(|(g, e)| json!({ "groupId": g, "error": e })).collect::<Vec<_>>(),
        "pages": r.pages,
        "relaunched": r.relaunched,
        "backupMode": r.backup_mode,
    }))
}

pub fn sync_groups(
    client_key: &str,
    requests: &[(String, String)],
    on_log: Option<&dyn Fn(&str)>,
) -> Result<Value, String> {
    let r = sync_groups_inner(client_key, requests, on_log)?;    Ok(json!({
        "ok": true,
        "count": r.outcomes.len(),
        "groups": r.outcomes.iter().map(|g| json!({
            "groupId": g.group_id,
            "direction": g.direction,
            "keptSid": g.kept_sid,
            "fromSid": g.from_sid,
            "removedRows": g.removed_rows,
            "writtenRows": g.written_rows,
        })).collect::<Vec<Value>>(),
        "pages": r.pages,
        "relaunched": r.relaunched,
        "backupDir": if r.backup_mode == "skipped" { Value::Null } else { json!(r.backup_dir.to_string_lossy()) },
        "backupMode": r.backup_mode,
    }))
}

/// 单组的同步计划：把 `from_sid` 的内容，写进保留 `kept_sid`（id 与归属都不动）。
#[derive(Debug, Clone)]
struct SyncPlan {
    group_id: String,
    direction: String,
    from_sid: String,
    kept_uid: String,
    kept_sid: String,
}

#[derive(Debug, Clone)]
struct SyncOutcome {
    group_id: String,
    direction: String,
    kept_sid: String,
    from_sid: String,
    removed_rows: usize,
    written_rows: usize,
}

struct BatchSyncResult {
    outcomes: Vec<SyncOutcome>,
    /// 单组失败清单（`(groupId, 原因)`）。
    ///
    /// ⚠️ 「一个组失败就整批不写」在**计划阶段**是对的（那时还没动数据），
    /// 但到了写库阶段，一组失败不该连累其它组 —— 同类项目 workbuddy-shift 0.8.0 专门修了这条
    /// （「单个目标失败不再中断整批」）。这里每组一个 SAVEPOINT：失败就回滚这一组，
    /// 其余照常写入；**部分失败必须带出去**，界面要说「N 组成功、M 组失败」，
    /// 不许把 0 组写成「已完成」。
    failures: Vec<(String, String)>,
    /// 库页数（`write_db_incremental_with` 统计口径）。
    pages: u64,
    relaunched: bool,
    backup_dir: PathBuf,
    /// `"delta"` / `"full"` / `"skipped"`（设置里关了）——
    /// ⚠️ 界面必须在 `skipped` 时显示「未备份」，不能拿一个不存在的目录冒充备份成功。
    backup_mode: String,
}

/// 按同步方向，把关联组的两端映射成「内容来源（from）/ 被覆盖（kept）」两方。
///
/// 返回 `(from_uid, from_sid, kept_uid, kept_sid)`：
/// `sourceToTarget` = 源的内容写进目标；`targetToSource` = 反之。
///
/// ⚠️ **保持单一出口**：归属校验（`kept` 端按 `kept_uid` 比对）与写库
/// （`CopyOpts.dst_uid` 取 `kept_uid`）**都必须**从这里取值 ——
/// 两边各写一套就会把 uid 配错，而这正是跨账号同步曾经 100% 失败的原因。
fn plan_roles(
    src_uid: String,
    src_sid: String,
    tgt_uid: String,
    tgt_sid: String,
    direction: &str,
) -> Result<(String, String, String, String), String> {
    match direction {
        "sourceToTarget" => Ok((src_uid, src_sid, tgt_uid, tgt_sid)),
        "targetToSource" => Ok((tgt_uid, tgt_sid, src_uid, src_sid)),
        other => Err(format!(
            "同步方向「{other}」不被识别（只认 sourceToTarget / targetToSource / from:<uid> / from:<uid>@<uid>）"
        )),
    }
}

/// 「以谁为准」→ **成对清单**（每组可能不止一对）。
///
/// `direction` 的三种写法：
/// * `sourceToTarget` / `targetToSource`：按关联组的规范角色（`linked_at` 最早的为源），
///   只在**两端**之间同步 —— 切号后的分叉提醒走这条。
/// * `from:<uid>`：显式指定「以这个账号的副本为准」，一次覆盖组内**其它全部**成员。
/// * `from:<uid>@<uid>`：以第一个为准，**只覆盖第二个这一份**（切号时用：
///   把当前账号的内容写到要切过去的那个账号，不牵连组里的第三份）。
///
/// ⚠️⚠️ 为什么必须有 `from:`：3 份以上的关联组用两端写法表达不出「以第三份为准」，
/// 而 `group_members` 里唯一的 `role == "target"` 只是**列表里第一个非源成员** ——
/// 旧实现 `.find(role == "target")` 会把第三个账号静默漏掉（点了「同步」看着成功、
/// 那份却仍是旧的）。
///
/// ⚠️⚠️ 为什么必须有 `@` 这一半：切号流程曾经传 `to_target`，而这里只认两端方向词 ⇒
/// 100% 报「未知同步方向: to_target」，一组都没同步，可「新建副本」那条路照常成功，
/// 界面于是出现「切换成功 / 但会话没同步上」这种自相矛盾的提示（2026-12-01 用户截图）。
/// 切号时必须精确到「源 → 目标这一份」，不能用 `from:` 波及第三份。
fn plan_pairs(
    client_key: &str,
    links: &[crate::modules::trae_session_links::GroupMemberView],
    direction: &str,
) -> Result<Vec<(String, String, String, String)>, String> {
    if let Some(want) = direction.strip_prefix("from:") {
        let (from_part, kept_part) = match want.split_once('@') {
            Some((f, k)) => (f.trim(), Some(k.trim())),
            None => (want.trim(), None),
        };
        if from_part.is_empty() {
            return Err("同步方向缺少账号 uid（应为 from:<uid> 或 from:<uid>@<uid>）".into());
        }
        let from = find_member(client_key, links, from_part)
            .ok_or_else(|| format!("这个账号（{from_part}）不在这条关联里，刷新后再试"))?;
        // 指定了「只覆盖哪一份」就只写它；没指定就覆盖其它全部。
        let kepts: Vec<&crate::modules::trae_session_links::GroupMemberView> = match kept_part {
            Some(k) => {
                if k.is_empty() {
                    return Err("同步方向里的目标账号是空的（from:<uid>@<uid>）".into());
                }
                let kept = find_member(client_key, links, k)
                    .ok_or_else(|| format!("目标账号（{k}）不在这条关联里，刷新后再试"))?;
                vec![kept]
            }
            None => links.iter().filter(|m| m.uid != from.uid).collect(),
        };
        let pairs: Vec<(String, String, String, String)> = kepts
            .into_iter()
            .filter(|m| m.uid != from.uid)
            .map(|m| {
                (
                    from.uid.clone(),
                    from.session_id.clone(),
                    m.uid.clone(),
                    m.session_id.clone(),
                )
            })
            .collect();
        if pairs.is_empty() {
            return Err("组里只有这一份副本（或来源与目标是同一份），没有可覆盖的对象".into());
        }
        return Ok(pairs);
    }
    let (src_uid, src_sid) = links
        .iter()
        .find(|m| m.role == "source")
        .map(|m| (m.uid.clone(), m.session_id.clone()))
        .ok_or("关联组缺少源成员")?;
    let (tgt_uid, tgt_sid) = links
        .iter()
        .find(|m| m.role == "target")
        .map(|m| (m.uid.clone(), m.session_id.clone()))
        .ok_or("关联组缺少目标成员")?;
    Ok(vec![plan_roles(src_uid, src_sid, tgt_uid, tgt_sid, direction)?])
}

/// 在组成员里按 uid 找一个，**容忍两种 uid 写法**（内部 id ↔ 库内真实 uid）。
///
/// 比较口径只有 [`trae_session_links::uid_aliases`] 一处（切号时前端传哪种都可能）。
/// 返回的成员仍是 store 里的原始 uid —— 后续归属校验要用它，不许拿请求里的写法替代。
fn find_member<'a>(
    client_key: &str,
    links: &'a [crate::modules::trae_session_links::GroupMemberView],
    want: &str,
) -> Option<&'a crate::modules::trae_session_links::GroupMemberView> {
    if let Some(m) = links.iter().find(|m| m.uid == want) {
        return Some(m);
    }
    let alts = crate::modules::trae_session_links::uid_aliases(client_key, want);
    links.iter().find(|m| alts.iter().any(|a| a == &m.uid))
}

fn sync_groups_inner(
    client_key: &str,
    requests: &[(String, String)],
    on_log: Option<&dyn Fn(&str)>,
) -> Result<BatchSyncResult, String> {
    sync_groups_inner_ex(client_key, requests, on_log, false)
}

/// [`sync_groups_inner`] 的可控版本：`already_stopped` = 调用方已结束客户端、
/// 并由调用方负责拉起（切号流程用，避免「切个号重启两次」）。
fn sync_groups_inner_ex(
    client_key: &str,
    requests: &[(String, String)],
    on_log: Option<&dyn Fn(&str)>,
    already_stopped: bool,
) -> Result<BatchSyncResult, String> {
    let log = |m: &str| {
        if let Some(cb) = on_log {
            cb(m);
        }
    };
    if requests.is_empty() {
        return Err("没有指定要同步的关联组".into());
    }
    let Some(client) = get_client(client_key) else {
        return Err(format!("未知客户端: {client_key}"));
    };

    // 归属校验只读一次会话库 —— 别每组调两次 `session_owner_uid`，
    // 那会按组数重复整库解密（N 组 ⇒ 2N 次全量解密）。
    //
    // ⚠️⚠️ 读之前必须先把快照刷新到实时库：这里拿旧快照去判「会话还在不在预期账号下」，
    // 会把刚同步过的会话判成错位并整批中止；反过来也可能放过已经改归属的数据。
    // 刷不出来就中止 —— 这是写库操作，不能拿过期数据做依据。
    crate::modules::trae_export::ensure_decrypted(client_key, None)
        .map_err(|e| format!("刷新会话快照失败，已中止同步（不会改动任何数据）：{e}"))?;
    let probe = open_decrypted(client_key).map_err(|e| format!("打开会话库失败: {e}"))?;
    let owner_of = |sid: &str| -> Option<String> {
        let v: rusqlite::types::Value = probe
            .query_row(
                "SELECT p.user_id FROM chat_session s JOIN project p ON s.project_id = p.project_id \
                 WHERE s.session_id = ?",
                params![sid],
                |r| r.get(0),
            )
            .ok()?;
        match v {
            rusqlite::types::Value::Text(s) => Some(s),
            rusqlite::types::Value::Integer(i) => Some(i.to_string()),
            _ => None,
        }
    };

    let mut plans: Vec<SyncPlan> = Vec::with_capacity(requests.len());
    for (group_id, direction) in requests {
        // 1) 定位关联组的成员（多账号组的成员数可以 > 2）
        let links = crate::modules::trae_session_links::group_members(client_key, group_id)?
            .ok_or_else(|| format!("没有找到关联组 {group_id}"))?;
        // 2) 方向 → 成对清单。`from:<uid>` 会展开成「以它为准覆盖其它每一份」，
        //    所以一个关联组可能贡献多个 plan（旧的「同组只许出现一次」检查必须放宽）。
        let pairs = plan_pairs(client_key, &links, direction)
            .map_err(|e| format!("关联组 {group_id}：{e}"))?;
        for (from_uid, from_sid, kept_uid, kept_sid) in pairs {
            if plans
                .iter()
                .any(|p| p.group_id == *group_id && p.kept_sid == kept_sid)
            {
                return Err(format!(
                    "关联组 {group_id}：目标会话 {kept_sid} 在本次同步里重复出现"
                ));
            }
            if from_sid == kept_sid {
                return Err(format!("关联组 {group_id}：两端是同一条会话，无需同步"));
            }
            //
            // ⚠️ 归属校验：**from 端按 from_uid 校验，kept 端按 kept_uid 校验**。
            //    这两个 uid 随 `direction` 互换 —— 一旦按 role 写死成「校验 src_uid」，
            //    跨账号（两端 uid 必然不同）的**每一次**同步都会被这一句判死。
            //    历史 bug：正是这个分支写反了，导致同步 100% 报「会话已不在预期账号下」。
            if owner_of(&from_sid).as_deref() != Some(from_uid.as_str()) {
                return Err(format!(
                    "关联组 {group_id}：较新一端的会话已不在预期账号下，请先刷新关联状态"
                ));
            }
            if owner_of(&kept_sid).as_deref() != Some(kept_uid.as_str()) {
                return Err(format!(
                    "关联组 {group_id}：被覆盖的会话已不在预期账号下，请先刷新关联状态"
                ));
            }
            log(&format!(
                "同步方向：{}（较新）→ {}（覆盖）",
                uid_suffix(&from_uid),
                uid_suffix(&kept_uid)
            ));
            plans.push(SyncPlan {
                group_id: group_id.clone(),
                direction: direction.clone(),
                from_sid,
                kept_uid,
                kept_sid,
            });
        }
    }
    // 同一批里两组若「互为来源 / 目标」，串行执行会让后一组读到前一组的写入结果。
    for p in &plans {
        if plans.iter().any(|q| q.group_id != p.group_id && q.from_sid == p.kept_sid) {
            return Err(format!(
                "关联组 {} 的目标会话同时是另一个组的拷贝源，无法在同一次同步里处理",
                p.group_id
            ));
        }
    }
    drop(probe);

    let dst_db = database_path(&client);
    if !dst_db.is_file() {
        return Err(format!("{} 在本机没有会话库", client.label));
    }

    // 2) 结束客户端（写库前提）—— ⚠️⚠️ T61：只碰它自己的程序，绝不碰承载方。
    //
    // `already_stopped` 时跳过：切号流程已经结束过客户端了，由它负责拉起。
    if already_stopped {
        log("客户端已由调用方结束（切号流程），本次只写库、不碰进程");
    } else {
        match stop_for_maintenance(&client, 20_000) {
            Ok(MaintenanceStop::NotRunning) => {}
            Ok(MaintenanceStop::NoOwnProgram) => log(&format!(
                "{} 已并入其他客户端、本机没有它自己的程序：不结束任何进程。",
                client.label
            )),
            Ok(MaintenanceStop::Stopped(n)) => {
                log(&format!("{} 正在运行，已结束 {n} 个进程，等待退出…", client.label));
            }
            Err(_) => return Err("客户端未能退出，无法写入数据库".into()),
        }
    }

    // 3) 密钥
    let enc_key_hex = match load_saved_key(client_key) {
        Some(k) => k,
        None => {
            log("没有存盘密钥，从进程内存扫描…");
            let scan = scan_for_key(client_key, &dst_db, None)
                .map_err(|e| format!("扫描密钥失败：{e}"))?;
            let k = scan.key.ok_or("未在客户端进程中找到有效密钥")?;
            save_key(client_key, &k)?;
            k
        }
    };
    {
        use std::io::Read;
        let mut page1 = [0u8; PAGE_SZ];
        std::fs::File::open(&dst_db)
            .map_err(|e| format!("打开库失败: {e}"))?
            .read_exact(&mut page1)
            .map_err(|e| format!("读首页失败: {e}"))?;
        let key = crate::modules::trae_decrypt::hex_to_bytes(&enc_key_hex);
        if !verify_page1_hmac(&key, &page1) {
            return Err("密钥不匹配（可能已重新登录），请重新扫描密钥".into());
        }
    }

    // 4) 解密目标库 → 明文副本（orig 留作增量比对基准）
    let work = crate::modules::trae_export::work_dir("import_tmp")
        .join(format!("{client_key}-sync-{}.db", chrono::Local::now().timestamp()));
    std::fs::create_dir_all(work.parent().unwrap_or(Path::new(".")))
        .map_err(|e| format!("创建工作目录失败: {e}"))?;
    let orig_plain = work.join("target-orig.db");
    let plain = work.join("target-plain.db");
    log("解密为明文副本…");
    let rep = decrypt_database(&dst_db, &enc_key_hex, &orig_plain, Some(&|m| log(&format!("   {m}"))))?;
    log(&format!("{} 页 / {} 表", rep.pages, rep.tables.len()));
    patch_reserved_field(&orig_plain)?;
    std::fs::copy(&orig_plain, &plain).map_err(|e| format!("复制明文副本失败: {e}"))?;
    patch_reserved_field(&plain)?;

    // 4b) 合并 WAL 中**已提交但未 checkpoint** 的帧。
    //
    // ⚠️ 不做这一步就一定会丢数据：同步随后会删掉 WAL/SHM，而客户端是 WAL 模式，
    //    刚写下的最新消息很可能还只在 WAL 里 ⇒ 只解密主库等于拿到一份陈旧内容，
    //    再删 WAL 就把它们永久抹掉。删除路径（`delete_sessions_core` 第 3 步）早就有
    //    这一步，同步路径此前漏了。
    // ⚠️ `orig_plain` **保持纯解密、不合并** —— 它是增量回写的逐页比对基准，必须与
    //    加密库的真实内容一一对应；只有工作副本 `plain` 带上 WAL 的新内容，
    //    这些页才会被判为「已变动」而重写进新库。
    {
        let wal = dst_db.with_extension("db-wal");
        let merged = crate::modules::trae_delete::merge_wal_into_plain(&plain, &wal, &enc_key_hex)
            .map_err(|e| format!("合并 WAL 失败: {e}"))?;
        if merged > 0 {
            log(&format!("已合并 WAL 中 {merged} 个已提交页面帧（防止丢失未落盘的最新改动）"));
            // 合并可能覆盖首页，reserved 字段要重新补一次。
            patch_reserved_field(&plain)?;
        }
    }

    // 5) 就地更新：每组删掉陈旧那条的全部行，再以**同一个 id** 写入新内容。
    //
    // ⚠️ 两步必须在同一个连接 / 同一次回写里完成，否则中途失败会留下
    // 「旧的已删、新的没写」的空洞会话。
    // ⚠️ `dst_uid` 取 kept 一侧（已在计划里随 direction 算好）—— 覆盖后的会话归属
    // **跟随被覆盖的那条**，同步只换内容，不该改变会话在账号间的归属。
    let conn = Connection::open(&plain).map_err(|e| format!("打开明文副本失败: {e}"))?;
    let mut outcomes: Vec<SyncOutcome> = Vec::with_capacity(plans.len());
    let mut failures: Vec<(String, String)> = Vec::new();
    for plan in &plans {
        // 每组一个 SAVEPOINT：失败只回滚这一组，**不让一条坏数据把整批拖死**。
        // 没有它就不能「继续下一组」—— 旧的已删、新的没写会留下空壳会话。
        let savepoint = "sync_one_group";
        if let Err(e) = conn.execute(&format!("SAVEPOINT {savepoint}"), []) {
            return Err(format!("开启分组保存点失败（未改动任何数据）：{e}"));
        }
        let one: Result<(usize, usize), String> = (|| {
            let removed = crate::modules::trae_delete::delete_rows_in_conn(&conn, &plan.kept_sid)?;
            log(&format!("已清除陈旧副本 {} 的 {removed} 行", plan.kept_sid));
            let opts = CopyOpts {
                dst_uid: Some(plan.kept_uid.clone()),
                same_db: true,
                // 固定 id ⇒ 写回来的还是原来那条，客户端里的位置不变。
                new_sid: Some(plan.kept_sid.clone()),
            };
            let written = match copy_session(&conn, &conn, &plan.from_sid, &opts, Some(&log)) {
                Ok(Some((n, out_sid))) => {
                    debug_assert_eq!(out_sid, plan.kept_sid);
                    n
                }
                Ok(None) => {
                    return Err("写入失败：目标 id 仍被占用（清除不彻底）".to_string())
                }
                Err(e) => return Err(format!("写入新内容失败：{e}")),
            };
            log(&format!("已写入 {written} 行（会话 id 保持 {}）", plan.kept_sid));
            Ok((removed, written))
        })();
        match one {
            Ok((removed, written)) => {
                let _ = conn.execute(&format!("RELEASE {savepoint}"), []);
                outcomes.push(SyncOutcome {
                    group_id: plan.group_id.clone(),
                    direction: plan.direction.clone(),
                    kept_sid: plan.kept_sid.clone(),
                    from_sid: plan.from_sid.clone(),
                    removed_rows: removed,
                    written_rows: written,
                });
            }
            Err(e) => {
                let _ = conn.execute(&format!("ROLLBACK TO {savepoint}"), []);
                let _ = conn.execute(&format!("RELEASE {savepoint}"), []);
                log(&format!("关联组 {} 同步失败（已回滚这一组，其它组继续）：{e}", plan.group_id));
                failures.push((plan.group_id.clone(), e));
            }
        }
    }

    // 一组都没成功 ⇒ 这不是「成功 0 组」，是**整批失败**，必须报错。
    if outcomes.is_empty() {
        let detail = failures
            .iter()
            .map(|(g, e)| format!("{g}：{e}"))
            .collect::<Vec<_>>()
            .join("；");
        return Err(if detail.is_empty() {
            "没有可同步的关联组".to_string()
        } else {
            format!("全部 {0} 组都同步失败，未写入任何数据：{detail}", failures.len())
        });
    }

    // 顺手对齐工程归属（T29 的历史脏数据规则，同样适用于就地重建的这条）。
    let _ = conn.execute(
        "UPDATE session_project SET project_id = (\
             SELECT s.project_id FROM chat_session s \
             WHERE s.session_id = session_project.session_id\
         ) \
         WHERE EXISTS (\
             SELECT 1 FROM chat_session s \
             WHERE s.session_id = session_project.session_id \
               AND ifnull(s.project_id, '') <> ifnull(session_project.project_id, '')\
         )",
        [],
    );
    let plain_sessions: i64 = conn
        .query_row("SELECT count(*) FROM chat_session", [], |r| r.get(0))
        .unwrap_or(0);
    conn.close().map_err(|(_, e)| format!("关闭明文副本失败: {e}"))?;

    // 6) 增量加密回写
    let new_db = work.join("target-new.db");
    log("增量加密回写（只重写变动页）…");
    let stats = write_db_incremental_with(
        &enc_key_hex,
        &dst_db,
        Some(&orig_plain),
        &plain,
        &new_db,
        Some(&|m| log(&format!("   {m}"))),
    )?;
    log(&format!(
        "回写完成：{} 页，重写 {} 页，耗时 {:.2} s",
        stats.pages,
        stats.changed_pages,
        stats.elapsed_ms as f64 / 1000.0
    ));
    let pages = stats.pages;

    // 7) 备份原库（统一出口，可在设置里关掉）→ 原子替换
    //
    // ⚠️ 目录名走 `entry_name`：旧名 `{client}-sync-{ts}` 会被保留策略拆成 owner `{client}-sync`，
    //    与 `{client}` 那一组**分成两组** ⇒ 两边的「最新一批」永不清，实际留存量翻倍。
    let bdir = crate::modules::trae_export::import_backup_dir();
    let backup_dir = bdir.join(crate::modules::trae_backup::entry_name(
        client_key,
        "sync",
        &crate::modules::trae_backup::new_stamp(),
    ));
    let backup_mode = {
        let out = match crate::modules::trae_backup::snapshot_before_write(
            &dst_db,
            &new_db,
            &backup_dir,
            client_key,
            "sync",
            "差异同步前的整库备份",
        ) {
            Ok(out) => out,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&work);
                return Err(format!("备份原库失败，已中止同步：{e}"));
            }
        };
        log(&format!("   {}", crate::modules::trae_backup::describe(&out)));
        out.get("mode").and_then(Value::as_str).unwrap_or("?").to_string()
    };
    // ⚠️ `-wal` / `-shm` 由 `swap_in_place` 连同旧库一起移走清掉，这里不手动删。
    if let Err(e) = crate::modules::trae_backup::swap_in_place(&new_db, &dst_db) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!("替换失败（原库未被改动）：{e}"));
    }

    // 8) 轻量自检
    let new_size = std::fs::metadata(&dst_db).map_err(|e| format!("读新库大小失败: {e}"))?.len();
    if new_size != pages * PAGE_SZ as u64 {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!("自检失败：新库大小 {new_size} ≠ {pages} 页 × {PAGE_SZ}（已保留备份）"));
    }
    {
        use std::io::Read;
        let mut h = [0u8; PAGE_SZ];
        std::fs::File::open(&dst_db)
            .map_err(|e| format!("打开新库失败: {e}"))?
            .read_exact(&mut h)
            .map_err(|e| format!("读新库首页失败: {e}"))?;
        let key = crate::modules::trae_decrypt::hex_to_bytes(&enc_key_hex);
        if !verify_page1_hmac(&key, &h) {
            let _ = std::fs::remove_dir_all(&work);
            return Err("自检失败：新库首页 HMAC 不通过（已保留备份）".into());
        }
    }
    let _ = std::fs::remove_dir_all(&work);
    log(&format!("自检通过：新库 {pages} 页，会话 {plain_sessions} 个"));

    let (pruned, pruned_bytes) =
        crate::modules::trae_export::prune_with_policy(&crate::modules::trae_export::import_backup_dir());
    if pruned > 0 {
        log(&format!(
            "已清理 {pruned} 个旧备份，回收 {:.1} MB（按设置里的整库备份保留策略）",
            pruned_bytes as f64 / 1_048_576.0
        ));
    }

    // 9) 重启客户端
    //
    // ⚠️ `already_stopped` 时**不重启**：切号流程在写登录态之后才拉起客户端，
    // 这里若抢先 launch，会用**旧登录态**起实例，把刚写好的登录态盖掉。
    let relaunched = if already_stopped {
        log(&format!(
            "同步完成（{} 个关联组）；客户端由切号流程统一拉起（本次不重启）",
            outcomes.len()
        ));
        false
    } else {
        match launch(client_key) {
            Ok(_) => {
                log(&format!(
                    "同步完成（{} 个关联组），已自动重启客户端",
                    outcomes.len()
                ));
                true
            }
            Err(e) => {
                log(&format!(
                    "同步完成（{} 个关联组），但自动重启客户端失败：{e}",
                    outcomes.len()
                ));
                false
            }
        }
    };

    Ok(BatchSyncResult {
        outcomes,
        failures,
        pages,
        relaunched,
        backup_dir,
        backup_mode,
    })
}

/// 备份目录清理（导入前旧临时目录）。
pub fn clean_stale_import_dirs() -> Result<(), String> {
    let dir = crate::modules::trae_export::work_dir("import_tmp");
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| format!("清理导入临时目录失败: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 把源码按「顶层函数」切段（用于静态护栏扫描）。
    ///
    /// ⚠️ **必须剔掉注释行**：否则把调用注释掉就能骗过护栏
    /// （`// merge_live_wal_into(...)` 仍含子串）—— 这一点已被负向测试坐实过。
    fn split_fn_bodies(src: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut cur: Option<String> = None;
        for line in src.lines() {
            let starts_fn = ["pub fn ", "fn ", "pub async fn ", "async fn "]
                .iter()
                .any(|p| line.starts_with(p));
            if starts_fn {
                if let Some(b) = cur.take() {
                    out.push(b);
                }
                cur = Some(String::new());
            }
            let trimmed = line.trim_start();
            let is_comment = trimmed.starts_with("//");
            if let Some(b) = cur.as_mut() {
                if !is_comment {
                    b.push_str(line);
                    b.push('\n');
                }
            }
        }
        if let Some(b) = cur {
            out.push(b);
        }
        out
    }

    /// ⚠️ **结构护栏：任何会毁掉实时库 WAL 的写路径，必须先合并 WAL。**
    ///
    /// 客户端是 WAL 模式，写入几乎全在 `database.db-wal` 里（主库文件字节往往纹丝不动）。
    /// 一条写路径若「只解密主库 → 改明文 → 回写 → 删 WAL」，就会把客户端**刚写下、还没落盘**
    /// 的内容永久抹掉 —— 表现是「复制/同步之后，客户端里刚聊的那几轮凭空消失」。
    ///
    /// 删除路径（`delete_sessions_core`）与同步路径（`sync_groups_inner`）一直有这一步；
    /// **复制（`import_sessions`）与自愈（`heal_session_projects`）曾经漏掉**（T32 补）。
    ///
    /// ⚠️⚠️ **T66 起「销毁 WAL」有两种形态**，只查旧的那种会让护栏**静默失效**：
    /// 1. 就地 `remove_file(&wal)`（老写法）；
    /// 2. 调 `trae_backup::swap_in_place()` —— 它会把 `-wal` / `-shm` **连同旧库一起移走清掉**，
    ///    所以调用方**一次 `remove_file` 都不写**，却照样把 WAL 毁了。
    /// 两种都要扫，而且**都**必须先合并 WAL。
    ///
    /// （`trae_backup.rs` 自己**不在扫描清单里**：`swap_in_place` / `restore_inner` 就是执行者，
    /// 合并义务落在调用方；把执行者也纳入会让护栏恒假。）
    #[test]
    fn every_wal_destroying_write_path_merges_wal_first() {
        let files: [(&str, &str); 4] = [
            ("trae_import.rs", include_str!("trae_import.rs")),
            ("trae_delete.rs", include_str!("trae_delete.rs")),
            // ⚠️ T66 补：这两条链路一直在合并 WAL，却从来没被护栏看过。
            ("trae_session_edit.rs", include_str!("trae_session_edit.rs")),
            ("workbuddy_import.rs", include_str!("workbuddy_import.rs")),
        ];
        // ⚠️⚠️ 判据字符串**必须拼出来**，不许在源码里写成完整字面量 ——
        //     `split_fn_bodies` 会把缩进的函数体并进「它前面那个顶层函数」，
        //     而 `mod tests` 里的缩进 `fn` 不是顶层函数 ⇒ **本用例自己的源码会被当成
        //     某个写路径的函数体**。写成完整字面量就会让命中数凭空 +1，
        //     而且会「顺手」命中旁边的 merge 字面量 ⇒ 护栏依然通过，却全是假的。
        let needle_wal_rm = concat!("remove_file(&", "wal)");
        let needle_swap = concat!("swap_in_place", "(");
        let merge_calls = [
            concat!("merge_wal_into_plain", "("),
            concat!("merge_live_wal_into", "("),
        ];
        let mut checked = 0usize;
        for (name, src) in files {
            for body in split_fn_bodies(src) {
                let destroys_wal = body.contains(needle_wal_rm) || body.contains(needle_swap);
                if !destroys_wal {
                    continue;
                }
                checked += 1;
                let head: Vec<&str> = body.lines().take(1).collect();
                assert!(
                    merge_calls.iter().any(|c| body.contains(c)),
                    "⚠️ {name} 的 `{}` 销毁了实时库 WAL（就地删 或 换库位），却没有先合并 WAL \
                     ⇒ 会永久丢掉客户端未 checkpoint 的写入。\
                     请在解密明文后、改动前调用 `merge_wal_into_plain` / `merge_live_wal_into`。",
                    head.first().unwrap_or(&"<未知函数>")
                );
            }
        }
        assert_eq!(
            checked, 11,
            "护栏失效或写路径数量变了：只扫到 {checked} 处「会毁掉 WAL」的写路径，预期 11 处\
             （删除 / 会话编辑 / WorkBuddy 导入 / Trae 导入 / 会话复制 / 分组同步 / \
               项目修复 heal_session_projects / token 修复 heal_zero_token_usage / 通用写 apply_sql / \
               账号归属修复 heal_project_uid / 多目标批量导入 import_sessions_multi_targets）。\
             新增写路径请一起加进来，别让护栏悄悄漏掉它。"
        );
    }

    /// 页级加密 ↔ 解密 round-trip：
    /// 合成 SQLCipher 明文页（尾部保留区清零）→ 加密 → 首页 HMAC 自检通过
    /// （页号按 4 字节参与 HMAC，与真实 SQLCipher 一致）→ 解密回字节级一致。
    #[test]
    fn roundtrip_sqlcipher_page() {
        let enc_key = {
            let mut r = [0u8; KEY_SZ];
            getrandom::getrandom(&mut r).unwrap();
            r
        };
        let salt = {
            let mut r = [0u8; SALT_SZ];
            getrandom::getrandom(&mut r).unwrap();
            r
        };
        let mac_key = derive_mac_key(&enc_key, &salt);
        for pgno in [1u64, 2, 5, 100] {
            // 合成明文页：伪随机内容，尾部保留区清零（SQLCipher 明文页特征）
            let mut plain = [0u8; PAGE_SZ];
            for (i, b) in plain.iter_mut().enumerate() {
                *b = ((i as u64) % 251) as u8;
            }
            plain[USABLE_SZ..].fill(0);
            let enc = encrypt_sqlcipher_page(&enc_key, &mac_key, salt, pgno, &plain).unwrap();
            // 首页 HMAC 必须通过（u32 页号约定）
            if pgno == 1 {
                assert!(verify_page1_hmac(&enc_key, &enc), "页 1 HMAC 自检失败");
            }
            let dec = crate::modules::trae_decrypt::decrypt_page(&enc_key, &enc, pgno);
            if pgno == 1 {
                // 页 1 前 16 字节以标准 SQLite 头重建，其余应逐字节还原
                assert_eq!(&dec[..16], b"SQLite format 3\x00");
                assert_eq!(&dec[16..], &plain[16..], "页 {pgno} round-trip 内容不一致");
            } else {
                assert_eq!(&dec[..USABLE_SZ], &plain[..USABLE_SZ], "页 {pgno} round-trip 内容不一致");
            }
        }
    }

    // -----------------------------------------------------------------------
    // 并行解密 / 增量回写
    // -----------------------------------------------------------------------

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("wb_{tag}_{n}"));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn random_key_hex() -> String {
        let mut r = [0u8; KEY_SZ];
        getrandom::getrandom(&mut r).unwrap();
        r.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// 合成一个「像 SQLCipher 明文页」的页：内容与页号相关，尾部保留区清零。
    fn synth_page(pgno: u64, seed: u64) -> [u8; PAGE_SZ] {
        let mut p = [0u8; PAGE_SZ];
        for (i, b) in p.iter_mut().enumerate() {
            *b = (pgno
                .wrapping_mul(1_000_003)
                .wrapping_add(i as u64)
                .wrapping_mul(2_654_435_761)
                .wrapping_add(seed)) as u8;
        }
        p[USABLE_SZ..].fill(0);
        p
    }

    /// 合成多页明文库（页 1 带标准 SQLite 头）。
    fn synth_plain(pages: u64, seed: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(pages as usize * PAGE_SZ);
        for pgno in 1..=pages {
            out.extend_from_slice(&synth_page(pgno, seed));
        }
        out[..16].copy_from_slice(b"SQLite format 3\x00");
        out
    }

    #[test]
    fn decrypt_database_parallel_restores_every_page() {
        // 24 页 > 并行度上限（8），分块边界与块内连续偏移都被覆盖
        let dir = tmp_dir("dec_mt");
        let plain = synth_plain(24, 7);
        let p_plain = dir.join("plain.db");
        let p_enc = dir.join("enc.db");
        let p_out = dir.join("out.db");
        std::fs::write(&p_plain, &plain).unwrap();

        let key = random_key_hex();
        encrypt_db_file(&key, &p_plain, &p_enc, None).unwrap();
        let rep =
            crate::modules::trae_decrypt::decrypt_database(&p_enc, &key, &p_out, None).unwrap();
        assert_eq!(rep.pages, 24);
        assert_eq!(
            std::fs::read(&p_out).unwrap(),
            plain,
            "并行解密必须与原明文逐字节一致（分块不能错位）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // 同库多会话复制：每个会话必须各自生成新 id
    // -----------------------------------------------------------------------

    /// ⚠️⚠️ 目标库有 UNIQUE、源库没有时，重复的消息引用不许把整条会话搞挂。
    ///
    /// 2026-10-24 用户实测：批量复制 600 条，其中一条报
    /// `UNIQUE constraint failed: chat_turn.response_message_id`，本机复现不出来。
    /// 成因是**两条会话引用了同一条消息**（源库允许，目标库的 UNIQUE 不允许），
    /// 于是第一条占住、第二条撞约束，整条会话复制失败。
    ///
    /// 现在的行为：冲突的那一列置 NULL，轮次行与会话都保留（置空 = 「这一轮没有对应
    /// 消息」，比留一个指向别人消息的假引用安全，也比整条会话丢掉强）。
    #[test]
    fn duplicate_turn_refs_are_nulled_instead_of_failing_the_copy() {
        let dir = std::env::temp_dir().join(format!("ts-turnref-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src_p = dir.join("src.db");
        let dst_p = dir.join("dst.db");

        let ddl = "CREATE TABLE chat_session (
                 session_id TEXT PRIMARY KEY, session_title TEXT, project_id TEXT,
                 created_at TEXT, updated_at TEXT, last_unread_turn_id TEXT);
             CREATE TABLE chat_message (
                 message_id TEXT PRIMARY KEY, session_id TEXT, turn_id TEXT,
                 role TEXT, content TEXT, reply_to_message_id TEXT, response_message_id TEXT);
             CREATE TABLE chat_message_general (
                 message_id TEXT PRIMARY KEY, session_id TEXT, turn_id TEXT, role TEXT, content TEXT);
             CREATE TABLE chat_message_task (
                 message_id TEXT PRIMARY KEY, session_id TEXT, turn_id TEXT, role TEXT, content TEXT);
             CREATE TABLE chat_turn (
                 turn_id TEXT PRIMARY KEY, session_id TEXT, conversation_id TEXT,
                 created_at TEXT, reply_to_message_id TEXT, response_message_id TEXT);
             CREATE TABLE session_project (session_id TEXT, project_id TEXT);
             CREATE TABLE agent_run (
                 agent_run_id TEXT PRIMARY KEY, session_id TEXT, parent_run_id TEXT,
                 turn_id TEXT, status TEXT);";
        for p in [&src_p, &dst_p] {
            let c = Connection::open(p).unwrap();
            c.execute_batch(ddl).unwrap();
        }
        // 只有**目标库**有 UNIQUE —— 这正是用户那台机器的形态（客户端版本不同）
        Connection::open(&dst_p)
            .unwrap()
            .execute_batch("CREATE UNIQUE INDEX ux_turn_resp ON chat_turn(response_message_id);")
            .unwrap();

        let src = Connection::open(&src_p).unwrap();
        for sid in ["s1", "s2"] {
            src.execute(
                "INSERT INTO chat_session (session_id, session_title) VALUES (?1, ?1)",
                params![sid],
            )
            .unwrap();
            src.execute(
                "INSERT INTO chat_message (message_id, session_id, role, content) \
                 VALUES (?1, ?2, 'assistant', 'x')",
                params![format!("msg-{sid}"), sid],
            )
            .unwrap();
            src.execute(
                "INSERT INTO chat_turn (turn_id, session_id, reply_to_message_id, response_message_id) \
                 VALUES (?1, ?2, 'shared-reply', 'shared-resp')",
                params![format!("t-{sid}"), sid],
            )
            .unwrap();
        }

        let dst = Connection::open(&dst_p).unwrap();
        // 跨库复制：id 原样带过去 —— 两条会话的轮次就会抢同一个 response_message_id
        let opts = CopyOpts::cross_db_for(None);
        copy_session(&src, &dst, "s1", &opts, None)
            .unwrap()
            .expect("s1 应当复制成功");
        copy_session(&src, &dst, "s2", &opts, None)
            .unwrap()
            .expect("s2 不许因为一个重复引用就整条失败");

        let rows: Vec<(String, Option<String>, Option<String>)> = dst
            .prepare(
                "SELECT session_id, reply_to_message_id, response_message_id \
                 FROM chat_turn ORDER BY session_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows.len(), 2, "两条会话的轮次都要在：{rows:?}");
        assert_eq!(rows[0].0, "s1");
        assert_eq!(rows[0].1.as_deref(), Some("shared-reply"), "先来的照原样写入");
        assert_eq!(rows[0].2.as_deref(), Some("shared-resp"));
        assert_eq!(rows[1].0, "s2", "后来的会话本身也要复制进去");
        assert_eq!(rows[1].1, None, "重复的 reply 引用要置空");
        assert_eq!(rows[1].2, None, "重复的 response 引用要置空");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2026-12-31 用户实测：一键互通复制会话 `6a3f79b0…` 整条失败，报
    /// `NOT NULL constraint failed: chat_turn.reply_to_message_id`。
    /// 成因：目标库（新版客户端）的 chat_turn 引用列带 NOT NULL，而旧护栏
    /// 对「撞占用的引用」一律置 NULL —— 在这种库里等于把整条会话炸掉。
    /// 现在的行为：NOT NULL 列改发全新占位 id（非空、不撞 UNIQUE、指向不存在的消息）。
    #[test]
    fn notnull_turn_refs_get_placeholder_ids_instead_of_failing() {
        let dir = std::env::temp_dir().join(format!("ts-turnnn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src_p = dir.join("src.db");
        let dst_p = dir.join("dst.db");

        let ddl = "CREATE TABLE chat_session (
                 session_id TEXT PRIMARY KEY, session_title TEXT, project_id TEXT,
                 created_at TEXT, updated_at TEXT, last_unread_turn_id TEXT);
             CREATE TABLE chat_message (
                 message_id TEXT PRIMARY KEY, session_id TEXT, turn_id TEXT,
                 role TEXT, content TEXT, reply_to_message_id TEXT, response_message_id TEXT);
             CREATE TABLE chat_message_general (
                 message_id TEXT PRIMARY KEY, session_id TEXT, turn_id TEXT, role TEXT, content TEXT);
             CREATE TABLE chat_message_task (
                 message_id TEXT PRIMARY KEY, session_id TEXT, turn_id TEXT, role TEXT, content TEXT);
             CREATE TABLE chat_turn (
                 turn_id TEXT PRIMARY KEY, session_id TEXT, conversation_id TEXT,
                 created_at TEXT,
                 reply_to_message_id TEXT NOT NULL,
                 response_message_id TEXT NOT NULL);
             CREATE TABLE session_project (session_id TEXT, project_id TEXT);
             CREATE TABLE agent_run (
                 agent_run_id TEXT PRIMARY KEY, session_id TEXT, parent_run_id TEXT,
                 turn_id TEXT, status TEXT);";
        for p in [&src_p, &dst_p] {
            let c = Connection::open(p).unwrap();
            c.execute_batch(ddl).unwrap();
        }
        // 目标库再加 UNIQUE（新版客户端两者都有）——占位 id 必须同时躲开两者。
        Connection::open(&dst_p)
            .unwrap()
            .execute_batch(
                "CREATE UNIQUE INDEX ux_turn_reply ON chat_turn(reply_to_message_id);
                 CREATE UNIQUE INDEX ux_turn_resp ON chat_turn(response_message_id);",
            )
            .unwrap();

        let src = Connection::open(&src_p).unwrap();
        for sid in ["s1", "s2"] {
            src.execute(
                "INSERT INTO chat_session (session_id, session_title) VALUES (?1, ?1)",
                params![sid],
            )
            .unwrap();
            src.execute(
                "INSERT INTO chat_message (message_id, session_id, role, content) \
                 VALUES (?1, ?2, 'assistant', 'x')",
                params![format!("msg-{sid}"), sid],
            )
            .unwrap();
            // 两条会话引用同一条会话外消息（悬空引用）——mid_map 改写不中，
            // 源 id 原样带进目标库，第二条就撞占用。
            src.execute(
                "INSERT INTO chat_turn (turn_id, session_id, reply_to_message_id, response_message_id) \
                 VALUES (?1, ?2, 'dangling-reply', 'dangling-resp')",
                params![format!("t-{sid}"), sid],
            )
            .unwrap();
        }

        let dst = Connection::open(&dst_p).unwrap();
        let opts = CopyOpts::cross_db_for(None);
        copy_session(&src, &dst, "s1", &opts, None)
            .unwrap()
            .expect("s1 应当复制成功");
        copy_session(&src, &dst, "s2", &opts, None)
            .unwrap()
            .expect("s2 不许因为 NOT NULL 约束整条失败");

        let rows: Vec<(String, Option<String>, Option<String>)> = dst
            .prepare(
                "SELECT session_id, reply_to_message_id, response_message_id \
                 FROM chat_turn ORDER BY session_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows.len(), 2, "两条会话的轮次都要在：{rows:?}");
        assert_eq!(rows[0].0, "s1");
        assert_eq!(
            rows[0].1.as_deref(),
            Some("dangling-reply"),
            "先来的照原样写入"
        );
        let (rep2, resp2) = (&rows[1].1, &rows[1].2);
        assert!(rep2.is_some() && resp2.is_some(), "NOT NULL 列不许置空");
        assert_ne!(
            rep2.as_deref(),
            Some("dangling-reply"),
            "占位 id 必须躲开已占用的引用"
        );
        assert_ne!(rep2.as_deref(), resp2.as_deref(), "两个占位 id 互不相同");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 建一个最小的真实 Trae 结构库（chat_session + project + chat_message）。
    ///
    /// `copy_session` 会按「源/目标列交集」逐表复制，交集为空就跳过，
    /// 所以只有它**无条件查询**的表必须建出来：`chat_session`、`chat_message`。
    /// 其余（chat_turn / agent_run / history_v2 / …）不建也不会报错。
    fn make_trae_db(path: &std::path::Path, sessions: &[(&str, &str, &str)]) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE project (
                 project_id TEXT PRIMARY KEY,
                 user_id TEXT,
                 absolute_path TEXT
             );
             CREATE TABLE chat_session (
                 session_id TEXT PRIMARY KEY,
                 session_title TEXT,
                 project_id TEXT,
                 created_at TEXT,
                 updated_at TEXT,
                 last_unread_turn_id TEXT
             );
             CREATE TABLE chat_message (
                 message_id TEXT PRIMARY KEY,
                 session_id TEXT,
                 turn_id TEXT,
                 role TEXT,
                 content TEXT,
                 reply_to_message_id TEXT,
                 response_message_id TEXT
             );
             CREATE TABLE chat_message_general (
                 message_id TEXT PRIMARY KEY,
                 session_id TEXT,
                 turn_id TEXT,
                 role TEXT,
                 content TEXT
             );
             CREATE TABLE chat_message_task (
                 message_id TEXT PRIMARY KEY,
                 session_id TEXT,
                 turn_id TEXT,
                 role TEXT,
                 content TEXT
             );
             CREATE TABLE chat_turn (
                 turn_id TEXT PRIMARY KEY,
                 session_id TEXT,
                 conversation_id TEXT,
                 created_at TEXT
             );
             CREATE TABLE session_project (
                 session_id TEXT,
                 project_id TEXT
             );
             CREATE TABLE agent_run (
                 agent_run_id TEXT PRIMARY KEY,
                 session_id TEXT,
                 parent_run_id TEXT,
                 turn_id TEXT,
                 status TEXT
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project (project_id, user_id, absolute_path) VALUES ('p1','u1','/x')",
            [],
        )
        .unwrap();
        for (sid, title, updated) in sessions {
            conn.execute(
                "INSERT INTO chat_session (session_id, session_title, project_id, created_at, updated_at)
                 VALUES (?1, ?2, 'p1', ?3, ?3)",
                rusqlite::params![sid, title, updated],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO chat_message (message_id, session_id, turn_id, role, content)
                 VALUES (?1, ?2, 't1', 'user', 'hello')",
                rusqlite::params![format!("{sid}-m1"), sid],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO chat_message_general (message_id, session_id, turn_id, role, content)
                 VALUES (?1, ?2, 't1', 'user', 'hello')",
                rusqlite::params![format!("{sid}-g1"), sid],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO chat_message_task (message_id, session_id, turn_id, role, content)
                 VALUES (?1, ?2, 't1', 'user', 'hello')",
                rusqlite::params![format!("{sid}-k1"), sid],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO chat_turn (turn_id, session_id, conversation_id, created_at)
                 VALUES (?1, ?2, 'c1', ?3)",
                rusqlite::params![format!("{sid}-t1"), sid, updated],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_project (session_id, project_id) VALUES (?1, 'p1')",
                rusqlite::params![sid],
            )
            .unwrap();
        }
        conn.close().unwrap();
    }

    /// ⚠️ 回归护栏：复制时为**目标账号新建的工程**不许继承源工程的 `work_mode`。
    ///
    /// 实测（2026-10-29）：用户「全选 4 条复制到另一个账号」，只有 1 条活下来。
    /// 活下来的那条复用了目标账号**已有的**工程；另外 3 条各自新建了工程，
    /// 而这些新工程照抄了源工程的 `work_mode='work'` —— 客户端启动校验时不认
    /// 这种「普通目录 + work 模式」的工程，**连带把名下会话一起清空**：
    /// 关联表里 4 条记录都在，`chat_session` 只剩 1 条，工程成了 0 会话的孤儿。
    #[test]
    fn copied_project_drops_inherited_work_mode() {
        let src = Connection::open_in_memory().unwrap();
        let dst = Connection::open_in_memory().unwrap();
        for c in [&src, &dst] {
            c.execute_batch(
                "CREATE TABLE project(id INTEGER PRIMARY KEY, project_id TEXT, user_id TEXT, \
                    absolute_path TEXT, biz_project_id TEXT, work_mode TEXT, project_kind TEXT);\
                 CREATE TABLE chat_session(session_id TEXT, project_id TEXT);",
            )
            .unwrap();
        }
        src.execute(
            "INSERT INTO project VALUES(1,'p1','u1','c:\\Users\\x\\WorkBuddy\\a','b1','work','workspace')",
            [],
        )
        .unwrap();
        src.execute("INSERT INTO chat_session VALUES('s1','p1')", [])
            .unwrap();

        let new_pid = ensure_project_for(&src, &dst, "s1", "u2").unwrap();
        let (uid, wm, kind): (String, Option<String>, String) = dst
            .query_row(
                "SELECT user_id, work_mode, project_kind FROM project WHERE project_id=?1",
                rusqlite::params![new_pid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(uid, "u2", "归属必须改写为目标账号");
        assert_eq!(wm, None, "work_mode 必须为 NULL：普通目录不许标成 Work 模式工程");
        assert_eq!(kind, "workspace", "其余列的取值照常保真");
    }

    /// ⚠️ 回归护栏：同库复制**多个**会话时，每个会话都必须拿到各自的新 id。
    ///
    /// 曾经的缺陷：`new_sid` 在循环外 `native_hex_id()` 只生成一次、整批共用，
    /// 于是第二个会话插入时撞上第一个刚写入的同一个 id，冲突检查判定「已存在」，
    /// 返回 `Ok(None)` 被上层当成「跳过」→ **多选复制只有第一个成功，其余静默丢失**。
    #[test]
    fn same_db_multi_copy_generates_distinct_ids_per_session() {
        let dir = tmp_dir("same_db_multi");
        let src_db = dir.join("src.db");
        let dst_db = dir.join("dst.db");
        make_trae_db(
            &src_db,
            &[
                ("s1", "first", "2026-10-01 10:00:00"),
                ("s2", "second", "2026-10-02 10:00:00"),
                ("s3", "third", "2026-10-03 10:00:00"),
            ],
        );
        // 目标库先只有 project，没有会话
        make_trae_db(&dst_db, &[]);

        let src = Connection::open(&src_db).unwrap();
        let dst = Connection::open(&dst_db).unwrap();
        let opts = CopyOpts::same_db_for(Some("u2"));

        let mut out_ids: Vec<String> = Vec::new();
        for sid in ["s1", "s2", "s3"] {
            match copy_session(&src, &dst, sid, &opts, None) {
                Ok(Some((_n, out_sid))) => out_ids.push(out_sid),
                Ok(None) => panic!("会话 {sid} 被当成「已存在」跳过了——这正是那个 id 共用的 bug"),
                Err(e) => panic!("复制会话 {sid} 失败：{e}"),
            }
        }

        assert_eq!(out_ids.len(), 3, "三个会话都应当被复制");
        let uniq: std::collections::HashSet<&String> = out_ids.iter().collect();
        assert_eq!(uniq.len(), 3, "三个会话的目标 id 必须两两不同，实际为 {out_ids:?}");
        for id in &out_ids {
            assert_ne!(id.as_str(), "s1");
            assert_ne!(id.as_str(), "s2");
            assert_ne!(id.as_str(), "s3");
            assert_eq!(id.len(), 24, "新 id 应是 24 位 hex（native_hex_id 的格式）");
        }

        // 目标库里必须真的有 3 条会话
        let n: i64 = dst
            .query_row("SELECT count(*) FROM chat_session", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3, "目标库中应新增 3 条会话");

        drop(src);
        drop(dst);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 跨库复制必须**保留**原 id（不同库之间唯一约束不冲突，且关联表要能对上）。
    #[test]
    fn cross_db_copy_keeps_original_ids() {
        let dir = tmp_dir("cross_db");
        let src_db = dir.join("src.db");
        let dst_db = dir.join("dst.db");
        make_trae_db(&src_db, &[("s1", "one", "2026-10-01 10:00:00")]);
        make_trae_db(&dst_db, &[]);

        let src = Connection::open(&src_db).unwrap();
        let dst = Connection::open(&dst_db).unwrap();
        let opts = CopyOpts::cross_db_for(None);
        match copy_session(&src, &dst, "s1", &opts, None) {
            Ok(Some((_n, out_sid))) => assert_eq!(out_sid, "s1", "跨库复制应保留原 id"),
            other => panic!("跨库复制应成功，实际 {:?}", other.map(|o| o.map(|(n, s)| (n, s)))),
        }
        drop(src);
        drop(dst);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同库复制时，重复复制同一个会话应被判定为「已存在」并跳过（不是静默覆盖）。
    /// 注意：这里要模拟「目标库里已经有源会话 s1 本身」的情况。
    #[test]
    fn same_db_copy_of_present_id_is_skipped() {
        let dir = tmp_dir("same_db_skip");
        let src_db = dir.join("src.db");
        let dst_db = dir.join("dst.db");
        make_trae_db(&src_db, &[("s1", "one", "2026-10-01 10:00:00")]);
        // 目标库已经有 s1（模拟源目标本来同库）
        make_trae_db(&dst_db, &[("s1", "one", "2026-10-01 10:00:00")]);

        let src = Connection::open(&src_db).unwrap();
        let dst = Connection::open(&dst_db).unwrap();
        let opts = CopyOpts::same_db_for(Some("u2"));
        // 同库复制会生成新 id，所以即便 s1 已存在也不应撞车 → 应当成功
        let r = copy_session(&src, &dst, "s1", &opts, None);
        assert!(
            matches!(r, Ok(Some(_))),
            "同库复制生成新 id，不该命中已存在的 s1"
        );
        drop(src);
        drop(dst);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ⚠️ 回归护栏：同库复制后，`session_project.project_id` 必须与
    /// `chat_session.project_id` **一致**（都指向目标账号的项目）。
    ///
    /// 曾经的缺陷：`session_project` 复制时**只改 `session_id`、照抄源行的 `project_id`**，
    /// 而 `chat_session.project_id` 已改成目标项目 ⇒ 副本挂在**源账号的旧项目**下。
    /// 后果是用户在 Trae 客户端里点删除**删不掉**（按当前项目归属校验），
    /// **重启 Trae 后记录原地复活**（用户实测反馈）。
    ///
    /// 同时锁定 `context.last_real_project_id` 也要跟着改写。
    #[test]
    fn same_db_copy_remaps_session_project_and_context_project_id() {
        let dir = tmp_dir("copy_proj_remap");
        let src_db = dir.join("src.db");
        let dst_db = dir.join("dst.db");
        make_trae_db(&src_db, &[("s1", "wenku", "2026-10-05 15:20:43")]);
        make_trae_db(&dst_db, &[]);

        // 源会话带上 context（含 last_real_project_id），并给两库补 context 列
        for db in [&src_db, &dst_db] {
            let c = Connection::open(db).unwrap();
            if c.prepare("SELECT context FROM chat_session").is_err() {
                c.execute("ALTER TABLE chat_session ADD COLUMN context TEXT", [])
                    .unwrap();
            }
        }
        {
            let c = Connection::open(&src_db).unwrap();
            c.execute(
                "UPDATE chat_session SET context=?1 WHERE session_id='s1'",
                rusqlite::params![r#"{"has_remote_counterpart":false,"last_real_project_id":"p1","vm_mode":"aha_vm"}"#],
            )
            .unwrap();
        }

        let src = Connection::open(&src_db).unwrap();
        let dst = Connection::open(&dst_db).unwrap();
        let opts = CopyOpts::same_db_for(Some("u2"));
        let (_n, out_sid) =
            copy_session(&src, &dst, "s1", &opts, None).unwrap().expect("应当复制成功");

        // 目标会话的 project_id
        let db_pid: String = dst
            .query_row(
                "SELECT project_id FROM chat_session WHERE session_id=?1",
                rusqlite::params![out_sid],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(db_pid, "p1", "副本必须挂到目标账号的新项目，而不是源项目 p1");

        // 关联表里的 project_id 必须与 chat_session 一致（本次修复的核心）
        let sp_pid: String = dst
            .query_row(
                "SELECT project_id FROM session_project WHERE session_id=?1",
                rusqlite::params![out_sid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            sp_pid, db_pid,
            "session_project.project_id 必须等于 chat_session.project_id（否则 Trae 里删不掉、重启复活）"
        );

        // context.last_real_project_id 也要改成新项目
        let ctx: String = dst
            .query_row(
                "SELECT context FROM chat_session WHERE session_id=?1",
                rusqlite::params![out_sid],
                |r| r.get(0),
            )
            .unwrap();
        let v: Value = serde_json::from_str(&ctx).unwrap();
        assert_eq!(
            v.get("last_real_project_id").and_then(Value::as_str),
            Some(db_pid.as_str()),
            "context.last_real_project_id 必须指向新项目"
        );

        drop(src);
        drop(dst);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `rewrite_last_real_project_id` 的纯函数行为：只认 JSON 对象里的该键；
    /// 非 JSON / 无该键 / 值已相同 一律返回 `None`（调用方保持原值，不写坏数据）。
    #[test]
    fn rewrite_last_real_project_id_only_touches_matching_json() {
        let ctx = r#"{"a":1,"last_real_project_id":"old","b":"x"}"#;
        let out = rewrite_last_real_project_id(ctx, "new").expect("应当改写");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v.get("last_real_project_id").and_then(Value::as_str), Some("new"));
        assert_eq!(v.get("a").and_then(Value::as_i64), Some(1), "其余键必须原样保留");
        assert_eq!(v.get("b").and_then(Value::as_str), Some("x"));

        // 值已相同 ⇒ 不动
        assert!(rewrite_last_real_project_id(ctx, "old").is_none());
        // 不是 JSON 对象
        assert!(rewrite_last_real_project_id("not-json", "new").is_none());
        assert!(rewrite_last_real_project_id("[1,2]", "new").is_none());
        // 没有该键
        assert!(rewrite_last_real_project_id(r#"{"a":1}"#, "new").is_none());
        // 空串
        assert!(rewrite_last_real_project_id("", "new").is_none());
    }

    /// 目标库自愈 SQL 的语义：把 `session_project.project_id` 对齐到 `chat_session.project_id`，
    /// 且**只动不一致的那行**、不动其他行、没有对应会话的行也不动。
    ///
    /// 用真 SQLite 跑（不 mock），因为这条 SQL 本身就是本次修复的核心。
    #[test]
    fn session_project_self_heal_aligns_project_id() {
        let dir = tmp_dir("self_heal");
        let db = dir.join("t.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE chat_session (session_id TEXT PRIMARY KEY, project_id TEXT);
             CREATE TABLE session_project (id INTEGER PRIMARY KEY, session_id TEXT, project_id TEXT);",
        )
        .unwrap();
        c.execute(
            "INSERT INTO chat_session (session_id, project_id) VALUES ('a','pA'),('b','pB'),('c','pC')",
            [],
        )
        .unwrap();
        // a 一致；b 不一致（要修成 pB）；c 没有关联行
        c.execute(
            "INSERT INTO session_project (id, session_id, project_id) VALUES
             (1,'a','pA'), (2,'b','OLD'), (3,'orphan','pX')",
            [],
        )
        .unwrap();

        let fixed = c
            .execute(
                "UPDATE session_project SET project_id = (\
                     SELECT s.project_id FROM chat_session s \
                     WHERE s.session_id = session_project.session_id\
                 ) \
                 WHERE EXISTS (\
                     SELECT 1 FROM chat_session s \
                     WHERE s.session_id = session_project.session_id \
                       AND ifnull(s.project_id, '') <> ifnull(session_project.project_id, '')\
                 )",
                [],
            )
            .unwrap();
        assert_eq!(fixed, 1, "只应修正 b 这一行");

        let get = |sid: &str| -> String {
            c.query_row(
                "SELECT project_id FROM session_project WHERE session_id=?1",
                rusqlite::params![sid],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(get("a"), "pA", "本来就是一致的不能被改");
        assert_eq!(get("b"), "pB", "b 必须被对齐成 chat_session 里的 pB");
        assert_eq!(get("orphan"), "pX", "没有对应会话的孤儿行不能被动");

        // 幂等：再跑一次不该再改任何行
        let again = c
            .execute(
                "UPDATE session_project SET project_id = (\
                     SELECT s.project_id FROM chat_session s \
                     WHERE s.session_id = session_project.session_id\
                 ) \
                 WHERE EXISTS (\
                     SELECT 1 FROM chat_session s \
                     WHERE s.session_id = session_project.session_id \
                       AND ifnull(s.project_id, '') <> ifnull(session_project.project_id, '')\
                 )",
                [],
            )
            .unwrap();
        assert_eq!(again, 0, "自愈必须是幂等的");

        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incremental_write_reuses_unchanged_ciphertext() {
        let dir = tmp_dir("incr_reuse");
        let key = random_key_hex();
        let base = synth_plain(20, 11);
        let p_base = dir.join("base-plain.db");
        let p_src = dir.join("src-enc.db");
        let p_new = dir.join("new-plain.db");
        let p_out = dir.join("out-enc.db");
        std::fs::write(&p_base, &base).unwrap();
        // src_enc 的 salt 由 encrypt_db_file 随机生成，增量回写必须沿用原库首页的 salt
        encrypt_db_file(&key, &p_base, &p_src, None).unwrap();

        // 新明文 = 原明文 + 改第 3 页 + 追加第 21、22 页
        let mut newp = base.clone();
        let off3 = 2 * PAGE_SZ;
        let mut p3 = [0u8; PAGE_SZ];
        p3.copy_from_slice(&newp[off3..off3 + PAGE_SZ]);
        for b in p3[..USABLE_SZ].iter_mut() {
            *b ^= 0x5a;
        }
        newp[off3..off3 + PAGE_SZ].copy_from_slice(&p3);
        newp.extend_from_slice(&synth_page(21, 99));
        newp.extend_from_slice(&synth_page(22, 99));
        std::fs::write(&p_new, &newp).unwrap();

        let stats = write_db_incremental(&key, &p_src, &p_new, &p_out, None).unwrap();
        assert_eq!(stats.src_pages, 20);
        assert_eq!(stats.pages, 22);
        assert_eq!(stats.appended_pages, 2);
        assert_eq!(
            stats.changed_pages, 3,
            "只有被改的第 3 页与新增的 2 页需要重新加密，其余 19 页沿用原密文"
        );

        let src = std::fs::read(&p_src).unwrap();
        let out = std::fs::read(&p_out).unwrap();
        assert_eq!(out.len(), 22 * PAGE_SZ);
        for pgno in 1..=20u64 {
            if pgno == 3 {
                continue;
            }
            let o = ((pgno - 1) * PAGE_SZ as u64) as usize;
            assert_eq!(
                &out[o..o + PAGE_SZ],
                &src[o..o + PAGE_SZ],
                "页 {pgno} 未变动，应逐字节复用原密文"
            );
        }
        // 整个新库解密后必须与目标明文逐字节一致
        let key_bytes = hex_to_bytes(&key);
        for pgno in 1..=22u64 {
            let o = ((pgno - 1) * PAGE_SZ as u64) as usize;
            let mut page = [0u8; PAGE_SZ];
            page.copy_from_slice(&out[o..o + PAGE_SZ]);
            assert_eq!(
                crate::modules::trae_decrypt::decrypt_page(&key_bytes, &page, pgno),
                newp[o..o + PAGE_SZ].to_vec(),
                "页 {pgno} 解密结果与目标明文不一致"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incremental_write_truncates_when_plaintext_shrinks() {
        let dir = tmp_dir("incr_shrink");
        let key = random_key_hex();
        let base = synth_plain(20, 3);
        let p_base = dir.join("base-plain.db");
        let p_src = dir.join("src-enc.db");
        let p_new = dir.join("new-plain.db");
        let p_out = dir.join("out-enc.db");
        std::fs::write(&p_base, &base).unwrap();
        encrypt_db_file(&key, &p_base, &p_src, None).unwrap();

        // 明文缩到 12 页（合成页里页 1 不记录页数，所以前 12 页内容未变）
        let newp = base[..12 * PAGE_SZ].to_vec();
        std::fs::write(&p_new, &newp).unwrap();
        let stats = write_db_incremental(&key, &p_src, &p_new, &p_out, None).unwrap();
        assert_eq!(stats.pages, 12);
        assert_eq!(stats.changed_pages, 0);
        assert_eq!(
            std::fs::metadata(&p_out).unwrap().len(),
            12 * PAGE_SZ as u64,
            "输出库必须按新明文页数截断"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 传入 `old_plain`（原库明文）时，**解密后的明文**必须与「不传、逐页解密比对」等价。
    ///
    /// ⚠️ 不能断言密文逐字节相同：SQLCipher 每页加密用**随机 IV**，同一明文页两次加密
    /// 得到不同密文（都合法）。所以判据是「解密回明文一致」+「变动页数一致」。
    /// 唯一能逐字节比的是**未变动页**——它们该直接沿用原密文。
    #[test]
    fn incremental_write_with_old_plain_matches_decrypt_path() {
        let dir = tmp_dir("incr_oldplain");
        let key = random_key_hex();
        let base = synth_plain(20, 11);
        let p_base = dir.join("base-plain.db");
        let p_src = dir.join("src-enc.db");
        let p_new = dir.join("new-plain.db");
        let p_slow = dir.join("slow-enc.db");
        let p_fast = dir.join("fast-enc.db");
        std::fs::write(&p_base, &base).unwrap();
        encrypt_db_file(&key, &p_base, &p_src, None).unwrap();

        // 新明文：改第 5 页 + 追加第 21 页（共 21 页）
        let mut newp = base.clone();
        let off5 = 4 * PAGE_SZ;
        let mut p5 = [0u8; PAGE_SZ];
        p5.copy_from_slice(&newp[off5..off5 + PAGE_SZ]);
        for b in p5[..USABLE_SZ].iter_mut() {
            *b ^= 0x3c;
        }
        newp[off5..off5 + PAGE_SZ].copy_from_slice(&p5);
        newp.extend_from_slice(&synth_page(21, 7));
        std::fs::write(&p_new, &newp).unwrap();
        let total_pages = 21u64;

        let slow = write_db_incremental(&key, &p_src, &p_new, &p_slow, None).unwrap();
        let fast =
            write_db_incremental_with(&key, &p_src, Some(&p_base), &p_new, &p_fast, None).unwrap();

        assert_eq!(slow.changed_pages, fast.changed_pages, "变动页数必须一致");
        assert_eq!(slow.appended_pages, fast.appended_pages);
        assert_eq!(slow.pages, fast.pages);
        assert_eq!(fast.changed_pages, 2, "只有改动的第 5 页与新增的第 21 页");

        // ① 两条路径产出的库解密后必须逐页等于目标明文
        let key_bytes = hex_to_bytes(&key);
        let (out_slow, out_fast) = (std::fs::read(&p_slow).unwrap(), std::fs::read(&p_fast).unwrap());
        assert_eq!(out_slow.len(), out_fast.len());
        assert_eq!(out_fast.len(), total_pages as usize * PAGE_SZ, "输出应为 21 页");
        for pgno in 1..=total_pages {
            let o = ((pgno - 1) * PAGE_SZ as u64) as usize;
            let mut a = [0u8; PAGE_SZ];
            let mut b = [0u8; PAGE_SZ];
            a.copy_from_slice(&out_slow[o..o + PAGE_SZ]);
            b.copy_from_slice(&out_fast[o..o + PAGE_SZ]);
            let want = &newp[o..o + PAGE_SZ];
            assert_eq!(
                crate::modules::trae_decrypt::decrypt_page(&key_bytes, &a, pgno),
                want.to_vec(),
                "慢路径页 {pgno} 解密结果与目标明文不一致"
            );
            assert_eq!(
                crate::modules::trae_decrypt::decrypt_page(&key_bytes, &b, pgno),
                want.to_vec(),
                "快路径页 {pgno} 解密结果与目标明文不一致"
            );
        }

        // ② 未变动页（除 5、21 外）两条路径都应**逐字节沿用原密文**
        let src = std::fs::read(&p_src).unwrap();
        for pgno in 1..=20u64 {
            if pgno == 5 {
                continue;
            }
            let o = ((pgno - 1) * PAGE_SZ as u64) as usize;
            assert_eq!(&out_fast[o..o + PAGE_SZ], &src[o..o + PAGE_SZ], "快路径页 {pgno} 应复用原密文");
            assert_eq!(&out_slow[o..o + PAGE_SZ], &src[o..o + PAGE_SZ], "慢路径页 {pgno} 应复用原密文");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 判定为「变动」的页若其**尾部保留区非零**，必须中止回写并报错、且不留下半成品文件。
    /// （保留区非零意味着加密会丢字节 ⇒ 宁可失败也不能写出坏库。）
    #[test]
    fn incremental_write_aborts_when_changed_page_reserved_area_dirty() {
        let dir = tmp_dir("incr_dirty_reserved");
        let key = random_key_hex();
        let base = synth_plain(8, 5);
        let p_base = dir.join("base-plain.db");
        let p_src = dir.join("src-enc.db");
        let p_dirty = dir.join("dirty-plain.db");
        let p_out = dir.join("out-enc.db");
        std::fs::write(&p_base, &base).unwrap();
        encrypt_db_file(&key, &p_base, &p_src, None).unwrap();

        // 待回写的明文里，第 3 页保留区塞非零；old_plain 用干净的原库明文 ⇒ 该页被判为变动。
        let mut dirty = base.clone();
        let o3 = 2 * PAGE_SZ;
        for b in dirty[o3 + USABLE_SZ..o3 + PAGE_SZ].iter_mut() {
            *b = 0x7f;
        }
        std::fs::write(&p_dirty, &dirty).unwrap();

        let r = write_db_incremental_with(&key, &p_src, Some(&p_base), &p_dirty, &p_out, None);
        assert!(r.is_err(), "保留区非零时应中止回写，而不是产出可能损坏的库");
        assert!(!p_out.exists(), "中止后不得留下半成品输出文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- 同步方向 → 两端角色（plan_roles）------------------------------------

    /// 回归：跨账号同步曾经 100% 报「会话已不在预期账号下」。
    /// 根因是**归属校验与写库各写了一套 uid**：校验按 role 写死取 src_uid，
    /// 而跨账号时两端 uid 必然不同 ⇒ 每次都判失败。
    /// 现在两者都走 `plan_roles` 这一个出口，这里把映射关系锁住。
    #[test]
    fn plan_roles_maps_from_and_kept_by_direction() {
        let src = ("u-src".to_string(), "s-src".to_string());
        let tgt = ("u-tgt".to_string(), "s-tgt".to_string());

        let got = plan_roles(
            src.0.clone(),
            src.1.clone(),
            tgt.0.clone(),
            tgt.1.clone(),
            "sourceToTarget",
        )
        .unwrap();
        // 内容来自源，**占据 id 与归属的是目标端**。
        assert_eq!(
            got,
            (
                "u-src".to_string(),
                "s-src".to_string(),
                "u-tgt".to_string(),
                "s-tgt".to_string()
            )
        );

        let got = plan_roles(src.0, src.1, tgt.0, tgt.1, "targetToSource").unwrap();
        assert_eq!(
            got,
            (
                "u-tgt".to_string(),
                "s-tgt".to_string(),
                "u-src".to_string(),
                "s-src".to_string()
            )
        );
    }

    #[test]
    fn plan_roles_rejects_unknown_direction() {
        let r = plan_roles(
            "u1".to_string(),
            "s1".to_string(),
            "u2".to_string(),
            "s2".to_string(),
            "sideways",
        );
        assert!(r.is_err(), "未知方向必须被拒，不能悄悄当成某一边");
    }

    fn member(role: &'static str, uid: &str, sid: &str) -> crate::modules::trae_session_links::GroupMemberView {
        crate::modules::trae_session_links::GroupMemberView {
            role,
            client_key: "trae".to_string(),
            uid: uid.to_string(),
            session_id: sid.to_string(),
        }
    }

    /// 回归护栏：**3 份以上的关联组**用「以此为准」必须覆盖到其它每一份。
    ///
    /// 旧实现只认 `role == "target"` 的那一个成员，第三个账号会被静默跳过
    /// （界面显示「已同步」，那份却还是旧内容）。`from:<uid>` 必须展开成 N-1 对。
    #[test]
    fn plan_pairs_from_uid_covers_every_other_member() {
        let links = vec![
            member("source", "u1", "s1"),
            member("target", "u2", "s2"),
            member("target", "u3", "s3"),
        ];
        // 以第三份（u3）为准 ⇒ 它当 from，u1/u2 各被覆盖一次。
        let pairs = plan_pairs("trae", &links, "from:u3").unwrap();
        assert_eq!(pairs.len(), 2, "组里 3 份 ⇒ 应产生 2 对，缺一份就是静默漏同步");
        assert!(pairs.iter().all(|(fu, fs, _, _)| fu == "u3" && fs == "s3"));
        let kept: Vec<&str> = pairs.iter().map(|(_, _, ku, _)| ku.as_str()).collect();
        assert_eq!(kept, vec!["u1", "u2"]);
        // 以源那份为准也一样能表达（不再依赖方向词）。
        let pairs = plan_pairs("trae", &links, "from:u1").unwrap();
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].0, "u1");
        // 切号用的精确写法：只覆盖指定那一份，不牵连第三份。
        let pairs = plan_pairs("trae", &links, "from:u3@u1").unwrap();
        assert_eq!(pairs.len(), 1, "带 @ 时只能写目标那一份");
        assert_eq!(pairs[0].0, "u3");
        assert_eq!(pairs[0].2, "u1");
    }

    /// `from:<uid>` 的边界：uid 不在组里 / 只有一份 —— 都必须报错，不能静默成功。
    #[test]
    fn plan_pairs_from_uid_rejects_unknown_and_lonely() {
        let links = vec![member("source", "u1", "s1"), member("target", "u2", "s2")];
        assert!(plan_pairs("trae", &links, "from:u9").is_err(), "不在组里的账号必须报错");
        assert!(plan_pairs("trae", &links, "from:").is_err(), "空 uid 必须报错");
        assert!(plan_pairs("trae", &links, "from:u1@").is_err(), "空的 @ 目标必须报错");
        assert!(plan_pairs("trae", &links, "from:u1@u9").is_err(), "@ 目标不在组里必须报错");
        // 只有一份时没有任何可覆盖对象（关联组理论上不会有，但别 panic/空转）。
        let solo = vec![member("source", "u1", "s1")];
        assert!(plan_pairs("trae", &solo, "from:u1").is_err());
        // 两端写法仍按规范角色走，且只产生一对。
        let two = plan_pairs("trae", &links, "sourceToTarget").unwrap();
        assert_eq!(two.len(), 1);
        assert_eq!(two[0].0, "u1");
        assert_eq!(two[0].2, "u2");
        // ⚠️ `to_target` 是界面语义，不是这里的方向词：必须**报错**而不是当成某一边，
        // 否则会拿错了方向去覆盖（切号曾经就是被这个值整批判死）。
        assert!(plan_pairs("trae", &links, "to_target").is_err());
    }

    // --- 同库复制：消息 id ↔ 内容/引用的对齐（zip 错位的回归护栏）----------------

    /// ⚠️ 回归护栏：同库复制时，「源 `message_id` → 新 id」的映射必须**按行自带的
    /// `message_id`** 建立，绝不能拿「源 id 列表」与「`IN` 查询返回的行」按位置硬配。
    ///
    /// 曾经的缺陷（用户实测「同步到另一账号后客户端只剩一句」）：
    /// `mids.iter().zip(rows)`。SQLite 的 `WHERE message_id IN (…)` 走 `message_id`
    /// 索引、**按字母序**返回，而 `mids` 是 `session_id` 索引的 rowid 序 —— 两者一错位，
    /// 每条消息被写上的新 id 就属于**另一条**源消息；`chat_turn` 的 reply/response
    /// （经 `mid_map` 改写）随之全部指向错人，客户端按轮次渲染就整段塌掉。
    ///
    /// 本用例刻意让 id 的**字母序与插入序完全相反**，一旦退回「按位置硬配」必然失败。
    #[test]
    fn same_db_copy_aligns_message_ids_with_their_own_rows() {
        let dir = tmp_dir("mid_align");
        let db = dir.join("t.db");
        make_trae_db(&db, &[("s1", "wenku", "2026-10-06 22:00:00")]);
        {
            let c = Connection::open(&db).unwrap();
            c.execute("ALTER TABLE chat_turn ADD COLUMN reply_to_message_id TEXT", [])
                .unwrap();
            c.execute("ALTER TABLE chat_turn ADD COLUMN response_message_id TEXT", [])
                .unwrap();
            for t in [
                "chat_message",
                "chat_message_general",
                "chat_message_task",
                "chat_turn",
            ] {
                c.execute(&format!("DELETE FROM {t}"), []).unwrap();
            }
            // 字母序 www < xxx < yyy < zzz，与插入序 zzz,yyy,xxx,www **完全相反**
            for (mid, role, content) in [
                ("zzz-m1", "user", "c1"),
                ("yyy-m2", "assistant", "c2"),
                ("xxx-m3", "user", "c3"),
                ("www-m4", "assistant", "c4"),
            ] {
                c.execute(
                    "INSERT INTO chat_message (message_id, session_id, turn_id, role, content) \
                     VALUES (?1,'s1','t1',?2,?3)",
                    rusqlite::params![mid, role, content],
                )
                .unwrap();
            }
            c.execute(
                "UPDATE chat_message SET reply_to_message_id='zzz-m1' WHERE message_id='yyy-m2'",
                [],
            )
            .unwrap();
            c.execute(
                "UPDATE chat_message SET reply_to_message_id='xxx-m3' WHERE message_id='www-m4'",
                [],
            )
            .unwrap();
            for (tid, reply, resp) in [("T1", "zzz-m1", "yyy-m2"), ("T2", "xxx-m3", "www-m4")] {
                c.execute(
                    "INSERT INTO chat_turn (turn_id, session_id, reply_to_message_id, response_message_id) \
                     VALUES (?1,'s1',?2,?3)",
                    rusqlite::params![tid, reply, resp],
                )
                .unwrap();
            }
        }

        let conn = Connection::open(&db).unwrap();
        let opts = CopyOpts::same_db_for(Some("u2"));
        let (_n, out) = copy_session(&conn, &conn, "s1", &opts, None)
            .unwrap()
            .expect("同库复制应当成功");

        // 副本里：新 message_id → 它承载的内容
        let mut content_of: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        {
            let mut st = conn
                .prepare("SELECT message_id, content FROM chat_message WHERE session_id=?1")
                .unwrap();
            let rows = st
                .query_map([&out], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .unwrap();
            for r in rows.flatten() {
                content_of.insert(r.0, r.1);
            }
        }
        assert_eq!(content_of.len(), 4, "源会话 4 条消息都要复制过来");

        // ① 轮次引用：reply→c1 的响应必须是 c2；错位时会变成 (c4,c3) 之类
        let mut pairs: Vec<(String, String)> = Vec::new();
        {
            let mut st = conn
                .prepare(
                    "SELECT reply_to_message_id, response_message_id FROM chat_turn WHERE session_id=?1",
                )
                .unwrap();
            let rows = st
                .query_map([&out], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .unwrap();
            for r in rows.flatten() {
                let a = content_of.get(&r.0).cloned().unwrap_or_else(|| "<缺>".into());
                let b = content_of.get(&r.1).cloned().unwrap_or_else(|| "<缺>".into());
                pairs.push((a, b));
            }
        }
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                ("c1".to_string(), "c2".to_string()),
                ("c3".to_string(), "c4".to_string()),
            ],
            "chat_turn 的 reply/response 必须按 id 映射落到对应消息上（zip 错位会打乱配对）"
        );

        // ② 消息自身引用：副本里的父子关系必须落在**副本自己的**消息上
        let mut child_pairs: Vec<(String, String)> = Vec::new();
        {
            let mut st = conn
                .prepare(
                    "SELECT message_id, reply_to_message_id FROM chat_message WHERE session_id=?1",
                )
                .unwrap();
            let rows = st
                .query_map([&out], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .unwrap();
            for r in rows.flatten() {
                if r.1.is_empty() {
                    continue;
                }
                let me = content_of.get(&r.0).cloned().unwrap_or_else(|| "<缺>".into());
                let parent = content_of
                    .get(&r.1)
                    .cloned()
                    .unwrap_or_else(|| "<缺>".into());
                child_pairs.push((me, parent));
            }
        }
        child_pairs.sort();
        assert_eq!(
            child_pairs,
            vec![
                ("c2".to_string(), "c1".to_string()),
                ("c4".to_string(), "c3".to_string()),
            ],
            "chat_message.reply_to_message_id 也必须按 id 映射（不能指向源会话的消息）"
        );

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- 真实数据只读演练（默认 #[ignore]，需显式跑）-----------------------------

    /// 把**当前实时库**解密到临时副本，在副本上重放 `sync_groups` 的核心
    /// （`delete_rows_in_conn` + `copy_session`），检查复制后 `chat_turn` 的
    /// 引用是否仍与消息类型对齐。
    ///
    /// ⚠️ 全程只读实时库：不替换、不写回、不重启客户端。
    ///
    ///   cargo test -p wb-switch-core real_data_sync_rehearsal -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_data_sync_rehearsal() {
        use crate::modules::{trae_decrypt, trae_delete, trae_discover};
        let client_key = std::env::var("TW_CLIENT_KEY").unwrap_or_else(|_| "solo-cn".into());
        let Some(client) = get_client(&client_key) else {
            println!("未安装客户端 {client_key}");
            return;
        };
        let Some(key) = crate::modules::trae_memory_scan::load_saved_key(&client_key) else {
            println!("没有存盘密钥，先跑一次「扫描密钥并解密」");
            return;
        };
        // 关联组的第一组；角色（source / target）由 `group_members` 推导。
        let store = crate::modules::config::store_dir().join("trae-session-links.json");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&store).expect("读关联表"))
            .expect("解析关联表");
        let Some(gid) = v["groups"][0]["id"].as_str().map(str::to_string) else {
            println!("关联表里还没有任何关联组");
            return;
        };
        let links = crate::modules::trae_session_links::group_members(&client_key, &gid)
            .ok()
            .flatten()
            .unwrap_or_default();
        let pick = |role: &str| {
            links
                .iter()
                .find(|m| m.role == role)
                .map(|m| (m.uid.clone(), m.session_id.clone()))
        };
        let (Some((s_uid, s_sid)), Some((t_uid, t_sid))) = (pick("source"), pick("target")) else {
            println!("关联组缺少 source/target 成员");
            return;
        };
        println!(
            "关联组 {gid}：source {} / target {}",
            &s_sid[..8.min(s_sid.len())],
            &t_sid[..8.min(t_sid.len())]
        );

        let live = trae_discover::database_path(&client);
        let wal = PathBuf::from(format!("{}-wal", live.to_string_lossy()));
        let dir = tmp_dir("real_rehearsal");
        let orig = dir.join("orig.db");
        let work = dir.join("work.db");
        trae_decrypt::decrypt_database(&live, &key, &orig, None).expect("解密实时库");
        std::fs::copy(&orig, &work).unwrap();
        let merged = trae_delete::merge_wal_into_plain(&work, &wal, &key).unwrap_or(0);
        println!("已合并 WAL {merged} 帧（只读副本）");

        let conn = Connection::open(&work).unwrap();

        // `(轮次引用错位数, 缺内容行的消息数, 词条镜像行数)`
        let probe = |tag: &str, sid: &str| -> (usize, usize, i64) {
            let mut bad = 0usize;
            let mut total = 0usize;
            let mut st = conn
                .prepare(
                    "SELECT t.reply_to_message_id, t.response_message_id, \
                            (SELECT message_type FROM chat_message WHERE message_id=t.reply_to_message_id), \
                            (SELECT message_type FROM chat_message WHERE message_id=t.response_message_id) \
                     FROM chat_turn t WHERE t.session_id=?1",
                )
                .unwrap();
            let rows = st
                .query_map([sid], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                })
                .unwrap();
            for r in rows.flatten() {
                total += 1;
                let ok = r.2.as_deref() == Some("general") && r.3.as_deref() == Some("task");
                if !ok {
                    bad += 1;
                    println!(
                        "   ✗ turn reply_type={:?} resp_type={:?}（应 general → task）",
                        r.2, r.3
                    );
                }
            }
            // ⚠️ 「只剩一句」的直接判据：**按类型**找内容行 —— `general` 消息要有
            // `chat_message_general` 行，`task` 消息要有 `chat_message_task` 行。
            // 不能图省事写成「两张表任一张有行就算有内容」：错位时 user 消息的 mid
            // 上恰好挂着一行 task 内容，那样数出来是 0，**假通过**。
            let missing: i64 = conn
                .query_row(
                    "SELECT count(*) FROM chat_message m WHERE m.session_id=?1 AND ( \
                       (m.message_type='general' AND NOT EXISTS \
                          (SELECT 1 FROM chat_message_general g WHERE g.message_id=m.message_id)) \
                       OR (m.message_type='task' AND NOT EXISTS \
                          (SELECT 1 FROM chat_message_task t WHERE t.message_id=m.message_id)) \
                     )",
                    [sid],
                    |r| r.get(0),
                )
                .unwrap_or(-1);
            let fts: i64 = conn
                .query_row(
                    "SELECT count(*) FROM fts_message_content WHERE session_id=?1",
                    [sid],
                    |r| r.get(0),
                )
                .unwrap_or(-1);
            println!(
                "[{tag}] sid {} → {total} 个 turn／{bad} 引用错位；{missing} 条消息缺内容；词条镜像 {fts} 行",
                &sid[..8.min(sid.len())]
            );
            (bad, missing as usize, fts)
        };

        // 按 `message_index` 取「客户端会渲染出来的内容」逐条快照，用于**逐条比对**。
        let contents = |sid: &str| -> Vec<(i64, String, String)> {
            let mut st = conn
                .prepare(
                    "SELECT m.message_index, m.message_role, \
                        ifnull((SELECT substr(content,1,80) FROM chat_message_general g WHERE g.message_id=m.message_id), \
                        ifnull((SELECT substr(content,1,80) FROM chat_message_task t WHERE t.message_id=m.message_id), '<无内容>')) \
                     FROM chat_message m WHERE m.session_id=?1 ORDER BY m.message_index",
                )
                .unwrap();
            st.query_map([sid], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
        };

        println!("--- 重放前 ---");
        let (bad_s, miss_s, fts_s) = probe("before source", &s_sid);
        let (bad_t, miss_t, fts_t) = probe("before target", &t_sid);
        println!(
            "内容对照：source {:?} / target {:?}",
            contents(&s_sid).len(),
            contents(&t_sid).len()
        );

        // 修复目标：把**当前引用错位**的那一侧当作 kept（保留它的会话 id 与归属），
        // 从**干净**的一侧把内容整份复制过来 —— 这就是「同步」本身要做的事。
        let (keep_sid, keep_uid, keep_before, from_sid) = if bad_s > 0 || miss_s > 0 {
            (s_sid.clone(), s_uid.clone(), bad_s.max(miss_s), t_sid.clone())
        } else {
            (t_sid.clone(), t_uid.clone(), bad_t.max(miss_t), s_sid.clone())
        };
        let _ = (fts_s, fts_t);
        println!(
            "演练方向：from {}（干净）→ kept {}（修它的引用）",
            &from_sid[..8.min(from_sid.len())],
            &keep_sid[..8.min(keep_sid.len())]
        );
        if keep_before == 0 {
            println!("两侧本来都没有引用错位，无需修复（跳过复制）");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let from_contents = contents(&from_sid);
        let _ = trae_delete::delete_rows_in_conn(&conn, &keep_sid);
        let opts = CopyOpts {
            dst_uid: Some(keep_uid),
            same_db: true,
            new_sid: Some(keep_sid.clone()),
        };
        let copied = copy_session(&conn, &conn, &from_sid, &opts, None);
        println!("复制结果：{copied:?}");
        println!("--- 重放后（修复后应当 0 个错位、0 条缺内容、内容逐条一致）---");
        let (after, missing_after, fts_after) = probe("after kept", &keep_sid);
        let kept_contents = contents(&keep_sid);

        // ⚠️⚠️ 这一条才是用户报的「同步过去还是旧记录」的直接判据：
        //     修复后 kept 端**逐条内容**必须与源端完全一致（条数、序号、role、正文）。
        assert_eq!(
            kept_contents.len(),
            from_contents.len(),
            "同步后消息条数必须与源端一致"
        );
        for (i, (k, f)) in kept_contents.iter().zip(from_contents.iter()).enumerate() {
            assert_eq!(k.0, f.0, "第 {i} 条 message_index 不一致");
            assert_eq!(k.1, f.1, "第 {i} 条 message_role 不一致");
            assert_eq!(
                k.2, f.2,
                "第 {i} 条内容不一致（同步后显示的必须是源端内容）：kept={:?} from={:?}",
                k.2, f.2
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(after, 0, "修复后不允许再出现 turn 引用错位");
        assert_eq!(missing_after, 0, "修复后不允许再有「消息在、内容行不在」");
        assert_eq!(
            fts_after, fts_t.max(fts_s),
            "词条镜像行数应与源端一致（否则客户端搜不到同步过来的内容）"
        );
        println!(
            "\n重放前错位 {keep_before} 个 / 缺内容 {miss_s} 条 → 重放后错位 {after} 个 / 缺内容 {missing_after} 条；\
             词条镜像 {fts_after} 行（实时库未被改动）"
        );
    }
}
