//! WorkBuddy 5.6+ 的 **at-rest 字段加密信封**解密。
//!
//! 客户端把登录态文件里的 `accessToken` / `refreshToken` / `nickname` 存成
//! `{"$wbEncrypted":1,"envelope":"<base64>"}`。本模块把它们解回明文，好让
//! 「读本机登录态 → 对齐账号库」这类链路能用上客户端最新一代令牌。
//!
//! ## 钥匙从哪来（不需要逆向二进制）
//!
//! ```text
//! ELECTRON_RUN_AS_NODE=1 WorkBuddy-app.exe probe.js
//!   └─ process._linkedBinding("electron_browser_workbuddy_storage").loggerGet()
//!        └─ {version:1, atRestSecretKey:"<base64>", atRestDeveloperPublicKey:"…"}
//! ```
//!
//! 探针脚本只回 `atRestSecretKey`，不做任何解密；密码学全在 Rust 侧。
//!
//! ## 密码学参数（逐字对照客户端 `app.asar` 的 at-rest-crypto 模块）
//!
//! - 套件 `suite=1`、`scheme="sym-v1"`、AES-256-GCM（nonce 12B、tag 16B 独立字段）
//! - `protectorKey = sha256(utf8(atRestSecretKey))`（32B）
//! - `keyId = sha256(protectorKey).hex[..16]`
//! - AAD 用 `framing="field"`，固定 **54 字节**（见 [`build_field_aad`]）
//! - 字段级加密直接使用 `protectorKey`，不经过 `~/.workbuddy/keyblob` 的 masterKey
//!   （后者是文件级加密用的）
//!
//! ⚠️ 取钥探针**只在需要解密信封时才启动**；没有加密字段的明文登录态不会多起进程。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use aes_gcm::aead::AeadInPlace;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, Tag};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::modules::config::now_ms;
use crate::modules::{workbuddy_auth, workbuddy_vault};

/// AAD 域前缀（客户端：`AAD_DOMAIN = Buffer.from("WB-AAD\0", "ascii")`）。
const AAD_DOMAIN: &[u8] = b"WB-AAD\0";
const FORMAT_ID_FIELD: &str = "WBEV1";
const FRAMING_CODE_FIELD: u8 = 2;
const SCHEME_SYM_V1: &str = "sym-v1";
const SUPPORTED_SUITE: u32 = 1;
/// 字段信封的 AAD 固定长度（写错就是 53 / 61，都会认证失败）。
pub const FIELD_AAD_LEN: usize = 54;
/// 取钥子进程超时。正常约 0.3~1 秒；超时直接 kill，绝不卡住界面。
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// 取钥探针（写进临时文件，交给官方 Electron 以 Node 模式执行）。
const KEY_PROBE_JS: &str = r#"
try {
  var n = process._linkedBinding("electron_browser_workbuddy_storage");
  var p = JSON.parse(n.loggerGet());
  if (typeof p.atRestSecretKey !== "string" || p.atRestSecretKey.length === 0) {
    console.log(JSON.stringify({ ok: false, error: "missing-at-rest-secret-key" }));
  } else {
    console.log(JSON.stringify({ ok: true, atRestSecretKey: p.atRestSecretKey }));
  }
} catch (e) {
  console.log(JSON.stringify({ ok: false, error: String(e && e.message || e) }));
}
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtRestError {
    /// 本机找不到可用的 WorkBuddy Electron 可执行文件。
    ClientMissing,
    /// 启动取钥子进程失败。
    Spawn(String),
    /// 取钥子进程超时。
    Timeout,
    /// 探针未返回可用密钥。
    Probe(String),
    /// 信封格式不合法。
    Envelope(String),
    /// 信封声明的 keyId 与密钥推出的 keyId 不符（客户端可能换了加密实现）。
    KeyIdMismatch { declared: String, derived: String },
    /// AES-GCM 认证失败（AAD / tag 不符）。
    Integrity,
}

impl AtRestError {
    pub fn code(&self) -> &'static str {
        match self {
            AtRestError::ClientMissing => "client-missing",
            AtRestError::Spawn(_) => "spawn-failed",
            AtRestError::Timeout => "probe-timeout",
            AtRestError::Probe(_) => "probe-failed",
            AtRestError::Envelope(_) => "envelope-invalid",
            AtRestError::KeyIdMismatch { .. } => "key-id-mismatch",
            AtRestError::Integrity => "integrity-error",
        }
    }
}

impl std::fmt::Display for AtRestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AtRestError::ClientMissing => write!(f, "未找到 WorkBuddy 桌面客户端，无法取得解密密钥"),
            AtRestError::Spawn(e) => write!(f, "启动 WorkBuddy 客户端取密钥失败：{e}"),
            AtRestError::Timeout => write!(f, "WorkBuddy 客户端取密钥超时"),
            AtRestError::Probe(e) => write!(f, "WorkBuddy 客户端未返回可用密钥：{e}"),
            AtRestError::Envelope(e) => write!(f, "加密信封格式无法解析：{e}"),
            AtRestError::KeyIdMismatch { declared, derived } => write!(
                f,
                "信封声明的 keyId({declared}) 与密钥推出的 keyId({derived}) 不符，客户端可能已升级加密实现"
            ),
            AtRestError::Integrity => write!(f, "信封认证失败（AAD / 认证标签不符）"),
        }
    }
}

impl std::error::Error for AtRestError {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Envelope {
    suite: u32,
    key_id: String,
    nonce: Vec<u8>,
    auth_tag: Vec<u8>,
    ciphertext: Vec<u8>,
}

/// `u32BE` 长度前缀 + UTF-8 字节（`encodeLengthPrefixed`）。
///
/// ⚠️ 前缀是 **u32BE** 不是 u8；写成 u8 会得到一个能编译但永远解不开的 AAD。
fn encode_length_prefixed(value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(4 + bytes.len());
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

/// `encodeOptionalUint64(void 0)` ⇒ 1 字节 `0x00`（不是空、也不是 8 个零）。
const OPTIONAL_UINT64_ABSENT: u8 = 0x00;
/// `final === undefined ⇒ 0`。
const FINAL_ABSENT: u8 = 0x00;

/// 构造 `framing="field"` 的 AAD（逐字对照客户端 `buildAuthenticatedContextAad`）：
///
/// ```text
/// "WB-AAD\0"  | 0x01 | u32BE(5)+"WBEV1" | u32BE(6)+"sym-v1"
/// | u32BE(suite) | u32BE(16)+keyId | 0x02 | 0x00 | 0x00   = 54B
/// ```
pub fn build_field_aad(key_id: &str, suite: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(FIELD_AAD_LEN);
    out.extend_from_slice(AAD_DOMAIN);
    out.push(0x01);
    out.extend_from_slice(&encode_length_prefixed(FORMAT_ID_FIELD));
    out.extend_from_slice(&encode_length_prefixed(SCHEME_SYM_V1));
    out.extend_from_slice(&suite.to_be_bytes());
    out.extend_from_slice(&encode_length_prefixed(key_id));
    out.push(FRAMING_CODE_FIELD);
    out.push(OPTIONAL_UINT64_ABSENT);
    out.push(FINAL_ABSENT);
    out
}

/// 由客户端给出的 `atRestSecretKey` 派生 protector key。
///
/// ⚠️ 是 **sha256(该字符串的 UTF-8 字节)**，不是「base64 解码后再 sha256」。
pub fn derive_protector_key(at_rest_secret_key: &str) -> [u8; 32] {
    let digest = Sha256::digest(at_rest_secret_key.as_bytes());
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    key
}

/// `sha256(key).hex[..16]`（小写十六进制）。
pub fn key_id_for(key: &[u8]) -> String {
    let digest = Sha256::digest(key);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex[..16].to_string()
}

fn parse_envelope(envelope_b64: &str) -> Result<Envelope, AtRestError> {
    let raw = B64
        .decode(envelope_b64.trim())
        .map_err(|e| AtRestError::Envelope(format!("base64 解码失败：{e}")))?;
    let inner: Value = serde_json::from_slice(&raw)
        .map_err(|e| AtRestError::Envelope(format!("内层 JSON 解析失败：{e}")))?;
    let suite = inner
        .get("suite")
        .and_then(Value::as_u64)
        .ok_or_else(|| AtRestError::Envelope("缺少 suite".into()))? as u32;
    if suite != SUPPORTED_SUITE {
        return Err(AtRestError::Envelope(format!("不支持的套件 suite={suite}")));
    }
    let key_id = inner
        .get("keyId")
        .and_then(Value::as_str)
        .ok_or_else(|| AtRestError::Envelope("缺少 keyId".into()))?
        .to_string();
    if key_id.len() != 16 || !key_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AtRestError::Envelope(format!("keyId 形态不对：{key_id}")));
    }
    let decode = |field: &str| -> Result<Vec<u8>, AtRestError> {
        inner
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| AtRestError::Envelope(format!("缺少 {field}")))
            .and_then(|s| {
                B64.decode(s)
                    .map_err(|e| AtRestError::Envelope(format!("{field} base64 解码失败：{e}")))
            })
    };
    let nonce = decode("nonce")?;
    if nonce.len() != 12 {
        return Err(AtRestError::Envelope(format!(
            "nonce 长度应为 12，实为 {}",
            nonce.len()
        )));
    }
    let auth_tag = decode("authTag")?;
    if auth_tag.len() != 16 {
        return Err(AtRestError::Envelope(format!(
            "authTag 长度应为 16，实为 {}",
            auth_tag.len()
        )));
    }
    Ok(Envelope {
        suite,
        key_id,
        nonce,
        auth_tag,
        ciphertext: decode("ciphertext")?,
    })
}

/// 用已知 protectorKey 解一个信封（单测可直接调用）。
pub fn decrypt_field_with_key(envelope_b64: &str, protector_key: &[u8; 32]) -> Result<String, AtRestError> {
    let envelope = parse_envelope(envelope_b64)?;
    let derived = key_id_for(protector_key);
    if derived != envelope.key_id {
        return Err(AtRestError::KeyIdMismatch {
            declared: envelope.key_id,
            derived,
        });
    }
    let cipher = Aes256Gcm::new_from_slice(protector_key)
        .map_err(|e| AtRestError::Envelope(format!("密钥长度不对：{e}")))?;
    let aad = build_field_aad(&envelope.key_id, envelope.suite);
    // ★ 用 detached 接口：tag 是独立字段，不是「密文‖tag」拼接。
    let mut buffer = envelope.ciphertext.clone();
    cipher
        .decrypt_in_place_detached(
            Nonce::from_slice(&envelope.nonce),
            &aad,
            &mut buffer,
            Tag::from_slice(&envelope.auth_tag),
        )
        .map_err(|_| AtRestError::Integrity)?;
    String::from_utf8(buffer).map_err(|e| AtRestError::Envelope(format!("明文非 UTF-8：{e}")))
}

// ---------------------------------------------------------------------------
// 取钥探针与缓存
// ---------------------------------------------------------------------------

/// 5.13+ 安装布局：`<root>/versions/<ver>/WorkBuddy-app.exe`，取版本号最大的那个。
fn newest_versioned_app_exe(root: &Path) -> Option<PathBuf> {
    let versions = root.join("versions");
    let mut best: Option<(Vec<u64>, PathBuf)> = None;
    for ent in std::fs::read_dir(&versions).ok()?.flatten() {
        let dir = ent.path();
        if !dir.is_dir() {
            continue;
        }
        let exe = dir.join("WorkBuddy-app.exe");
        if !exe.is_file() {
            continue;
        }
        let ver: Vec<u64> = dir
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| {
                s.split('.')
                    .map(|p| p.parse::<u64>().unwrap_or(0))
                    .collect()
            })
            .unwrap_or_default();
        if best.as_ref().map(|(b, _)| ver > *b).unwrap_or(true) {
            best = Some((ver, exe));
        }
    }
    best.map(|(_, p)| p)
}

/// 找取钥用的 **Electron 可执行文件**（不是根目录那枚小启动器）。
///
/// 顺序：运行中的 `WorkBuddy-app` 进程 → `resolve_exe()` 推导（同级 versions/）→
/// 常见安装目录的 `versions/*/WorkBuddy-app.exe` → 直接就是 WorkBuddy-app.exe。
pub fn probe_exe() -> Option<PathBuf> {
    // ① 正在运行的进程（最准，自定义目录也能命中）
    for p in crate::modules::process_list::find_by_names_ex(&["WorkBuddy-app".to_string()]) {
        if let Some(exe) = crate::modules::process_list::exe_path_of_pid(p.pid) {
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    // ② resolve_exe() 推算
    if let Some(exe) = crate::modules::workbuddy_switch::resolve_exe() {
        {
            let name = exe
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if name == "workbuddy-app.exe" && exe.is_file() {
                return Some(exe);
            }
        }
        if let Some(root) = exe.parent() {
            if let Some(found) = newest_versioned_app_exe(root) {
                return Some(found);
            }
        }
    }
    // ③ 常见安装目录
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(pf) = std::env::var("PROGRAMFILES") {
        roots.push(Path::new(&pf).join("WorkBuddy"));
    }
    if let Ok(pf86) = std::env::var("PROGRAMFILES(X86)") {
        roots.push(Path::new(&pf86).join("WorkBuddy"));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        roots.push(Path::new(&local).join("Programs").join("WorkBuddy"));
    }
    for root in roots {
        if let Some(found) = newest_versioned_app_exe(&root) {
            return Some(found);
        }
    }
    None
}

fn key_probe_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "twin-switch-wb-at-rest-key-{}.js",
        uuid::Uuid::new_v4().simple()
    ))
}

/// 探针文件的随作用域守卫：任何返回路径（含 panic）都会删除它。
struct ProbeFile(PathBuf);

impl Drop for ProbeFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

static PROBE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn build_command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW：不闪黑框
    }
    cmd
}

/// 起子进程取 `atRestSecretKey`。
pub fn fetch_build_key(exe: &Path) -> Result<String, AtRestError> {
    if !exe.is_file() {
        return Err(AtRestError::ClientMissing);
    }
    let _guard = PROBE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let probe = ProbeFile(key_probe_path());
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe.0)
            .map_err(|e| AtRestError::Spawn(format!("写探针脚本失败：{e}")))?;
        file.write_all(KEY_PROBE_JS.as_bytes())
            .map_err(|e| AtRestError::Spawn(format!("写探针脚本失败：{e}")))?;
    }

    let mut child = build_command(exe)
        .arg(&probe.0)
        .env("ELECTRON_RUN_AS_NODE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| AtRestError::Spawn(e.to_string()))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| AtRestError::Spawn("无法读取子进程 stdout".into()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| AtRestError::Spawn("无法读取子进程 stderr".into()))?;
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(AtRestError::Timeout);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(AtRestError::Spawn(e.to_string())),
        }
    }
    let out = out_reader.join().unwrap_or_default();
    let err = err_reader.join().unwrap_or_default();

    let text = String::from_utf8_lossy(&out);
    let line = text
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .ok_or_else(|| {
            AtRestError::Probe(format!(
                "探针无 JSON 输出；stderr={}",
                String::from_utf8_lossy(&err).trim()
            ))
        })?;
    let parsed: Value = serde_json::from_str(line.trim())
        .map_err(|e| AtRestError::Probe(format!("探针输出不是 JSON：{e}")))?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(AtRestError::Probe(
            parsed
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
        ));
    }
    parsed
        .get("atRestSecretKey")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| AtRestError::Probe("探针未返回 atRestSecretKey".into()))
}

/// 进程级取钥缓存：`None` 没取过；成功与 ClientMissing 永久缓存，其它失败退避后重试。
struct KeyCacheEntry {
    result: Result<String, AtRestError>,
    at_ms: i64,
}

/// 探针非确定性失败（超时 / 无输出 / 解析失败）后的最短重试间隔：
/// 避免客户端升级、被杀或临时异常时每次同步都起一次子进程（最长阻塞 15 秒）。
const KEY_FAILURE_BACKOFF_MS: i64 = 5 * 60 * 1000;

static KEY_CACHE: OnceLock<Mutex<Option<KeyCacheEntry>>> = OnceLock::new();

fn key_cache() -> &'static Mutex<Option<KeyCacheEntry>> {
    KEY_CACHE.get_or_init(|| Mutex::new(None))
}

/// 取钥（带进程级缓存）。解锁链路一律走这个。
///
/// `atRestSecretKey` 是客户端二进制的编译期 payload，进程生命周期内不会变
/// （客户端升级后需重启本应用才生效）。
pub fn cached_build_key() -> Result<String, AtRestError> {
    if let Some((cached, at_ms)) = key_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|e| (e.result.clone(), e.at_ms))
    {
        match &cached {
            Ok(_) | Err(AtRestError::ClientMissing) => return cached,
            Err(_) if now_ms().saturating_sub(at_ms) < KEY_FAILURE_BACKOFF_MS => return cached,
            Err(_) => {}
        }
    }
    // 找不到客户端时不缓存：用户随后安装/升级客户端后立即可用。
    let Some(exe) = probe_exe() else {
        return Err(AtRestError::ClientMissing);
    };
    let result = fetch_build_key(&exe);
    *key_cache().lock().unwrap_or_else(|e| e.into_inner()) = Some(KeyCacheEntry {
        result: result.clone(),
        at_ms: now_ms(),
    });
    result
}

/// 解一个信封字符串（自动取钥 + 缓存）。失败返回错误。
pub fn decrypt_envelope(envelope_b64: &str) -> Result<String, AtRestError> {
    // 先解析格式：坏的 base64 / 缺字段在起子进程之前就报错。
    let _ = parse_envelope(envelope_b64)?;
    let secret = cached_build_key()?;
    let protector = derive_protector_key(&secret);
    decrypt_field_with_key(envelope_b64, &protector)
}

/// 账号/登录态对象里某个字段：明文直接用；加密信封则尝试解成明文。
///
/// 解不开返回 `None`（调用方自行决定是否保留原信封对象）。
pub fn plaintext_field(v: &Value, key: &str) -> Option<String> {
    match v.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(Value::Object(map)) if map.contains_key("$wbEncrypted") => {
            let env = map.get("envelope").and_then(Value::as_str)?;
            match decrypt_envelope(env) {
                Ok(text) => Some(text),
                Err(e) => {
                    crate::modules::diag_log::info(
                        "workbuddy-at-rest",
                        format!("信封字段 {key} 未能解出明文（{}：{e}），按原样保留", e.code()),
                    );
                    None
                }
            }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 从本机登录态同步最新一代令牌进账号库（定时任务用）
// ---------------------------------------------------------------------------

/// 登录态文件的变更签名：`(mtime_ns, 字节数)`。
///
/// 供定时任务做事件驱动同步：客户端每次刷新都会重写登录态文件，签名一变就抄一次，
/// 不必每小时空转解密/起探针。文件不存在或读不到元数据返回 `None`。
pub fn login_file_signature() -> Option<(u128, u64)> {
    let path = workbuddy_auth::auth_file_path();
    let meta = std::fs::metadata(&path).ok()?;
    let modified = meta.modified().ok()?;
    let since = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((since, meta.len()))
}

fn login_file_mtime_ms() -> i64 {
    workbuddy_auth::auth_file_path()
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 本机登录态解出的一代凭据（仅内存，不落盘、不进日志）。
#[derive(Debug, Clone)]
struct ClientLogin {
    uid: String,
    access_token: String,
    refresh_token: String,
    access_exp_ms: i64,
    refresh_exp_ms: i64,
    /// 登录态文件修改时间（毫秒）；账号库信封没有可用代次信息时用它做保守兜底。
    source_mtime_ms: i64,
    /// 至少有一个令牌来自加密信封（便于诊断日志区分明文/密文）。
    from_envelope: bool,
}

fn login_ts_ms(v: Option<&Value>) -> i64 {
    workbuddy_auth::norm_ts(v)
        .map(crate::modules::jwt::normalize_ms)
        .filter(|v| *v > 0)
        .unwrap_or(0)
}

/// 是否加密信封对象：与 [`plaintext_field`] 同口径，必须带 `$wbEncrypted` 标记。
/// 只有 `envelope` 字段的普通对象不算信封（当未知类型拒绝，避免误当密文去探针）。
fn is_envelope(v: &Value) -> bool {
    matches!(v.as_object(), Some(m) if m.contains_key("$wbEncrypted"))
}

/// 令牌字段转明文：字符串去空白、信封对象解出明文，其它类型/空值报错。
fn token_text(value: &Value) -> Result<String, String> {
    match value {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Err("令牌为空".to_string())
            } else {
                Ok(t.to_string())
            }
        }
        Value::Object(_) if is_envelope(value) => {
            let env = value
                .get("envelope")
                .and_then(Value::as_str)
                .ok_or_else(|| "信封缺少 envelope 字段".to_string())?;
            decrypt_envelope(env).map_err(|e| e.to_string())
        }
        _ => Err("令牌字段类型不支持".to_string()),
    }
}

/// 从登录态 JSON 解析最新一代明文凭据（纯函数：不读盘、不取文件时间，便于单测）。
///
/// 与 `workbuddy_auth::import_from_auth_file` 共用同一份字段口径与信封判定；
/// 额外保留 JWT `exp` 与信封来源标记，供代次比较使用。
fn parse_client_login(root: &Value) -> Result<ClientLogin, String> {
    let uid = workbuddy_auth::current_uid_of(root)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "登录态缺少当前账号 uid".to_string())?;
    let auth = root
        .get("auth")
        .filter(|v| v.is_object())
        .ok_or_else(|| "登录态缺少 auth 段".to_string())?;

    let access_val = auth
        .get("accessToken")
        .or_else(|| auth.get("access_token"))
        .or_else(|| root.get("accessToken"))
        .or_else(|| root.get("access_token"))
        .ok_or_else(|| "登录态缺少 accessToken".to_string())?;
    let access_token = token_text(access_val)?;

    let refresh_val = auth
        .get("refreshToken")
        .or_else(|| auth.get("refresh_token"))
        .or_else(|| root.get("refreshToken"))
        .or_else(|| root.get("refresh_token"));
    let refresh_token = match refresh_val {
        Some(Value::String(s)) if s.trim().is_empty() => String::new(),
        Some(v) => token_text(v)?,
        None => String::new(),
    };

    let access_exp_ms = {
        let from_jwt = crate::modules::jwt::exp_ms(&access_token);
        if from_jwt > 0 {
            from_jwt
        } else {
            login_ts_ms(auth.get("expiresAt").or_else(|| root.get("expiresAt")))
        }
    };
    let refresh_exp_ms = if refresh_token.is_empty() {
        0
    } else {
        let from_jwt = crate::modules::jwt::exp_ms(&refresh_token);
        if from_jwt > 0 {
            from_jwt
        } else {
            login_ts_ms(
                auth.get("refreshExpiresAt")
                    .or_else(|| root.get("refreshExpiresAt")),
            )
        }
    };
    let from_envelope = is_envelope(access_val)
        || matches!(refresh_val, Some(v) if is_envelope(v));

    Ok(ClientLogin {
        uid,
        access_token,
        refresh_token,
        access_exp_ms,
        refresh_exp_ms,
        source_mtime_ms: 0,
        from_envelope,
    })
}

/// 读当前登录态并解出明文令牌（含文件修改时间；从 async 里调用时请走 `spawn_blocking`）。
fn read_client_login() -> Result<ClientLogin, String> {
    let root = workbuddy_auth::read_auth_file()
        .ok_or_else(|| "未找到 WorkBuddy 登录态文件".to_string())?;
    let mut login = parse_client_login(&root)?;
    login.source_mtime_ms = login_file_mtime_ms();
    Ok(login)
}

/// 账号库当前代次的到期时间（毫秒）：**与客户端侧同口径**——优先 JWT `exp`，
/// 解不出（信封 / 非 JWT）再回退到 `expiresAt` 字段。
fn account_exp_ms(acc: &Value) -> i64 {
    if let Some(exp) = acc
        .get("access_token")
        .and_then(Value::as_str)
        .map(crate::modules::jwt::exp_ms)
        .filter(|v| *v > 0)
    {
        return exp;
    }
    login_ts_ms(acc.get("expiresAt"))
}

/// 账号库记录的最近写入时间（毫秒），用于信封无 `expiresAt` 时的保守兜底。
fn account_saved_ms(cur: &Value) -> i64 {
    ["refreshedAt", "updatedAt", "createdAt"]
        .iter()
        .filter_map(|k| cur.get(*k).and_then(Value::as_i64))
        .map(crate::modules::jwt::normalize_ms)
        .filter(|v| *v > 0)
        .max()
        .unwrap_or(0)
}

fn token_available(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::String(s)) if !s.trim().is_empty())
}

/// 只升不降：内容完全相同跳过；更晚一代采用；账号库是不可用信封时在代次不旧的前提
/// 下升级为明文；账号库缺可用 `refresh_token` 时同代补全（否则该账号无法续期）。
fn should_update_account(login: &ClientLogin, cur: &Value) -> bool {
    let cur_at = cur.get("access_token");
    let cur_rt = cur.get("refresh_token");
    if cur_at.and_then(Value::as_str) == Some(login.access_token.as_str())
        && cur_rt.and_then(Value::as_str) == Some(login.refresh_token.as_str())
    {
        return false;
    }
    let cur_exp = account_exp_ms(cur);
    let cur_plain = matches!(cur_at, Some(Value::String(_)));
    // ① 更晚一代（留 1 秒容差防亚秒抖动）。账号库是信封且没有 expiresAt（cur_exp == 0）时
    //    读不到旧代次，不能凭「login exp > 0」当作更新一代，交给 ② 按保守规则判断。
    let strictly_newer = if cur_exp > 0 {
        login.access_exp_ms > cur_exp.saturating_add(1000)
    } else {
        cur_plain && login.access_exp_ms > 0
    };
    // ② 账号库的 access_token 不是可读明文（信封对象 / 其它类型）：升级为明文。
    //    expiresAt 可读时按到期时间比代次；读不到才用登录态文件修改时间兜底，
    //    文件比账号库记录更旧时拒绝（防备份恢复/客户端降级后的旧登录态覆盖新信封）。
    let upgrade_envelope = !cur_plain
        && if cur_exp > 0 {
            login.access_exp_ms >= cur_exp
        } else {
            let saved = account_saved_ms(cur);
            saved <= 0 || login.source_mtime_ms >= saved
        };
    // ③ 账号库是明文同代但缺可用的 refresh_token（缺失 / 空串 / 信封对象）：补全。
    let backfill_refresh = cur_plain
        && !login.refresh_token.is_empty()
        && !token_available(cur_rt)
        && (cur_exp == 0 || login.access_exp_ms.saturating_add(1000) >= cur_exp);
    strictly_newer || upgrade_envelope || backfill_refresh
}

/// 把本机登录态里最新一代令牌同步进本工具账号库（只读客户端、只升不降）。
///
/// 定时任务在 `src-tauri/src/lib.rs`：启动后延迟 5 分钟首次；之后登录态文件变更
/// （mtime/大小）即触发，每小时再做一次兜底全量同步。只读登录态文件、不写回客户端、
/// 不调用刷新接口、不消耗 refresh_token；返回结果不含任何令牌明文或密钥。
pub async fn sync_current_login_to_vault() -> Value {
    if !workbuddy_auth::is_logged_in() {
        return serde_json::json!({ "ok": true, "synced": false, "reason": "not_logged_in" });
    }
    // 解密信封可能启动客户端探针子进程（首次或失败重试，最长 15s）：放进阻塞线程池，
    // 不占 tokio worker。
    let login_res = match tokio::task::spawn_blocking(read_client_login).await {
        Ok(res) => res,
        Err(e) => Err(format!("读取登录态后台任务异常：{e}")),
    };
    let login = match login_res {
        Ok(l) => l,
        Err(e) => {
            // 失败必须落 error 级：默认日志级别是「仅错误」，warn 在默认配置下不会落盘。
            crate::modules::diag_log::error(
                "wb-token-sync",
                format!("读取客户端登录态失败：{e}"),
            );
            return serde_json::json!({
                "ok": false,
                "synced": false,
                "reason": "login_decode_failed",
                "error": e,
            });
        }
    };
    if login.refresh_token.is_empty() {
        return serde_json::json!({ "ok": true, "synced": false, "reason": "no_refresh_token" });
    }
    let account = match workbuddy_vault::load_accounts()
        .into_iter()
        .find(|a| a.get("uid").and_then(Value::as_str) == Some(login.uid.as_str()))
    {
        Some(a) => a,
        None => {
            return serde_json::json!({ "ok": true, "synced": false, "reason": "account_not_found" });
        }
    };
    let account_id = workbuddy_vault::account_id(&account);
    if account_id.is_empty() {
        return serde_json::json!({ "ok": true, "synced": false, "reason": "account_id_missing" });
    }

    // 与 `refresh_account_locked_seen` 共用同账号门闩：避免「同步写」与「网络刷新写」交叉。
    let gate = crate::modules::token_gate::gate(&format!("workbuddy::{account_id}"));
    let _held = gate.lock().await;
    let latest = match workbuddy_vault::find_account(&account_id) {
        Some(a) => a,
        None => {
            return serde_json::json!({ "ok": true, "synced": false, "reason": "account_disappeared" });
        }
    };
    if !should_update_account(&login, &latest) {
        return serde_json::json!({ "ok": true, "synced": false, "reason": "not_newer" });
    }

    let mut updated = serde_json::json!({
        "access_token": login.access_token.clone(),
        "refresh_token": login.refresh_token.clone(),
        "expiresAt": login.access_exp_ms,
        "refreshedAt": now_ms(),
    });
    if login.refresh_exp_ms > 0 {
        updated["refreshExpiresAt"] = serde_json::json!(login.refresh_exp_ms);
    }
    // 写锁内再判一次：防止两次读之间别的路径刚写入更新一代被覆盖。
    match workbuddy_vault::update_tokens_if(&account_id, &updated, |cur| {
        should_update_account(&login, cur)
    }) {
        Ok(true) => {
            crate::modules::diag_log::info(
                "wb-token-sync",
                format!(
                    "已从客户端登录态同步最新令牌 uid={} id={account_id} envelope={} exp={}",
                    login.uid, login.from_envelope, login.access_exp_ms
                ),
            );
            serde_json::json!({
                "ok": true,
                "synced": true,
                "reason": "updated",
                "uid": login.uid,
                "expiresAt": login.access_exp_ms,
                "refreshExpiresAt": login.refresh_exp_ms,
            })
        }
        Ok(false) => serde_json::json!({ "ok": true, "synced": false, "reason": "not_newer" }),
        Err(e) => {
            // 同上：默认「仅错误」级别下 warn 不落盘，写失败用 error。
            crate::modules::diag_log::error(
                "wb-token-sync",
                format!("同步令牌写账号库失败：{e}"),
            );
            serde_json::json!({
                "ok": false,
                "synced": false,
                "reason": "write_failed",
                "error": e,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes_gcm::aead::Aead;

    /// 造一枚只带 `exp`（秒）的假 JWT，用于验证「JWT exp 优先」链路。
    fn fake_jwt(exp_ms: i64) -> String {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let payload = serde_json::json!({ "exp": exp_ms / 1000, "typ": "Bearer" });
        format!(
            "e30.{}.sig",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap())
        )
    }

    fn test_login(access_exp_ms: i64, source_mtime_ms: i64) -> ClientLogin {
        ClientLogin {
            uid: "u-1".into(),
            access_token: "new-at".into(),
            refresh_token: "new-rt".into(),
            access_exp_ms,
            refresh_exp_ms: 1_900_000_000_000,
            source_mtime_ms,
            from_envelope: true,
        }
    }

    #[test]
    fn token_text_passthrough_and_rejects_invalid_shapes() {
        assert_eq!(token_text(&serde_json::json!("abc.def.ghi")).unwrap(), "abc.def.ghi");
        assert!(token_text(&serde_json::json!("   ")).is_err());
        assert!(token_text(&serde_json::json!(123)).is_err());
        // 带 $wbEncrypted 但信封本身是坏 base64：在取钥探针之前就报错（不启动子进程）
        let bad_env = serde_json::json!({ "$wbEncrypted": 1, "envelope": "not-base64" });
        assert!(token_text(&bad_env).is_err());
        // 只有 envelope 字段、没有 $wbEncrypted：不按信封处理，拒绝
        let not_env = serde_json::json!({ "envelope": "whatever" });
        assert!(token_text(&not_env).is_err());
    }

    #[test]
    fn parse_client_login_reads_plaintext_and_prefers_jwt_exp() {
        let at = fake_jwt(1_800_000_002_000);
        let rt = fake_jwt(1_900_000_003_000);
        let root = serde_json::json!({
            "account": { "uid": "u-1" },
            "auth": {
                "accessToken": at,
                "refreshToken": rt,
                "expiresAt": 1_700_000_000_000i64,
            }
        });
        let login = parse_client_login(&root).unwrap();
        assert_eq!(login.uid, "u-1");
        assert_eq!(login.access_token, at);
        assert_eq!(login.refresh_token, rt);
        assert_eq!(login.access_exp_ms, 1_800_000_002_000, "JWT exp 优先于 expiresAt 字段");
        assert_eq!(login.refresh_exp_ms, 1_900_000_003_000);
        assert!(!login.from_envelope);
        assert_eq!(login.source_mtime_ms, 0, "纯函数不读文件时间，由 read_client_login 填");
    }

    #[test]
    fn parse_client_login_handles_aliases_seconds_and_missing_refresh() {
        let root = serde_json::json!({
            "uid": "u-2",
            "access_token": "opaque-at",
            "auth": { "expiresAt": 1_800_000_000i64 }
        });
        let login = parse_client_login(&root).unwrap();
        assert_eq!(login.access_exp_ms, 1_800_000_000_000, "秒值有效期应归一成毫秒");
        assert!(login.refresh_token.is_empty());
        assert_eq!(login.refresh_exp_ms, 0);

        assert!(parse_client_login(&serde_json::json!({ "auth": { "accessToken": "a" } })).is_err());
        let bad_obj = serde_json::json!({
            "uid": "u-3",
            "auth": { "accessToken": { "envelope": "abc" } }
        });
        assert!(parse_client_login(&bad_obj).is_err(), "非信封对象不得当令牌接受");
    }

    #[test]
    fn account_exp_ms_prefers_jwt_exp_over_field() {
        let at = fake_jwt(1_800_000_002_000);
        let plain = serde_json::json!({ "access_token": at, "expiresAt": 1_700_000_000_000i64 });
        assert_eq!(account_exp_ms(&plain), 1_800_000_002_000);
        let envelope = serde_json::json!({
            "access_token": { "$wbEncrypted": 1 },
            "expiresAt": 1_800_000_000_000i64
        });
        assert_eq!(account_exp_ms(&envelope), 1_800_000_000_000, "信封解密不到 JWT 时回退字段");
    }

    #[test]
    fn sync_update_only_for_newer_generation_or_envelope_upgrade() {
        let login = test_login(1_800_000_002_000, 0);
        let newer = serde_json::json!({ "access_token": "a", "refresh_token": "r", "expiresAt": 1_800_000_003_000i64 });
        assert!(!should_update_account(&login, &newer), "账号库代次更新不得回退");
        let older = serde_json::json!({ "access_token": "a", "refresh_token": "r", "expiresAt": 1_800_000_000_000i64 });
        assert!(should_update_account(&login, &older), "更晚一代应被采用");
        let same = serde_json::json!({ "access_token": "new-at", "refresh_token": "new-rt", "expiresAt": 1_800_000_000_000i64 });
        assert!(!should_update_account(&login, &same), "内容完全相同跳过");
        let envelope = serde_json::json!({
            "access_token": { "$wbEncrypted": 1 },
            "refresh_token": { "$wbEncrypted": 1 },
            "expiresAt": 1_800_000_002_000i64
        });
        assert!(should_update_account(&login, &envelope), "信封升级为明文");
        let envelope_sec = serde_json::json!({
            "access_token": { "$wbEncrypted": 1, "envelope": "x" },
            "expiresAt": 1_800_000_002i64
        });
        assert!(should_update_account(&login, &envelope_sec), "秒值 expiresAt 归一后同代也升级");
    }

    #[test]
    fn sync_backfills_refresh_token_for_same_generation() {
        let login = test_login(1_800_000_002_000, 0);
        let missing_rt = serde_json::json!({ "access_token": "new-at", "expiresAt": 1_800_000_002_000i64 });
        assert!(should_update_account(&login, &missing_rt), "同代缺 refresh_token 应补全");
        let envelope_rt = serde_json::json!({
            "access_token": "new-at",
            "refresh_token": { "$wbEncrypted": 1, "envelope": "x" },
            "expiresAt": 1_800_000_002_000i64
        });
        assert!(should_update_account(&login, &envelope_rt), "refresh_token 是信封对象应升级");
        let newer_missing_rt = serde_json::json!({ "access_token": "a", "expiresAt": 1_800_000_005_000i64 });
        assert!(!should_update_account(&login, &newer_missing_rt), "不得用旧代覆盖更新代");
        let same_gen_other_rt = serde_json::json!({
            "access_token": "new-at",
            "refresh_token": "other-rt",
            "expiresAt": 1_800_000_002_000i64
        });
        assert!(!should_update_account(&login, &same_gen_other_rt), "同代且 RT 可用时不覆盖");
    }

    #[test]
    fn envelope_without_expiry_uses_file_mtime_guard() {
        let stale_login = test_login(1_800_000_002_000, 1_800_000_001_000);
        let fresh_login = test_login(1_800_000_002_000, 1_800_000_020_000);
        let cur = serde_json::json!({
            "access_token": { "$wbEncrypted": 1, "envelope": "x" },
            "refresh_token": { "$wbEncrypted": 1, "envelope": "y" },
            "refreshedAt": 1_800_000_010_000i64
        });
        assert!(
            !should_update_account(&stale_login, &cur),
            "登录态文件比账号库记录旧时不得覆盖信封（防备份恢复/降级回退）"
        );
        assert!(should_update_account(&fresh_login, &cur), "登录态文件更新时允许升级信封");
        let old_cur = serde_json::json!({ "access_token": { "$wbEncrypted": 1, "envelope": "x" } });
        assert!(
            should_update_account(&stale_login, &old_cur),
            "账号库无任何时间元数据时保持可升级（老数据自救）"
        );
    }

    /// AAD 必须正好 54 字节，且逐段布局与客户端一致（可证伪：u8 前缀得 44，
    /// 空 optional 得 53，8 个零得 61）。
    #[test]
    fn field_aad_layout_is_exactly_54_bytes() {
        let key_id = "9127dea1b44020a7";
        let aad = build_field_aad(key_id, 1);
        assert_eq!(aad.len(), FIELD_AAD_LEN, "AAD 长度必须是 54");
        assert_eq!(&aad[0..7], b"WB-AAD\0");
        assert_eq!(aad[7], 0x01);
        assert_eq!(&aad[8..12], &5u32.to_be_bytes());
        assert_eq!(&aad[12..17], b"WBEV1");
        assert_eq!(&aad[17..21], &6u32.to_be_bytes());
        assert_eq!(&aad[21..27], b"sym-v1");
        assert_eq!(&aad[27..31], &1u32.to_be_bytes());
        assert_eq!(&aad[31..35], &16u32.to_be_bytes());
        assert_eq!(&aad[35..51], key_id.as_bytes());
        assert_eq!(aad[51], 2);
        assert_eq!(aad[52], 0);
        assert_eq!(aad[53], 0);
    }

    #[test]
    fn derive_key_id_matches_known_client_key_id_shape() {
        let key = derive_protector_key("unit-test-secret");
        let id = key_id_for(&key);
        assert_eq!(id.len(), 16);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        // 同输入稳定
        assert_eq!(derive_protector_key("unit-test-secret"), key);
    }

    #[test]
    fn decrypt_round_trip_with_synthetic_envelope() {
        // 用真实算法封装一段明文，再解回来（验证 AAD / detached tag 用对）
        let protector = derive_protector_key("synthetic-at-rest-secret");
        let key_id = key_id_for(&protector);
        let plaintext = "eyJhbGciOiJIUzI1NiJ9.demo.sig";
        let cipher = Aes256Gcm::new_from_slice(&protector).unwrap();
        let nonce_bytes = [7u8; 12];
        let aad = build_field_aad(&key_id, 1);
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                aes_gcm::aead::Payload {
                    msg: plaintext.as_bytes(),
                    aad: &aad,
                },
            )
            .unwrap();
        // 拆出末尾 16 字节 tag，换成客户端的三段字段信封
        let split = ct.len() - 16;
        let envelope = serde_json::json!({
            "suite": 1,
            "keyId": key_id,
            "nonce": B64.encode(nonce_bytes),
            "authTag": B64.encode(&ct[split..]),
            "ciphertext": B64.encode(&ct[..split]),
        });
        let b64 = B64.encode(serde_json::to_vec(&envelope).unwrap());
        assert_eq!(decrypt_field_with_key(&b64, &protector).unwrap(), plaintext);

        // key 不匹配必须报 key-id-mismatch，而不是糊成 integrity-error
        let wrong = derive_protector_key("another-secret");
        match decrypt_field_with_key(&b64, &wrong) {
            Err(AtRestError::KeyIdMismatch { .. }) => {}
            other => panic!("应报 keyId 不匹配，实为 {other:?}"),
        }
    }

    #[test]
    fn malformed_envelopes_fail_without_spawning_probe() {
        assert!(decrypt_envelope("not-base64!!").is_err());
        assert!(decrypt_envelope("e30=").is_err()); // "{}" 缺 suite
        assert!(plaintext_field(&serde_json::json!({"access_token": "plain"}), "access_token")
            .as_deref()
            == Some("plain"));
        assert!(plaintext_field(&serde_json::json!({"access_token": {"$wbEncrypted": 1, "envelope": "bad"}}), "access_token").is_none());
    }
}
