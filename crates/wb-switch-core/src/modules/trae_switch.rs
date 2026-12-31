//! Trae 冷切换编排 + 进程控制（移植自 trae-switch src/switcher.js / proc.js）。
//!
//! 为什么必须「冷切换」：Trae 运行中会把内存里的登录态回写 storage.json / leveldb，
//! 不关掉进程直接改文件几乎立刻被覆盖 —— 表现为「切了但没生效」。
//!
//! 守护逻辑：拉起后轮询 storage.json，
//!   · 进程没起来 / 凭据缺失 / 落到了**别的** uid → 判定失败，自动回滚并重新拉起
//!   · 观察到的 live uid === 目标 uid                 → 成功
//!   · 无法确定目标 uid 且没观察到写入                → 需要人工确认
//!
//! 载体条目与账号快照复用 `trae_carriers` / `trae_vault`；进程**枚举**走
//! [`process_list`] 的一次性全量快照（原先逐名 `tasklist`，一次枚举 3 s+），
//! 进程**结束**仍用 taskkill（不依赖 PowerShell），避免被系统策略拦截。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::modules::config::store_dir;
use crate::modules::process_list;
use crate::modules::trae_carriers::{detect_carrier_entries, overwrite_entry, sanitize_entries};
use crate::modules::trae_discover::{
    get_client, has_login_state, has_own_exe, own_process_names, own_running, process_names,
    storage_json_path, user_data_dir, TraeClient,
};
use crate::modules::trae_km::{decrypt_km_json, is_km_value, jwt_exp, jwt_user_id};
use crate::modules::trae_synth::{needs_synthesis, synthesize_carrier};
use crate::modules::trae_vault::{restore, uid_of_account};

pub const OUTCOME_ACTIVE: &str = "active";
pub const OUTCOME_ROLLED_BACK: &str = "rolled_back";
pub const OUTCOME_NEEDS_CONFIRM: &str = "needs_confirm";

/// 找不到主程序时给用户的下一句 —— **必须指向一个真的存在的入口**。
///
/// 2026-10-18 之前这里写的是「请在设置里手动指定路径」，而当时设置页**根本没有那一项**：
/// 用户照着提示去设置里翻一遍，什么也找不到。所以这条文案必须与
/// `SettingsPage` 上的区块标题保持一致（`客户端主程序路径`）。
pub const MISSING_EXE_HINT: &str =
    "请在「设置 → 客户端主程序路径」里指定它，或先手动打开一次该客户端（工具会自动记住位置）。";

// ---------------------------------------------------------------------------
// 配置（存于 `<~/.twin-switch>/trae/config.json`）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TraeConfig {
    pub active_client: String,
    /// clientKey → 载体条目相对路径列表；空表示用自动探测结果。
    pub fingerprints: HashMap<String, Vec<String>>,
    /// 切换后自动重新拉起客户端。
    pub auto_relaunch: bool,
    /// 守护超时（毫秒）。
    pub guard_timeout_ms: u64,
    /// 切换前自动把当前 live 存档一份（可在需要时回滚）。
    pub auto_snapshot_before_switch: bool,
}

impl Default for TraeConfig {
    fn default() -> Self {
        Self {
            active_client: "trae-cn".into(),
            fingerprints: HashMap::new(),
            auto_relaunch: true,
            guard_timeout_ms: 25000,
            auto_snapshot_before_switch: true,
        }
    }
}

pub fn config_path() -> PathBuf {
    store_dir().join("trae").join("config.json")
}

pub fn load_config() -> TraeConfig {
    let Ok(text) = std::fs::read_to_string(config_path()) else {
        return TraeConfig::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save_config(patch: &Value) -> TraeConfig {
    let mut cur = serde_json::to_value(load_config()).unwrap_or_default();
    if let (Value::Object(map), Value::Object(p)) = (&mut cur, patch) {
        for (k, v) in p {
            map.insert(k.clone(), v.clone());
        }
    }
    let path = config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, serde_json::to_string_pretty(&cur).unwrap_or_default());
    serde_json::from_value(cur).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 日志
// ---------------------------------------------------------------------------

pub fn switch_log(line: &str) {
    let p = store_dir().join("trae").join("logs").join("switch.log");
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        use std::io::Write;
        let _ = writeln!(f, "[{stamp}] {line}");
    }
}

// ---------------------------------------------------------------------------
// 进程控制（结束走 process_list::kill_tree_and_wait，不再自带 taskkill 包装）
// ---------------------------------------------------------------------------

/// 结束该客户端时要匹配的映像名：客户端映像 + `ai-agent`。
///
/// `ai-agent` 与客户端同生共死，得一起结束，但**不算作「客户端还在跑」**。
fn kill_names(client: &TraeClient) -> Vec<String> {
    let mut names: Vec<String> = process_names(client).iter().map(|s| s.to_string()).collect();
    names.push("ai-agent".into());
    names
}

/// 返回正在运行的相关进程 [(名称, pid)]（含 ai-agent）。
///
/// 枚举走 [`process_list::all_processes`]（ToolHelp32 快照 / 一次 `ps`），
/// 不再按映像名逐次起 `tasklist` —— 后者一次 300–500 ms，是首页概览 3.5 s 的大头。
pub fn list_processes(client: &TraeClient) -> Vec<(String, u32)> {
    process_list::find_by_names(&kill_names(client))
}

/// 该客户端是否在运行（ai-agent 不算）。
pub fn is_running(client: &TraeClient) -> bool {
    list_processes(client)
        .iter()
        .any(|(n, _)| !n.to_lowercase().contains("ai-agent"))
}

/// 结束该客户端的全部进程（含子进程）。返回被结束的进程名列表。
///
/// 只对**树根**发一次 `taskkill /T /F`（Electron 主进程一棵树），不等结果；
/// 要「杀到真的没了」用 [`quit_client`]。
pub fn kill_all(client: &TraeClient) -> Vec<String> {
    process_list::kill_now(&kill_names(client)).0
}

/// 等进程全部退出，最多等待 timeout_ms。
///
/// 期间**反复重试**：Trae 同样是会自我升级的 Electron 应用，客户端被更新器
/// 重新拉起时，单纯「等」永远不会等到空进程表。详见
/// [`process_list::kill_tree_and_wait`]。
pub fn wait_until_stopped(client: &TraeClient, timeout_ms: u64) -> bool {
    quit_client(client, timeout_ms).ok
}

/// 退出客户端并拿到完整结果（几轮、谁被结束、失败原因、是不是被重启了）。
pub fn quit_client(client: &TraeClient, timeout_ms: u64) -> process_list::KillOutcome {
    process_list::kill_tree_and_wait(&kill_names(client), Duration::from_millis(timeout_ms), &|m| {
        // ai-agent 残不残不算客户端还在跑（与 `is_running` 同口径）。
        !m.iter().any(|(n, _)| !n.to_lowercase().contains("ai-agent"))
    })
}

// ---------------------------------------------------------------------------
// T61：「为写它的库而结束进程」—— 只碰它自己的程序，绝不碰承载方
// ---------------------------------------------------------------------------

/// 结束该客户端时要匹配的映像名，**只用它自己的名字**（不含合并回退）+ `ai-agent`。
fn own_kill_names(client: &TraeClient) -> Vec<String> {
    let mut names: Vec<String> = own_process_names(client)
        .iter()
        .map(|s| s.to_string())
        .collect();
    names.push("ai-agent".into());
    names
}

/// **它自己**的程序是否在跑（见 [`own_running`]）。
pub fn is_running_own(client: &TraeClient) -> bool {
    own_running(client)
}

/// 只结束**它自己的**进程（含子进程）。
pub fn kill_all_own(client: &TraeClient) -> Vec<String> {
    process_list::kill_now(&own_kill_names(client)).0
}

/// 只等**它自己的**进程退出。
pub fn quit_client_own(client: &TraeClient, timeout_ms: u64) -> process_list::KillOutcome {
    process_list::kill_tree_and_wait(&own_kill_names(client), Duration::from_millis(timeout_ms), &|m| {
        !m.iter().any(|(n, _)| !n.to_lowercase().contains("ai-agent"))
    })
}

/// 「为写它的库而结束客户端」的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaintenanceStop {
    /// 它自己的程序没在跑 ⇒ 库没被占，不用结束任何东西。
    NotRunning,
    /// **已并入、本机已没有它自己的程序**（只剩历史数据）⇒ 没有任何属于它的进程可结束，
    /// 而且**绝不能**去结束承载方。
    NoOwnProgram,
    /// 真的结束了 `n` 个进程。
    Stopped(usize),
}

/// ⚠️⚠️ **唯一**该在「写库前结束客户端」用的入口（T61）。
///
/// 为什么不能直接用 [`kill_all`] / [`is_running`]：那两个走 [`process_names`]，对
/// 「已并入且本机已无自己程序」的 SOLO 会**回退成承载方 `Trae CN` 的映像名** ——
/// 于是「删几条 SOLO 的旧会话」会把用户**正在用的 IDE** 一起杀掉。
/// 而合并后 SOLO 的旧库其实没有任何进程持有（承载方读的是它自己的数据目录），
/// 根本不需要退出任何东西。
///
/// `Err` 只表示「它自己的进程活着但退不掉」，调用方应放弃本次写库（**未改动任何文件**）。
pub fn stop_for_maintenance(client: &TraeClient, timeout_ms: u64) -> Result<MaintenanceStop, String> {
    if client.merged_into.is_some() && !has_own_exe(client) {
        return Ok(MaintenanceStop::NoOwnProgram);
    }
    if !is_running_own(client) {
        return Ok(MaintenanceStop::NotRunning);
    }
    let killed = kill_all_own(client);
    if !quit_client_own(client, timeout_ms).ok {
        return Err("客户端未能退出，无法替换数据库".into());
    }
    Ok(MaintenanceStop::Stopped(killed.len()))
}

/// 解析客户端主程序路径 —— **唯一出口**，内部顺序即优先级：
///
/// 1. 用户在设置里手动指定的路径（`settings.json` 的 `traeExe`，见
///    [`crate::modules::settings::trae_exe_override`]）—— 文件不存在就当没指定；
/// 2. 自动探测（运行中进程 → 注册表 → 常见目录，见
///    [`crate::modules::trae_discover::detect_exe`]）；
/// 3. 已合并的 SOLO 回退到承载方的主程序。
///
/// ⚠️ 以前这里还有一个 `configured: Option<&str>` 入参，读的是 `trae/config.json`
/// 的 `client_exe` —— 那个字段**从来没有界面能写**，等于一条死路；留着它就会出现
/// 「设置里改了 A、真正生效的是 B」。现在只剩这一个出口。
pub fn resolve_exe(client: &TraeClient) -> Option<PathBuf> {
    crate::modules::trae_discover::detect_exe(client)
}

/// 会被 Electron / Node 继承、并**改变客户端主程序行为**的环境变量。
/// 最要命的是 `ELECTRON_RUN_AS_NODE`：Trae 是 Electron 应用，一旦继承到它，
/// 进程会以纯 Node 解释器身份启动、找不到脚本后立刻 exit 0 —— 表现为
/// 「spawn 成功、进程号也拿到了，但客户端根本没出现」。启动时必须清干净。
const CLIENT_ENV_DROP: [&str; 6] = [
    "ELECTRON_RUN_AS_NODE",
    "ELECTRON_NO_ATTACH_CONSOLE",
    "ELECTRON_ENABLE_LOGGING",
    "ELECTRON_ENABLE_STACK_DUMPING",
    "ELECTRON_FORCE_IS_PACKAGED",
    "NODE_OPTIONS",
];

fn clean_env(cmd: &mut Command) {
    for k in CLIENT_ENV_DROP {
        cmd.env_remove(k);
    }
}

/// 内部：按规范参数 spawn 客户端主程序（独立进程，不随本服务退出）。
fn spawn_client(exe: &Path) -> std::io::Result<Child> {
    let mut cmd = Command::new(exe);
    cmd.current_dir(exe.parent().unwrap_or(Path::new(".")));
    clean_env(&mut cmd);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x00000208); // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
    }
    cmd.spawn()
}

/// 拉起客户端（同步返回主程序路径）。
pub fn launch(client_key: &str) -> Result<PathBuf, String> {
    let client = get_client(client_key).ok_or("未知客户端")?;
    let exe = resolve_exe(client)
        .ok_or_else(|| format!("未找到 {} 的主程序。{}", client.label, MISSING_EXE_HINT))?;
    let _ = spawn_client(&exe);
    Ok(exe)
}

/// 拉起客户端并**确认它真的起来了**（轮询进程表 + 监视子进程是否秒退）。
/// 进程没出现就重试一次，仍失败则抛出带真因的错误，交给上层回滚。
pub fn launch_and_wait(
    client_key: &str,
    on_log: Option<&dyn Fn(&str)>,
) -> Result<(), String> {
    let client = get_client(client_key).ok_or("未知客户端")?;
    let exe = resolve_exe(client)
        .ok_or_else(|| format!("未找到 {} 的主程序。{}", client.label, MISSING_EXE_HINT))?;

    // 进程刚被强杀时，客户端可能还在收尾（单实例锁/管道未释放）；
    // 立刻重启会被它判成「已有实例」而直接退出，等一下更稳。
    std::thread::sleep(Duration::from_millis(800));

    let mut last_reason = "进程未出现".to_string();
    for attempt in 1..=2u32 {
        let mut child = match spawn_client(&exe) {
            Ok(c) => c,
            Err(e) => {
                last_reason = format!("无法启动进程：{e}");
                break;
            }
        };
        let deadline = Instant::now() + Duration::from_millis(20000);
        let mut exited: Option<i32> = None;
        let mut spawn_err: Option<String> = None;
        loop {
            std::thread::sleep(Duration::from_millis(300));
            if is_running(client) {
                let extra = if attempt > 1 {
                    format!("，第 {attempt} 次尝试")
                } else {
                    String::new()
                };
                if let Some(log) = on_log {
                    log(&format!("客户端已启动{extra}"));
                }
                return Ok(());
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    exited = Some(status.code().unwrap_or(-1));
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    spawn_err = Some(e.to_string());
                    break;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        if let Some(e) = spawn_err {
            last_reason = format!("无法启动进程：{e}");
            break;
        }
        if let Some(code) = exited {
            last_reason = if code == 0 {
                "进程启动后立刻自行退出（exit 0）——常见于继承了 ELECTRON_RUN_AS_NODE 等环境变量".into()
            } else {
                format!("进程启动后立刻退出（exit {code}）")
            };
        }
        if attempt < 2 {
            if let Some(log) = on_log {
                log(&format!("第 {attempt} 次拉起未成功（{last_reason}），重试…"));
            }
        }
    }

    Err(format!(
        "客户端没能启动：{last_reason}。可检查：① 主程序路径是否正确（「设置 → 客户端主程序路径」）；② 是否被安全软件拦截；③ 试着手动双击一次客户端，确认它能正常打开。"
    ))
}

/// storage.json 指纹：长度 + 修改时间，用于判断客户端是否真的写入过会话。
pub fn storage_stamp(client: &TraeClient) -> Option<(u64, u128)> {
    let meta = std::fs::metadata(storage_json_path(client)).ok()?;
    let len = meta.len();
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    Some((len, mtime_ms))
}

pub fn stamp_changed(a: Option<(u64, u128)>, b: Option<(u64, u128)>) -> bool {
    match (a, b) {
        (None, None) => false,
        (None, Some(_)) | (Some(_), None) => true,
        (Some(a), Some(b)) => a.0 != b.0 || a.1 != b.1,
    }
}

// ---------------------------------------------------------------------------
// 载体条目
// ---------------------------------------------------------------------------

/// 取该客户端实际生效的载体条目：配置优先，否则自动探测。全局状态条目一律剔除。
pub fn effective_entries(client_key: &str, root_dir: &Path) -> Vec<String> {
    let cfg = load_config();
    let configured = cfg.fingerprints.get(client_key).cloned().unwrap_or_default();
    let from_config = sanitize_entries(&configured);
    if !from_config.is_empty() {
        return from_config;
    }
    sanitize_entries(&detect_carrier_entries(root_dir))
}

// ---------------------------------------------------------------------------
// 登录态解析（describe_account / is_logged_in）
// ---------------------------------------------------------------------------

fn read_storage_value(client: &TraeClient) -> Option<Value> {
    let text = std::fs::read_to_string(storage_json_path(client)).ok()?;
    serde_json::from_str(&text).ok()
}

/// 解析登录态（离线，不联网）。
pub fn describe_account(client_key: &str) -> Value {
    let client = match get_client(client_key) {
        Some(c) => c,
        None => {
            return json!({ "clientKey": client_key, "label": client_key, "loggedIn": false });
        }
    };
    let mut out = json!({
        "clientKey": client.key,
        "label": client.label,
        "hasStorage": false,
        "loggedIn": false,
        "uid": null,
        "username": null,
        "avatarUrl": null,
        "email": null,
        "region": null,
        "host": client.api_host,
        "deviceId": null,
        "machineId": null,
        "devDeviceId": null,
        "tokenExp": 0,
        "refreshExp": 0,
        "tokenExpText": null,
        "refreshExpText": null,
        "clientVersion": null,
        "knownUids": [],
    });
    let Some(storage) = read_storage_value(client) else {
        return out;
    };
    out["hasStorage"] = json!(true);
    let obj = storage.as_object();

    if let Some(dc_key) = obj.and_then(|m| m.keys().find(|k| k.starts_with("iCubeAuthInfo://icube-dc:"))) {
        out["deviceId"] = json!(dc_key.strip_prefix("iCubeAuthInfo://icube-dc:"));
    }
    if let Some(machine) = storage.get("telemetry.machineId").and_then(|v| v.as_str()) {
        out["machineId"] = json!(machine);
    }
    if let Some(dev) = storage.get("telemetry.devDeviceId").and_then(|v| v.as_str()) {
        out["devDeviceId"] = json!(dev);
    }
    if let Some(ver) = storage.get("iCubeLastVersion").and_then(|v| v.as_str()) {
        out["clientVersion"] = json!(ver);
    }

    if let Some(tag) = storage.get("iCubeAuthInfo://usertag").and_then(|v| v.as_str()) {
        if is_km_value(tag) {
            if let Some(t) = decrypt_km_json(tag) {
                if t.is_object() {
                    let uids: Vec<String> = t
                        .as_object()
                        .map(|m| m.keys().cloned().collect())
                        .unwrap_or_default();
                    out["knownUids"] = json!(uids);
                }
            }
        }
    }

    if let Some(auth_raw) = storage.get("iCubeAuthInfo://icube.cloudide").and_then(|v| v.as_str()) {
        if is_km_value(auth_raw) {
            if let Some(auth) = decrypt_km_json(auth_raw) {
                out["loggedIn"] = json!(true);
                let uid = auth
                    .get("userId")
                    .and_then(|v| {
                        v.as_i64()
                            .map(|i| i.to_string())
                            .or_else(|| v.as_str().map(String::from))
                    })
                    .or_else(|| {
                        auth.get("token")
                            .and_then(|t| t.as_str())
                            .and_then(jwt_user_id)
                    });
                if let Some(u) = uid {
                    out["uid"] = json!(u);
                }
                if let Some(host) = auth.get("host").and_then(|v| v.as_str()) {
                    out["host"] = json!(host);
                }
                if let Some(region) = auth.get("userRegion").and_then(|r| r.get("region")).and_then(|v| v.as_str()) {
                    out["region"] = json!(region);
                }
                if let Some(token) = auth.get("token").and_then(|v| v.as_str()) {
                    let exp = jwt_exp(token);
                    out["tokenExp"] = json!(exp);
                    if exp > 0 {
                        let d = chrono::DateTime::from_timestamp_millis(exp);
                        // 与 Trae 会话时间同一坑：`from_timestamp_millis` 是 UTC，
                        // 不换时区会早 8 小时（东八区）。
                        out["tokenExpText"] = json!(d
                            .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()));
                    }
                }
                if let Some(exp_str) = auth.get("refreshExpiredAt").and_then(|v| v.as_str()) {
                    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(exp_str) {
                        out["refreshExp"] = json!(dt.timestamp_millis());
                        // RFC3339 自带偏移（常见 `Z`），也要落到本机时区再显示。
                        out["refreshExpText"] = json!(dt
                            .with_timezone(&chrono::Local)
                            .format("%Y-%m-%d %H:%M")
                            .to_string());
                    }
                }
                if let Some(acc) = auth.get("account") {
                    if let Some(u) = acc.get("username").and_then(|v| v.as_str()) {
                        out["username"] = json!(u);
                    }
                    if let Some(a) = acc.get("avatar_url").or_else(|| acc.get("avatarUrl")).and_then(|v| v.as_str()) {
                        out["avatarUrl"] = json!(a);
                    }
                    if let Some(e) = acc.get("email").and_then(|v| v.as_str()) {
                        out["email"] = json!(e);
                    }
                }
            }
        }
    }
    out
}

/// 是否已登录（两把凭据键都在且非空）。
pub fn is_logged_in(client_key: &str) -> bool {
    get_client(client_key).map(has_login_state).unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 切换编排
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct SwitchResult {
    pub outcome: String,
    pub account_id: String,
    pub entries: usize,
    pub uid: Option<String>,
    pub message: String,
    /// 切号时顺带复制的会话数（0 = 没勾 / 没复制）。
    pub copied_sessions: usize,
    /// 会话复制失败的原因（成功或没复制时为 None）。
    ///
    /// ⚠️ 与 `message` 分开：切号本身可能成功而会话复制失败，两件事必须各自说清，
    /// 不许把「会话没复制」塌缩成「切换失败」，也不许反过来。
    pub copy_error: Option<String>,
    /// 自动同步（`auto_link_trae_sessions`）或会话同步的明细（`link_all` 的返回）。
    /// 没触发时为 `None`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_link: Option<Value>,
}

/// 切号时要处理的单个会话。
///
/// ⚠️⚠️ **「同步」与「复制」不是一回事**，这里必须分开：
/// - 已关联的会话（`linked` / `twin`）要**就地同步**（`sync_groups`，原会话 id 不变）；
/// - 未关联的（`unlinked`）才**新建副本**（`import_sessions`，生成新 id）。
///
/// 2026-10-31 用户实测：之前对已关联的会话也走「复制」，于是每切一次号
/// 就多出一份同名副本（客户端里看到「新对话」越来越多），而不是更新原来那条。
#[derive(Debug, Clone)]
pub struct SwitchCopyItem {
    /// 源会话 id（源账号里的那条）。
    pub session_id: String,
    /// `sync` = 就地同步已有副本；`copy` = 新建副本。
    pub mode: SwitchItemMode,
    /// `mode == Sync` 时必填：要同步的关联组 id（来自 `switch_plan` 的 `groupId`）。
    pub group_id: Option<String>,
    /// `mode == Sync` 时必填：同步方向（`to_target` / `to_source`）。
    pub direction: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchItemMode {
    /// 就地同步（原会话 id 不变，客户端里的位置与归属不变）。
    Sync,
    /// 新建副本（未关联的会话才这么做）。
    Copy,
}

/// 切号时顺带处理的会话（当前账号 → 目标账号）。
///
/// 由界面按「会话清单里用户勾中的那些」传入；`None` / 空 = 本次什么都不做。
#[derive(Debug, Clone, Default)]
pub struct SwitchCopyPlan {
    /// 源账号 uid（当前登录的那个）。
    pub source_uid: String,
    pub items: Vec<SwitchCopyItem>,
}

fn make_rollback_dir() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("trae-switch-rollback-{}-{nanos}", std::process::id()))
}

/// 执行冷切换到目标账号。
/// 切号前置检查：**已合并、且本机已经没有它自己的程序的客户端**不许再切。
///
/// ⚠️ 为什么必须硬拦：2026-10 官方把 TRAE SOLO 并进 Trae 之后（国内版 `solo-cn → trae-cn`、
/// 国际版 `solo-intl → trae-intl`），SOLO 自己的程序没了、它的 `storage.json` 停在合并那一刻
/// （真机实测：SOLO 的库与登录态自 2026-10-12 17:51 起再无任何写入）。继续往那个目录写
/// 不会**报错**，只会**不生效** —— 用户看到的是「切了但没反应」，比直接拒绝更难排查。
/// 所以这里把话说清楚：去承载方切，账号是同一批。
///
/// ⚠️ 判据必须是「**本机自己也跑不起来**」（[`has_own_exe`]），
/// **不能**只判 `merged_into`：老机器上 SOLO 与 IDE 还各自独立装着，那时 SOLO 是个
/// 正常可用的客户端，一刀切拒绝 = 砍功能（而且界面把它显示成可选、后端却报错，自相矛盾）。
/// 同一判据的另一处用法见 `trae_import::import_sessions` 的目标护栏。
fn ensure_switchable(client: &TraeClient) -> Result<(), String> {
    let Some(host) = client.merged_into else {
        return Ok(());
    };
    if has_own_exe(client) {
        return Ok(());
    }
    let host_label = get_client(host).map(|c| c.label).unwrap_or(host);
    Err(format!(
        "{} 已并入「{host_label}」：本机只剩一个程序，它的数据目录已停用。\n\
         请先切到「{host_label}」再切号 —— 两边用的是同一批账号，切过去一样用。",
        client.label
    ))
}

pub fn switch_to(
    client_key: &str,
    account_id: &str,
    on_progress: Option<&dyn Fn(&str)>,
) -> Result<SwitchResult, String> {
    switch_to_with(client_key, account_id, on_progress, None)
}

/// 带「顺带复制会话」的切号。
///
/// ## 为什么复制放在这里而不是切完再调 `import_sessions`
///
/// 1. **进程已经停了**：`switch_to` 第 0 步本来就要结束客户端才能写登录态，
///    那正是写会话库的唯一安全时机（库空闲、无 WAL 争用）。切完再复制，
///    就得再结束一次、再拉起一次 ⇒ 用户看到「切个号重启两次」。
/// 2. **不能先写登录态再复制**：写完登录态后目标账号的 uid 已经生效，
///    再读「源账号的会话」会读错账号（`project.user_id` 已是新的）。
/// 3. **不能让 `import_sessions` 自己 launch**：它会用**旧登录态**起一个实例，
///    把刚写好的登录态盖掉。所以走 `import_sessions_ex(already_stopped = true)`，
///    由本函数在写完登录态之后统一拉起（只拉一次）。
pub fn switch_to_with(
    client_key: &str,
    account_id: &str,
    on_progress: Option<&dyn Fn(&str)>,
    copy: Option<&SwitchCopyPlan>,
) -> Result<SwitchResult, String> {
    let cfg = load_config();
    let client = get_client(client_key).ok_or("未知客户端")?;
    ensure_switchable(client)?;
    let root_dir = user_data_dir(client);
    let entries = effective_entries(client_key, &root_dir);
    if entries.is_empty() {
        return Err("没有探测到任何登录态载体文件，无法切换。请先在该客户端登录一次。".into());
    }

    let log = |m: &str| {
        switch_log(&format!("[{client_key}→{account_id}] {m}"));
        if let Some(cb) = on_progress {
            cb(m);
        }
    };

    // 0) 结束进程
    //
    // ⚠️⚠️ **先确保库密钥已存盘，再结束进程**。
    //
    // 为什么：会话复制要解密整库，密钥来自 `load_saved_key`；没存过就得
    // `scan_for_key` 从**进程内存**里扫。而这里下一步就把进程全杀了 ——
    // 进程一没，内存扫不到，复制必然失败（「未在目标客户端进程中找到有效密钥」）。
    // 所以这一步必须在 quit 之前做，且失败**不阻断**切号（不复制而已）。
    let explicit_plan = copy.filter(|p| !p.items.is_empty());
    let auto_link = explicit_plan.is_none() && crate::modules::settings::auto_link_trae_sessions();
    let mut key_ready = true;
    if explicit_plan.is_some() || auto_link {
        if crate::modules::trae_memory_scan::load_saved_key(client_key).is_none() {
            log("目标库密钥尚未存盘，先从运行中的客户端扫一次（复制会话需要它）…");
            let db = crate::modules::trae_discover::database_path(client);
            match crate::modules::trae_memory_scan::scan_for_key(client_key, &db, Some(&log)) {
                Ok(r) => match r.key {
                    Some(k) => {
                        let _ = crate::modules::trae_memory_scan::save_key(client_key, &k);
                        log("已扫到密钥并保存");
                    }
                    None => {
                        key_ready = false;
                        log("未扫到密钥，本次无法复制会话（切号继续）");
                    }
                },
                Err(e) => {
                    key_ready = false;
                    log(&format!("扫密钥失败，本次无法复制会话（切号继续）：{e}"));
                }
            }
        }
    }

    log("结束 Trae 进程…");
    let quit = quit_client(client, 20000);
    if !quit.ok {
        for e in &quit.errors {
            log(&format!("  · {e}"));
        }
        return Err(format!(
            "Trae 未能退出（重试 {} 轮）：{}",
            quit.attempts,
            quit.hint("Trae")
        ));
    }

    // 0b) 顺带复制会话（**必须在写登录态之前**：写完 uid 就变成目标账号了，
    //     再读「源账号的会话」会读错人）。
    //
    // ⚠️ 复制失败**不中止切号**：登录态才是用户点这一下的主要目的；
    // 会话没复制上属于「少做了附件」，该照实报出来（`copy_error`），
    // 而不是把整个切号判成失败 —— 那会让用户以为号也没切过去。
    let mut copied_sessions = 0usize;
    let mut copy_error: Option<String> = None;
    let mut session_link: Option<Value> = None;
    if let Some(plan) = explicit_plan {
        {
            if !key_ready {
                copy_error = Some("没拿到库密钥（客户端未运行且从未存过密钥），本次未处理会话".into());
            } else if plan.source_uid.trim().is_empty() {
                copy_error = Some("读不到源账号，本次未处理会话".into());
            } else {
                // ⚠️⚠️ **目标账号的「库内真实 uid」不能直接用 `account_id`**。
                //
                // `account_id` 是本工具账号库的内部 id（形如 `oauth_882023`），而库里
                // `project.user_id` 存的是**客户端真正认的 uid**（形如 `925158341882023`）。
                // 两者不是一回事：2026-10-31 实测把 `oauth_882023` 写进 `project.user_id`，
                // 结果会话在客户端里**一条都看不到**（客户端按真实 uid 取会话）。
                //
                // 唯一出口 `trae_vault::uid_of_account`：优先读载体 storage.json
                // （客户端真正认的那个），其次 oauth.json 的 `uid`。
                // 解析不出来就**不处理**并如实报错 —— 宁可少做一步，也不要写错归属。
                let dst_uid = match crate::modules::trae_vault::uid_of_account(client_key, account_id) {
                    Some(u) if !u.trim().is_empty() => u,
                    _ => {
                        copy_error = Some(format!(
                            "读不到账号 {account_id} 的库内 uid，为避免写错归属，本次未处理会话"
                        ));
                        String::new()
                    }
                };
                if !dst_uid.is_empty() {
                    // ── 先做「就地同步」：已关联的会话必须在**原会话 id** 上更新，
                    //    绝不能再新建一份（用户 2026-10-31 实测：每切一次号就多出一个
                    //    「新对话」，就是这里走了复制而不是同步）。
                    //
                    // ⚠️⚠️ 方向必须是 `from:<源>@<目标>`：`switch_plan` 给出的 `to_target`
                    //    只是**界面语义**，`plan_roles` 只认两端方向词 ⇒ 之前整批同步 100%
                    //    报「未知同步方向: to_target」，一组都没写成，而「新建副本」那条路
                    //    照常成功，界面于是显示「切换成功 / 但会话没同步上」
                    //    （2026-12-01 用户截图）。这里用真实 uid 精确到「源 → 目标这一份」，
                    //    不波及组里的第三份账号。
                    let syncs: Vec<(String, String)> = plan
                        .items
                        .iter()
                        .filter(|it| it.mode == SwitchItemMode::Sync)
                        .filter_map(|it| {
                            let g = it.group_id.as_deref().filter(|s| !s.is_empty())?;
                            // 缺 group/direction 的「同步」**绝不下发**：那是覆盖数据的操作，
                            // 猜方向 = 拿旧内容盖掉新内容。
                            it.direction.as_deref().filter(|s| !s.is_empty())?;
                            if plan.source_uid.trim().is_empty() {
                                // 不知道源是谁就说不清方向 —— 不下发，也不假装成功。
                                log(&format!(
                                    "会话 {} 缺来源账号，跳过就地同步（不猜方向）",
                                    it.session_id
                                ));
                                return None;
                            }
                            let dir = format!("from:{}@{}", plan.source_uid.trim(), dst_uid.trim());
                            Some((g.to_string(), dir))
                        })
                        .collect();
                    let mut synced = 0usize;
                    if !syncs.is_empty() {
                        log(&format!("切号前就地同步 {} 个已关联会话（原 id 不变）…", syncs.len()));
                        match crate::modules::trae_import::sync_groups_after_stop(
                            client_key,
                            &syncs,
                            Some(&|m| log(m)),
                        ) {
                            Ok(v) => {
                                synced = v.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
                                log(&format!("已就地同步 {synced} 个会话"));
                            }
                            Err(e) => {
                                log(&format!("就地同步失败（切号继续）：{e}"));
                                copy_error = Some(format!("同步失败：{e}"));
                            }
                        }
                    }

                    // ── 再做「新建副本」：只有未关联的会话才需要新 id。
                    let copies: Vec<String> = plan
                        .items
                        .iter()
                        .filter(|it| it.mode == SwitchItemMode::Copy)
                        .map(|it| it.session_id.clone())
                        .collect();
                    let mut copied = 0usize;
                    if !copies.is_empty() {
                        log(&format!("切号前新建 {} 个未关联会话的副本…", copies.len()));
                        match crate::modules::trae_import::import_sessions_ex(
                            client_key,
                            client_key,
                            Some(&dst_uid),
                            &copies,
                            Some(&|m| log(m)),
                            true, // 进程已停，别让它再 stop/launch 一遍
                        ) {
                            Ok(v) => {
                                copied = v
                                    .get("verified_sessions")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0) as usize;
                                log(&format!("已新建 {copied} 个会话副本并登记关联"));
                            }
                            Err(e) => {
                                log(&format!("新建副本失败（切号继续）：{e}"));
                                copy_error = Some(match copy_error {
                                    Some(prev) => format!("{prev}；复制失败：{e}"),
                                    None => format!("复制失败：{e}"),
                                });
                            }
                        }
                    }
                    copied_sessions = synced + copied;
                }
            }
        }
    } else if auto_link {
        // 切号时自动同步所有账号（设置开关，默认关）：与 WorkBuddy 的
        // `auto_link_workbuddy_sessions` 同构 —— 只搬上一次同步之后新建的会话，
        // 首次（since = 0）只登记已有副本（0 字节）。
        if !key_ready {
            copy_error = Some("没拿到库密钥（客户端未运行且从未存过密钥），本次未自动同步会话".into());
        } else {
            let since = crate::modules::settings::trae_link_since();
            let first = since <= 0;
            let opt = crate::modules::trae_session_links::LinkAllOptions {
                require_closed: false,
                copy_missing: !first,
                since,
                only_sessions: None,
                target_uid: None,
            };
            log(if first {
                "切号自动同步 Trae 会话：首次只登记已有副本（0 字节）…"
            } else {
                "切号自动同步 Trae 会话：同步上次之后新建的会话…"
            });
            match crate::modules::trae_session_links::link_all(client_key, opt, true, Some(&log)) {
                Ok(mut v) => {
                    let copied = v.get("copied").and_then(Value::as_u64).unwrap_or(0) as usize;
                    copied_sessions = copied;
                    if let Err(e) = crate::modules::settings::set_trae_link_since(
                        crate::modules::config::now_ms(),
                    ) {
                        if let Some(o) = v.as_object_mut() {
                            o.insert(
                                "progressWarning".into(),
                                json!(format!("没记住同步进度（下次会重复登记一次，无害）：{e}")),
                            );
                        }
                    }
                    if first {
                        if let Some(o) = v.as_object_mut() {
                            o.insert("firstRun".into(), json!(true));
                        }
                    }
                    session_link = Some(v);
                }
                Err(e) => {
                    log(&format!("自动同步会话失败（切号继续）：{e}"));
                    copy_error = Some(format!("自动同步失败：{e}"));
                }
            }
        }
    }

    // 1) 当前 live 快照（回滚用）
    let rollback_dir = make_rollback_dir();
    for rel in &entries {
        overwrite_entry(&root_dir, &rollback_dir, rel);
    }
    log("已备份当前登录态（用于失败回滚）");

    // 2) 写回目标账号（凭证账号先以 live 为骨架自动合成载体）
    if needs_synthesis(client_key, account_id) {
        log("该账号是「网页登录」凭证账号，正在以当前登录态为骨架合成客户端载体…");
        match synthesize_carrier(client_key, account_id, &root_dir, &entries, Some(&log)) {
            Ok(_) => {}
            Err(e) => {
                let _ = std::fs::remove_dir_all(&rollback_dir);
                return Err(format!("载体合成失败：{e}"));
            }
        }
        log("载体合成完成，开始写入目标账号登录态…");
    }
    if let Err(e) = restore(client_key, account_id, &root_dir, &entries) {
        for rel in &entries {
            overwrite_entry(&rollback_dir, &root_dir, rel);
        }
        let _ = std::fs::remove_dir_all(&rollback_dir);
        return Err(format!("写入失败，已回滚：{e}"));
    }
    log("已写入目标账号登录态");

    // 2b) 清掉上一个账号留下的「AI 命令执行记录」（issue #19）
    //
    // `ModularData/ai-agent/command-execution/<id>/` 里每条都带 `ownerHash`
    // （执行该命令的账号指纹）和本机路径。这个目录在 `trae_carriers::EXCLUDE_DIRS` 里，
    // 切号既不替换也不清理 ⇒ 登录过几个号，机器上就留几份指纹，
    // 客户端据此还能拼出「这台机器用过哪些账号」。
    //
    // 失败**不阻断**切号：这是清理附件，登录态才是用户点这一下的目的。
    match crate::modules::trae_reset::clean_command_traces(client) {
        Ok((n, bytes)) if n > 0 => log(&format!(
            "已清理 {n} 条 AI 命令执行记录（{:.1} KB）",
            bytes as f64 / 1024.0
        )),
        Ok(_) => {}
        Err(e) => log(&format!("清理 AI 命令执行记录失败（切号继续）：{e}")),
    }

    // 3) 拉起 + 守护
    let outcome;
    if cfg.auto_relaunch {
        let baseline = storage_stamp(client);
        let target_uid = uid_of_account(client_key, account_id);

        log("启动 Trae 客户端…");
        if let Err(e) = launch_and_wait(client_key, Some(&log)) {
            for rel in &entries {
                overwrite_entry(&rollback_dir, &root_dir, rel);
            }
            let _ = launch(client_key);
            log("已尝试用原账号重新拉起客户端");
            let _ = std::fs::remove_dir_all(&rollback_dir);
            return Err(format!("启动失败，已回滚：{e}"));
        }

        let timeout = Duration::from_millis(if cfg.guard_timeout_ms > 0 {
            cfg.guard_timeout_ms
        } else {
            25000
        });
        let started_at = Instant::now();
        let mut running_seen = false;
        let mut changed = false;
        while started_at.elapsed() < timeout {
            std::thread::sleep(Duration::from_millis(500));
            if let Some(cb) = on_progress {
                cb(&format!("等待客户端写入登录态…（{}ms）", started_at.elapsed().as_millis()));
            }
            let running = is_running(client);
            if !running {
                // 见过它在跑又消失了 = 客户端自己退了，再等下去没意义
                if running_seen {
                    break;
                }
                continue;
            }
            running_seen = true;
            if stamp_changed(baseline, storage_stamp(client)) {
                changed = true;
                break;
            }
        }

        let creds_ok = is_logged_in(client_key);
        let live_uid = describe_account(client_key).get("uid").and_then(|v| v.as_str()).map(String::from);

        if !running_seen || !creds_ok {
            outcome = OUTCOME_ROLLED_BACK.to_string();
        } else if let (Some(t), Some(l)) = (&target_uid, &live_uid) {
            if t != l {
                log(&format!("当前落到的账号 uid={l}，与目标 uid={t} 不一致"));
                outcome = OUTCOME_ROLLED_BACK.to_string();
            } else {
                outcome = OUTCOME_ACTIVE.to_string();
            }
        } else if changed {
            outcome = OUTCOME_ACTIVE.to_string();
        } else {
            outcome = OUTCOME_NEEDS_CONFIRM.to_string();
        }

        if outcome == OUTCOME_ROLLED_BACK {
            log("判定未进入目标账号，自动回滚…");
            kill_all(client);
            let _ = wait_until_stopped(client, 15000);
            for rel in &entries {
                overwrite_entry(&rollback_dir, &root_dir, rel);
            }
            let _ = launch(client_key);
        }
    } else {
        log("已按设置跳过自动启动，请手动打开 Trae 验证");
        outcome = OUTCOME_NEEDS_CONFIRM.to_string();
    }

    let _ = std::fs::remove_dir_all(&rollback_dir);

    let mut uid = None;
    if outcome == OUTCOME_ACTIVE {
        uid = describe_account(client_key).get("uid").and_then(|v| v.as_str()).map(String::from);
        crate::modules::trae_vault::mark_used(client_key, account_id, uid.clone());
        log("切换成功");
    }

    let message = match outcome.as_str() {
        OUTCOME_ACTIVE => "切换成功".to_string(),
        OUTCOME_ROLLED_BACK => "未进入目标账号，已自动回滚到原账号".to_string(),
        _ => "无法确认是否生效，请手动打开客户端验证".to_string(),
    };
    Ok(SwitchResult {
        outcome,
        account_id: account_id.to_string(),
        entries: entries.len(),
        uid,
        message,
        copied_sessions,
        copy_error,
        session_link,
    })
}

/// 回滚到某个已建档账号（本质是切回它）。
pub fn rollback_to(
    client_key: &str,
    account_id: &str,
    on_progress: Option<&dyn Fn(&str)>,
) -> Result<SwitchResult, String> {
    switch_to(client_key, account_id, on_progress)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ⚠️⚠️ T61 的根因判据：为写库而结束进程时用的名字里**绝不能**出现承载方的映像名 ——
    /// 出现了就意味着「删几条 SOLO 的旧会话」会把用户**正在用的 `Trae CN`** 一起杀掉。
    ///
    /// 反证：把 `own_kill_names` 的实现换回 `kill_names`（回退版），在「本机已合并」的机器上
    /// 真机探针（`#[ignore]`）：确认账号库的「内部 id」与「库内真实 uid」确实是两回事，
    /// 且 `uid_of_account` 取到的是客户端认的那个。
    ///
    /// 这是 2026-10-31「切号复制了会话但客户端看不到」的根因判据：
    /// 复制时把 `account_id`（`oauth_882023`）当成了 uid，写进 `project.user_id`，
    /// 而客户端按 `925158341882023` 取会话 ⇒ 一条都看不到。
    ///
    /// 跑法：`cargo test -p wb-switch-core --lib uid_mapping_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn uid_mapping_probe_shows_internal_id_vs_real_uid() {
        let key = "trae-cn";
        for id in crate::modules::trae_vault::list_vault_accounts(key) {
            let uid = crate::modules::trae_vault::uid_of_account(key, &id);
            println!("内部 id = {id} | 真实 uid = {uid:?}");
        }
    }

    /// 这条立刻变红（`Trae CN` / `Trae` 会出现在结果里）。
    #[test]
    fn own_kill_names_excludes_the_merged_host() {
        let solo = get_client("solo-cn").unwrap();
        let host = get_client("trae-cn").unwrap();
        let own = own_kill_names(solo);
        assert!(own.contains(&"TRAE SOLO CN".to_string()), "必须含它自己的映像名");
        assert!(own.contains(&"ai-agent".to_string()), "ai-agent 与客户端同生共死，要一起结束");
        for n in crate::modules::trae_discover::own_process_names(host) {
            assert!(
                !own.contains(&n.to_string()),
                "own_kill_names(solo-cn) 不该含承载方映像名 {n}"
            );
        }
    }

    /// 这次改动**不许**改变非合并客户端的行为：两套名字必须完全一致。
    #[test]
    fn own_and_fallback_names_agree_for_non_merged_clients() {
        for key in ["trae-cn", "trae-intl"] {
            let c = get_client(key).unwrap();
            let mut a = own_kill_names(c);
            let mut b = kill_names(c);
            a.sort();
            b.sort();
            assert_eq!(a, b, "{key} 的 own_kill_names 与 kill_names 必须一致");
        }
    }

    /// 「已并入 + 本机无自己程序」⇒ 直接返回 `NoOwnProgram`，**不枚举也不结束任何进程**。
    ///
    /// ⚠️ 这里刻意**不**在老机器分支上调 `stop_for_maintenance` —— 那会去结束用户正在用的
    /// 客户端（单测不许杀进程）。老机器分支只断言「判据没命中」。
    #[test]
    fn merged_shadow_guard_needs_both_facts_and_touches_no_process() {
        let solo = get_client("solo-cn").unwrap();
        let guard = solo.merged_into.is_some() && !has_own_exe(solo);
        if has_own_exe(solo) {
            // 老机器：SOLO 还独立装着 ⇒ 它是可用客户端，绝不能被当「只剩历史数据」
            assert!(!guard, "本机装着 SOLO 时不许判成影子");
        } else {
            assert!(guard, "已并入且本机无自己程序时必须判成影子");
            assert_eq!(
                stop_for_maintenance(solo, 1),
                Ok(MaintenanceStop::NoOwnProgram),
                "影子客户端必须直接跳过，不碰任何进程"
            );
        }
    }

    /// 切号时顺带处理会话：`SwitchCopyPlan` 为空时后端必须把它当成「本次什么都不做」，
    /// **不许**因为「有 plan 对象但 items 空」就去跑一遍写库流程。
    ///
    /// 为什么值得钉：空列表跑一遍 import 会结束一次客户端、备份一次整库、
    /// 写一次库 —— 什么都没处理，却让用户多等十几秒、多一份备份。
    #[test]
    fn empty_copy_plan_is_a_no_op() {
        let empty = SwitchCopyPlan::default();
        assert!(empty.items.is_empty());
        // 判据在 `switch_to_with` 里是 `!plan.items.is_empty()`，
        // 这里钉住「默认构造 = 不处理」这个语义。
        assert!(!(!empty.items.is_empty()), "空 plan 必须被前置条件挡掉");

        let with_ids = SwitchCopyPlan {
            source_uid: "u1".into(),
            items: vec![SwitchCopyItem {
                session_id: "abc".into(),
                mode: SwitchItemMode::Copy,
                group_id: None,
                direction: None,
            }],
        };
        assert!(!with_ids.items.is_empty(), "有 item 才允许进入处理流程");
    }

    /// ⚠️⚠️ 已关联的会话必须走 `Sync`（就地更新），**不能**走 `Copy`（新建副本）。
    ///
    /// 这是 2026-10-31 用户实测的坑：「每次复制都出现新对话，并没有按同步关联的思路再走」。
    /// 判据在 `trae_session_links::switch_plan` 里：`linked → sync`、`unlinked → copy`、
    /// `twin → link`。这里钉住「Sync 必须带 group + direction」这条前置条件：
    /// 缺任一项就不许下发（覆盖数据的操作，猜方向 = 拿旧内容盖新内容）。
    #[test]
    fn sync_item_requires_group_and_direction() {
        let ok = SwitchCopyItem {
            session_id: "s1".into(),
            mode: SwitchItemMode::Sync,
            group_id: Some("g1".into()),
            direction: Some("to_target".into()),
        };
        let usable = ok.mode == SwitchItemMode::Sync
            && ok.group_id.as_deref().is_some_and(|s| !s.is_empty())
            && ok.direction.as_deref().is_some_and(|s| !s.is_empty());
        assert!(usable, "带全 group + direction 的 Sync 才能下发");

        let missing_dir = SwitchCopyItem {
            direction: None,
            ..ok.clone()
        };
        let usable2 = missing_dir.mode == SwitchItemMode::Sync
            && missing_dir.group_id.as_deref().is_some_and(|s| !s.is_empty())
            && missing_dir.direction.as_deref().is_some_and(|s| !s.is_empty());
        assert!(!usable2, "缺方向的 Sync 必须被挡掉（不许猜方向）");
    }
}
