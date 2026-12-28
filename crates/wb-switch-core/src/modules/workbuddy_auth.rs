//! WorkBuddy（**国内版**）官方登录态文件 `workbuddy-desktop.info` 的路径与读写。
//!
//! 只做国内版单档位：不引入 Cn / Ai 变体枚举，档位相关字面量集中在本文开头。
//! 参考实现（workbuddy-switch）里同一份逻辑按 `WbVariant` 分叉，这里取 `Cn` 一支。
//!
//! 登录态文件是**四段 JSON**：
//!
//! ```text
//! {
//!   "account":     { uid, nickname, type, accountType, … },   // 当前账号资料
//!   "auth":        { accessToken, refreshToken, tokenType, domain, … },
//!   "accounts":    [ … ],                                     // 历史账号（并入 allAccounts）
//!   "allAccounts": [ … ]
//! }
//! ```
//!
//! 两条必须遵守的事实（踩过的坑，详见各函数注释）：
//! 1. **token 可能是 WorkBuddy 5.6 起的加密信封** `{"$wbEncrypted":…,"envelope":…}`，
//!    必须**原样**读写；降级成空串会静默毁掉登录态。
//! 2. **退出标记** `workbuddy-desktop.info.logged-out` 存在时，即使凭据齐全 WorkBuddy
//!    也视为未登录。写入成功后必须清理它。

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

use crate::modules::config::{atomic_write, now_ms};

// ---------------------------------------------------------------------------
// 国内版常量（单一事实来源）
// ---------------------------------------------------------------------------

/// 官方登录态文件名（国内版）。
pub const AUTH_FILE_NAME: &str = "workbuddy-desktop.info";

/// 登录态文件所在目录（相对家目录，按平台）。
const AUTH_DIR_REL: &str = if cfg!(target_os = "windows") {
    "AppData/Local/CodeBuddyExtension/Data/Public/auth"
} else if cfg!(target_os = "macos") {
    "Library/Application Support/CodeBuddyExtension/Data/Public/auth"
} else {
    ".local/share/CodeBuddyExtension/Data/Public/auth"
};

/// 客户端数据根（会话正文 `projects/`、元数据 `workbuddy.db` 都在这下面）。
pub const DATA_ROOT_NAME: &str = ".workbuddy";

/// Windows 进程映像名（精确匹配，忽略 `.exe` 与大小写）。
///
/// ⚠️ 5.12.x 客户端主程序已从 `WorkBuddy.exe` 改名为 **`WorkBuddy-app.exe`**
/// （实测 5.12.2：`D:\AIWorks\WorkBuddy\versions\5.12.2\WorkBuddy-app.exe`）。
/// 清单是**精确**匹配（见 `process_list::find_by_names`），两个名字都要列：
/// 缺新名 → 状态探测永远「未运行」、切号杀不到进程、启动路径探测落空；
/// 缺旧名 → 5.12 之前的老版本客户端又探测不到。
pub const WINDOWS_IMAGE_NAMES: [&str; 2] = ["WorkBuddy-app", "WorkBuddy"];

/// 国内版 API 基址（OAuth 与刷新用）。
pub const API_ENDPOINT: &str = "https://www.codebuddy.cn";

/// **登录页**域名（与 API 域名分开）。
///
/// 官方 5.9.x 客户端的登录页是 `https://www.workbuddy.cn/login/?platform=workbuddy&state=…`
/// （用户实测的地址）；而 API 仍在 `www.codebuddy.cn`。之前拿 API 域名拼登录页，
/// 打开的是旧页面，登录后 state 对不上。
pub const LOGIN_ENDPOINT: &str = "https://www.workbuddy.cn";

// ---------------------------------------------------------------------------
// 路径
// ---------------------------------------------------------------------------

/// 新版登录态目录（WorkBuddy 5.13+）：`~/.workbuddy/auth`。
const AUTH_DIR_NEW_REL: &str = ".workbuddy/auth";

/// 官方登录态文件路径。
///
/// ⚠️⚠️ **新版优先，这是切号「成功但界面不变」的根因**（2026-12-12 本机实测 5.13.1）：
/// 客户端把登录态从 `%LOCALAPPDATA%\CodeBuddyExtension\Data\Public\auth` **迁到了**
/// `~/.workbuddy/auth/`，并在旧目录留下 `workbuddy-desktop.info.migrated`
/// （`{"version":1,"result":"copied","appVersion":"5.13.1"}`）。此后它**只读新位置**：
/// 我们继续写旧位置时，写后校验读的是自己刚写的那个文件 —— 校验当然通过，
/// 客户端却完全不认，表现就是「切换成功、WorkBuddy 还是旧账号」。
///
/// 判定用「新文件存在」而不是版本号：5.13 之前没有这个目录，老版本照旧走原来的路径。
pub fn auth_file_path() -> PathBuf {
    resolve_auth_file_path(&crate::modules::config::home_dir())
}

/// 路径判定的纯函数版本（单测可注入临时家目录）。
///
/// 判定顺序（对齐 5.13.x 客户端自己的状态机）：
/// 1. 新路径 `.info` 或它的 `.logged-out` 标记存在 ⇒ 新路径；
/// 2. 新路径迁移标记 `workbuddy-desktop.info.migrated` 存在 ⇒ 新路径（旧路径已被客户端废弃）；
/// 3. 旧主路径 `.info` 存在 ⇒ 旧路径（≤ 5.12.x 正常态）；
/// 4. 都没有：新目录已存在则新路径，否则旧路径（首次安装的保守落点）。
///
/// ⚠️ 只认新 `.info` 会在「用户在新路径登出后 `.info` 被删（只剩 `.logged-out`）」时
///    回落到旧路径，写入看似成功、校验也能过，但 5.13.x 客户端根本不读旧路径。
fn resolve_auth_file_path(home: &Path) -> PathBuf {
    let new_dir = home.join(AUTH_DIR_NEW_REL);
    let new = new_dir.join(AUTH_FILE_NAME);
    if new.is_file() || logout_marker_path(&new).exists() {
        return new;
    }
    let migrated = new_dir.join(format!("{AUTH_FILE_NAME}.migrated"));
    if migrated.exists() {
        return new;
    }
    let old = home.join(AUTH_DIR_REL).join(AUTH_FILE_NAME);
    if old.is_file() {
        return old;
    }
    if new_dir.is_dir() {
        return new;
    }
    old
}

/// 客户端数据根 `~/.workbuddy`。
pub fn data_root() -> PathBuf {
    // ⚠️ 必须与 `workbuddy_source::data_root()` **同一个出口**：读（列表 / 搜索）认用户手改的
    // 数据根，写（导入 / 复制 / 会话编辑）却仍写 `~/.workbuddy` 的话，界面上的数字与
    // 实际落盘位置就分家了（issue #26 的手动数据根就是这么暴露出来的）。
    crate::modules::workbuddy_source::data_root()
}

/// 会话正文目录 `~/.workbuddy/projects`。
pub fn projects_dir() -> PathBuf {
    data_root().join("projects")
}

/// 会话元数据库 `~/.workbuddy/workbuddy.db`。
pub fn workbuddy_db_path() -> PathBuf {
    data_root().join("workbuddy.db")
}

/// 登录态备份目录（「备份」那一类的根下，用户可在设置里改盘）。
fn backup_dir() -> PathBuf {
    crate::modules::config::data_subdir(crate::modules::config::DataKind::Backups, &["backups"])
}

/// 官方退出标记：在完整认证文件名后**追加**后缀（不是替换 `.info`）。
fn logout_marker_path(auth_path: &Path) -> PathBuf {
    let mut marker = auth_path.as_os_str().to_os_string();
    marker.push(".logged-out");
    PathBuf::from(marker)
}

// ---------------------------------------------------------------------------
// 读
// ---------------------------------------------------------------------------

/// 读取本机登录态；不存在或解析失败返回 `None`。
pub fn read_auth_file() -> Option<Value> {
    read_auth_file_at(&auth_file_path())
}

/// 读取指定路径的登录态（单测注入临时文件用）。
pub fn read_auth_file_at(path: &Path) -> Option<Value> {
    if !path.exists() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// 当前登录账号 uid（登录态 `account.uid`）。
pub fn current_uid() -> Option<String> {
    current_uid_of(&read_auth_file()?)
}

/// 从登录态 JSON 取 uid（`account.uid` → 根 `uid` → `account.id`）。
pub fn current_uid_of(root: &Value) -> Option<String> {
    let account = root.get("account").filter(|v| v.is_object());
    get_str(root, "uid")
        .or_else(|| account.and_then(|a| get_str(a, "uid")))
        .or_else(|| account.and_then(|a| get_str(a, "id")))
}

/// 是否已登录：有登录态、有 uid、且**没有**退出标记。
pub fn is_logged_in() -> bool {
    let path = auth_file_path();
    if logout_marker_path(&path).exists() {
        return false;
    }
    read_auth_file_at(&path)
        .as_ref()
        .and_then(current_uid_of)
        .is_some()
}

// ---------------------------------------------------------------------------
// 备份与写
// ---------------------------------------------------------------------------

/// 切换前备份当前登录态，返回备份路径；无登录态返回 `None`。
pub fn backup_auth_file() -> Option<PathBuf> {
    let path = auth_file_path();
    if !path.exists() {
        return None;
    }
    let dir = backup_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let stem = AUTH_FILE_NAME.trim_end_matches(".info");
    let dest = dir.join(format!("{stem}.{ts}.info"));
    std::fs::copy(&path, &dest).ok()?;
    Some(dest)
}

/// 备份目录里找该 uid 最新一份登录态备份，按账号库记录形状返回（没有则 `None`）。
///
/// 切回某账号时账号库凭据可能落后于它上次被切走时的登录态（客户端在那一轮里自己刷新过），
/// 从备份里捞最新一代来对齐，避免把已消费的旧 refresh_token 写回登录态文件。
pub fn latest_backup_for_uid(uid: &str) -> Option<Value> {
    if uid.is_empty() {
        return None;
    }
    let dir = backup_dir();
    let mut best: Option<(std::time::SystemTime, Value)> = None;
    for ent in std::fs::read_dir(&dir).ok()?.flatten() {
        let path = ent.path();
        if path.extension().and_then(|e| e.to_str()) != Some("info") {
            continue;
        }
        let Some(root) = read_auth_file_at(&path) else {
            continue;
        };
        if current_uid_of(&root).as_deref() != Some(uid) {
            continue;
        }
        let Some(rec) = imported_account_from_root(root) else {
            continue;
        };
        let ts = ent
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().map(|(b, _)| ts > *b).unwrap_or(true) {
            best = Some((ts, rec));
        }
    }
    best.map(|(_, v)| v)
}

/// 从账号库记录构造官方 `account` 字段。
pub fn build_account_obj(acc: &Value) -> Value {
    let mut obj: Map<String, Value> = match acc.get("profile_raw") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    obj.insert(
        "uid".to_string(),
        acc.get("uid").cloned().unwrap_or_else(|| json!("")),
    );
    obj.insert(
        "nickname".to_string(),
        acc.get("nickname").cloned().unwrap_or_else(|| json!("")),
    );
    setdefault(&mut obj, "type", json!("personal"));
    setdefault(&mut obj, "accountType", json!(""));
    setdefault(&mut obj, "idp", json!(""));
    setdefault(&mut obj, "oneidAccountId", json!(""));
    setdefault(&mut obj, "areaInfoComplete", json!(false));
    setdefault(&mut obj, "isCurrentOneIdEnterprise", json!(false));
    setdefault(&mut obj, "isCurrentOneIdPersonal", json!(false));
    setdefault(&mut obj, "isFirstLogin", json!(false));
    setdefault(&mut obj, "isCreator", json!(false));
    setdefault(&mut obj, "isAdmin", json!(false));
    setdefault(&mut obj, "uin", json!(""));
    setdefault(&mut obj, "phoneNumber", json!(""));
    setdefault(&mut obj, "lastLogin", json!(true));
    setdefault(&mut obj, "pluginEnabled", json!(true));
    setdefault(
        &mut obj,
        "deployStatus",
        json!({"statusCode": 0, "statusMsg": "", "detailMsg": ""}),
    );
    setdefault(
        &mut obj,
        "sso",
        json!({"domain": "", "domainModifiedTimes": 0}),
    );
    Value::Object(obj)
}

/// 从账号库记录构造官方 `auth` 字段。
///
/// token 用 `secret_value` 读取：明文字符串与 5.6 加密信封都原样写回，
/// 由 WorkBuddy 自行解密（同一 keyblob）。
/// `expiresAt` 缺失/非正时用明文 token 的 JWT exp 兜底；信封解不出才落 `expiresIn: 0`。
pub fn build_auth_obj(acc: &Value) -> Value {
    let mut obj: Map<String, Value> = Map::new();
    let raw = acc.get("auth_raw");
    if let Some(Value::Object(m)) = raw {
        let inner = match m.get("auth") {
            Some(Value::Object(im)) => im.clone(),
            _ => m.clone(),
        };
        obj.extend(inner);
    }
    let token_type = acc
        .get("token_type")
        .and_then(|v| v.as_str())
        .unwrap_or("Bearer")
        .to_string();
    // expiresAt 缺失或 <=0 时，用**明文** access_token 的 JWT exp 兜底（加密信封解不出，
    // 走原 expiresIn=0 分支）。否则写出 expiresIn=0，客户端一启动就判过期、立即自刷 ——
    // 若 refresh_token 恰是旧代，会被上游判「令牌复用」而吊销整族（2026-12-24 排查）。
    // ⚠️ 账档值先过 normalize_ms：导入路径（parse_ts）不做秒→毫秒换算，秒值原样写进
    //    登录态的话 expiresIn 一样被算成 0，JWT 兜底挡不住「有值但单位是秒」的情况。
    let expires_at = acc
        .get("expiresAt")
        .and_then(|v| v.as_i64())
        .filter(|m| *m > 0)
        .map(crate::modules::jwt::normalize_ms)
        .filter(|m| *m > 0)
        .or_else(|| {
            let token = secret_value(acc, "access_token")
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            let ms = crate::modules::jwt::exp_ms(&token);
            (ms > 0).then_some(ms)
        });
    let now = now_ms();

    obj.insert(
        "accessToken".to_string(),
        secret_value(acc, "access_token").unwrap_or_else(|| json!("")),
    );
    obj.insert(
        "refreshToken".to_string(),
        secret_value(acc, "refresh_token").unwrap_or_else(|| json!("")),
    );
    obj.insert("tokenType".to_string(), token_type.into());
    obj.insert(
        "domain".to_string(),
        get_str(acc, "domain").unwrap_or_default().into(),
    );
    obj.insert("lastRefreshTime".to_string(), json!(now));
    setdefault(
        &mut obj,
        "scope",
        json!("openid profile offline_access email"),
    );

    if let Some(expires_at) = expires_at {
        obj.insert("expiresAt".to_string(), json!(expires_at));
        obj.insert(
            "expiresIn".to_string(),
            json!(((expires_at - now) / 1000).max(0)),
        );
        let refresh_exp = raw
            .and_then(|r| r.get("refreshExpiresAt"))
            .and_then(|v| v.as_i64())
            .unwrap_or(expires_at);
        if !obj.contains_key("refreshExpiresAt") {
            obj.insert("refreshExpiresAt".to_string(), json!(refresh_exp));
        }
        obj.insert(
            "refreshExpiresIn".to_string(),
            json!(((refresh_exp - now) / 1000).max(0)),
        );
    } else {
        setdefault(&mut obj, "expiresIn", json!(0));
        setdefault(&mut obj, "refreshExpiresIn", json!(0));
    }
    setdefault(&mut obj, "notBeforePolicy", json!(0));
    setdefault(&mut obj, "sessionState", json!(""));
    Value::Object(obj)
}

/// 把账号写入本机登录态文件（原子写 + 写后校验 + 清理退出标记）。
pub fn write_account_to_auth_file(acc: &Value) -> Result<(), String> {
    write_account_to_auth_file_at(acc, &auth_file_path())
}

/// 写入指定路径（单测注入临时文件用）。
pub fn write_account_to_auth_file_at(acc: &Value, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let account_obj = build_account_obj(acc);
    let auth_obj = build_auth_obj(acc);

    // ★ 官方登录态文件是**当前账号的单账号快照**，不是账号库镜像（对齐参考项目 P 系列
    //   风控隔离）：旧实现把历史 allAccounts 合并写回，官方客户端一次能看到多个账号。
    //   账号历史仍由本工具账号库保管；这里只交目标账号。
    let all: Vec<Value> = vec![account_obj.clone()];

    let session = json!({
        "account": &account_obj,
        "auth": &auth_obj,
        "accounts": &all,
        "allAccounts": &all,
    });
    let content = serde_json::to_string_pretty(&session).map_err(|e| e.to_string())?;
    atomic_write(path, &content).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            "无权限写入 WorkBuddy 登录态文件：请先完全退出 WorkBuddy 后重试".to_string()
        } else {
            e.to_string()
        }
    })?;

    // 写后校验：按值比较（token 可能是明文，也可能是加密信封对象）
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let written_token = written
        .get("auth")
        .and_then(|a| a.get("accessToken"))
        .cloned()
        .unwrap_or(Value::Null);
    let expect_token = auth_obj.get("accessToken").cloned().unwrap_or(Value::Null);
    if written_token != expect_token {
        return Err("登录态文件写后校验失败，未写入目标账号".to_string());
    }

    // 退出标记优先于凭据：写入成功后必须清理，否则 WorkBuddy 仍显示未登录。
    let marker = logout_marker_path(path);
    match std::fs::remove_file(&marker) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "清理 WorkBuddy 退出标记失败（{}）：{e}",
                marker.display()
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 导入本机登录态
// ---------------------------------------------------------------------------

/// 从本机 WorkBuddy 当前登录态导入一条账号；无有效 token 返回 `None`。
pub fn import_from_auth_file() -> Option<Value> {
    imported_account_from_root(read_auth_file()?)
}

/// 读一个「明文或加密信封」字段，解出明文串（只有确实拿到非空明文才返回）。
fn at_rest_text(v: &Value, key: &str) -> Option<String> {
    crate::modules::workbuddy_at_rest::plaintext_field(v, key)
}

/// 明文 → String，加密信封 → 解出的明文 String；都失败才返回 None（回落原信封值）。
fn at_rest_value(v: &Value, key: &str) -> Option<Value> {
    at_rest_text(v, key).map(Value::String)
}

/// 从登录态 JSON 构造账号库记录（单测可注入）。
pub fn imported_account_from_root(root: Value) -> Option<Value> {
    let account_obj = root
        .get("account")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let auth_obj = root
        .get("auth")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));

    let uid = current_uid_of(&root);
    // 5.6+ 的 token / 昵称可能是 `$wbEncrypted` 信封：优先解成明文（解不开才按原信封保留，
    // 与旧行为一致）。这样「读本机登录态对齐账号库」才能拿到客户端最新一代令牌。
    let nickname = at_rest_value(&root, "nickname")
        .or_else(|| at_rest_value(&root, "name"))
        .or_else(|| at_rest_value(&account_obj, "nickname"))
        .or_else(|| at_rest_value(&account_obj, "label"))
        .or_else(|| secret_value(&root, "nickname"))
        .or_else(|| secret_value(&root, "name"))
        .or_else(|| secret_value(&account_obj, "nickname"))
        .or_else(|| secret_value(&account_obj, "label"));
    let email = get_str(&root, "email")
        .or_else(|| get_str(&account_obj, "email"))
        .or_else(|| get_str(&auth_obj, "email"));
    let access_token = at_rest_value(&auth_obj, "accessToken")
        .or_else(|| at_rest_value(&auth_obj, "access_token"))
        .or_else(|| at_rest_value(&root, "accessToken"))
        .or_else(|| at_rest_value(&root, "access_token"))
        .or_else(|| secret_value(&auth_obj, "accessToken"))
        .or_else(|| secret_value(&auth_obj, "access_token"))
        .or_else(|| secret_value(&root, "accessToken"))
        .or_else(|| secret_value(&root, "access_token"));
    let refresh_token = at_rest_value(&auth_obj, "refreshToken")
        .or_else(|| at_rest_value(&auth_obj, "refresh_token"))
        .or_else(|| at_rest_value(&root, "refreshToken"))
        .or_else(|| at_rest_value(&root, "refresh_token"))
        .or_else(|| secret_value(&auth_obj, "refreshToken"))
        .or_else(|| secret_value(&auth_obj, "refresh_token"))
        .or_else(|| secret_value(&root, "refreshToken"))
        .or_else(|| secret_value(&root, "refresh_token"));
    let token_type = get_str(&auth_obj, "tokenType")
        .or_else(|| get_str(&auth_obj, "token_type"))
        .unwrap_or_else(|| "Bearer".to_string());
    let domain = get_str(&root, "domain").or_else(|| get_str(&auth_obj, "domain"));
    let expires_at = parse_ts(root.get("expiresAt").or_else(|| auth_obj.get("expiresAt")));
    let refresh_expires_at = parse_ts(
        root.get("refreshExpiresAt")
            .or_else(|| auth_obj.get("refreshExpiresAt")),
    );

    // 没有 token 就没有账号（空串 / 纯空白同样算没有）
    access_token.as_ref()?;

    Some(json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "uid": uid,
        "nickname": nickname,
        "email": email,
        "access_token": access_token,
        "refresh_token": refresh_token,
        "token_type": token_type,
        "domain": domain,
        "expiresAt": expires_at,
        "refreshExpiresAt": refresh_expires_at,
        "auth_raw": root,
        "profile_raw": account_obj,
        "createdAt": now_ms(),
    }))
}

// ---------------------------------------------------------------------------
// 工具侧刷新后的凭据同步
// ---------------------------------------------------------------------------

/// 只更新登录态文件 `auth` 里的 token 相关字段（不动 `account` / `allAccounts`）。
///
/// 用于工具侧刷新令牌成功后，把新凭据同步给**同 uid 的当前登录态**：
/// 整档重写（[`write_account_to_auth_file`]）会拿账号库快照覆盖客户端自己维护的
/// `account` 字段，这里只换 token / 有效期，其余原样保留。
/// 文件不存在、uid 对不上、凭据缺失一律 `Err`，由调用方决定是否兜底。
pub fn patch_auth_tokens_in_auth_file(refreshed: &Value, expect_uid: &str) -> Result<(), String> {
    patch_auth_tokens_in_auth_file_at(refreshed, expect_uid, &auth_file_path())
}

/// 指定路径版本（单测注入用）。
pub fn patch_auth_tokens_in_auth_file_at(
    refreshed: &Value,
    expect_uid: &str,
    path: &Path,
) -> Result<(), String> {
    let mut root =
        read_auth_file_at(path).ok_or_else(|| "登录态文件不存在或无法解析，跳过凭据同步".to_string())?;
    // 只在文件确实是这个账号的登录态时才动它，别把 A 账号的新 token 写进 B 的文件。
    let file_uid = current_uid_of(&root).unwrap_or_default();
    if expect_uid.is_empty() || file_uid != expect_uid {
        return Err(format!(
            "登录态文件的账号是 {file_uid:?}，与待同步的 {expect_uid:?} 不一致，跳过凭据同步"
        ));
    }
    let access = secret_value(refreshed, "access_token")
        .ok_or_else(|| "刷新结果里没有可用的 access_token，跳过凭据同步".to_string())?;

    let now = now_ms();
    let mut auth = match root.get("auth") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    auth.insert("accessToken".to_string(), access);
    if let Some(rt) = secret_value(refreshed, "refresh_token") {
        auth.insert("refreshToken".to_string(), rt);
    }
    if let Some(exp) = refreshed.get("expiresAt").and_then(|v| v.as_i64()) {
        auth.insert("expiresAt".to_string(), json!(exp));
        auth.insert("expiresIn".to_string(), json!(((exp - now) / 1000).max(0)));
    }
    if let Some(rexp) = refreshed
        .get("refreshExpiresAt")
        .and_then(|v| v.as_i64())
    {
        auth.insert("refreshExpiresAt".to_string(), json!(rexp));
        auth.insert(
            "refreshExpiresIn".to_string(),
            json!(((rexp - now) / 1000).max(0)),
        );
    }
    auth.insert("lastRefreshTime".to_string(), json!(now));

    root["auth"] = Value::Object(auth);
    let content = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    atomic_write(path, &content).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// 工具
// ---------------------------------------------------------------------------

/// 取非空字符串字段；空 / 缺失返回 `None`。
pub fn get_str(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 凭据字段读取：明文字符串或 WorkBuddy 5.6 加密信封对象，其它类型返回 `None`。
///
/// 空白字符串按「没有值」处理——否则 `"accessToken": ""` 会被判为已登录，
/// 导入一条空凭据账号。
pub fn secret_value(v: &Value, key: &str) -> Option<Value> {
    match v.get(key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(Value::String(s.clone())),
        Some(o @ Value::Object(map)) if map.contains_key("$wbEncrypted") => Some(o.clone()),
        _ => None,
    }
}

/// 字符串 / 数字时间戳转 i64，**秒自动升为毫秒**（官方部分接口返回相对
/// `expiresIn` 的绝对秒，混用时差 1000 倍）。
pub fn norm_ts(v: Option<&Value>) -> Option<i64> {
    let mut ts: i64 = match v {
        Some(Value::String(s)) => s.trim().parse::<f64>().ok()? as i64,
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))?,
        _ => return None,
    };
    if ts < 10_000_000_000 {
        ts *= 1000;
    }
    Some(ts)
}

/// 字符串 / 数字时间戳转 i64（数字原样，不做秒↔毫秒换算）。
fn parse_ts(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().map(|f| f as i64),
        _ => None,
    }
}

/// 把账号记录里的到期时间统一成**毫秒**（`expiresAt` / `refreshExpiresAt`，>0 才动）。
///
/// 为什么要有它：导入路径 [`parse_ts`] 不做秒→毫秒换算，备份/登录态里带出来的可能是
/// 秒值。秒值进账号库后，与毫秒当前时间比较会被判成「永远过期」，写进登录态则
/// `expiresIn` 被算成 0 —— 客户端一启动就刷新。写回/合并前统一归一。
pub fn normalize_cred_ts(rec: &mut Value) {
    for key in ["expiresAt", "refreshExpiresAt"] {
        if let Some(v) = rec.get(key).and_then(Value::as_i64) {
            if v > 0 {
                rec[key] = json!(crate::modules::jwt::normalize_ms(v));
            }
        }
    }
}

fn setdefault(map: &mut Map<String, Value>, key: &str, value: Value) {
    if !map.contains_key(key) {
        map.insert(key.to_string(), value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempAuth(PathBuf);
    impl TempAuth {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "wb-auth-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> PathBuf {
            self.0.join(AUTH_FILE_NAME)
        }
        fn marker(&self) -> PathBuf {
            self.0.join(format!("{AUTH_FILE_NAME}.logged-out"))
        }
    }
    impl Drop for TempAuth {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn auth_file_path_points_at_codebuddy_extension_dir() {
        let p = auth_file_path();
        let s = p.to_string_lossy();
        // 新版（5.13+）会命中 `~/.workbuddy/auth/`，老版才是 CodeBuddyExtension ——
        // 这里只断言「落在某个 auth 目录下的同名文件」，不锁定具体代际。
        assert!(s.contains("auth"), "路径应含 auth 目录: {s}");
        assert!(s.ends_with(AUTH_FILE_NAME), "文件名应为 {AUTH_FILE_NAME}: {s}");
    }

    #[test]
    fn write_clears_logout_marker_and_verifies_token() {
        // 明文与 5.6 加密信封两种 token 形态都要能原样写回
        for token in [
            json!("test-access-token"),
            json!({"$wbEncrypted": 1, "envelope": {"v": 1, "wrapped": "test"}}),
        ] {
            let dir = TempAuth::new();
            let path = dir.path();
            let marker = dir.marker();
            std::fs::write(&marker, "logged-out").unwrap();
            let acc = json!({"uid": "u-target", "access_token": token});

            write_account_to_auth_file_at(&acc, &path).unwrap();

            assert!(!marker.exists(), "切换成功必须清理退出标记");
            let written = read_auth_file_at(&path).unwrap();
            assert_eq!(written["auth"]["accessToken"], token, "token 必须原样写回");
            assert_eq!(written["account"]["uid"], "u-target");
            assert_eq!(written["allAccounts"].as_array().unwrap().len(), 1);
        }
    }

    #[test]
    fn write_keeps_single_account_snapshot() {
        let dir = TempAuth::new();
        let path = dir.path();
        write_account_to_auth_file_at(&json!({"uid": "u-1", "access_token": "t1"}), &path).unwrap();
        write_account_to_auth_file_at(&json!({"uid": "u-2", "access_token": "t2"}), &path).unwrap();
        write_account_to_auth_file_at(&json!({"uid": "u-1", "access_token": "t1b"}), &path).unwrap();

        let written = read_auth_file_at(&path).unwrap();
        let all = written["allAccounts"].as_array().unwrap();
        assert_eq!(all.len(), 1, "官方文件只写当前账号快照，不留历史账号: {all:?}");
        assert_eq!(all[0]["uid"], "u-1");
        assert_eq!(written["account"]["uid"], "u-1");
        assert_eq!(written["accounts"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn auth_path_resolution_prefers_relocated_when_markers_exist() {
        let root = std::env::temp_dir().join(format!(
            "wb-auth-path-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let new_dir = root.join(AUTH_DIR_NEW_REL);
        let old_dir = root.join(AUTH_DIR_REL);
        std::fs::create_dir_all(&new_dir).unwrap();
        std::fs::create_dir_all(&old_dir).unwrap();
        let new = new_dir.join(AUTH_FILE_NAME);
        let old = old_dir.join(AUTH_FILE_NAME);

        // 只有旧文件：走旧路径
        std::fs::write(&old, "{}").unwrap();
        assert_eq!(resolve_auth_file_path(&root), old);

        // 迁移标记（旧文件还在）⇒ 新路径（客户端已迁走）
        std::fs::write(new_dir.join(format!("{AUTH_FILE_NAME}.migrated")), "{}").unwrap();
        assert_eq!(resolve_auth_file_path(&root), new);
        std::fs::remove_file(new_dir.join(format!("{AUTH_FILE_NAME}.migrated"))).unwrap();

        // 只有新路径登出标记 ⇒ 新路径，不得回落旧路径
        std::fs::write(logout_marker_path(&new), "").unwrap();
        assert_eq!(resolve_auth_file_path(&root), new);
        std::fs::remove_file(logout_marker_path(&new)).unwrap();

        std::fs::write(&new, "{}").unwrap();
        assert_eq!(resolve_auth_file_path(&root), new);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn blank_access_token_is_not_imported() {
        for blank in ["", "   ", "\t\n"] {
            let imported = imported_account_from_root(json!({
                "account": {"uid": "u-1", "nickname": "小明"},
                "auth": {"accessToken": blank, "refreshToken": "RT-1"}
            }));
            assert!(imported.is_none(), "空 accessToken（{blank:?}）不得导入");
        }
        // 加密信封不受影响
        let envelope = json!({"$wbEncrypted": 1, "envelope": "enc"});
        let imported = imported_account_from_root(json!({
            "account": {"uid": "u-1"},
            "auth": {"accessToken": envelope.clone()}
        }))
        .expect("加密信封必须可导入");
        assert_eq!(imported["access_token"], envelope);
    }

    #[test]
    fn import_extracts_uid_nickname_and_expiry() {
        let acc = imported_account_from_root(json!({
            "account": {"uid": "u-1", "nickname": "小明", "email": "a@b.c"},
            "auth": {
                "accessToken": "AT-1", "refreshToken": "RT-1",
                "tokenType": "Bearer", "domain": "www.codebuddy.cn",
                "expiresAt": "1791912333558"
            }
        }))
        .expect("应导入");
        assert_eq!(acc["uid"], "u-1");
        assert_eq!(acc["nickname"], "小明");
        assert_eq!(acc["email"], "a@b.c");
        assert_eq!(acc["expiresAt"], 1791912333558i64);
        assert_eq!(acc["token_type"], "Bearer");
        assert!(acc["id"].as_str().unwrap().len() > 0);
    }

    #[test]
    fn failed_marker_cleanup_is_not_reported_as_success() {
        let dir = TempAuth::new();
        let path = dir.path();
        let marker = dir.marker();
        // 同名非空目录 → remove_file 失败，且不依赖平台权限行为
        std::fs::create_dir(&marker).unwrap();
        std::fs::write(marker.join("keep"), "x").unwrap();

        let err = write_account_to_auth_file_at(&json!({"uid": "u", "access_token": "t"}), &path)
            .unwrap_err();
        assert!(err.contains("退出标记"), "错误应说明未清理退出标记: {err}");
        assert!(marker.exists());
    }

    #[test]
    fn patch_auth_tokens_updates_only_auth_fields_and_checks_uid() {
        let dir = TempAuth::new();
        let path = dir.path();
        write_account_to_auth_file_at(
            &json!({
                "uid": "u-1", "nickname": "小明",
                "access_token": "at-old", "refresh_token": "rt-old"
            }),
            &path,
        )
        .unwrap();

        let refreshed = json!({
            "uid": "u-1",
            "access_token": "at-new", "refresh_token": "rt-new",
            "expiresAt": 1791912333558i64, "refreshExpiresAt": 1792992333558i64
        });
        patch_auth_tokens_in_auth_file_at(&refreshed, "u-1", &path).unwrap();
        let root = read_auth_file_at(&path).unwrap();
        assert_eq!(root["auth"]["accessToken"], "at-new");
        assert_eq!(root["auth"]["refreshToken"], "rt-new");
        assert_eq!(root["auth"]["expiresAt"], 1791912333558i64);
        assert_eq!(root["auth"]["refreshExpiresAt"], 1792992333558i64);
        // account / allAccounts 段必须原样保留（不整档重写）
        assert_eq!(root["account"]["uid"], "u-1");
        assert_eq!(root["account"]["nickname"], "小明");
        assert_eq!(root["allAccounts"].as_array().unwrap().len(), 1);

        // 文件账号与待同步账号不一致：拒绝写入
        let err = patch_auth_tokens_in_auth_file_at(&refreshed, "u-other", &path).unwrap_err();
        assert!(err.contains("不一致"), "应说明 uid 不一致: {err}");
        assert_eq!(read_auth_file_at(&path).unwrap()["auth"]["accessToken"], "at-new");
    }

    #[test]
    fn is_logged_in_respects_marker_and_uid() {
        // 只测纯函数分支，不碰真实登录态
        assert_eq!(current_uid_of(&json!({"account": {"uid": "u-1"}})), Some("u-1".to_string()));
        assert_eq!(current_uid_of(&json!({"uid": "u-root"})), Some("u-root".to_string()));
        assert_eq!(current_uid_of(&json!({})), None);
    }

    #[test]
    fn build_auth_obj_falls_back_to_jwt_exp_when_expires_at_missing() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;

        // 造一个 exp 为毫秒的明文 JWT（不签名，解析用不到）；exp 必须在未来，
        // 否则 expiresIn 被 `.max(0)` 归零，测不出兜底是否生效
        let head = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(br#"{"exp":1798920888000}"#);
        let token = format!("{head}.{body}.sig");

        // 账号档没有 expiresAt：用 JWT exp 兜底，expiresIn 必须为正
        let auth = build_auth_obj(&json!({"uid": "u-1", "access_token": token, "refresh_token": "rt"}));
        assert_eq!(auth["expiresAt"], 1798920888000i64);
        assert!(auth["expiresIn"].as_i64().unwrap() > 0, "expiresIn 不得再是 0");
        assert_eq!(auth["refreshExpiresAt"], 1798920888000i64);

        // 账号档有 expiresAt（毫秒）：原样优先，不被 JWT 覆盖
        let auth2 = build_auth_obj(&json!({
            "uid": "u-1", "access_token": token, "expiresAt": 1_792_000_000_000i64
        }));
        assert_eq!(auth2["expiresAt"], 1_792_000_000_000i64);

        // expiresAt=0 视同缺失：同样走 JWT 兜底
        let auth3 = build_auth_obj(&json!({"uid": "u-1", "access_token": token, "expiresAt": 0i64}));
        assert_eq!(auth3["expiresAt"], 1798920888000i64);

        // 加密信封解不出 exp：维持原 expiresIn=0 分支
        let auth4 = build_auth_obj(&json!({
            "uid": "u-1",
            "access_token": {"$wbEncrypted": 1, "envelope": "e"}
        }));
        assert_eq!(auth4["expiresIn"], 0);
        assert_eq!(auth4["refreshExpiresIn"], 0);

        // 明文但不是 JWT（解不出 exp）：同样维持 expiresIn=0
        let auth5 = build_auth_obj(&json!({"uid": "u-1", "access_token": "not-a-jwt"}));
        assert_eq!(auth5["expiresIn"], 0);

        // 账档 expiresAt 是**秒值**（导入路径 parse_ts 不归一）：写回前必须升毫秒，
        // 否则 expiresIn 被算成 0，客户端启动即刷新
        let auth6 = build_auth_obj(&json!({
            "uid": "u-1", "access_token": "not-a-jwt", "expiresAt": 1798920888i64
        }));
        assert_eq!(auth6["expiresAt"], 1798920888000i64);
        assert!(auth6["expiresIn"].as_i64().unwrap() > 0);
    }
}
