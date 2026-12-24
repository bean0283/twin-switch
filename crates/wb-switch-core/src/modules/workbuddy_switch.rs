//! WorkBuddy（国内版）账号切换编排：结束客户端 → 备份 → 写登录态 → 校验 → 重启。
//!
//! 与 Trae 侧的 `trae_switch` 同构，但载体不同：
//! - Trae 切换改的是客户端 `storage.json` 等**载体文件**；
//! - WorkBuddy 切换只改**一份官方登录态文件** `workbuddy-desktop.info`
//!   （`workbuddy_auth::auth_file_path`）。
//!
//! 失败回滚靠切换前那一份备份：写登录态失败或写后校验不过，就把备份复制回去。
//!
//! ⚠️ 切换会**结束 WorkBuddy 全部进程**，当前未保存的会话会中断。

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::modules::config::{now_ms, store_dir};
use crate::modules::{process_list, settings};
use crate::modules::workbuddy_auth;
use crate::modules::workbuddy_vault;

/// 同一时刻只允许一个切换 / 收尾 / 回滚在跑。
///
/// 界面已禁用按钮，但命令可能被并发入口（快捷键、重放、另一个窗口）再次触发；
/// 后端这道闸是最后防线：第二个请求直接拒绝，绝不出现两个线程交错杀进程/写登录态。
static SWITCH_BUSY: AtomicBool = AtomicBool::new(false);

struct SwitchBusyGuard;

impl SwitchBusyGuard {
    fn acquire() -> Result<Self, String> {
        SWITCH_BUSY
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| "已有切换操作正在进行中，请等待当前操作完成".to_string())?;
        Ok(SwitchBusyGuard)
    }
}

impl Drop for SwitchBusyGuard {
    fn drop(&mut self) {
        SWITCH_BUSY.store(false, Ordering::SeqCst);
    }
}

/// 是否有切换 / 收尾 / 回滚正在进行中。
///
/// 给窗口层用：切换中是「登录态已改写、会话同步/客户端拉起还没完成」的半截状态，
/// 此时关窗（哪怕是隐藏到托盘）会让用户以为操作被中断，也让托盘入口在之后
/// 重新切回这个半截状态。窗口层据此拦截关闭并提示「切换进行中」。
pub fn switch_in_progress() -> bool {
    SWITCH_BUSY.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// 进程
// ---------------------------------------------------------------------------

/// 需要匹配的进程映像名（不含 `.exe`）。
///
/// WorkBuddy 是 Electron 应用，主进程与渲染 / 工具子进程同名，
/// 按映像名一次枚举即可覆盖全部。
fn image_names() -> Vec<String> {
    workbuddy_auth::WINDOWS_IMAGE_NAMES
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// 枚举 WorkBuddy 进程，返回 `(映像名, pid)`。
///
/// 走 [`process_list::find_by_names`]（一次全量快照后内存过滤），
/// 不再按映像名逐个起 `tasklist`。
pub fn list_processes() -> Vec<(String, u32)> {
    process_list::find_by_names(&image_names())
}

/// 客户端是否在运行。
pub fn is_running() -> bool {
    !list_processes().is_empty()
}

/// 结束全部 WorkBuddy 进程（只对**树根**发一次 `taskkill /T /F`，不等结果）。
///
/// 返回出现过的映像名列表。要「杀到真的没了」用 [`wait_until_stopped`]。
pub fn kill_all() -> Vec<String> {
    process_list::kill_now(&image_names()).0
}

/// 等待进程全部退出；期间**反复重试**杀死新冒出来的进程。
///
/// 单纯「等」是不够的：客户端如果被更新器/守护进程重新拉起，进程表永远非空。
/// 详见 [`process_list::kill_tree_and_wait`]。
pub fn wait_until_stopped(timeout_ms: u64) -> bool {
    quit_client(timeout_ms).ok
}

/// 退出客户端并拿到完整结果（谁被结束、几轮、失败原因、是不是被重启了）。
pub fn quit_client(timeout_ms: u64) -> process_list::KillOutcome {
    process_list::kill_tree_and_wait(
        &image_names(),
        Duration::from_millis(timeout_ms),
        &|m| m.is_empty(),
    )
}

// ---------------------------------------------------------------------------
// 客户端路径与启动
// ---------------------------------------------------------------------------

fn exe_cache_file() -> PathBuf {
    store_dir().join("workbuddy-exe.json")
}

fn load_exe_cache() -> Option<PathBuf> {
    let text = std::fs::read_to_string(exe_cache_file()).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let p = PathBuf::from(v.get("path").and_then(|x| x.as_str())?);
    if p.exists() {
        Some(p)
    } else {
        None
    }
}

fn save_exe_cache(p: &Path) {
    let _ = std::fs::create_dir_all(store_dir());
    let _ = std::fs::write(
        exe_cache_file(),
        serde_json::to_string(&json!({ "path": p, "savedAt": now_ms() })).unwrap_or_default(),
    );
}

/// 探测 WorkBuddy 可执行文件 —— **唯一出口**，顺序即优先级：
///
/// 1. **用户在设置里手动指定**的路径（`settings.json` 的 `workbuddyExe`；
///    文件不存在就当没指定，见 [`settings::workbuddy_exe_override`]）；
/// 2. 上次探测成功记下的缓存；
/// 3. 常见安装路径；
/// 4. **它正在跑的进程**（`QueryFullProcessImageNameW`）—— 装到自定义目录时靠这条。
///
/// 不用注册表（`reg.exe` 在受限环境会被拦截），也不用 `wmic`（新系统已移除）。
pub fn resolve_exe() -> Option<PathBuf> {
    if let Some(p) = settings::workbuddy_exe_override() {
        return Some(p);
    }
    if let Some(cached) = load_exe_cache() {
        return Some(cached);
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    // 每个映像名各推一遍常见安装路径（5.12.x 主程序叫 WorkBuddy-app.exe，老版本叫 WorkBuddy.exe）。
    for name in workbuddy_auth::WINDOWS_IMAGE_NAMES {
        if let Ok(pf) = std::env::var("PROGRAMFILES") {
            candidates.push(Path::new(&pf).join(name).join(format!("{name}.exe")));
        }
        if let Ok(pf86) = std::env::var("PROGRAMFILES(X86)") {
            candidates.push(Path::new(&pf86).join(name).join(format!("{name}.exe")));
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            candidates.push(Path::new(&local).join("Programs").join(name).join(format!("{name}.exe")));
            candidates.push(Path::new(&local).join(name).join(format!("{name}.exe")));
        }
    }
    for c in candidates {
        if c.exists() {
            save_exe_cache(&c);
            return Some(c);
        }
    }
    // 兜底：问一次**正在跑的进程**（Electron 多进程，取第一个读得到路径的那条）。
    let names: Vec<String> = workbuddy_auth::WINDOWS_IMAGE_NAMES
        .iter()
        .map(|s| s.to_string())
        .collect();
    for p in crate::modules::process_list::find_by_names_ex(&names) {
        let Some(exe) = crate::modules::process_list::exe_path_of_pid(p.pid) else {
            continue;
        };
        if exe.is_file() {
            save_exe_cache(&exe);
            return Some(exe);
        }
    }
    None
}

/// 启动客户端。
pub fn launch() -> Result<PathBuf, String> {
    let exe = resolve_exe().ok_or_else(|| {
        "未找到 WorkBuddy 安装位置，请手动启动客户端（或把它装到默认目录后重试）".to_string()
    })?;
    Command::new(&exe)
        .spawn()
        .map_err(|e| format!("启动 WorkBuddy 失败（{}）：{e}", exe.display()))?;
    Ok(exe)
}

/// 拉起客户端并**确认它真的起来了**（轮询进程表 + 监视子进程是否秒退）。
///
/// ⚠️⚠️ 为什么不能只用 [`launch`]：`spawn()` 成功只代表「命令发出去了」。
/// 客户端被强杀后单实例锁/管道还没释放时，新进程会被自己判成「已有实例」**立刻退出** ——
/// 而 `spawn` 依然返回 Ok，调用方以为启动成功，用户看到的是「写完了但客户端没起来，
/// 得自己再点一次」（2026-12-06 用户反馈：切号无感、复制会话后要手动重启才生效）。
///
/// Trae 侧早就有 `trae_switch::launch_and_wait`，WorkBuddy 一直缺这个对称实现。
pub fn launch_and_wait(timeout_ms: u64) -> Result<PathBuf, String> {
    let exe = resolve_exe().ok_or_else(|| {
        "未找到 WorkBuddy 安装位置，请手动启动客户端（或把它装到默认目录后重试）".to_string()
    })?;

    // 进程刚被强杀时客户端可能还在收尾，等一下更稳（Trae 侧同一处理）。
    std::thread::sleep(Duration::from_millis(800));

    let mut last_reason = "进程未出现".to_string();
    for attempt in 1..=2u32 {
        let mut child = match Command::new(&exe).spawn() {
            Ok(c) => c,
            Err(e) => {
                last_reason = format!("无法启动进程：{e}");
                break;
            }
        };
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(3_000));
        loop {
            std::thread::sleep(Duration::from_millis(300));
            if is_running() {
                return Ok(exe);
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    last_reason = format!(
                        "进程启动后立即退出（code {:?}）—— 多半是上一个实例还没完全释放单实例锁",
                        status.code().unwrap_or(-1)
                    );
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    last_reason = format!("无法查询进程状态：{e}");
                    break;
                }
            }
            if Instant::now() >= deadline {
                last_reason = "等待进程出现超时".to_string();
                break;
            }
        }
        if attempt == 1 {
            std::thread::sleep(Duration::from_millis(600));
        }
    }
    Err(format!("WorkBuddy 未能启动：{last_reason}"))
}

// ---------------------------------------------------------------------------
// 切换
// ---------------------------------------------------------------------------

fn last_switch_file() -> PathBuf {
    store_dir().join("workbuddy-last-switch.json")
}

/// 上一次切换记录（含备份路径），供回滚用。
pub fn last_switch() -> Option<Value> {
    let text = std::fs::read_to_string(last_switch_file()).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_last_switch(v: &Value) {
    let _ = std::fs::create_dir_all(store_dir());
    let _ = std::fs::write(
        last_switch_file(),
        serde_json::to_string_pretty(v).unwrap_or_default(),
    );
}

/// 上一次「切号同步定时任务」的现场：`~/.twin-switch/workbuddy/automation-sync.json`。
///
/// 为什么单独落一份：这份报告以前只跟着切号返回值走，界面上是个几秒就消失的 toast，
/// 诊断日志又默认关 —— 用户事后想知道「到底同步了几个、为什么没同步」时**没有任何痕迹**。
/// 现在每次切号都覆盖写一份（带 `at` 时间戳），排查时打开就能看到最后一次的真实结果。
pub fn last_automation_sync() -> Option<Value> {
    let p = automation_sync_file();
    let txt = std::fs::read_to_string(p).ok()?;
    serde_json::from_str(&txt).ok()
}

fn automation_sync_file() -> PathBuf {
    crate::modules::config::store_dir()
        .join("workbuddy")
        .join("automation-sync.json")
}

fn remember_automation_sync(report: &Value) {
    let p = automation_sync_file();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut v = report.clone();
    if let Some(o) = v.as_object_mut() {
        // 时间戳放前面读起来顺；`at` 用毫秒，与库里其它记录同一口径。
        o.insert("at".into(), json!(now_ms()));
    }
    let _ = std::fs::write(p, serde_json::to_string_pretty(&v).unwrap_or_default());
}

/// 切号时用户勾选的会话同步范围（界面传过来，`None` = 老行为：只看看设置）。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSelection {
    /// `selected` = 只同步 `session_ids`；`none` = 这次不同步；其余按设置。
    pub mode: String,
    #[serde(default)]
    pub session_ids: Vec<String>,
}

/// 切换到指定账号。
///
/// `relaunch = true` 时写成功后重新启动客户端。返回切换报告。
///
/// `sessions` 是界面上那张会话勾选表的结果（`None` = 用户没走勾选流程，按设置来）。
pub fn switch_to(
    id: &str,
    relaunch: bool,
    sessions: Option<SessionSelection>,
) -> Result<Value, String> {
    switch_to_with_progress(id, relaunch, sessions, &|_, _| {})
}

/// [`switch_to`] 的带进度版本：`progress(0~100, 中文阶段说明)`，供界面显示实时百分比。
///
/// 阶段划分按实际耗时权重给：杀客户端（最多 20s）与会话比对/复制是大头。
pub fn switch_to_with_progress(
    id: &str,
    relaunch: bool,
    sessions: Option<SessionSelection>,
    progress: &(dyn Fn(u8, &str) + Sync),
) -> Result<Value, String> {
    let _busy = SwitchBusyGuard::acquire()?;
    progress(2, "准备切换");
    let acc = workbuddy_vault::find_account(id)
        .ok_or_else(|| format!("账号不存在：{id}"))?;
    if crate::modules::workbuddy_auth::secret_value(&acc, "access_token").is_none() {
        return Err("该账号没有可用凭据，无法切换（可删除后用「扫码添加账号」重新添加）".to_string());
    }
    let target_uid = crate::modules::workbuddy_auth::get_str(&acc, "uid").unwrap_or_default();

    // 0) 记下切换前的账号：定时任务是按 `owner_user_id` 归属的，同步时要用它当来源。
    //    ⚠️ 必须在写登录态**之前**取，写完读到的就是目标账号了。
    let previous_uid = workbuddy_auth::current_uid();

    // 0.5) 目标账号是当前登录账号：用登录态文件凭据修正账号档；否则从该账号最新一份
    //      登录态备份里取（仅当比账号库更新时）。两种都只动凭据字段。
    //      不修正的话，写回的可能是**已消费的旧 refresh_token**，
    //      客户端随后自刷会被上游判成「令牌复用」而吊销整族（2026-12-21 排查）。
    let acc = if target_uid.is_empty() {
        acc
    } else if previous_uid.as_deref() == Some(target_uid.as_str()) {
        merge_local_credentials(acc, workbuddy_auth::import_from_auth_file().as_ref(), &target_uid)
    } else if let Some(backup_rec) = workbuddy_auth::latest_backup_for_uid(&target_uid) {
        merge_backup_credentials_if_newer(acc, &backup_rec, &target_uid)
    } else {
        acc
    };

    // 1) 备份当前登录态（可能没有登录态 → None）
    progress(5, "备份当前登录态");
    let backup = workbuddy_auth::backup_auth_file();

    // 2) 结束客户端并等待退出（反复重试；区分「杀不掉」与「被更新器拉起来」）
    progress(8, "正在退出 WorkBuddy 客户端");
    let quit = quit_client(20_000);
    if !quit.ok {
        return Err(format!(
            "WorkBuddy 未能退出（重试 {} 轮），切换已中止。{}",
            quit.attempts,
            quit.hint("WorkBuddy")
        ));
    }
    let killed = quit.killed;

    // 3) 写登录态
    progress(34, "写入登录态");
    if let Err(e) = workbuddy_auth::write_account_to_auth_file(&acc) {
        // 写失败：立刻用备份还原，不让用户停在「登录态被写坏」的状态
        if let Some(b) = &backup {
            let _ = restore_backup(b);
        }
        return Err(format!("写入登录态失败：{e}（已尝试还原备份）"));
    }

    // 4) 写后校验：当前 uid 必须是目标
    progress(40, "校验登录态");
    let now_uid = workbuddy_auth::current_uid();
    if !target_uid.is_empty() && now_uid.as_deref() != Some(target_uid.as_str()) {
        if let Some(b) = &backup {
            let _ = restore_backup(b);
        }
        return Err(format!(
            "切换后校验失败：登录态里的账号是 {:?}，期望 {target_uid}（已还原备份）",
            now_uid
        ));
    }

    // 4.5) 把定时任务同步给新账号（可在设置里关闭）。
    //
    // ⚠️ 失败**不阻断**切号：定时任务是附属功能，切号本身已经成功了，
    //    把报告带回界面照实显示即可（不许静默，也不许因此回滚登录态）。
    //
    // ⚠️ 报告里**必须带上 `enabled` / `fromUid` / `toUid`**（2026-11-11 补）：
    //    之前只有 `{ok, notNeeded, reason}`，三种「没同步」的原因（开关关着 /
    //    没有源账号 / 目标已有同款）在界面上一模一样，用户只能靠猜。
    //    现在开关状态与两个 uid 一并回传，界面上写清楚「为什么没同步」。
    let automation_enabled = settings::sync_workbuddy_automations();
    progress(44, "同步定时任务");
    // 目标账号已有同一个任务时：`skip`（跳过，默认）/ `overwrite`（用源内容覆盖）。
    // 真正的分支判定在 `workbuddy_automations::sync_owner_with_mode` 里 —— 两种模式
    // 共用同一套「同一个任务」的判定键（name + 等价 rrule，不比 prompt），这里只负责传模式、
    // 并把生效模式一并回传给界面（否则用户改了设置也不知道这次到底按哪种跑的）。
    let automation_mode = settings::workbuddy_automation_sync_mode();
    let mut automation_sync = if automation_enabled {
        match previous_uid.as_deref().filter(|u| !u.is_empty()) {
            Some(from) if from != target_uid => {
                // ⚠️ 成功/失败都由 `sync_owner_with_mode` 内部落诊断日志（带模式与各项条数），
                //    这里**不再重复记一遍** —— 同一次同步在日志里出现两行、数字还各说各话，
                //    排查时会先怀疑数据坏了，其实是日志写了两份。
                match crate::modules::workbuddy_automations::sync_owner_with_mode(
                    from,
                    &target_uid,
                    automation_mode,
                ) {
                    Ok(v) => v,
                    // 失败不阻断切号：报告原样带回界面（toast 第二行），日志已落盘。
                    Err(e) => json!({ "ok": false, "error": e }),
                }
            }
            _ => json!({ "ok": true, "notNeeded": true, "reason": "没有切换前的账号或同一个账号" }),
        }
    } else {
        json!({ "ok": true, "notNeeded": true, "reason": "设置里已关闭定时任务同步" })
    };
    // 统一补齐「这次到底有没有尝试同步」几个字段（四种分支同一个形状）。
    if let Some(o) = automation_sync.as_object_mut() {
        o.insert("enabled".into(), json!(automation_enabled));
        o.insert("mode".into(), json!(automation_mode.as_str()));
        o.insert("fromUid".into(), json!(previous_uid));
        o.insert("toUid".into(), json!(target_uid));
    }
    // 落一份「最近一次同步」到盘上（`~/.twin-switch/workbuddy/automation-sync.json`）。
    // 原因：toast 会消失、诊断日志默认关 —— 用户回头问「到底同步没同步」时，
    // 至少还有一个带时间戳的现场。失败不影响切号。
    remember_automation_sync(&automation_sync);

    // 4.6) 会话同步（设置里打开才做）—— **只做增量，绝不搬历史存量**。
    //
    // 位置**不能挪**：必须在 `quit_client` 之后（会话库没有客户端在写）、
    // `launch` 之前（新账号起来后库又被占用）。放到「切号成功之后」是错的：
    // 那时目标账号正是当前登录账号，会被 `TARGET_IN_USE` 门禁直接拒掉。
    //
    // ⚠️⚠️ 为什么切号只做增量：实测本机 4 账号 / 25 会话时，一次全量要复制
    //    **74 个副本、约 2.98 GB**。把它塞进「切号」这种高频动作，用户会遇到
    //    「切个号卡几分钟 + 磁盘少 3 GB」，而且没有任何确认机会。
    //    历史存量走会话页的「一键互相关联」（先给数字、再确认）；
    //    切号只搬 `wb_link_since` 之后新建的会话，首次（起点为 0）连复制都不做、
    //    只登记已有副本（0 字节）。
    // ⚠️ 失败**不阻断**切号：切号本身已经成功，会话同步是附属动作，照实带回去。
    // 勾选模式优先于设置：用户在切号弹窗里明确点过，就照他的选择来。
    let selected: Option<Vec<String>> = sessions.as_ref().and_then(|s| {
        if s.mode == "selected" {
            Some(s.session_ids.clone())
        } else {
            None
        }
    });
    let skip_all = sessions.as_ref().map(|s| s.mode == "none").unwrap_or(false);

    progress(52, "同步会话内容");
    let link_progress = |sub: u8, label: &str| {
        let pct = (52u16 + (sub as u16 * 36 / 100)).min(89) as u8;
        progress(pct, label);
    };
    let session_link = if let Some(ids) = selected {
        // ⚠️ 勾了但一条都没勾上 = 用户就是不想同步，不是「同步失败」。
        if ids.is_empty() {
            json!({ "ok": true, "notNeeded": true, "reason": "本次切换没有勾选任何会话" })
        } else {
            match crate::modules::workbuddy_sessions::link_all_with_progress(
                crate::modules::workbuddy_sessions::LinkOptions {
                    require_closed: false,
                    copy_missing: true,
                    since: 0,
                    only_sessions: Some(ids.clone()),
                    target_uid: Some(target_uid.clone()),
                    // 勾选的「已关联」会话要把内容同步过去 —— 这正是「切号自动同步」。
                    refresh_linked: true,
                },
                Some(&link_progress),
            ) {
                Ok(v) => v,
                Err(e) => json!({ "ok": false, "error": e, "selectedCount": ids.len() }),
            }
        }
    } else if skip_all {
        json!({ "ok": true, "notNeeded": true, "reason": "本次切换未勾选会话同步" })
    } else if settings::auto_link_workbuddy_sessions() {
        let since = settings::wb_link_since();
        let first = since <= 0;
        match crate::modules::workbuddy_sessions::link_all_with_progress(
            crate::modules::workbuddy_sessions::LinkOptions::new(false, !first, since),
            Some(&link_progress),
        ) {
            Ok(mut v) => {
                // 成功才推进起点（失败时下次还会重试这批，不会漏）。
                // 这里写不进去只影响「下次重复登记一次」（幂等、无害），不阻断切号。
                if let Err(e) = settings::set_wb_link_since(now_ms()) {
                    if let Some(o) = v.as_object_mut() {
                        o.insert(
                            "progressWarning".to_string(),
                            json!(format!("没记住同步进度（下次会重复登记一次，无害）：{e}")),
                        );
                    }
                }
                if first {
                    if let Some(o) = v.as_object_mut() {
                        o.insert("firstRun".to_string(), json!(true));
                    }
                }
                v
            }
            Err(e) => json!({ "ok": false, "error": e }),
        }
    } else {
        json!({ "ok": true, "notNeeded": true, "reason": "设置里未开启「切号时自动同步会话」" })
    };

    // 5) 记录切换点（供回滚）+ 记录使用
    save_last_switch(&json!({
        "accountId": id,
        "uid": target_uid,
        "backup": backup,
        "at": now_ms(),
    }));
    workbuddy_vault::mark_used(id);

    // 5.5) **有分歧就先别启动**，等用户裁决完再启。
    //
    // 为什么不能先启动再说：客户端一起来就会往会话库里写，
    // 用户还没选完「以哪边为准」，这边已经换了内容 —— 实测就是这个体验
    // （2026-11-02 用户反馈「我还没确认，WorkBuddy 就已经重启了」）。
    //
    // 返回整组明细（不止源/目标两方）：最新内容可能落在第三个账号上。
    let diverged_keys = diverged_group_keys(&session_link);
    let mut divergence: Vec<Value> = Vec::new();
    let mut restart_deferred = false;
    progress(90, "检查会话差异");
    if relaunch && !diverged_keys.is_empty() {
        // ⚠️ **不在切换路径上强制比对**：实测 4 份 × 288 MB 要 34 秒（2026-11-02 本机），
        // 卡在这里用户只会以为程序挂了。改用「按修改时间给默认值（后端已算好
        // `newestSessionId`）+ 界面后台再逐份比对刷新」。
        match crate::modules::workbuddy_session_groups::groups_for(&diverged_keys) {
            Ok(v) if !v.is_empty() => {
                divergence = v;
                restart_deferred = true;
                // 记一笔：万一应用在这之后没了，下次启动靠它把客户端补拉起来。
                mark_pending_restart(true);
            }
            _ => {} // 取不到明细就别拦着启动，照常重启（宁可少一次裁决，也别把客户端憋着）
        }
    }

    // 6) 可选重启（被推迟时这里不启，由 `finish_deferred` 在用户裁决后启）
    let mut relaunched = false;
    let mut relaunch_error: Option<String> = None;
    // 客户端启动后**可能把登录态改回去**（token 不被接受 / 启动时按缓存重写），
    // 光看「进程起来了」不够 —— 这里复查真正落盘的 uid。
    let mut reverted_to: Option<String> = None;
    if relaunch && !restart_deferred {
        progress(95, "启动 WorkBuddy 客户端");
        // ⚠️ 用 `launch_and_wait` 而不是 `launch`：`spawn` 成功只代表命令发出去了。
        // 客户端刚被强杀时单实例锁没释放，新进程会**立刻退出**，而 `launch` 仍返回 Ok ⇒
        // 界面报「切换成功、客户端已重启」，用户看到的却是旧窗口/没窗口
        // （2026-12-12 用户反馈「显示切换成功，但 WorkBuddy 还在旧账号」）。
        match launch_and_wait(15_000) {
            Ok(_) => {
                relaunched = true;
                // 等客户端把登录态读一遍再复查：它若拒绝新 token，会把文件改回旧账号。
                std::thread::sleep(Duration::from_millis(2_500));
                if let Some(uid) = workbuddy_auth::current_uid() {
                    if !target_uid.is_empty() && uid != target_uid {
                        reverted_to = Some(uid);
                    }
                }
            }
            Err(e) => relaunch_error = Some(e),
        }
    }

    progress(100, if restart_deferred { "等待确认会话差异" } else { "切换完成" });
    Ok(json!({
        "ok": true,
        "accountId": id,
        "uid": target_uid,
        "backup": backup,
        "killed": killed,
        "relaunched": relaunched,
        // 启动失败的原因（`relaunched=false` 时才有值）。界面必须**照实报**，
        // 不许把「没起来」显示成「切换成功」。
        "relaunchError": relaunch_error,
        // 非空 = 客户端启动后把登录态换回了这个 uid（账号没真正切换过去）。
        "revertedTo": reverted_to,
        // `true` = 客户端**还没**启动，等 `workbuddy_switch_finish` 裁决后再启。
        "restartDeferred": restart_deferred,
        // 有分歧的关联组（每组含全部成员与 `isNewest`）。
        "divergence": divergence,
        "automationSync": automation_sync,
        "sessionLink": session_link,
    }))
}

/// 「客户端被故意留在关闭状态」的标记文件。
///
/// 为什么要它：推迟启动后，客户端要等用户在弹窗里选完才起来。
/// 万一这中间应用崩了 / 被强退 / 用户直接杀进程，WorkBuddy 就一直是关的 ——
/// 用户下次开本工具时，靠这个标记把它补拉起来。
fn pending_restart_marker() -> PathBuf {
    crate::modules::config::store_dir()
        .join("workbuddy")
        .join("pending-restart.json")
}

fn mark_pending_restart(on: bool) {
    let p = pending_restart_marker();
    if on {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&p, json!({"at": now_ms()}).to_string());
    } else {
        let _ = std::fs::remove_file(&p);
    }
}

/// 上次是不是「推迟了启动但没走完收尾」——是就补拉起来并清理标记。
///
/// 返回 `Some(true)` = 这次补拉了客户端。
pub fn resume_pending_restart() -> Option<bool> {
    let p = pending_restart_marker();
    if !p.is_file() {
        return None;
    }
    // 用户可能自己已经把客户端开起来了：那就只清标记，不要重复拉一个。
    let relaunched = if is_running() {
        false
    } else {
        launch().is_ok()
    };
    let _ = std::fs::remove_file(&p);
    Some(relaunched)
}

/// 从 `link_all` 的结果里取出「有分歧的关联组键」（去重 + 稳定顺序）。
///
/// 抽成独立函数是为了能单测：它决定「要不要把客户端启动推迟」，
/// 判断错了要么拦不住（用户还没选就被重启），要么白拦（客户端干等）。
pub fn diverged_group_keys(session_link: &Value) -> Vec<String> {
    session_link
        .get("diverged")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|d| d.get("groupKey").and_then(Value::as_str))
                .filter(|k| !k.is_empty())
                .map(str::to_string)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect()
        })
        .unwrap_or_default()
}

/// 分歧裁决后收尾：按用户选择同步，然后启动客户端。
///
/// 只有 `switch_to` 返回 `restartDeferred: true` 时才该调用它 ——
/// 那时客户端被**故意**留在关闭状态，等这里统一启动，避免「还没选完就起来了」。
///
/// - `resolutions`：每项 `{groupKey, sessionId}`，`sessionId` = 用户选定的标准副本
/// - `relaunch`：裁决完是否启动客户端（正常是 true）
///
/// 每条独立成败：一份失败不影响其它份，也不影响启动 —— 用户至少能拿回客户端。
pub fn finish_deferred(resolutions: &[SwitchResolution], relaunch: bool) -> Result<Value, String> {
    finish_deferred_with_progress(resolutions, relaunch, &|_, _| {})
}

/// [`finish_deferred`] 的带进度版本：`progress(0~100, 阶段说明)`。
pub fn finish_deferred_with_progress(
    resolutions: &[SwitchResolution],
    relaunch: bool,
    progress: &(dyn Fn(u8, &str) + Sync),
) -> Result<Value, String> {
    let _busy = SwitchBusyGuard::acquire()?;
    progress(2, "同步会话内容");
    let mut applied: Vec<Value> = Vec::new();
    let valid: Vec<&SwitchResolution> = resolutions
        .iter()
        .filter(|r| !r.group_key.trim().is_empty() && !r.session_id.trim().is_empty())
        .collect();
    let total = valid.len().max(1);
    let mut done = 0usize;
    for r in resolutions {
        if r.group_key.trim().is_empty() || r.session_id.trim().is_empty() {
            continue;
        }
        let pct = (5 + (done * 65 / total)) as u8;
        done += 1;
        progress(pct, "同步会话内容");
        // 客户端此时是关的（切号时被推迟），所以 `close_client = false` 不会被拒。
        match crate::modules::workbuddy_session_groups::unify(&r.group_key, &r.session_id, false) {
            Ok(v) => applied.push(json!({
                "groupKey": r.group_key,
                "ok": true,
                "verified": v.get("verified").cloned().unwrap_or(Value::Null),
                "backupDir": v.get("backupDir").cloned().unwrap_or(Value::Null),
                // 真正写过几份 / 本来就一致几份：界面要能说清「这次其实没改东西」。
                "synced": v.get("syncedCount").cloned().unwrap_or(json!(0)),
                "unchanged": v.get("unchangedCount").cloned().unwrap_or(json!(0)),
            })),
            Err(e) => applied.push(json!({
                "groupKey": r.group_key,
                "ok": false,
                "error": e,
            })),
        }
    }
    // 与 `switch_to` 同一口径：`spawn` 成功 ≠ 客户端起来了（单实例锁未释放时会秒退）。
    progress(78, "启动 WorkBuddy 客户端");
    let (relaunched, relaunch_error) = if relaunch {
        match launch_and_wait(15_000) {
            Ok(_) => (true, None),
            Err(e) => (false, Some(e)),
        }
    } else {
        (false, None)
    };
    // 清标记：走到这里客户端已经（尝试）启动，标记的使命结束。
    mark_pending_restart(false);
    progress(100, "收尾完成");
    Ok(json!({
        "ok": true,
        "applied": applied,
        "relaunched": relaunched,
        "relaunchError": relaunch_error,
        // 一条都没裁决也要照实说，界面据此判断「是同步了还是直接启动」
        "resolved": applied.iter().filter(|a| a["ok"] == json!(true)).count(),
    }))
}

/// [`finish_deferred`] 的一条裁决。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchResolution {
    pub group_key: String,
    pub session_id: String,
}

/// 回滚到上一次切换前的登录态。
pub fn rollback() -> Result<Value, String> {
    let _busy = SwitchBusyGuard::acquire()?;
    let last = last_switch().ok_or_else(|| "没有可回滚的切换记录".to_string())?;
    let backup = last
        .get("backup")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "上一次切换没有留下登录态备份，无法回滚".to_string())?;
    let backup_path = PathBuf::from(backup);
    if !backup_path.exists() {
        return Err(format!("备份文件已不存在：{backup}"));
    }
    let killed = quit_client(20_000).killed;
    restore_backup(&backup_path)?;
    let uid = workbuddy_auth::current_uid();
    Ok(json!({ "ok": true, "uid": uid, "killed": killed, "restoredFrom": backup }))
}

fn restore_backup(backup: &Path) -> Result<(), String> {
    let dest = workbuddy_auth::auth_file_path();
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::copy(backup, &dest).map_err(|e| e.to_string())?;
    // 备份里的令牌可能已被消费（切走后该账号又被刷新过）：账号库若更新一代则以它为准。
    adopt_vault_credentials_if_newer(&dest);
    // 备份里没有退出标记语义：还原后清理，避免 WorkBuddy 仍显示未登录
    let mut marker = dest.as_os_str().to_os_string();
    marker.push(".logged-out");
    match std::fs::remove_file(PathBuf::from(marker)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("清理退出标记失败：{e}")),
    }
    Ok(())
}

/// 目标账号 = 当前登录账号时，用登录态文件里的最新凭据修正账号档（只动凭据字段）。
///
/// 登录态文件是客户端实际在用的那份；账号库可能落后于客户端自己的令牌轮换。
/// 把文件里的凭据带回去，切号写回的就不是一枚可能已被消费的旧 refresh_token。
/// 本机登录态读不出（`local = None`）或 uid 对不上时原样返回。
fn merge_local_credentials(acc: Value, local: Option<&Value>, target_uid: &str) -> Value {
    let Some(local) = local else {
        return acc;
    };
    if workbuddy_auth::get_str(local, "uid").as_deref() != Some(target_uid) {
        return acc;
    }
    let mut acc = acc;
    for key in [
        "access_token",
        "refresh_token",
        "expiresAt",
        "refreshExpiresAt",
        "refreshedAt",
    ] {
        if let Some(v) = local.get(key).filter(|v| !v.is_null()) {
            acc[key] = v.clone();
        }
    }
    acc
}

/// 账号记录里 access token 的到期时间（毫秒）；没有或信封解不出明文返回 `0`。
///
/// `pub(crate)`：切号前的凭据健康门禁（`workbuddy_credits::switch_credential_gate`）
/// 用同一口径判断 AT 是否过期，避免两处各算各的。
pub(crate) fn token_exp_ms(acc: &Value) -> i64 {
    if let Some(ms) = acc.get("expiresAt").and_then(|v| v.as_i64()) {
        if ms > 0 {
            return crate::modules::jwt::normalize_ms(ms);
        }
    }
    let token = workbuddy_auth::secret_value(acc, "access_token")
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    crate::modules::jwt::exp_ms(&token)
}

/// 只有当备份里的凭据确实比账号库更新时才合并（防止旧备份把当前新代降级）。
fn merge_backup_credentials_if_newer(acc: Value, backup: &Value, target_uid: &str) -> Value {
    if workbuddy_auth::get_str(backup, "uid").as_deref() != Some(target_uid) {
        return acc;
    }
    if token_exp_ms(backup) <= token_exp_ms(&acc).saturating_add(1000) {
        return acc;
    }
    let mut merged = merge_local_credentials(acc, Some(backup), target_uid);
    // 备份记录里的到期时间可能是秒：合并前统一成毫秒（与 refresh 落盘口径一致）。
    workbuddy_auth::normalize_cred_ts(&mut merged);
    merged
}

/// 还原备份后，若账号库里同一 uid 有更新一代的凭据（备份之后账号被刷新过），
/// 用它补写登录态文件的 token 字段 —— 否则写回的是已消费旧令牌，客户端自刷被判复用。
fn adopt_vault_credentials_if_newer(dest: &Path) {
    let Some(root) = workbuddy_auth::read_auth_file_at(dest) else {
        return;
    };
    let Some(uid) = workbuddy_auth::current_uid_of(&root) else {
        return;
    };
    let Some(backup_rec) = workbuddy_auth::imported_account_from_root(root) else {
        return;
    };
    let Some(vault_rec) = workbuddy_vault::load_accounts()
        .into_iter()
        .find(|a| workbuddy_auth::get_str(a, "uid").as_deref() == Some(uid.as_str()))
    else {
        return;
    };
    if token_exp_ms(&vault_rec) <= token_exp_ms(&backup_rec).saturating_add(1000) {
        return;
    }
    // best-effort：失败不影响回滚本身，但必须留痕——否则「回滚后仍被注销」无从排查。
    if let Err(e) = workbuddy_auth::patch_auth_tokens_in_auth_file(&vault_rec, &uid) {
        crate::modules::diag_log::warn(
            "workbuddy-switch",
            format!("回滚后用账号库更新凭据补写登录态失败 uid={uid}：{e}"),
        );
    }
}

/// 切换前的门禁检查（只读）：进程状态、登录态可用性、目标账号是否已在登录。
pub fn precheck(id: &str) -> Value {
    let acc = workbuddy_vault::find_account(id);
    let current = workbuddy_auth::current_uid();
    let has_token = acc
        .as_ref()
        .map(|a| crate::modules::workbuddy_auth::secret_value(a, "access_token").is_some())
        .unwrap_or(false);
    let target_uid = acc
        .as_ref()
        .and_then(|a| crate::modules::workbuddy_auth::get_str(a, "uid"))
        .unwrap_or_default();
    json!({
        "running": is_running(),
        "exe": resolve_exe(),
        "loggedIn": workbuddy_auth::is_logged_in(),
        "currentUid": current,
        "hasToken": has_token,
        "alreadyCurrent": !target_uid.is_empty() && current.as_deref() == Some(target_uid.as_str()),
        "authFilePath": workbuddy_auth::auth_file_path(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_names_covers_workbuddy() {
        let names = image_names();
        assert!(names.iter().any(|n| n == "WorkBuddy"), "{names:?}");
    }

    /// 分歧组键：去重、丢弃空值、没有 `diverged` 时为空。
    #[test]
    fn diverged_group_keys_dedupes_and_ignores_bad_rows() {
        let link = json!({
            "ok": true,
            "diverged": [
                { "id": "a", "groupKey": "link:g1" },
                { "id": "b", "groupKey": "link:g1" }, // 同一组的两条会话 → 只算一次
                { "id": "c", "groupKey": "link:g2" },
                { "id": "d" },                        // 没有 groupKey
                { "id": "e", "groupKey": "" },        // 空串
            ],
        });
        let keys = diverged_group_keys(&link);
        assert_eq!(keys, vec!["link:g1".to_string(), "link:g2".to_string()]);
    }

    #[test]
    fn diverged_group_keys_empty_when_no_divergence() {
        assert!(diverged_group_keys(&json!({ "ok": true })).is_empty());
        assert!(diverged_group_keys(&json!({ "diverged": [] })).is_empty());
        assert!(diverged_group_keys(&json!(null)).is_empty());
    }

    #[test]
    fn merge_local_credentials_only_touches_token_fields() {
        let acc = json!({
            "id": "a1", "uid": "u-1", "nickname": "旧名",
            "access_token": "at-old", "refresh_token": "rt-old",
            "profile_raw": {"uid": "u-1"}
        });
        let local = json!({
            "uid": "u-1", "access_token": "at-new", "refresh_token": "rt-new",
            "expiresAt": 123i64, "refreshExpiresAt": 456i64
        });
        let merged = merge_local_credentials(acc.clone(), Some(&local), "u-1");
        assert_eq!(merged["access_token"], "at-new");
        assert_eq!(merged["refresh_token"], "rt-new");
        assert_eq!(merged["expiresAt"], 123i64);
        assert_eq!(merged["refreshExpiresAt"], 456i64);
        assert_eq!(merged["nickname"], "旧名", "展示字段不许被改");
        assert_eq!(merged["profile_raw"], acc["profile_raw"]);

        // uid 对不上 / 没有本机登录态：原样返回
        let untouched = merge_local_credentials(acc.clone(), Some(&local), "u-other");
        assert_eq!(untouched["access_token"], "at-old");
        let none = merge_local_credentials(acc, None, "u-1");
        assert_eq!(none["access_token"], "at-old");
    }

    #[test]
    fn merge_backup_credentials_only_when_newer() {
        let acc = json!({
            "id": "a1", "uid": "u-1", "access_token": "at-old", "refresh_token": "rt-old",
            "expiresAt": 1_000_000_000_000i64
        });
        let newer = json!({
            "uid": "u-1", "access_token": "at-new", "refresh_token": "rt-new",
            "expiresAt": 1_000_000_100_000i64
        });
        let merged = merge_backup_credentials_if_newer(acc.clone(), &newer, "u-1");
        assert_eq!(merged["access_token"], "at-new");
        assert_eq!(merged["refresh_token"], "rt-new");

        let older = json!({
            "uid": "u-1", "access_token": "at-ancient", "expiresAt": 1_000_000_000_000i64
        });
        let kept = merge_backup_credentials_if_newer(acc.clone(), &older, "u-1");
        assert_eq!(kept["access_token"], "at-old", "旧备份不能把当前代降级");

        let other_uid = merge_backup_credentials_if_newer(acc.clone(), &newer, "u-2");
        assert_eq!(other_uid["access_token"], "at-old", "uid 不符不合并");
    }

    #[test]
    fn switch_to_unknown_account_is_rejected_without_touching_auth_file() {
        // 用一个不可能存在的 id：必须在写登录态之前就失败
        let err = switch_to("__no_such_account__", false, None).unwrap_err();
        assert!(err.contains("账号不存在"), "错误应说明账号不存在: {err}");
    }

    #[test]
    fn resolve_exe_does_not_panic_when_missing() {
        // 只验证不 panic：本机可能装了也可能没装
        let _ = resolve_exe();
    }

    #[test]
    fn precheck_reports_unknown_account_as_not_current() {
        let v = precheck("__no_such_account__");
        assert_eq!(v["hasToken"], false);
        assert_eq!(v["alreadyCurrent"], false);
        assert!(v["authFilePath"].is_string());
    }

    #[test]
    fn rollback_without_record_is_rejected() {
        // 只在没有切换记录时断言失败分支；有记录时不改动真实登录态
        if last_switch().is_none() {
            let err = rollback().unwrap_err();
            assert!(err.contains("回滚"), "错误应说明无法回滚: {err}");
        }
    }
}
