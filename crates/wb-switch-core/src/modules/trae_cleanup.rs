//! Trae 本机清理：会话记录 / 工具残留 / 客户端残留。
//!
//! 与「WorkBuddy 清理」对称：先把这台机器上 **Trae 相关**的可回收物扫出来（**只读**），
//! 再由用户逐项勾选执行。分四类：
//!
//! 1. **会话与记录** —— Trae 库里的会话。走 `trae_delete` 的成熟链路：密钥校验 → 结束
//!    客户端 → 解密 + 合并 WAL → 删行 → 增量加密回写 → 整库备份 + 原子替换 → 会话文件
//!    进回收站。批量删除只做**一次**回写、只留**一份**备份（逐条删会让备份按整库大小
//!    线性膨胀，实测曾把 `trae/backup` 堆到 2.2 GB）。
//! 2. **工具残留** —— 本工具自己的中间产物与备份（`~/.twin-switch`）。整库备份每批
//!    ≈ 300 MB，实测累计到 GB 级；解密快照删掉后下次读取会自动重建。
//! 3. **客户端残留** —— Trae 自身的可再生缓存（Chromium/Electron 缓存、日志、崩溃转储）。
//!    删这些**不动**登录态与偏好设置（`Local Storage` / `Network` / `Preferences` 一律不碰），
//!    但要求客户端已关闭，否则文件被占用会删不掉。
//! 4. **回收站** —— 会话回收站（`deleted_sessions`）与本页的回收站，清空即彻底释放。
//!
//! 默认策略：`hard = false` 时**不真删**，而是移入本工具的回收站
//! （`~/.twin-switch/trash`，同盘 rename，几乎零成本），随时可清空释放空间。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

use crate::modules::config::{self, store_dir};
use crate::modules::fs_remove::remove_tree_with_retry;
use crate::modules::trae_delete::delete_sessions;
use crate::modules::trae_discover::{
    get_client, is_merged_shadow, list_installed_clients, merged_host_label, user_data_dir,
};
use crate::modules::trae_export::{
    backup_dir, batches_with_facts, deleted_sessions_dir, export_dir, import_backup_dir,
    wb_import_backup_dir,
};
use crate::modules::trae_switch::is_running_own;

/// 客户端里**可再生**的缓存/日志（相对 userData 根）。第二个元素是给人看的说明。
///
/// 刻意不含 `Local Storage` / `Session Storage` / `Network` / `User/globalStorage` /
/// `Preferences` —— 那些关系到登录态与偏好，删了要重新登录。
const CLIENT_RESIDUE: [(&str, &str); 17] = [
    ("Cache", "HTTP 磁盘缓存"),
    ("Code Cache", "JS 代码缓存"),
    ("GPUCache", "GPU 缓存"),
    ("DawnGraphiteCache", "Dawn 图形缓存"),
    ("DawnWebGPUCache", "Dawn WebGPU 缓存"),
    ("GrShaderCache", "着色器缓存"),
    ("ShaderCache", "着色器缓存"),
    ("VMCache", "V8 编译缓存"),
    ("CachedData", "Electron 数据缓存"),
    ("CachedConfigurations", "配置缓存"),
    ("CachedExtensionVSIXs", "扩展 VSIX 缓存"),
    ("CachedProfilesData", "配置档案缓存"),
    ("blob_storage", "Blob 临时存储"),
    ("Shared Dictionary", "共享压缩字典"),
    ("DIPS", "隐私沙盒统计"),
    ("VideoDecodeStats", "视频解码统计"),
    ("Crashpad", "崩溃转储"),
];

/// 客户端分区（`Partitions/<name>/`）里同样可再生的子目录。
const PARTITION_RESIDUE: [&str; 7] = [
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "Shared Dictionary",
    "DIPS",
];

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

fn mb(bytes: u64) -> f64 {
    (bytes as f64 / 1_048_576.0 * 10.0).round() / 10.0
}

/// 递归统计路径字节数（只读）。
fn path_size(p: &Path) -> u64 {
    let Ok(md) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    if md.is_file() {
        return md.len();
    }
    if !md.is_dir() {
        return 0;
    }
    let Ok(rd) = std::fs::read_dir(p) else {
        return 0;
    };
    rd.flatten().map(|e| path_size(&e.path())).sum()
}

/// 条目 id：`前缀 + 规范化绝对路径`。仅用于前后端之间对齐选择。
fn id_of(prefix: &str, p: &Path) -> String {
    format!("{prefix}:{}", p.to_string_lossy().replace('\\', "/"))
}

/// 本页回收站根目录。
pub fn trash_root() -> PathBuf {
    crate::modules::config::data_dir(crate::modules::config::DataKind::Trash).join("trash")
}

/// 硬删除（文件 / 目录 / 符号链接）。
fn hard_remove(p: &Path) -> Result<(), String> {
    let md = std::fs::symlink_metadata(p).map_err(|e| e.to_string())?;
    if md.is_dir() {
        std::fs::remove_dir_all(p).map_err(|e| e.to_string())
    } else {
        std::fs::remove_file(p).map_err(|e| e.to_string())
    }
}

/// 词法规范化：消掉 `.` / `..`，**不碰文件系统**（不要求路径存在）。
///
/// ⚠️ `Path::starts_with` 是**逐组件**比较的，对 `a/trash/../trae` 这种写法它会认为
/// 「以 `a/trash` 开头」⇒ 判据会被 `..` 骗过去。凡是拿路径做「在不在某目录下」的
/// 判断，两边都必须先过这里。
pub fn lexically_normalized(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 该路径是否必须**硬删**（不进回收站）。
///
/// ⚠️⚠️ 回收站自己（以及它里面的任何东西）只有一个合理动作：**清空**。
///    「把回收站移进回收站」不只是没意义 —— 它就是 2026-10-14 撑爆 C 盘那次事故
///    （116 GB）的触发器，机制见 [`move_to_trash`] 的注释。所以这里钉死成硬删。
fn must_hard_remove(p: &Path) -> bool {
    let t = lexically_normalized(&trash_root());
    let q = lexically_normalized(p);
    q == t || q.starts_with(&t)
}

/// 移入回收站（同盘 `rename`，几乎零成本）；跨盘时退化为「复制 + 删除」。
///
/// ⚠️⚠️ **绝不能把某个目录移进它自己里面**（`dest` 落在 `p` 的子树中）。两个原因：
///   ① 同盘 `rename` 在这种情形下必然失败（Windows 报 `os error 5 / 拒绝访问`），
///   ② 于是退化到 `copy_recursive`，而它一边写、一边又能读到刚写出来的那些目录
///      ⇒ **无限自我嵌套**，直到把盘写满。
///    真机症状：用户在清理页勾了「清理回收站」→ 回收站被「移进回收站」→
///    `~/.twin-switch/trash` 里出现 `trash/<stamp>/000/trash/<stamp>/000/trash/…`，
///    一路写到 C 盘只剩 0 字节（实测 2 MB 的回收站能涨到 100 MB+ 仍未停）。
///    正常调用链已被 [`must_hard_remove`] 拦住，这里是纵深的第二道闸。
fn move_to_trash(p: &Path, stamp: &str, seq: usize) -> Result<PathBuf, String> {
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".to_string());
    let dest_dir = trash_root().join(stamp).join(format!("{seq:03}"));
    let dest = dest_dir.join(&name);
    if lexically_normalized(&dest).starts_with(&lexically_normalized(p)) {
        return Err(format!(
            "拒绝执行：目标 {} 落在源目录自己里面（会造成无限自我复制），已跳过",
            dest.display()
        ));
    }
    std::fs::create_dir_all(&dest_dir).map_err(|e| format!("创建回收站目录失败: {e}"))?;
    if std::fs::rename(p, &dest).is_ok() {
        return Ok(dest);
    }
    // 跨盘：递归复制后再删源
    copy_recursive(p, &dest, &dest).map_err(|e| format!("移入回收站失败: {e}"))?;
    hard_remove(p)?;
    Ok(dest)
}

/// 递归复制。`stop_at` = 本次要写出的目标根 —— **遇到它会成为其祖先的条目一律跳过**，
/// 否则源里包含目标时会把新写出的内容再复制一遍，无限嵌套（见 [`move_to_trash`]）。
fn copy_recursive(src: &Path, dst: &Path, stop_at: &Path) -> std::io::Result<()> {
    let md = std::fs::symlink_metadata(src)?;
    if md.is_dir() {
        std::fs::create_dir_all(dst)?;
        for e in std::fs::read_dir(src)?.flatten() {
            let child = e.path();
            if stop_at.starts_with(&child) {
                continue;
            }
            copy_recursive(&child, &dst.join(e.file_name()), stop_at)?;
        }
        Ok(())
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst).map(|_| ())
    }
}

/// 组装一个「目录/文件」型条目。
fn file_item(
    category: &'static str,
    path: &Path,
    title: String,
    detail: String,
    recommended: bool,
    needs_client_stop: bool,
) -> Value {
    let bytes = path_size(path);
    json!({
        "id": id_of(category, path),
        "kind": if path.is_dir() { "dir" } else { "file" },
        "category": category,
        "title": title,
        "detail": detail,
        "bytes": bytes,
        "bytes_mb": mb(bytes),
        "recommended": recommended,
        "needs_client_stop": needs_client_stop,
        "client_key": "",
        "client_label": "",
        "session_id": "",
        "turns": 0,
        "updated": "",
        "paths": [path.to_string_lossy()],
    })
}

// ---------------------------------------------------------------------------
// 扫描（只读）
// ---------------------------------------------------------------------------

/// 扫描缓存文件名（落在 `config::cache_dir()`）。
const CACHE_NAME: &str = "trae-cleanup.json";
/// 缓存结构版本，字段一改就 +1。
///
/// v2（T62）：新增 `backup_policy`，以及每个备份批次的 `over_policy` / `policy_reason`；
/// `tool_dirs` 补上 `trae/heal_tmp` 与 `trae/edit_tmp`（原来完全清不到，实测 626 MB + 379 MB）。
const CACHE_VERSION: u64 = 3;
/// 「这份缓存算旧了」的阈值：10 分钟。
///
/// **注意它不再是「过期就丢」的闸门**（v0.0.23 改）：以前超过 10 分钟就回落到实时扫描，
/// 结果是「每次点进清理页都白等几秒」，与用户「之前扫过的记录可以用」的诉求相反。
/// 现在超时只是给结果打上 `stale = true`，由界面提示、由用户决定要不要重扫。
const CACHE_TTL_MS: i64 = 10 * 60 * 1000;

/// 带缓存的扫描：**有缓存就用缓存**（毫秒级），只有在根本没有缓存时才扫。
///
/// `force = true` 跳过缓存（前端「重新扫描」按钮）。
///
/// 返回值在原结构上多四个字段：
/// - `cached`：本次结果是否来自缓存；
/// - `scannedAt`：这一份数据的生成时间；
/// - `ageMs`：距离生成过了多久（实时扫描为 0）；
/// - `stale`：缓存是否已超过 [`CACHE_TTL_MS`]（界面上提示「建议重新扫描」）。
///
/// 为什么要缓存：`scan()` 要递归统计几 GB 目录（本机实测 5.5 s）。它虽然已经
/// 走后台线程、不再冻界面，但每次进清理页都白等 5 秒没有意义。
///
/// 新鲜数据从哪来：**应用启动时首页会在后台扫一遍**（`HomePage::loadReclaim`），
/// 清理完之后也会立刻重扫一次。所以「进页面」这条路完全可以只读缓存。
pub fn cached(force: bool) -> Result<Value, String> {
    if !force {
        if let Some((mut payload, age, stale)) =
            config::read_cache_slot_stale_ok(CACHE_NAME, CACHE_VERSION, CACHE_TTL_MS)
        {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("cached".into(), json!(true));
                obj.insert("ageMs".into(), json!(age));
                obj.insert("stale".into(), json!(stale));
            }
            return Ok(payload);
        }
    }
    let mut out = scan()?;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("cached".into(), json!(false));
        obj.insert("stale".into(), json!(false));
        obj.insert("scannedAt".into(), json!(config::now_ms()));
        obj.insert("ageMs".into(), json!(0));
    }
    config::write_cache_slot(CACHE_NAME, CACHE_VERSION, &out);
    Ok(out)
}

/// 扫描本机 Trae 相关的全部可清理项；**不改动任何文件与数据库**。
pub fn scan() -> Result<Value, String> {
    let mut cats: Vec<Value> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    let (sessions, mut sess_notes) = scan_sessions();
    notes.append(&mut sess_notes);
    cats.push(sessions);
    cats.push(scan_tool_residue());
    let (client, mut cli_notes) = scan_client_residue();
    notes.append(&mut cli_notes);
    cats.push(client);
    cats.push(scan_recycle());

    let total: u64 = cats.iter().filter_map(|c| c["bytes"].as_u64()).sum();
    Ok(json!({
        "store_root": store_dir().to_string_lossy(),
        "trash_root": trash_root().to_string_lossy(),
        "total_bytes": total,
        "total_mb": mb(total),
        "categories": cats,
        "notes": notes,
    }))
}

/// 第 1 类：Trae 库里的会话。
fn scan_sessions() -> (Value, Vec<String>) {
    let mut items: Vec<Value> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    for c in list_installed_clients() {
        if !c.installed {
            continue;
        }
        let Some(client) = get_client(&c.key) else {
            continue;
        };
        if is_merged_shadow(&c) {
            // ⚠️⚠️ T61：这里**绝不能**报「正在运行」——`is_running` 会回退成承载方
            //    `Trae CN` 的映像名，只要用户开着 IDE 就是谎报；而用户照着提示去删会话，
            //    旧实现真的会把 IDE 一起杀掉。合并后它的旧库没有任何进程持有。
            if let Some(host) = merged_host_label(&c) {
                notes.push(format!(
                    "{} 已并入{}、本机已没有它自己的程序 —— 只剩历史数据；删除它的会话不会结束任何进程。",
                    c.label, host
                ));
            }
        } else if is_running_own(client) {
            notes.push(format!(
                "{} 正在运行：删除会话时会自动结束进程，并在完成后重新启动。",
                c.label
            ));
        }
        match crate::modules::trae_export::list_sessions(&c.key) {
            Ok(list) => {
                for s in list {
                    // 空会话（一轮都没有）几乎都是误建/中断留下的，默认勾选
                    let empty = s.turns == 0;
                    items.push(json!({
                        "id": format!("session:{}:{}", c.key, s.id),
                        "kind": "session",
                        "category": "sessions",
                        "title": if s.title.trim().is_empty() { "（无标题）".to_string() } else { s.title.clone() },
                        "detail": format!("{} · {} 轮 · 更新 {}", c.label, s.turns, s.updated),
                        "bytes": 0,
                        "bytes_mb": 0.0,
                        "recommended": empty,
                        "needs_client_stop": true,
                        "client_key": c.key,
                        "client_label": c.label,
                        "session_id": s.id,
                        "turns": s.turns,
                        "owner": s.owner_label,
                        "owner_uid": s.owner_uid,
                        "updated": s.updated,
                        "created": s.created,
                        "paths": [],
                    }));
                }
            }
            Err(e) => notes.push(format!("{} 的会话列表暂时读不到：{e}", c.label)),
        }
    }

    let recommended = items.iter().filter(|i| i["recommended"] == json!(true)).count();
    (
        json!({
            "id": "sessions",
            "title": "Trae 会话与记录",
            "desc": "删除 Trae 库里的会话（整库备份 → 加密回写 → 会话文件进回收站）。批量删除只做一次回写、只留一份备份。",
            "bytes": 0,
            "count": items.len(),
            "recommended_count": recommended,
            "items": items,
        }),
        notes,
    )
}

/// 第 2 类：本工具的中间产物与备份。
fn scan_tool_residue() -> Value {
    let mut items: Vec<Value> = Vec::new();

    // 本页的「可清理」标记必须与真正删文件的判据**同源** ⇒ 用当前设置里的保留策略来判，
    // 界面上同时把策略原文摆出来（用户要能对上「我设的 30 天 / 3 份 / 4 GB」）。
    let policy = crate::modules::settings::load().backup_retention;
    let now_ms = crate::modules::config::now_ms();

    // 2.1 整库备份批次 —— 每批 ≈ 一个整库（300 MB 量级），按批列出让用户自己挑
    for (dir, label, prefix) in [
        (backup_dir(), "删除会话前的整库备份", "backup"),
        (import_backup_dir(), "分批导入的整库备份", "import_backup"),
        (wb_import_backup_dir(), "WorkBuddy 导入的整库备份", "wb_import_backup"),
        (
            crate::modules::trae_export::wb_export_backup_dir(),
            "导出到 WorkBuddy 前的整库备份",
            "wb_export_backup",
        ),
    ] {
        let mut pairs = batches_with_facts(&dir);
        if pairs.is_empty() {
            continue;
        }
        // ⚠️ **按真实时间重排**（owner 升序 → 时间升序 → 名字兜底），不要照抄 `list_backup_batches`
        //    的 `(owner, stamp)` 字典序。字典序只在「名字里带得出时间」时才等于时间序：
        //    T66 起历史遗留的 `heal-1791298713` 与裸时间戳目录会**共用一个 owner**，
        //    而 `heal-*` 的字典序排在 `2026...` 后面 ⇒ 会被误标成「最新一批」，
        //    用户按「先清最老的」去勾就会勾错。`at_ms` 才是唯一的排序依据。
        pairs.sort_by(|a, b| {
            a.0.owner
                .cmp(&b.0.owner)
                .then(a.1.at_ms.cmp(&b.1.at_ms))
                .then(a.0.stamp.cmp(&b.0.stamp))
        });
        // 谁超出策略，由**唯一那个**判定函数说了算（界面上的原因与它同源）
        let facts: Vec<crate::modules::settings::BatchFacts> =
            pairs.iter().map(|(_, f)| f.clone()).collect();
        let over: BTreeMap<usize, String> = crate::modules::settings::excess_with_reasons(
            &facts,
            &policy,
            now_ms,
        )
        .into_iter()
        .map(|(i, rules)| {
            let txt = rules
                .iter()
                .map(|r| r.describe(&policy))
                .collect::<Vec<_>>()
                .join("；");
            (i, txt)
        })
        .collect();
        // 每个客户端最旧 / 最新的一批。
        // ⚠️ `pairs` 现已按 owner 分组、组内**从旧到新** —— 这正是用户要的
        //    「优先清最老的」：列表头几条就是该先清的。
        let mut first_of: BTreeMap<&str, usize> = BTreeMap::new();
        let mut last_of: BTreeMap<&str, usize> = BTreeMap::new();
        for (i, (b, _)) in pairs.iter().enumerate() {
            first_of.entry(b.owner.as_str()).or_insert(i);
            last_of.insert(b.owner.as_str(), i);
        }
        for (i, (b, _)) in pairs.iter().enumerate() {
            let is_newest = last_of.get(b.owner.as_str()) == Some(&i);
            let is_oldest = !is_newest && first_of.get(b.owner.as_str()) == Some(&i);
            // 有些批次名不带客户端前缀（例如 `20261004-220644`），此时解析出的
            // stamp 为空、owner 本身就是时间戳 —— 显示时要把它当时间用。
            let (owner_disp, stamp_disp) = if b.stamp.is_empty() {
                (String::new(), pretty_stamp(&b.owner))
            } else {
                (b.owner.clone(), pretty_stamp(&b.stamp))
            };
            let shown_title = if owner_disp.is_empty() {
                format!("{label} · {stamp_disp}")
            } else {
                format!("{label} · {owner_disp} · {stamp_disp}")
            };
            let reason = over.get(&i).cloned().unwrap_or_default();
            let tail = if is_newest {
                "· 最新一批，保留可回滚".to_string()
            } else if is_oldest && !reason.is_empty() {
                format!("· 该客户端最旧的一批 · 超出保留策略：{reason}")
            } else if is_oldest {
                "· 该客户端最旧的一批".to_string()
            } else if reason.is_empty() {
                "· 在保留策略内".to_string()
            } else {
                format!("· 超出保留策略：{reason}")
            };
            let detail = format!("{}（{} 个文件）{tail}", dir_label(&dir), b.paths.len());
            items.push(json!({
                "id": format!("{prefix}:{}:{}", b.owner, b.stamp),
                "kind": "batch",
                "category": "tool_residue",
                "title": shown_title,
                "detail": detail,
                "bytes": b.bytes,
                "bytes_mb": mb(b.bytes),
                // 超出策略的默认勾选；最新一批是安全网，默认不勾
                "recommended": !is_newest && !reason.is_empty(),
                "over_policy": !reason.is_empty(),
                "policy_reason": reason,
                // 该客户端当前最旧的一批 —— 界面上给它一个「最旧」标记，
                // 让「先从最老的清」这条规则看得见。
                "oldest": is_oldest,
                "needs_client_stop": false,
                "client_key": b.owner.clone(),
                "client_label": "",
                "session_id": "",
                "turns": 0,
                "updated": stamp_disp,
                "paths": b.paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
            }));
        }
    }

    // 2.2 中间产物 / 快照 / 日志
    //
    // ⚠️ T62 补了 `trae/heal_tmp` 与 `trae/edit_tmp`：这两个目录原来**完全没被列出**，
    //    所以用户点「清理」也清不到它们（本机实测 626 MB + 379 MB 一直躺着）。
    //    同一个功能里攒中间产物的目录有七八个，加新目录时务必一起加进来。
    //
    // ⚠️ issue #26：这里的路径**必须**走 `data_subdir(Cache, ..)`，与真正写盘的
    //    `trae_export::work_dir()` / `workbuddy_import` 同源。写死 `store_dir()` 时
    //    用户把缓存改到 D 盘，页面还在扫 C 盘 —— 显示 0 B，实际几十 MB 躺在新位置。
    let cache = crate::modules::config::DataKind::Cache;
    let csub = |parts: &[&str]| crate::modules::config::data_subdir(cache, parts);
    let mut tool_dirs: Vec<(PathBuf, &str, &str, bool)> = vec![
        (csub(&["workbuddy_import"]), "WorkBuddy 导入的中间产物", "导入时写库暂存，可随时重建", true),
        (csub(&["workbuddy_scan"]), "WorkBuddy 库扫描快照", "为避免与客户端争 WAL 锁而复制，可随时重建", true),
        (csub(&["trae", "import_tmp"]), "分批导入临时目录", "导入中断留下的中间文件", true),
        (csub(&["trae", "delete_tmp"]), "删除临时目录", "删除中断留下的中间文件", true),
        (csub(&["trae", "edit_tmp"]), "编辑回写临时目录", "改回合中断留下的中间文件", true),
        (csub(&["trae", "heal_tmp"]), "修复临时目录", "修复整库中断留下的中间文件", true),
        (csub(&["trae", "usage_heal_tmp"]), "用量修复临时目录", "修复用量中断留下的中间文件", true),
        (csub(&["trae", "heal_uid_tmp"]), "归属修复临时目录", "修复账号归属中断留下的中间文件", true),
        (csub(&["trae", "sql_tmp"]), "手工 SQL 临时目录", "执行 SQL 中断留下的中间文件", true),
        (csub(&["trae", "clone_diag"]), "克隆诊断临时目录", "诊断克隆中断留下的中间文件", true),
        (csub(&["trae", "decrypted"]), "解密快照", "读取会话时的解密副本，删后下次读取自动重建", true),
        (store_dir().join("trae").join("logs"), "工具运行日志", "", true),
        (export_dir(), "导出产物（会话包 / Markdown）", "「导出」功能生成的文件", false),
    ];
    // 旧位置残留：用户把某一类数据改到别的盘之后，原盘里那批**不会被自动搬迁**
    // （改目录只影响新写入），所以仍然列出来，让他自己决定删不删。
    let legacy: [(PathBuf, &str); 7] = [
        (store_dir().join("workbuddy_import"), "WorkBuddy 导入的中间产物（旧位置）"),
        (store_dir().join("workbuddy_scan"), "WorkBuddy 库扫描快照（旧位置）"),
        (store_dir().join("trae").join("import_tmp"), "分批导入临时目录（旧位置）"),
        (store_dir().join("trae").join("delete_tmp"), "删除临时目录（旧位置）"),
        (store_dir().join("trae").join("edit_tmp"), "编辑回写临时目录（旧位置）"),
        (store_dir().join("trae").join("heal_tmp"), "修复临时目录（旧位置）"),
        (store_dir().join("trae").join("decrypted"), "解密快照（旧位置）"),
    ];
    for (p, title) in legacy {
        if p.exists() && !tool_dirs.iter().any(|(q, ..)| *q == p) {
            tool_dirs.push((p, title, "改数据目录前留在原位置的文件，可随时删", true));
        }
    }
    for (p, title, detail, rec) in tool_dirs {
        if p.exists() {
            items.push(file_item(
                "tool_residue",
                &p,
                title.to_string(),
                detail.to_string(),
                rec,
                false,
            ));
        }
    }
    // 工具根目录的错误日志
    for name in ["error.log"] {
        let p = store_dir().join(name);
        if p.is_file() {
            items.push(file_item(
                "tool_residue",
                &p,
                "工具错误日志".to_string(),
                String::new(),
                true,
                false,
            ));
        }
    }

    let mut cat = tool_category(
        "tool_residue",
        "工具残留（本工具目录）",
        // ⚠️ 这段是**纯文本**渲染（前端 `{cat.desc}`），不要写 Markdown 星号 ——
        //    会原样显示成 `**…**`。
        "整库备份、解密快照、导入中间产物与日志。删除后不影响已写入 Trae 的数据。\
         整库备份按客户端分组、最旧的排在前面 —— 清理顺序就是先从最老的清，\
         每个客户端最新的一批永远保留（可回滚）。",
        items,
    );
    // 把当前保留策略原文摆到这一类的头上：界面上「哪些批次超出策略」的标法必须与它同源，
    // 用户看到「超出保留策略：超过 30 天」时也要能直接对上自己在设置里填的数。
    if let Some(o) = cat.as_object_mut() {
        o.insert(
            "backup_policy".into(),
            json!({
                "summary": policy.summary(),
                "enabled": policy.enabled,
                "keepDays": policy.keep_days,
                "keepCount": policy.keep_count,
                "maxTotalMb": policy.max_total_mb,
                // T66：写库前备份的开关状态也一并带出来 —— 清理页是用户「发现备份占了盘」
                // 的第一现场，不在这里告诉他「新备份已经默认不做了」，他就只能看到一堆旧备份发懵。
                "beforeWrite": crate::modules::settings::backup_before_write(),
            }),
        );
    }
    cat
}

/// 一条条目吃掉**多个**路径（合并视图用；删除侧本来就按 `paths` 逐个删，见 `delete_items`）。
///
/// ⚠️ `id` 必须**跨扫描稳定**：用 `synthetic_id`（调用方给一个不随目录内容变化的名字），
/// 别拿第一个路径 —— 那份缓存被删掉之后 id 就变了，勾选状态会错位。
fn file_item_multi(
    category: &'static str,
    synthetic_id: &str,
    paths: &[PathBuf],
    title: String,
    detail: String,
    recommended: bool,
    needs_client_stop: bool,
) -> Value {
    let bytes: u64 = paths.iter().map(|p| path_size(p)).sum();
    json!({
        "id": format!("{category}:{synthetic_id}"),
        "kind": "dir",
        "category": category,
        "title": title,
        "detail": detail,
        "bytes": bytes,
        "bytes_mb": mb(bytes),
        "recommended": recommended,
        "needs_client_stop": needs_client_stop,
        "client_key": "",
        "client_label": "",
        "session_id": "",
        "turns": 0,
        "updated": "",
        "paths": paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
        "merged_paths": paths.len(),
    })
}

/// 第 3 类：Trae 客户端的可再生缓存。
fn scan_client_residue() -> (Value, Vec<String>) {
    let mut items: Vec<Value> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    for c in list_installed_clients() {
        if !c.installed {
            continue;
        }
        let Some(client) = get_client(&c.key) else {
            continue;
        };
        let root = user_data_dir(client);
        // ⚠️ T61：同上 —— 已并入且本机无自己程序的客户端，它的缓存**没有被任何进程占用**，
        //    不能提示「请先关闭客户端」（那个客户端已经不存在了）。
        let merged_shadow = is_merged_shadow(&c);
        let running = !merged_shadow && is_running_own(client);
        if running {
            notes.push(format!(
                "{} 正在运行：客户端缓存被进程占用，请先关闭客户端再清理（其余项不受影响）。",
                c.label
            ));
        }

        // 先把这一份客户端的残留收成一个局部列表，再决定「逐条列」还是「折成一条」。
        //
        // ⚠️ 分成两堆：`cache_rows` 是可再生的缓存/日志（合并视图里可以默认勾选）；
        //    `keep_rows` 是**删了找不回来**的东西（编辑器的本地文件历史）—— 它永远单独成条、
        //    永远不默认勾选。合并成一条时如果把它一起吞进去，就等于替用户勾了「删掉撤销历史」。
        let mut cache_rows: Vec<(PathBuf, String, String)> = Vec::new();
        let mut keep_rows: Vec<(PathBuf, String, String)> = Vec::new();
        let mut push = |p: PathBuf, label: String, desc: String, generable: bool| {
            if p.exists() && path_size(&p) > 0 {
                if generable {
                    cache_rows.push((p, label, desc));
                } else {
                    keep_rows.push((p, label, desc));
                }
            }
        };

        for (rel, desc) in CLIENT_RESIDUE {
            push(
                root.join(rel),
                rel.to_string(),
                format!("{desc}（可再生，不影响登录态）"),
                true,
            );
        }
        push(
            root.join("logs"),
            "logs".into(),
            "客户端运行日志（可再生）".into(),
            true,
        );
        push(
            root.join("User").join("History"),
            "本地文件历史".into(),
            "编辑器的文件历史与撤销记录，删后无法找回".into(),
            false,
        );
        // 分区缓存：只碰缓存子目录，绝不动 Local Storage / Network
        let partitions = root.join("Partitions");
        if let Ok(rd) = std::fs::read_dir(&partitions) {
            for ent in rd.flatten() {
                if !ent.path().is_dir() {
                    continue;
                }
                for rel in PARTITION_RESIDUE {
                    let part = ent.file_name().to_string_lossy().into_owned();
                    push(
                        ent.path().join(rel),
                        format!("{part}/{rel}"),
                        "分区缓存（可再生，不影响登录态）".to_string(),
                        true,
                    );
                }
            }
        }

        if merged_shadow {
            // ⚠️⚠️ T61：合并后只剩历史数据 —— 真机上这一份会刷出 **17 行**
            //    `TRAE SOLO CN · Cache / Code Cache / GPUCache / …`，看着像这个客户端还装着。
            //    折成**一条**（只折可再生的那些）：标题写明「已并入谁」，说明写明「只剩历史数据」。
            if !cache_rows.is_empty() {
                let host = merged_host_label(&c).unwrap_or("承载方");
                let paths: Vec<PathBuf> = cache_rows.iter().map(|(p, _, _)| p.clone()).collect();
                let mut item = file_item_multi(
                    "client_residue",
                    &format!("merged-shadow:{}", c.key),
                    &paths,
                    format!("{}（已并入 {}）· 历史缓存", c.label, host),
                    format!(
                        "本机已没有它自己的程序，只剩合并前留下的 {} 项缓存与日志。删除它们不会影响 {}，\
                         也不会结束任何进程（均可再生，登录态与偏好设置不受影响）。",
                        paths.len(), host
                    ),
                    true,
                    false,
                );
                // 界面据此画「已并入」标记 / 自查探针据此断言「影子没有再拆成十几行」。
                item["merged_shadow"] = json!(true);
                item["client_key"] = json!(c.key);
                items.push(item);
            }
            for (p, label, desc) in keep_rows {
                items.push(file_item(
                    "client_residue",
                    &p,
                    format!("{}（已并入）· {}", c.label, label),
                    format!("{desc}（本机已没有这个客户端的程序，只剩历史数据）"),
                    false,
                    false,
                ));
            }
            continue;
        }

        for (p, label, desc) in cache_rows.into_iter().chain(keep_rows) {
            items.push(file_item(
                "client_residue",
                &p,
                format!("{} · {}", c.label, label),
                desc,
                false,
                true,
            ));
        }
    }

    (
        tool_category(
            "client_residue",
            "客户端残留（Trae 自身缓存）",
            "Chromium/Electron 缓存、日志与崩溃转储。不碰登录态与偏好设置；清理前请关闭客户端。",
            items,
        ),
        notes,
    )
}

/// 第 4 类：回收站。
fn scan_recycle() -> Value {
    let mut items: Vec<Value> = Vec::new();
    let ds = deleted_sessions_dir();
    if ds.is_dir() {
        let n = std::fs::read_dir(&ds).map(|r| r.flatten().count()).unwrap_or(0);
        if n > 0 {
            items.push(file_item(
                "recycle",
                &ds,
                "会话回收站".to_string(),
                format!("{n} 个已删除会话的归档文件，清空后无法恢复"),
                false,
                false,
            ));
        }
    }
    let t = trash_root();
    if t.is_dir() {
        let n = std::fs::read_dir(&t).map(|r| r.flatten().count()).unwrap_or(0);
        if n > 0 {
            items.push(file_item(
                "recycle",
                &t,
                "清理回收站".to_string(),
                format!("{n} 批本页清理时移入的内容，清空后无法恢复"),
                false,
                false,
            ));
        }
    }
    tool_category(
        "recycle",
        "回收站",
        "这两处是安全网：确认不再需要回滚后再清空，才能真释放磁盘。",
        items,
    )
}

/// 统一的分类包装。
fn tool_category(id: &str, title: &str, desc: &str, items: Vec<Value>) -> Value {
    let bytes: u64 = items.iter().filter_map(|i| i["bytes"].as_u64()).sum();
    let recommended = items.iter().filter(|i| i["recommended"] == json!(true)).count();
    json!({
        "id": id,
        "title": title,
        "desc": desc,
        "bytes": bytes,
        "bytes_mb": mb(bytes),
        "count": items.len(),
        "recommended_count": recommended,
        "items": items,
    })
}

fn dir_label(p: &Path) -> String {
    // 备份目录可能已经不在核心目录下（用户在设置里改到别的盘），
    // 所以逐个数据根试一遍，相对路径比一长串绝对路径好读。
    let roots = [
        store_dir(),
        crate::modules::config::data_dir(crate::modules::config::DataKind::Cache),
        crate::modules::config::data_dir(crate::modules::config::DataKind::Backups),
        crate::modules::config::data_dir(crate::modules::config::DataKind::Exports),
        crate::modules::config::data_dir(crate::modules::config::DataKind::Trash),
    ];
    for r in roots {
        if let Ok(rel) = p.strip_prefix(&r) {
            return rel.to_string_lossy().replace('\\', "/");
        }
    }
    p.to_string_lossy().into_owned()
}

/// `20261005_093156` → `2026-10-05 09:31`
fn pretty_stamp(s: &str) -> String {
    let digits: String = s.chars().filter(char::is_ascii_digit).collect();
    if digits.len() >= 12 {
        format!(
            "{}-{}-{} {}:{}",
            &digits[0..4],
            &digits[4..6],
            &digits[6..8],
            &digits[8..10],
            &digits[10..12]
        )
    } else {
        s.to_string()
    }
}

// ---------------------------------------------------------------------------
// 执行
// ---------------------------------------------------------------------------

/// 执行清理。
///
/// `ids` 来自 [`scan`] 的条目 id；`hard = true` 表示直接删除（不进回收站）。
pub fn purge(ids: &[String], hard: bool, on_log: Option<&dyn Fn(&str)>) -> Result<Value, String> {
    let log = |m: &str| {
        if let Some(f) = on_log {
            f(m);
        }
    };
    if ids.is_empty() {
        return Err("没有选中任何要清理的项".to_string());
    }

    // 重新扫描拿权威定义，避免前端传来过期的 id / 路径
    let snapshot = scan()?;
    let wanted: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
    let mut known: BTreeSet<String> = BTreeSet::new();

    let mut session_sel: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // (客户端, 会话 id, 归属账号 uid) —— uid 必须在这里就取出来，
    // 本地删完之后解密库里就没有这一行了，云端同步会无从判断归属。
    let mut session_targets: Vec<(String, String, String)> = Vec::new();
    let mut file_sel: Vec<(String, PathBuf, bool)> = Vec::new();

    for cat in snapshot["categories"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        let category = cat["id"].as_str().unwrap_or("").to_string();
        let Some(items) = cat["items"].as_array() else {
            continue;
        };
        for it in items {
            let id = it["id"].as_str().unwrap_or("").to_string();
            known.insert(id.clone());
            if !wanted.contains(id.as_str()) {
                continue;
            }
            if category == "sessions" {
                let ck = it["client_key"].as_str().unwrap_or("").to_string();
                let sid = it["session_id"].as_str().unwrap_or("").to_string();
                if !ck.is_empty() && !sid.is_empty() {
                    session_targets.push((
                        ck.clone(),
                        sid.clone(),
                        it["owner_uid"].as_str().unwrap_or("").to_string(),
                    ));
                    session_sel.entry(ck).or_default().push(sid);
                }
                continue;
            }
            for p in it["paths"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                if let Some(s) = p.as_str() {
                    let pb = PathBuf::from(s);
                    // 兜底：绝不允许把工具根目录 / 用户数据根目录整个删掉
                    if is_protected(&pb) {
                        continue;
                    }
                    // ⚠️⚠️ 回收站自己（含它里面的东西）一律**硬删**：见 `must_hard_remove`。
                    //    它一进 `move_to_trash` 就会「被移进自己里面」⇒ 无限自我复制撑爆磁盘。
                    let force_hard = must_hard_remove(&pb);
                    file_sel.push((category.clone(), pb, force_hard));
                }
            }
        }
    }

    let unknown: Vec<String> = wanted
        .iter()
        .filter(|w| !known.contains(**w))
        .map(|w| (*w).to_string())
        .collect();

    let mut errors: Vec<String> = Vec::new();
    let mut details: Vec<Value> = Vec::new();
    let mut removed = 0usize;
    let mut freed = 0u64;

    // 1) 会话：按客户端各走一趟批量删除
    for (ck, sids) in &session_sel {
        log(&format!("{}：批量删除 {} 个会话…", ck, sids.len()));
        match delete_sessions(ck, sids, on_log) {
            Ok(v) => {
                removed += sids.len();
                details.push(json!({
                    "kind": "sessions",
                    "client": ck,
                    "count": sids.len(),
                    "result": v,
                }));
            }
            Err(e) => errors.push(format!("{ck}：删除会话失败 —— {e}")),
        }
    }

    // 2) 文件 / 目录
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S").to_string();
    let mut seq = 0usize;
    for (category, p, force_hard) in &file_sel {
        if !p.exists() {
            continue;
        }
        let sz = path_size(p);
        let effective_hard = hard || *force_hard;
        let outcome = if effective_hard {
            hard_remove(p)
        } else {
            move_to_trash(p, &stamp, seq).map(|_| ())
        };
        match outcome {
            Ok(_) => {
                seq += 1;
                removed += 1;
                freed += sz;
                details.push(json!({
                    "kind": "path",
                    "category": category,
                    "path": p.to_string_lossy(),
                    "bytes": sz,
                    "bytes_mb": mb(sz),
                    "hard": effective_hard,
                }));
            }
            Err(e) => errors.push(format!("{}：{e}", p.display())),
        }
    }

    log(&format!(
        "完成：处理 {removed} 项，回收 {:.1} MB{}",
        mb(freed),
        if hard { "" } else { "（未真删，内容已移入回收站）" }
    ));

    // 盘面刚刚变了，扫描缓存立刻作废（下一次进清理页会重扫）。
    config::clear_cache_json(CACHE_NAME);

    Ok(json!({
        "ok": true,
        "hard": hard,
        "removed": removed,
        "freed_bytes": freed,
        "freed_mb": mb(freed),
        "session_count": session_sel.values().map(Vec::len).sum::<usize>(),
        "session_targets": session_targets
            .iter()
            .map(|(c, s, u)| json!({ "client_key": c, "session_id": s, "owner_uid": u }))
            .collect::<Vec<_>>(),
        "details": details,
        "errors": errors,
        "unknown_ids": unknown,
        "trash_root": trash_root().to_string_lossy(),
    }))
}

/// 清空本页回收站（真删，不可恢复）。
///
/// ⚠️ 2026-10-09（T45）：与 `workbuddy_cleanup::empty_trash` **改成同构** ——
/// 逐项删 + 先清只读 + 短退避重试（都走 [`remove_tree_with_retry`]），并把**删不掉的
/// 条目如实上报**（`failed` / `failed_count`）。
///
/// 原来的失败是**静默**的：`hard_remove(&p).is_ok()` 一 `continue` 就等于没发生 ——
/// 用户点「清空回收站」看到的是「已清空 N 项」，实际还留着几个删不掉的目录。
/// 判据：**「清空」要能说清「还剩什么没清掉」。**
pub fn empty_trash() -> Result<Value, String> {
    let root = trash_root();
    let before = path_size(&root);
    let mut removed = 0usize;
    let mut freed = 0u64;
    let mut failed: Vec<String> = Vec::new();
    if root.is_dir() {
        let rd = std::fs::read_dir(&root).map_err(|e| format!("读取回收站失败: {e}"))?;
        for ent in rd.flatten() {
            let p = ent.path();
            let sz = path_size(&p);
            match remove_tree_with_retry(&p) {
                Ok(()) => {
                    removed += 1;
                    freed += sz;
                }
                Err(e) => failed.push(format!("{}（{e}）", ent.file_name().to_string_lossy())),
            }
        }
    }
    // 盘面刚变了，扫描缓存立刻作废。
    config::clear_cache_json(CACHE_NAME);
    Ok(json!({
        "ok": true,
        "removed": removed,
        "before_mb": mb(before),
        "freed_bytes": freed,
        "freed_mb": mb(freed),
        "failed": failed,
        "failed_count": failed.len(),
    }))
}

/// 保护名单：这些路径绝不能被本模块清掉。
///
/// 扫描逻辑本身不会产出它们，这里是**防御性**兜底 —— 万一 id/路径被伪造或过期，
/// 宁可什么都不做，也不能把工具根目录、密钥库、用户数据根整个删掉。
fn is_protected(p: &Path) -> bool {
    let s = p.to_string_lossy().replace('\\', "/");
    let store = store_dir().to_string_lossy().replace('\\', "/");
    if s == store || s == format!("{store}/trae") {
        return true;
    }
    for tail in ["/keys", "/vault", "/handoff"] {
        if s.ends_with(tail) {
            return true;
        }
    }
    // 用户数据根目录本身（`…/Trae CN`）
    list_installed_clients().iter().any(|c| {
        let root = c.user_data_dir.replace('\\', "/");
        s == root
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "trae-cleanup-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn path_size_sums_recursively() {
        let d = tmp("size");
        std::fs::write(d.join("a.txt"), b"12345").unwrap();
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("sub").join("b.txt"), b"123").unwrap();
        assert_eq!(path_size(&d), 8);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// ⚠️⚠️ 回归判据（2026-10-14 撑爆 C 盘那次）：回收站整棵子树都必须走硬删。
    ///
    /// 反证：把 `must_hard_remove` 改回 `false`（即旧行为，回收站也走 `move_to_trash`），
    /// 这条立刻变红 —— 而真机上它会让 `~/.twin-switch/trash` 无限自我嵌套直到写满磁盘。
    #[test]
    fn the_whole_trash_subtree_must_be_hard_removed() {
        let t = trash_root();
        assert!(must_hard_remove(&t), "回收站根必须硬删");
        assert!(
            must_hard_remove(&t.join("20261014_081500").join("000")),
            "回收站里的批次目录必须硬删"
        );
        // 正常条目不受影响：该进回收站的还得进
        assert!(
            !must_hard_remove(&t.join("..").join("trae").join("import_backup")),
            "`..` 写法不许骗过判据（starts_with 不规范化，必须先词法规范化）"
        );
        assert!(!must_hard_remove(&t.join("..").join("trae").join("deleted_sessions")));
        assert!(!must_hard_remove(&store_dir().join("trae").join("deleted_sessions")));
        // 词法上「像」但组件不同的兄弟目录不能误伤
        assert!(!must_hard_remove(&t.join("..").join("trash-old")));
    }

    /// 词法规范化本身：`..` 要真的被消掉。
    #[test]
    fn lexical_normalization_collapses_parent_dir() {
        let base = trash_root();
        assert_eq!(
            lexically_normalized(&base.join("..").join("trae")),
            lexically_normalized(&store_dir().join("trae"))
        );
        assert_eq!(
            lexically_normalized(&base.join(".").join("x")),
            base.join("x")
        );
    }

    /// ⚠️⚠️ 回归判据：复制时**遇到目标所在的那棵子树必须停**。
    ///
    /// 场景就是事故本身 —— 源是回收站，目标写在回收站里面。
    /// 旧实现（`copy_recursive` 没有 `stop_at` 这道闸）会把刚写出的 `trash` 目录再复制一遍，
    /// 2 MB 的输入实测能涨到 124 MB 且**还没停**（自嵌套 185 层）⇒ 撑爆磁盘。
    #[test]
    fn copy_recursive_never_descends_into_the_destination_subtree() {
        let d = tmp("selfnest");
        let src = d.join("trash");
        let old = src.join("20261010_194737").join("000");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("a.bin"), vec![0u8; 4096]).unwrap();

        // 目标落在源里面：src/<新批次>/000/trash
        let dest = src.join("20261014_081500").join("000").join("trash");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();

        copy_recursive(&src, &dest, &dest).unwrap();

        // 只应复制到「旧批次」那一支，绝不能出现嵌套的 trash
        assert_eq!(path_size(&dest), 4096, "应当恰好只有源里的那 4 KB");
        assert!(
            !dest.join("20261014_081500").exists(),
            "目标自己不能被复制进目标里"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 纵深第二道闸：`move_to_trash` 必须能认出「目标在源里面」并**报错返回**，
    /// 而不是退化成复制（真实 `trash_root()` 不可注入，这里验证判据本身）。
    #[test]
    fn move_to_trash_detects_when_the_destination_is_inside_the_source() {
        let d = tmp("guard");
        let src = d.join("trash");
        std::fs::create_dir_all(&src).unwrap();
        let dest = src.join("batch").join("000").join("trash");
        assert!(
            lexically_normalized(&dest).starts_with(&lexically_normalized(&src)),
            "判据必须认出这是自嵌套"
        );
        // 加 `..` 也骗不过去
        let sneaky = src.join("batch").join("..").join("batch").join("000").join("trash");
        assert!(lexically_normalized(&sneaky).starts_with(&lexically_normalized(&src)));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn hard_remove_handles_file_and_dir() {
        let d = tmp("hard");
        let f = d.join("x.txt");
        std::fs::write(&f, b"x").unwrap();
        hard_remove(&f).unwrap();
        assert!(!f.exists());
        let sub = d.join("nested");
        std::fs::create_dir_all(sub.join("deep")).unwrap();
        std::fs::write(sub.join("deep").join("y"), b"y").unwrap();
        hard_remove(&sub).unwrap();
        assert!(!sub.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn copy_recursive_reproduces_tree() {
        let d = tmp("copy");
        let src = d.join("src");
        std::fs::create_dir_all(src.join("a")).unwrap();
        std::fs::write(src.join("a").join("1.txt"), b"hello").unwrap();
        let dst = d.join("dst");
        copy_recursive(&src, &dst, &dst).unwrap();
        assert_eq!(std::fs::read(dst.join("a").join("1.txt")).unwrap(), b"hello");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn pretty_stamp_formats_compact_timestamps() {
        assert_eq!(pretty_stamp("20261005_093156"), "2026-10-05 09:31");
        assert_eq!(pretty_stamp("20261005-093156"), "2026-10-05 09:31");
        assert_eq!(pretty_stamp(""), "");
    }

    #[test]
    fn protected_paths_are_refused() {
        // 工具根目录与 trae 子目录整删会连带毁掉密钥与账号资料
        assert!(is_protected(&store_dir()));
        assert!(is_protected(&store_dir().join("trae")));
        assert!(is_protected(&store_dir().join("trae").join("keys")));
        assert!(is_protected(&store_dir().join("trae").join("vault")));
        // 正常目标不受影响
        assert!(!is_protected(&store_dir().join("trae").join("backup")));
        assert!(!is_protected(&store_dir().join("trae").join("decrypted")));
    }

    #[test]
    fn id_is_stable_and_path_normalized() {
        let p = PathBuf::from("C:\\a\\b\\c");
        assert_eq!(id_of("tool_residue", &p), "tool_residue:C:/a/b/c");
    }
}
