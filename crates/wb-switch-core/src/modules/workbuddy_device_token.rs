//! WorkBuddy 国内版 CN 设备令牌（`X-Device-Token`）获取。
//!
//! ## 背景（2026-12 实证，issue #312 / workbuddy-to-dsh Discussions #42）
//!
//! 官方 WorkBuddy 5.13.2 起，模型请求携带约 0.8~1.3KB 的 `x-device-token`：
//! 由客户端自带 `native/turing-sdk` 原生模块采集设备信息 → 服务端签发（`v3:` 前缀），
//! 约 5 分钟轮换，本地无持久化、不可离线伪造。
//!
//! **不带该头的 CN 请求会被上游「先放行一次、随后吊销整条会话」**
//! （表现为 `401/12153 invalid_grant: refresh token revoked`，且会连带官方桌面端被踢下线）。
//! 这正是用户反馈「扫码重新登录多次，账号仍很快变成 refresh token 被作废」的根因：
//! 新登录拿到的令牌本身没问题，是后续请求没带设备令牌，被上游吊销了整族会话。
//!
//! ## 实现策略
//!
//! - 原生模块（`turing_sdk.node` + `TuringShieldSDK.dll`）从**本机已安装的 WorkBuddy
//!   客户端**读取（不随本包分发闭源二进制），经短生命周期 Node 子进程调用
//!   （N-API 只能由 Node 加载，Rust 无法直连）；子进程崩溃/超时不拖垮网关。
//! - **成功才附带**：SDK 缺失 / 加载失败 / 超时一律回落「不附带该头」的既有形态
//!   （零行为回归，不存在伪造 token 的风控面）。
//! - 令牌**仅驻内存**：不落盘、不进日志（日志只记长度与状态转换）；默认 4 分钟主动刷新
//!   （低于官方 5 分钟有效期留裕量），失败沿用 5 分钟内旧值并按 60s 退避重试；
//!   结构性失败（无客户端 / 无 node / SDK 挂死）按 1h 退避。
//! - **variant 守卫**：SDK 的 `turing-sdk-variant.json` 必须为 `domestic`
//!   （国际版 bundle 实证为 `overseas`，oversea 令牌配 CN 端点属风控面）；
//!   文件缺失/不可解析放行（兼容旧版 SDK），明确非 domestic 一律 fail-closed。
//! - 逃生门：`TWIN_SWITCH_WB_DEVICE_TOKEN=off`（或 0/false/no）整体关闭；
//!   `TWIN_SWITCH_WB_TURING_SDK_DIR` 显式指定 SDK 目录（值也可以是安装根）；
//!   `TWIN_SWITCH_WB_TURING_CHANNEL_ID` / `TWIN_SWITCH_WB_TURING_PRODUCT_VERSION`
//!   显式提供 SDK configure 参数；`TWIN_SWITCH_WB_NODE_PATH` 显式指定 Node 运行时。
//!
//! 测试构建（`cfg(test)`）恒返回 `None`，保证既有头形态断言确定性；
//! 纯函数（版本解析 / variant 判定 / worker 输出解析 / 令牌形态校验）各有单测。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

/// 主动刷新周期：令牌龄达到该值即触发刷新（早于官方 5min 有效期留裕量）。
const REFRESH_INTERVAL_SECS: u64 = 240;
/// 刷新失败后旧令牌最长沿用时长（官方签发约 5min 有效期）。
const TOKEN_MAX_AGE_SECS: u64 = 300;
/// 单次取令牌超时（与子进程内看门狗一致）。
const FETCH_TIMEOUT_MS: u64 = 15_000;
/// 瞬态失败退避。
const FAIL_BACKOFF_SECS: u64 = 60;
/// 结构性失败（无客户端 / 无 node / SDK 不可用）退避。
const STRUCTURAL_RETRY_SECS: u64 = 3600;
/// 失败日志防刷屏：同类失败至少间隔。
const FAIL_LOG_MIN_INTERVAL_SECS: u64 = 1800;
/// 官方默认 channelId（product.json 解析不到时兜底）。
const DEFAULT_CHANNEL_ID: i64 = 109144;
/// productVersion 兜底（与 `gateway_wb::CLIENT_VERSION` 对齐）。
const FALLBACK_PRODUCT_VERSION: &str = "5.13.2";
/// 客户端内置 CLI 版本兜底（UA 第三段）。
const FALLBACK_CLI_VERSION: &str = "2.185.0";

/// 取令牌子进程允许继承的环境变量白名单（不含 NODE_OPTIONS / 任意业务密钥）。
const WORKER_ENV_ALLOW: &[&str] = &[
    "PATH",
    "SystemRoot",
    "ComSpec",
    "TEMP",
    "TMP",
    "LOCALAPPDATA",
    "APPDATA",
    "USERPROFILE",
    "SystemDrive",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
    "HOMEDRIVE",
    "HOMEPATH",
    "PATHEXT",
    "windir",
    "OS",
];

/// 取令牌子进程脚本（CJS）：stdout 仅输出一行 JSON `{"ok":true,"token":"v3:…"}`；
/// 退出码 0 成功 / 1 SDK 不可用 / 2 取令牌失败 / 3 看门狗超时。token 不进 stderr。
const WORKER_SCRIPT: &str = r#"(function(){
  const s=(process.env.TURING_SDK_DIR||'').trim();
  const t=Number.parseInt(process.env.TURING_TIMEOUT_MS||'',10)||15000;
  let done=false,wd=null;
  function fin(c,o){if(done)return;done=true;if(wd)clearTimeout(wd);try{process.stdout.write(JSON.stringify(o)+'\n',function(){process.exit(c);});}catch(e){process.exit(c);}}
  wd=setTimeout(function(){fin(3,{ok:false,reason:'timeout'});},t);
  try{
    const sdk=require(s);
    const sup=(typeof sdk.isSupported==='function')?sdk.isSupported():true;
    if(!sup){fin(1,{ok:false,reason:'unsupported'});return;}
    const ch=Number.parseInt(process.env.TURING_CHANNEL_ID||'109144',10);
    const pv=process.env.TURING_PRODUCT_VERSION||'5.13.2';
    const pn=process.env.TURING_PRODUCT_NAME||'WorkBuddy';
    sdk.configure(ch,pn,pv,false);
    Promise.resolve(sdk.fetchDeviceToken({usingCachedMessage:true,includesOutdatedMessage:true,includesDeviceInfo:true,timeoutMs:Math.max(1000,t-2000)}))
      .then(function(v){const raw=(typeof v==='string')?v:(v&&(v.token||v.deviceToken))||'';const tok=String(raw).trim();if(!tok){fin(2,{ok:false,reason:'empty'});return;}fin(0,{ok:true,token:tok});})
      .catch(function(e){fin(2,{ok:false,reason:'fetch-failed',message:String(e&&e.message||e).slice(0,300)});});
  }catch(e){fin(1,{ok:false,reason:'load-failed',message:String(e&&e.message||e).slice(0,300)});}
})();"#;

/// 管道 drain 上限（字节）：正常令牌 ~1KB，留足余量（含 SDK 向 stdout 打杂讯的形态）。
const PIPE_DRAIN_MAX_BYTES: u64 = 64 * 1024;
/// 子进程退出后汇合 reader 线程的最长等待。
const PIPE_JOIN_TIMEOUT_SECS: u64 = 2;

struct CacheEntry {
    token: String,
    fetched_at: Instant,
}

/// 令牌缓存：快路径读锁直返（绝不阻塞请求热路径），取数成功后写锁更新。
static TOKEN_CACHE: RwLock<Option<CacheEntry>> = RwLock::new(None);
/// 取数锁：同一时刻至多一个线程执行子进程取数（含 15s 看门狗窗口）。
static FETCH_LOCK: Mutex<()> = Mutex::new(());
/// 后台刷新标记：避免过期窗口内每个并发请求都去 spawn 一次线程。
static REFRESH_INFLIGHT: AtomicBool = AtomicBool::new(false);

struct FailState {
    /// 最近一次失败：(时刻, 是否结构性失败)。
    last_fail: Option<(Instant, bool)>,
    /// 最近一次失败落日志时刻（防刷屏）。
    last_fail_logged: Option<Instant>,
    /// 上次取数结果（true=失败）：仅状态翻转时落日志。
    last_result_was_fail: bool,
}

static FAIL_STATE: Mutex<FailState> = Mutex::new(FailState {
    last_fail: None,
    last_fail_logged: None,
    last_result_was_fail: true,
});

/// 当前可用设备令牌（CN 请求头附带用）。
///
/// - 缓存新鲜（< 4min）：读锁零阻塞直返；
/// - 缓存已过刷新周期但仍在有效期（< 5min）：后台线程异步刷新，先返回旧值不阻塞请求；
/// - 无有效缓存：同步取数（首次约数秒），失败返回 `None`（= 不附带该头）。
pub fn current_token() -> Option<String> {
    if cfg!(test) {
        return None;
    }
    if device_token_disabled() {
        return None;
    }
    if let Some(tok) = cached_token(REFRESH_INTERVAL_SECS) {
        return Some(tok);
    }
    if let Some(old) = cached_token(TOKEN_MAX_AGE_SECS) {
        spawn_background_refresh();
        return Some(old);
    }
    let _guard = lock_recover(&FETCH_LOCK);
    // 等锁期间他方（后台刷新）可能刚写好缓存。
    if let Some(tok) = cached_token(REFRESH_INTERVAL_SECS) {
        return Some(tok);
    }
    try_fetch_locked()
}

/// 把设备令牌塞进请求头表（成功取到才写）。
pub fn attach_header(headers: &mut std::collections::HashMap<String, String>) {
    if let Some(tok) = current_token() {
        headers.insert("X-Device-Token".to_string(), tok);
    }
}

/// 动态解析本机 WorkBuddy 客户端的 UA（`WorkBuddy/{app} WorkBuddy/{app} CLI/{cli}`）。
///
/// 客户端升级后版本段自动跟上；测试构建与未安装客户端时回落编译期常量。
pub fn effective_ua() -> String {
    let (app, cli) = effective_client_versions();
    format!("WorkBuddy/{app} WorkBuddy/{app} CLI/{cli}")
}

/// 本机客户端版本 `(appVersion, CLI 版本)`；解析不到回落默认常量。
///
/// 探测要走 `probe_exe`（枚举进程 + 读安装文件），而 UA / `x-ide-version` 是每请求
/// 热路径 ⇒ 带 TTL 缓存（2027-01-01 审查 #32）。命中 60s；探测失败（回落常量）
/// 只缓存 15s，客户端刚装好/刚升级能较快跟上。
pub fn effective_client_versions() -> (String, String) {
    if cfg!(test) {
        return (
            FALLBACK_PRODUCT_VERSION.to_string(),
            FALLBACK_CLI_VERSION.to_string(),
        );
    }
    let mut g = lock_recover(&VERSION_CACHE);
    cached_versions(
        &mut g,
        Instant::now(),
        Duration::from_secs(VERSION_CACHE_TTL_SECS),
        Duration::from_secs(VERSION_FALLBACK_TTL_SECS),
        || {
            let app = client_app_version();
            let cli = client_cli_version();
            let ok = app.is_some() && cli.is_some();
            (
                app.unwrap_or_else(|| FALLBACK_PRODUCT_VERSION.to_string()),
                cli.unwrap_or_else(|| FALLBACK_CLI_VERSION.to_string()),
                ok,
            )
        },
    )
}

/// 版本探测命中缓存时长。
const VERSION_CACHE_TTL_SECS: u64 = 60;
/// 探测失败（回落常量）时的短缓存时长。
const VERSION_FALLBACK_TTL_SECS: u64 = 15;

/// 版本缓存：(探测时刻, app 版本, CLI 版本, 是否探测成功)。
static VERSION_CACHE: Mutex<Option<(Instant, String, String, bool)>> = Mutex::new(None);

/// 带 TTL 的版本缓存（纯逻辑，便于单测）：命中到期前不重复探测。
fn cached_versions(
    slot: &mut Option<(Instant, String, String, bool)>,
    now: Instant,
    ttl_hit: Duration,
    ttl_fallback: Duration,
    fetch: impl FnOnce() -> (String, String, bool),
) -> (String, String) {
    if let Some((at, app, cli, ok)) = slot.as_ref() {
        let ttl = if *ok { ttl_hit } else { ttl_fallback };
        if now.saturating_duration_since(*at) < ttl {
            return (app.clone(), cli.clone());
        }
    }
    let (app, cli, ok) = fetch();
    *slot = Some((now, app.clone(), cli.clone(), ok));
    (app, cli)
}

pub fn client_app_version() -> Option<String> {
    let sdk_dir = locate_sdk_dir()?;
    app_version_of(&sdk_dir)
}

pub fn client_cli_version() -> Option<String> {
    if cfg!(test) {
        return None;
    }
    let sdk_dir = locate_sdk_dir()?;
    let res = resources_dir_of(&sdk_dir)?;
    let pkg = res
        .join("app.asar.unpacked")
        .join("cli")
        .join("package.json");
    let s = std::fs::read_to_string(pkg).ok()?;
    parse_cli_version(&s)
}

fn lock_recover<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn cached_token(max_age_secs: u64) -> Option<String> {
    let cache = TOKEN_CACHE.read().unwrap_or_else(|e| e.into_inner());
    let (entry, ok) = match cache.as_ref() {
        Some(e) => (e, e.fetched_at.elapsed() < Duration::from_secs(max_age_secs)),
        None => return None,
    };
    if ok {
        Some(entry.token.clone())
    } else {
        None
    }
}

fn spawn_background_refresh() {
    if REFRESH_INFLIGHT
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("wb-device-token".to_string())
        .spawn(|| {
            {
                let _guard = lock_recover(&FETCH_LOCK);
                if cached_token(REFRESH_INTERVAL_SECS).is_none() {
                    let _ = try_fetch_locked();
                }
            }
            REFRESH_INFLIGHT.store(false, Ordering::SeqCst);
        });
    if spawned.is_err() {
        REFRESH_INFLIGHT.store(false, Ordering::SeqCst);
    }
}

/// 持 `FETCH_LOCK` 调用：查退避 → 真取数 → 更新缓存 / 失败态。
fn try_fetch_locked() -> Option<String> {
    if let Some(tok) = cached_token(REFRESH_INTERVAL_SECS) {
        return Some(tok);
    }
    {
        let fail = lock_recover(&FAIL_STATE);
        if let Some((at, structural)) = fail.last_fail {
            let backoff = if structural {
                STRUCTURAL_RETRY_SECS
            } else {
                FAIL_BACKOFF_SECS
            };
            if at.elapsed() < Duration::from_secs(backoff) {
                return cached_token(TOKEN_MAX_AGE_SECS);
            }
        }
    }
    match fetch_fresh() {
        Ok(tok) => {
            {
                let mut cache = TOKEN_CACHE.write().unwrap_or_else(|e| e.into_inner());
                *cache = Some(CacheEntry {
                    token: tok.clone(),
                    fetched_at: Instant::now(),
                });
            }
            let mut fail = lock_recover(&FAIL_STATE);
            fail.last_fail = None;
            let was_fail = fail.last_result_was_fail;
            fail.last_result_was_fail = false;
            drop(fail);
            if was_fail {
                log_state(true, tok.len(), None);
            }
            Some(tok)
        }
        Err((msg, structural)) => {
            let mut fail = lock_recover(&FAIL_STATE);
            fail.last_fail = Some((Instant::now(), structural));
            let should_log = fail.last_result_was_fail
                || fail
                    .last_fail_logged
                    .map(|t| t.elapsed() >= Duration::from_secs(FAIL_LOG_MIN_INTERVAL_SECS))
                    .unwrap_or(true);
            if should_log {
                fail.last_fail_logged = Some(Instant::now());
            }
            drop(fail);
            if should_log {
                log_state(false, 0, Some(&msg));
            }
            cached_token(TOKEN_MAX_AGE_SECS)
        }
    }
}

fn device_token_disabled() -> bool {
    matches!(
        std::env::var("TWIN_SWITCH_WB_DEVICE_TOKEN")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "0" | "false" | "off" | "no"
    )
}

/// 结构化失败：(消息, 是否结构性)。结构性失败按 1h 退避；瞬态按 60s 退避并沿用旧值。
type FetchErr = (String, bool);

fn fetch_fresh() -> Result<String, FetchErr> {
    let sdk_dir = locate_sdk_dir().ok_or((
        "未找到本机 WorkBuddy turing-sdk（客户端未安装或非默认布局）".to_string(),
        true,
    ))?;
    let product_version = std::env::var("TWIN_SWITCH_WB_TURING_PRODUCT_VERSION")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            app_version_of(&sdk_dir).unwrap_or_else(|| FALLBACK_PRODUCT_VERSION.to_string())
        });
    let channel_id = std::env::var("TWIN_SWITCH_WB_TURING_CHANNEL_ID")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or_else(|| channel_id_of(&sdk_dir));
    spawn_token_fetch(&sdk_dir, &product_version, channel_id)
}

/// node 可执行文件：显式覆盖 → WorkBuddy 自带 Node 运行时 → Program Files\\(nodejs\\) → PATH。
fn node_exe() -> String {
    if let Ok(p) = std::env::var("TWIN_SWITCH_WB_NODE_PATH") {
        let p = p.trim();
        if !p.is_empty() && Path::new(p).is_file() {
            return p.to_string();
        }
    }
    if let Some(home) = dirs::home_dir() {
        let versions = home
            .join(".workbuddy")
            .join("binaries")
            .join("node")
            .join("versions");
        if let Ok(rd) = std::fs::read_dir(&versions) {
            let mut best: Option<(Vec<u64>, PathBuf)> = None;
            for ent in rd.flatten() {
                let dir = ent.path();
                let exe = dir.join("node.exe");
                if !exe.is_file() {
                    continue;
                }
                let ver: Vec<u64> = dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(version_segments)
                    .unwrap_or_default();
                if best.as_ref().map(|(b, _)| ver > *b).unwrap_or(true) {
                    best = Some((ver, exe));
                }
            }
            if let Some((_, exe)) = best {
                return exe.to_string_lossy().into_owned();
            }
        }
    }
    if let Ok(pf) = std::env::var("ProgramFiles") {
        let p = Path::new(&pf).join("nodejs").join("node.exe");
        if p.is_file() {
            return p.to_string_lossy().into_owned();
        }
    }
    "node".to_string()
}

fn version_segments(s: &str) -> Vec<u64> {
    s.split(['.', '-', '_'])
        .map(|p| p.parse::<u64>().unwrap_or(0))
        .collect()
}

/// turing-sdk 目录定位：显式覆盖 → 本机客户端 bundle 内（`native/turing-sdk`）。
/// 兼容 5.13+ 版本化布局（`versions\\5.14.2\\resources\\app.asar.unpacked\\...`）
/// 与旧根目录布局（`resources\\app.asar.unpacked\\...`）。所有命中均须通过 variant 守卫。
fn locate_sdk_dir() -> Option<PathBuf> {
    if let Ok(d) = std::env::var("TWIN_SWITCH_WB_TURING_SDK_DIR") {
        let p = PathBuf::from(d.trim());
        if !p.as_os_str().is_empty() {
            if is_complete_sdk(&p) {
                return Some(p);
            }
            let nested = p
                .join("resources")
                .join("app.asar.unpacked")
                .join("native")
                .join("turing-sdk");
            if is_complete_sdk(&nested) {
                return Some(nested);
            }
            let nested2 = p
                .join("app.asar.unpacked")
                .join("native")
                .join("turing-sdk");
            if is_complete_sdk(&nested2) {
                return Some(nested2);
            }
        }
    }
    let exe = crate::modules::workbuddy_at_rest::probe_exe()?;
    let root = exe.parent()?;
    let candidate = root
        .join("resources")
        .join("app.asar.unpacked")
        .join("native")
        .join("turing-sdk");
    if is_complete_sdk(&candidate) {
        return Some(candidate);
    }
    None
}

fn is_complete_sdk(dir: &Path) -> bool {
    dir.join("index.cjs").is_file()
        && dir.join("build").join("Release").join("turing_sdk.node").is_file()
        && sdk_variant_allows(dir)
}

fn sdk_variant_allows(sdk_dir: &Path) -> bool {
    let s = std::fs::read_to_string(
        sdk_dir
            .join("build")
            .join("Release")
            .join("turing-sdk-variant.json"),
    )
    .ok();
    variant_allows(s.as_deref())
}

/// variant 判定：缺失/不可解析放行；明确非 domestic 拒绝（fail-closed）。
fn variant_allows(json: Option<&str>) -> bool {
    match json {
        None => true,
        Some(s) => serde_json::from_str::<serde_json::Value>(s)
            .ok()
            .and_then(|v| {
                v.get("variant")
                    .and_then(serde_json::Value::as_str)
                    .map(|x| x == "domestic")
            })
            .unwrap_or(true),
    }
}

/// SDK 目录向上三层 = 客户端 `resources` 目录。
fn resources_dir_of(sdk_dir: &Path) -> Option<PathBuf> {
    sdk_dir.ancestors().nth(3).map(Path::to_path_buf)
}

/// productVersion：`install-manifest.json` 的 `appVersion`。
fn app_version_of(sdk_dir: &Path) -> Option<String> {
    let res = resources_dir_of(sdk_dir)?;
    let text = std::fs::read_to_string(res.join("install-manifest.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let ver = v.get("appVersion").and_then(serde_json::Value::as_str)?.trim();
    if ver.is_empty() {
        None
    } else {
        Some(ver.to_string())
    }
}

/// channelId：客户端 `cli/product.json` 的 `turingSdk.channelId` → 官方默认 109144。
fn channel_id_of(sdk_dir: &Path) -> i64 {
    if let Some(res) = resources_dir_of(sdk_dir) {
        let pj = res
            .join("app.asar.unpacked")
            .join("cli")
            .join("product.json");
        if let Ok(s) = std::fs::read_to_string(&pj) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                if let Some(id) = v
                    .pointer("/turingSdk/channelId")
                    .and_then(serde_json::Value::as_i64)
                {
                    return id;
                }
            }
        }
    }
    DEFAULT_CHANNEL_ID
}

/// 从 cli/package.json 文本解析 CLI 版本：顶层有效非占位 `version` 优先，
/// 否则 `publishConfig.customPackage.version`；均无效 → None。
fn parse_cli_version(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let top = v.get("version").and_then(serde_json::Value::as_str).unwrap_or("");
    if top != "0.0.0" && valid_cli_version(top) {
        return Some(top.to_string());
    }
    let custom = v
        .pointer("/publishConfig/customPackage/version")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if valid_cli_version(custom) {
        return Some(custom.to_string());
    }
    None
}

/// CLI 版本形态校验：`N.N.N` 或 `N.N.N-pre.x`；拒绝空白/控制字符（防 UA 头注入）。
fn valid_cli_version(s: &str) -> bool {
    if s.is_empty() || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let core = s.split('-').next().unwrap_or(s);
    let segs: Vec<&str> = core.split('.').collect();
    segs.len() == 3 && segs.iter().all(|x| !x.is_empty() && x.chars().all(|c| c.is_ascii_digit()))
}

fn drain_pipe<R: Read + Send + 'static>(r: R, tx: std::sync::mpsc::Sender<String>) {
    let mut buf = Vec::new();
    let _ = r.take(PIPE_DRAIN_MAX_BYTES).read_to_end(&mut buf);
    let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
}

fn recv_pipe(tx: &std::sync::mpsc::Receiver<String>, deadline: Instant) -> String {
    let wait = deadline.saturating_duration_since(Instant::now());
    tx.recv_timeout(wait).unwrap_or_default()
}

fn spawn_token_fetch(
    sdk_dir: &Path,
    product_version: &str,
    channel_id: i64,
) -> Result<String, FetchErr> {
    let node = node_exe();
    let mut cmd = Command::new(&node);
    cmd.arg("-e").arg(WORKER_SCRIPT);
    // 固定 CWD 到受信任的客户端 SDK 目录（Windows DLL 搜索顺序中 CWD 优先于 PATH）。
    cmd.current_dir(sdk_dir);
    cmd.env_clear();
    for k in WORKER_ENV_ALLOW {
        if let Ok(v) = std::env::var(k) {
            cmd.env(k, v);
        }
    }
    cmd.env("TURING_SDK_DIR", sdk_dir.as_os_str());
    cmd.env("TURING_CHANNEL_ID", channel_id.to_string());
    cmd.env("TURING_PRODUCT_NAME", "WorkBuddy");
    cmd.env("TURING_PRODUCT_VERSION", product_version);
    cmd.env("TURING_TIMEOUT_MS", FETCH_TIMEOUT_MS.to_string());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| (format!("Node 子进程启动失败（PATH 无 node？）: {e}"), true))?;

    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    if let Some(out) = child.stdout.take() {
        std::thread::spawn(move || drain_pipe(out, out_tx));
    }
    if let Some(err) = child.stderr.take() {
        std::thread::spawn(move || drain_pipe(err, err_tx));
    }

    let start = Instant::now();
    let mut timed_out = false;
    let mut exit_code: Option<i32> = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code();
                break;
            }
            Ok(None) => {
                if start.elapsed() >= Duration::from_millis(FETCH_TIMEOUT_MS) {
                    match child.try_wait() {
                        Ok(Some(status)) => exit_code = status.code(),
                        _ => {
                            let _ = child.kill();
                            let _ = child.wait();
                            timed_out = true;
                        }
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err((format!("Node 子进程等待失败: {e}"), true));
            }
        }
    }
    let stdout = recv_pipe(&out_rx, Instant::now() + Duration::from_secs(PIPE_JOIN_TIMEOUT_SECS));
    let stderr = recv_pipe(&err_rx, Instant::now() + Duration::from_secs(PIPE_JOIN_TIMEOUT_SECS));
    parse_worker_output(&stdout, &stderr, timed_out, exit_code)
}

/// 子进程输出解析：stdout 逐行找 worker JSON；无合法 JSON 且退出码非零归结构性失败。
fn parse_worker_output(
    stdout: &str,
    stderr: &str,
    timed_out: bool,
    exit_code: Option<i32>,
) -> Result<String, FetchErr> {
    let mut last_err_msg = if timed_out {
        "看门狗超时（15s 无响应，已杀子进程）".to_string()
    } else {
        "子进程未输出令牌".to_string()
    };
    let mut last_reason = String::new();
    let mut parsed_any = false;
    for line in stdout.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        parsed_any = true;
        if v.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
            let tok = v
                .get("token")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim();
            if is_plausible_token(tok) {
                return Ok(tok.to_string());
            }
            last_err_msg = "子进程返回空/异常形态令牌".to_string();
        } else {
            last_reason = v
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string();
            let detail = v
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(if last_reason.is_empty() {
                    "unknown"
                } else {
                    &last_reason
                });
            last_err_msg = format!("turing-sdk 取令牌失败（{}）", detail);
        }
    }
    let stderr_hint = {
        let s: String = stderr
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let s = s.trim();
        if s.is_empty() {
            String::new()
        } else {
            format!("；stderr: {}", s.chars().take(240).collect::<String>())
        }
    };
    if !parsed_any && !timed_out && exit_code.is_some_and(|c| c != 0) {
        return Err((
            format!(
                "Node 子进程异常退出（code={}）{}",
                exit_code.unwrap_or(-1),
                stderr_hint
            ),
            true,
        ));
    }
    if !parsed_any && !stderr_hint.is_empty() {
        last_err_msg.push_str(&stderr_hint);
    }
    Err((
        last_err_msg,
        worker_failure_structural(timed_out, &last_reason),
    ))
}

/// 失败是否结构性：父进程看门狗超时 / load-failed / unsupported → 1h 退避。
fn worker_failure_structural(timed_out: bool, reason: &str) -> bool {
    timed_out || matches!(reason, "load-failed" | "unsupported")
}

/// 令牌形态 sanity：`v3:` 前缀、长度合理、仅 ASCII 可打印字符（防 HTTP 头注入）。
fn is_plausible_token(tok: &str) -> bool {
    tok.starts_with("v3:")
        && (100..=8192).contains(&tok.len())
        && chars_ascii_graphic(tok)
}

fn chars_ascii_graphic(s: &str) -> bool {
    s.chars().all(|c| c.is_ascii_graphic())
}

fn log_state(ok: bool, token_len: usize, err: Option<&str>) {
    let msg = if ok {
        format!("wb 设备令牌：获取成功（len={token_len}，约 4min 后台刷新，仅内存）")
    } else {
        format!(
            "wb 设备令牌：不可用（{}）—— CN 请求暂不附带 x-device-token，稍后自动重试",
            err.unwrap_or("未知原因").chars().take(240).collect::<String>()
        )
    };
    crate::modules::diag_log::info("workbuddy-device-token", msg);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cli_version_prefers_top_level_valid() {
        assert_eq!(
            parse_cli_version(r#"{"name":"@genie/agent-cli","version":"2.185.0"}"#).as_deref(),
            Some("2.185.0")
        );
        assert_eq!(
            parse_cli_version(
                r#"{"version":"0.0.0","publishConfig":{"customPackage":{"version":"2.185.0"}}}"#
            )
            .as_deref(),
            Some("2.185.0")
        );
        assert_eq!(parse_cli_version(r#"{"version":"0.0.0"}"#), None);
        assert_eq!(
            parse_cli_version(
                r#"{"version":"abc","publishConfig":{"customPackage":{"version":"2.137.1-rc.1"}}}"#
            )
            .as_deref(),
            Some("2.137.1-rc.1")
        );
        assert_eq!(parse_cli_version("not json"), None);
    }

    #[test]
    fn valid_cli_version_rejects_injection() {
        assert!(valid_cli_version("2.185.0"));
        assert!(valid_cli_version("2.137.1-rc.1"));
        assert!(!valid_cli_version("2.185.0 evil"));
        assert!(!valid_cli_version("2.185.0\r\nX"));
        assert!(!valid_cli_version(""));
        assert!(!valid_cli_version("2.185"));
        assert!(!valid_cli_version("a.b.c"));
    }

    #[test]
    fn token_sanity_gate() {
        let tok = format!("v3:{}", "a".repeat(1100));
        assert!(is_plausible_token(&tok));
        assert!(!is_plausible_token("v3:short"));
        assert!(!is_plausible_token(&format!("v3:{} extra", "a".repeat(1100))));
        assert!(!is_plausible_token(&format!("v3:{}", "a".repeat(9000))));
        assert!(!is_plausible_token(&format!("v3:{}é", "a".repeat(1100))));
    }

    #[test]
    fn variant_guard_accepts_missing_but_rejects_overseas() {
        assert!(variant_allows(None));
        assert!(variant_allows(Some(r#"{"variant":"domestic"}"#)));
        assert!(!variant_allows(Some(r#"{"variant":"overseas"}"#)));
        assert!(variant_allows(Some("not json")));
    }

    #[test]
    fn parse_worker_output_covers_normal_and_crash() {
        let good = format!("v3:{}", "a".repeat(1100));
        let ok_line = format!(r#"{{"ok":true,"token":"{good}"}}"#);
        assert_eq!(
            parse_worker_output(&format!("junk\n{ok_line}\n"), "warn", false, Some(0)).as_deref(),
            Ok(good.as_str())
        );
        let (msg, structural) = parse_worker_output("", "boom\nline2", false, Some(-1073741819))
            .unwrap_err();
        assert!(structural);
        assert!(msg.contains("code=-1073741819"));
        assert!(msg.contains("boom line2"), "stderr 折叠为单行：{msg}");
        let (_, structural) = parse_worker_output(
            r#"{"ok":false,"reason":"fetch-failed","message":"net"}"#,
            "",
            false,
            Some(2),
        )
        .unwrap_err();
        assert!(!structural);
        let (_, structural) = parse_worker_output("", "", true, None).unwrap_err();
        assert!(structural);
        assert!(worker_failure_structural(false, "load-failed"));
        assert!(!worker_failure_structural(false, "empty"));
    }

    #[test]
    fn test_build_uses_fallback_versions_and_no_device_token() {
        // 测试构建：头形态保持确定性，不附带设备令牌、版本回落常量。
        assert_eq!(
            effective_client_versions(),
            ("5.13.2".to_string(), "2.185.0".to_string())
        );
        assert_eq!(current_token(), None);
    }

    /// #32：版本探测命中 TTL 内不重复调用；失败回落只按短 TTL 缓存。
    #[test]
    fn version_cache_respects_ttl_and_fallback_window() {
        let t0 = Instant::now();
        let hit = Duration::from_secs(60);
        let fallback = Duration::from_secs(15);
        let mut slot = None;
        let mut calls = 0usize;
        let first = cached_versions(&mut slot, t0, hit, fallback, || {
            calls += 1;
            ("5.14.2".to_string(), "2.191.1".to_string(), true)
        });
        assert_eq!(first, ("5.14.2".to_string(), "2.191.1".to_string()));
        assert_eq!(calls, 1);
        // TTL 内命中缓存，不再探测
        let again = cached_versions(&mut slot, t0 + Duration::from_secs(30), hit, fallback, || {
            panic!("命中缓存却再次探测")
        });
        assert_eq!(again, ("5.14.2".to_string(), "2.191.1".to_string()));
        // 过期后重新探测
        let refreshed =
            cached_versions(&mut slot, t0 + Duration::from_secs(61), hit, fallback, || {
                ("5.15.0".to_string(), "2.200.0".to_string(), true)
            });
        assert_eq!(refreshed, ("5.15.0".to_string(), "2.200.0".to_string()));

        // 探测失败（回落常量）：15s 内仍缓存，之后重试
        let mut slot_fail = None;
        let fallback_v = cached_versions(&mut slot_fail, t0, hit, fallback, || {
            ("5.13.2".to_string(), "2.185.0".to_string(), false)
        });
        assert_eq!(fallback_v, ("5.13.2".to_string(), "2.185.0".to_string()));
        let still = cached_versions(&mut slot_fail, t0 + Duration::from_secs(10), hit, fallback, || {
            panic!("回落窗口内不应重复探测")
        });
        assert_eq!(still, ("5.13.2".to_string(), "2.185.0".to_string()));
        let retried =
            cached_versions(&mut slot_fail, t0 + Duration::from_secs(16), hit, fallback, || {
                ("5.14.2".to_string(), "2.191.1".to_string(), true)
            });
        assert_eq!(retried, ("5.14.2".to_string(), "2.191.1".to_string()));
    }
}
