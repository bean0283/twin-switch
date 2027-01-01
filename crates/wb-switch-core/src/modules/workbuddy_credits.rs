//! WorkBuddy 积分 / 积分包查询（**国内版**）。
//!
//! 从参考实现 `credits.rs` 只提取国内版链路：
//!
//! - 主链路：`summary` / `paid-packages` / `free-packages` 三路并行查（国内版只有一个
//!   路径候选，无需 404 回落）；
//! - 回退链路：任一路 404 时退到旧的 `POST /v2/billing/meter/get-user-resource`；
//! - 鉴权：先按「惰性刷新」保证 token 新鲜，遇到 401/403 再刷新一次并重试**该路**，
//!   一次查询最多刷新一次（三路同时刷新会用旧 refresh token 互相覆盖）；
//! - 归一化：把五花八门的容量字段收敛成 `total` / `remaining` / `used` / `expireAt`，
//!   并算出「总额度、总剩余、近期到期、已过期」。
//!
//! ## 账号来源：**只用本工具账号库**
//!
//! 账号一律取自 `~/.twin-switch/workbuddy-accounts.json`（`workbuddy_vault`），刷新出来的
//! 新 token 也就只有这一个落点。
//!
//! ⚠️ 这里**不许**再去读别的工具的账号库（T42 之前曾经借读过，已整段删除）：
//! 一旦查询结果依赖外部文件，本工具就永远说不清「这个数字是我查的还是别人查的」，
//! 而且那个文件什么时候消失、内容是谁写的都不由我们决定。要别的库里的明文凭据，
//! 走 `workbuddy_vault::import_reference_accounts()` **一次性搬进来**，搬完就不再有关系。
//! 护栏 `credits_never_reference_the_other_tool_store` 会盯着这一条。
//!
//! ## 加密信封
//!
//! WorkBuddy 5.6 起，「导入本机登录态」拿到的凭据可能是 `{"$wbEncrypted":…}` 信封对象，
//! 解不出明文 → **任何接口都只会换回 401**。这类账号在入口直接短路成可读提示，
//! 不发空 `Bearer` 出去（参考实现 issue #94 的教训）。

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use crate::modules::config::{self, http_request, now_ms};
use crate::modules::workbuddy_accounts;
use crate::modules::workbuddy_auth::{self, API_ENDPOINT};
use crate::modules::workbuddy_vault;

/// 报表接口前缀（国内版与官方客户端一致）。
const CHECKIN_API_PREFIX: &str = "/v2/billing/meter";
/// 插件接口前缀 —— **续期走这条**（`{base}/v2/plugin/auth/token/refresh`）。
///
/// ⚠️⚠️ 别和上面那个混：`/v2/billing/meter` 是**账单 / 报表**前缀，
///    `/v2/plugin` 才是 **OAuth 续期**前缀。T56 第一版把两者写成了同一个常量
///    ⇒ 续期打到 `{base}/v2/billing/meter/auth/token/refresh`（服务端不认这条路径）
///    ⇒ 界面永远「刷新失败」，且因为失败文案不区分原因，看不出是路径问题。
///    参考实现 `modules/refresh.rs` 用的是 `variant.api_prefix()`
///    = `WORKBUDDY_API_PREFIX = "/v2/plugin"`（其单测把 CN 的完整 URL 钉死在
///    `https://www.codebuddy.cn/v2/plugin/auth/token/refresh`）。
const PLUGIN_API_PREFIX: &str = "/v2/plugin";
/// 旧资源接口后缀。
const USER_RESOURCE_SUFFIX: &str = "/get-user-resource";
const RESOURCE_SUMMARY_PATH: &str = "/billing/meter/get-user-resource-summary";
const RESOURCE_PAID_PACKAGES_PATH: &str = "/billing/meter/get-user-resource-paid-packages";
const RESOURCE_FREE_PACKAGES_PATH: &str = "/billing/meter/get-user-resource-free-packages";
const WORKBUDDY_WEB_ENDPOINT: &str = "https://www.workbuddy.cn";
const PRODUCT_CODE: &str = "p_tcaca";

/// 到期在 7 天内算「近期到期」。
const EXPIRING_SOON_DAYS: i64 = 7;
/// `DeductionEndTime` 比 `CycleEndTime` 晚超过该天数时，视前者为长期占位。
const EXPIRY_CYCLE_OVERRIDE_DAYS: i64 = 365;
/// 距 now 超过该天数的到期时间视为长期有效（置 `null`）。
const FAR_FUTURE_EXPIRY_DAYS: i64 = 730;

/// 查询结果缓存有效期。
const CACHE_TTL_MS: i64 = 5 * 60 * 1000;
/// 惰性刷新窗口：剩余不足该小时数就提前刷新。
const LAZY_REFRESH_HOURS: i64 = 24;

/// 付费 / 免费包查询码表（国内版公开套餐配置）。
///
/// 多带不存在的码对请求无副作用，解析器也不依赖这份清单（summary 仍可带回未列出的包）。
const PAID_PACKAGE_CODES: &[&str] = &[
    "TCACA_code_002_AkiJS3ZHF5",
    "TCACA_code_023_4xbGhMrE6q",
    "TCACA_code_026_BaESVICNoi",
    "TCACA_code_027_0FCGVA6vSa",
    "TCACA_code_009_0XmEQc2xOf",
    "TCACA_code_038_OhvqZtiPKr",
    "TCACA_code_003_FAnt7lcmRT",
    "TCACA_code_036_lupO5WgNdG",
];
const FREE_PACKAGE_CODES: &[&str] = &[
    "TCACA_code_008_cfWoLwvjU4",
    "TCACA_code_007_nzdH5h4Nl0",
    "TCACA_code_028_NtpWi0jzXs",
    "TCACA_code_029_6wCGEWquYy",
    "TCACA_code_030_BjSt89qTvr",
    "TCACA_code_001_PqouKr6QWV",
    "TCACA_code_006_DbXS0lrypC",
    "TCACA_code_035_ArVxJcGDsm",
    "TCACA_code_037_WxOD3MpI2o",
    "TCACA_code_039_KRcQj7wUat",
    "TCACA_code_040_mi9rCYg46x",
];

// ---------------------------------------------------------------------------
// 账号来源合并
// ---------------------------------------------------------------------------

/// 凭据形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenState {
    /// 明文 token，可直接调接口。
    Plain,
    /// WorkBuddy 加密信封，解不出来，任何接口都会 401。
    Envelope,
    /// 没有凭据（只导入过登录态但没采到 token）。
    Missing,
}

impl TokenState {
    fn as_str(self) -> &'static str {
        match self {
            TokenState::Plain => "plain",
            TokenState::Envelope => "envelope",
            TokenState::Missing => "missing",
        }
    }
}

/// 一个可查询积分的账号（含凭据，只在内存中流转，不进前端）。
#[derive(Debug, Clone)]
pub struct CreditAccount {
    /// 稳定键：本工具账号库的 `id`。
    pub id: String,
    pub uid: String,
    /// 展示名（解析不出来时是 `uid …尾号`）。
    pub name: String,
    pub domain: String,
    pub token_state: TokenState,
    /// 待发请求的账号对象（含 `access_token` / `refresh_token` / `uid` / `domain`）。
    pub raw: Value,
}

impl CreditAccount {
    /// 能不能发请求拿积分。
    pub fn queryable(&self) -> bool {
        self.token_state == TokenState::Plain
    }

    /// 不可查询时的可读原因。
    pub fn blocked_reason(&self) -> Option<String> {
        match self.token_state {
            TokenState::Plain => None,
            // ⚠️ 这里**只能**指向真的会发生的动作。曾经写的是「去点『导入参考工具账号』」，
            // 而那个按钮后来被删掉了（改成启动时自动导入，2026-10-09）—— 提示指着一个
            // 不存在的入口，用户就只能白白找一圈。现在两条路都是「用户不用点」或「用户点得到」。
            TokenState::Envelope => Some(
                "该账号凭据是 WorkBuddy 加密信封，本地解不出明文，无法直接调用积分接口；\
                 本工具会在每次启动时自动尝试从参考工具账号库搬入该账号的明文凭据，\
                 若那边也没有，用「扫码添加账号」重新扫码即可"
                    .to_string(),
            ),
            TokenState::Missing => Some("该账号没有采集到凭据，无法查询积分".to_string()),
        }
    }

    /// 脱敏后的展示信息（不含任何凭据字段）。
    fn public_info(&self) -> Value {
        json!({
            "id": self.id,
            "uid": self.uid,
            "name": self.name,
            "tokenState": self.token_state.as_str(),
            "queryable": self.queryable(),
            "blockedReason": self.blocked_reason(),
        })
    }
}

fn str_at(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.trim().to_string(),
        _ => String::new(),
    }
}

/// 字段是否是加密信封对象。*不*复制 `workbuddy_auth` 的实现，避免两处判定漂移——
/// 这里只判断「不是字符串」即可（信封一定是对象）。
fn is_envelope(v: &Value, key: &str) -> bool {
    matches!(v.get(key), Some(Value::Object(_)))
}

fn token_state_of(acc: &Value) -> TokenState {
    if is_envelope(acc, "access_token") {
        return TokenState::Envelope;
    }
    if str_at(acc, "access_token").is_empty() {
        TokenState::Missing
    } else {
        TokenState::Plain
    }
}

/// 账号清单：**只取本工具账号库**，按 uid 去重（同 uid 只留第一条）。
///
/// 账号库写入侧（`workbuddy_vault::upsert_into`）已经按 uid 合并，正常不会出现重复；
/// 这里再去一次重是为了防手改 JSON 留下的脏数据，判据「先到先得」——**不对同一份数据
/// 做第二次解释**（T42 之前这里还要跨两个库比「谁的凭据更优」，那套规则已随借读一起删掉）。
fn collect_accounts() -> Vec<CreditAccount> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<CreditAccount> = Vec::new();

    for a in workbuddy_vault::load_accounts() {
        let uid = str_at(&a, "uid");
        if uid.is_empty() || !seen.insert(uid.clone()) {
            continue;
        }
        out.push(CreditAccount {
            id: str_at(&a, "id"),
            name: workbuddy_vault::display_name(&a),
            uid,
            domain: str_at(&a, "domain"),
            token_state: token_state_of(&a),
            raw: a,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// 纯解析工具（与参考实现逐条对齐）
// ---------------------------------------------------------------------------

fn first_value<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| value.get(*key))
}

fn parse_number(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn first_number(value: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| parse_number(value.get(*key)))
}

/// 时间戳：秒 / 毫秒 / RFC3339 / `%Y-%m-%d %H:%M:%S` / `%Y-%m-%d`（当天 23:59:59）。
fn parse_timestamp_ms(value: Option<&Value>) -> Option<i64> {
    use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};
    let value = value?;
    if let Some(number) = parse_number(Some(value)) {
        let millis = if number.abs() < 10_000_000_000.0 {
            number * 1000.0
        } else {
            number
        };
        return Some(millis.round() as i64);
    }
    let text = value.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(parsed.timestamp_millis());
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(text, fmt) {
            if let Some(v) = Local.from_local_datetime(&parsed).single() {
                return Some(v.timestamp_millis());
            }
        }
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(23, 59, 59))
        .and_then(|date| Local.from_local_datetime(&date).single())
        .map(|date| date.timestamp_millis())
}

fn value_at_path<'a>(mut current: &'a Value, path: &[&str]) -> Option<&'a Value> {
    for key in path {
        current = current.get(*key)?;
    }
    Some(current)
}

const ACCOUNT_PATHS: &[&[&str]] = &[
    &["data", "Accounts"],
    &["data", "data", "Accounts"],
    &["data", "Response", "Data", "Accounts"],
    &["data", "data", "Response", "Data", "Accounts"],
    &["data", "accounts"],
    &["data", "data", "accounts"],
];

const PACKAGE_PATHS: &[&[&str]] = &[
    &["data", "Packages"],
    &["data", "data", "Packages"],
    &["data", "Response", "Data", "Packages"],
    &["data", "data", "Response", "Data", "Packages"],
    &["data", "packages"],
    &["data", "data", "packages"],
];

fn list_at_paths<'a>(response: &'a Value, paths: &[&[&str]]) -> Option<Vec<&'a Value>> {
    paths
        .iter()
        .find_map(|path| value_at_path(response, path).and_then(Value::as_array))
        .map(|items| items.iter().collect())
}

fn resource_accounts(response: &Value) -> Vec<&Value> {
    list_at_paths(response, ACCOUNT_PATHS).unwrap_or_default()
}

fn resource_packages(response: &Value) -> Vec<&Value> {
    list_at_paths(response, PACKAGE_PATHS).unwrap_or_default()
}

fn has_resource_accounts(response: &Value) -> bool {
    list_at_paths(response, ACCOUNT_PATHS).is_some()
}

fn has_resource_packages(response: &Value) -> bool {
    list_at_paths(response, PACKAGE_PATHS).is_some()
}

/// 到期时间：优先 `DeductionEndTime`；仅当 `CycleEndTime` 比它早超过
/// `EXPIRY_CYCLE_OVERRIDE_DAYS` 时改用周期结束时间（视前者为长期占位）；
/// 最终值距 now 超过 `FAR_FUTURE_EXPIRY_DAYS` 视为长期有效（返回 `None`）。
fn resolve_expire_at(raw: &Value, now: i64) -> Option<i64> {
    let deduction_end = parse_timestamp_ms(first_value(
        raw,
        &[
            "DeductionEndTime",
            "deductionEndTime",
            "ExpiredTime",
            "expiredTime",
        ],
    ));
    let cycle_end = parse_timestamp_ms(first_value(raw, &["CycleEndTime", "cycleEndTime"]));
    let override_ms = EXPIRY_CYCLE_OVERRIDE_DAYS * 24 * 3600 * 1000;
    let expire_at = match (deduction_end, cycle_end) {
        (Some(deduction), Some(cycle)) if deduction.saturating_sub(cycle) > override_ms => {
            Some(cycle)
        }
        (Some(deduction), _) => Some(deduction),
        (None, cycle) => cycle,
    };
    let far_future_ms = FAR_FUTURE_EXPIRY_DAYS * 24 * 3600 * 1000;
    expire_at.filter(|value| value.saturating_sub(now) <= far_future_ms)
}

const TOTAL_KEYS: [&str; 7] = [
    "CycleCapacitySizePrecise",
    "CycleCapacitySize",
    "CycleTotalCapacity",
    "CapacitySizePrecise",
    "CapacitySize",
    "SlicePeriodCapacitySizePrecise",
    "SlicePeriodCapacitySize",
];
const REMAIN_KEYS: [&str; 7] = [
    "CycleCapacityRemainPrecise",
    "CycleCapacityRemain",
    "CycleRemainCapacity",
    "CapacityRemainPrecise",
    "CapacityRemain",
    "SlicePeriodCapacityRemainPrecise",
    "SlicePeriodCapacityRemain",
];
const USED_KEYS: [&str; 7] = [
    "CycleCapacityUsedPrecise",
    "CycleCapacityUsed",
    "CycleUsedCapacity",
    "CapacityUsedPrecise",
    "CapacityUsed",
    "SlicePeriodCapacityUsedPrecise",
    "SlicePeriodCapacityUsed",
];

/// 把一条积分包记录归一化成统一字段。
fn resource_summary(raw: &Value, now: i64) -> Value {
    let slice = first_value(raw, &["SlicePeriodUsageDetails", "slicePeriodUsageDetails"])
        .and_then(Value::as_array)
        .and_then(|items| items.first());
    let raw_total = first_number(raw, &TOTAL_KEYS)
        .or_else(|| slice.and_then(|value| first_number(value, &TOTAL_KEYS)));
    let raw_remaining = first_number(raw, &REMAIN_KEYS)
        .or_else(|| slice.and_then(|value| first_number(value, &REMAIN_KEYS)));
    let raw_used = first_number(raw, &USED_KEYS)
        .or_else(|| slice.and_then(|value| first_number(value, &USED_KEYS)));
    let total = raw_total
        .or_else(|| {
            raw_remaining
                .zip(raw_used)
                .map(|(remaining, used)| remaining + used)
        })
        .or(raw_remaining)
        .or(raw_used)
        .unwrap_or(0.0)
        .max(0.0);
    let remaining = raw_remaining
        .unwrap_or_else(|| (total - raw_used.unwrap_or(0.0)).max(0.0))
        .max(0.0);
    let used = raw_used
        .unwrap_or_else(|| (total - remaining).max(0.0))
        .max(0.0);
    let expire_at = resolve_expire_at(raw, now);
    let expired = expire_at.map(|value| value <= now).unwrap_or(false);
    let expiring_soon = expire_at
        .map(|value| value > now && value - now <= EXPIRING_SOON_DAYS * 24 * 3600 * 1000)
        .unwrap_or(false);
    let status = first_value(raw, &["Status", "status"])
        .and_then(|value| parse_number(Some(value)))
        .map(|value| value as i64);

    json!({
        "packageCode": first_value(raw, &["PackageCode", "packageCode"]),
        "packageName": first_value(raw, &["PackageName", "packageName"]),
        "total": total,
        "remaining": remaining,
        "used": used,
        "status": status,
        "expireAt": expire_at,
        "expired": expired,
        "expiringSoon": expiring_soon,
    })
}

fn response_code(response: &Value) -> Option<i64> {
    fn parse_code(value: &Value) -> Option<i64> {
        value.as_i64().or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<i64>().ok())
        })
    }
    response
        .get("code")
        .and_then(parse_code)
        .or_else(|| response.get("data")?.get("code").and_then(parse_code))
}

fn response_error(response: &Value) -> String {
    let nested = response.get("data").filter(|value| value.is_object());
    let code = response_code(response).unwrap_or(-1);
    response
        .get("message")
        .or_else(|| response.get("msg"))
        .or_else(|| nested.and_then(|value| value.get("message")))
        .or_else(|| nested.and_then(|value| value.get("msg")))
        .and_then(|value| value.as_str())
        .filter(|message| !message.trim().is_empty())
        .map(|message| message.chars().take(160).collect::<String>())
        .unwrap_or_else(|| format!("积分查询失败（code={code}）"))
}

fn is_success(response: &Value) -> bool {
    if !response.is_object() {
        return false;
    }
    match response_code(response) {
        Some(0) | Some(200) => true,
        Some(_) => false,
        None => {
            response.get("data").is_some()
                && response.get("ok").and_then(Value::as_bool) != Some(false)
                && response.get("success").and_then(Value::as_bool) != Some(false)
        }
    }
}

fn is_unauthorized(response: &Value) -> bool {
    let code = response_code(response).unwrap_or(-1);
    // 网关 WAF 10085 是客户端指纹拦截，不是 token 过期；刷新无效。
    if code == 10085 {
        return false;
    }
    if code == 401 || code == 403 {
        return true;
    }
    let message = response
        .get("message")
        .or_else(|| response.get("msg"))
        .or_else(|| response.get("data").and_then(|value| value.get("message")))
        .or_else(|| response.get("data").and_then(|value| value.get("msg")))
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_lowercase();
    // 只认明确的鉴权失效文案：以前把「过期 / 登录 / token」这类词全算 401，
    // 业务报错（如「积分包已过期」）也会误触发刷新、白烧一代 refresh_token。
    [
        "unauthorized",
        "invalid token",
        "invalid_token",
        "token expired",
        "token 已过期",
        "token已过期",
        "token 过期",
        "token过期",
        "token失效",
        "token 失效",
        "token无效",
        "token 无效",
        "登录状态已失效",
        "登录已失效",
        "登录态已失效",
        "登录失效",
        "认证失败",
    ]
    .iter()
    .any(|keyword| message.contains(keyword))
}

fn is_route_missing(response: &Value) -> bool {
    response_code(response) == Some(404)
}

fn is_transport_error(response: &Value) -> bool {
    response_code(response) == Some(-1)
        && response
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|message| !message.trim().is_empty())
}

// ---------------------------------------------------------------------------
// 鉴权 / 刷新
// ---------------------------------------------------------------------------

/// 国内版只认这两个官方 origin；账号数据不能拼出任意主机。
fn api_base_for(account: &Value) -> &'static str {
    match account
        .get("domain")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("workbuddy.cn") | Some("www.workbuddy.cn") => WORKBUDDY_WEB_ENDPOINT,
        _ => API_ENDPOINT,
    }
}

fn build_auth_headers(account: &Value) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    headers.insert(
        "Authorization".to_string(),
        format!("Bearer {}", str_at(account, "access_token")),
    );
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    if let Some(uid) = workbuddy_auth::get_str(account, "uid") {
        headers.insert("X-User-Id".to_string(), uid);
    }
    if let Some(domain) = workbuddy_auth::get_str(account, "domain") {
        headers.insert("X-Domain".to_string(), domain);
    }
    // 用户中心的 axios 拦截器始终携带该头，桌面端复用同一组 billing 接口时保持一致。
    headers.insert("X-Client-Platform".to_string(), "web".to_string());
    headers.insert(
        "Accept".to_string(),
        "application/json, text/plain, */*".to_string(),
    );
    // CN 设备令牌：与官方客户端一致。缺失时上游会「先放行一次、随后吊销整条会话」
    // （401/12153 refresh token revoked）；取不到就不附带（不伪造）。
    crate::modules::workbuddy_device_token::attach_header(&mut headers);
    headers
}

/// 资源接口请求头：在鉴权头基础上补 `Origin` / `Referer`（跟随本次请求 host）。
fn resource_auth_headers(account: &Value, base: &str) -> HashMap<String, String> {
    let mut headers = build_auth_headers(account);
    headers.insert("Origin".to_string(), base.to_string());
    headers.insert("Referer".to_string(), format!("{base}/profile/plans-usage"));
    headers
}

/// 刷新接口 URL（国内版）。
///
/// ⚠️⚠️ 前缀是 `/v2/plugin`（OAuth 续期），**不是** `/v2/billing/meter`（账单/报表）。
///    两者一字之差，打错时服务端不会说「路径错了」，只会回一个业务错误码 ⇒
///    表现成「刷新永远失败」。见 [`PLUGIN_API_PREFIX`] 的注释。
fn refresh_url(_account: &Value) -> String {
    // WorkBuddy 5.13.2 客户端续期走 www.workbuddy.cn（参考 issue #345）；
    // 旧 codebuddy.cn 域名在部分账号上会被端侧会话风控拒绝。
    format!("{}{PLUGIN_API_PREFIX}/auth/token/refresh", WORKBUDDY_WEB_ENDPOINT)
}

/// 刷新请求头。
///
/// `X-Auth-Refresh-Source: plugin` 必须保留：官方客户端刷新时发送该头，
/// 缺失时网关会把这次刷新判定成另一个 client 来源并返回 invalid_grant。
fn refresh_headers(account: &Value, refresh_token: &str) -> HashMap<String, String> {
    let mut headers = build_auth_headers(account);
    headers.insert("X-Refresh-Token".to_string(), refresh_token.to_string());
    headers.insert("X-Auth-Refresh-Source".to_string(), "plugin".to_string());
    headers.insert(
        "User-Agent".to_string(),
        crate::modules::workbuddy_device_token::effective_ua(),
    );
    headers
}

/// 刷新一次 token。
///
/// 返回 `(刷新后的账号, 失败原因)`：`None` = 成功；`Some(原因)` = 失败（账号原样返回）。
///
/// ⚠️ 失败原因必须带上**服务端的 code / message 与响应字段名**。以前这里只回一个 `bool`，
///    于是两种完全不同的失败（服务端拒绝 vs 响应缺字段）共用同一句
///    「服务端没有返回新的 accessToken」—— 既分不清是凭据失效还是我们打错了接口，
///    也看不出响应到底长什么样（T57 的续期排查就是被这类「万能文案」拖慢的）。
async fn refresh_account_token(mut account: Value) -> (Value, Option<String>) {
    let rt = str_at(&account, "refresh_token");
    if rt.is_empty() {
        return (account, Some("账号档里没有 refresh_token。".to_string()));
    }
    let url = refresh_url(&account);
    let resp = http_request(&url, "POST", Some(json!({})), Some(&refresh_headers(&account, &rt))).await;
    if is_transport_error(&resp) {
        return (
            account,
            Some(format!("请求没能与服务端完成交互（{url}）：{resp}")),
        );
    }
    let code = resp.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
    if code != 0 && code != 200 {
        let msg = resp
            .get("message")
            .or_else(|| resp.get("msg"))
            .and_then(|v| v.as_str())
            .unwrap_or("（响应里没有 message / msg 字段）");
        // ⚠️ 鉴权失败必须**说成鉴权失败**。同类项目实测（workbuddy-shift 0.7.4）：上游吊销
        // 凭据时回 401 + 一张通用错误网页，卡片上却写「可能是代理或网关拦截」，用户去查网络，
        // 而真正原因是这枚凭据已经被作废。这里把「不是网络问题」直接写进文案。
        //
        // WorkBuddy 吊销 refresh token 的业务码是 **12153**（`refresh token revoked`），
        // HTTP 状态码仍是 200/401 都可能出现 —— 不能只认 code==401/403。
        //
        // ⚠️ 但**裸 401/403**（body 是边缘网关 HTML / 空体、没有任何吊销措辞）不是吊销：
        // dsh-xdpool 口径 —— 同账号其它请求仍可能 200（边缘执行不一致），凭一条边缘 401
        // 把号判死、写 6 小时吊销退避，会把健康号白关半天。只做短防抖。
        match classify_refresh_rejection(code, &msg) {
            RefreshRejection::BareHttpAuth => {
                return (
                    account,
                    Some(format!(
                        "疑似边缘网关裸 {code}（响应体未带任何吊销措辞，同账号其它请求可能仍正常）：\
                         不判凭据死亡，短暂防抖后可重试。上游原文：{}",
                        msg.chars().take(160).collect::<String>()
                    )),
                );
            }
            RefreshRejection::Revoked => {
                let label = if code == 401 || code == 403 {
                    format!("HTTP {code}")
                } else {
                    format!("code={code}")
                };
                return (
                    account,
                    Some(format!(
                        "登录已失效（{label}），refresh token 已被服务端作废/吊销。请先退出其他持有该账号的客户端/工具（多端争用一次性 refresh token 或模型请求缺少设备令牌都会触发整族吊销），再重新登录一次 —— 不是网络或代理问题。上游原文：{}",
                        msg.chars().take(160).collect::<String>()
                    )),
                );
            }
            RefreshRejection::Business => {
                return (
                    account,
                    Some(format!("服务端拒绝（POST {url} → code={code}）：{msg}")),
                );
            }
        }
    }
    let data = resp.get("data").cloned().unwrap_or_else(|| json!({}));
    let Some(new_at) = data
        .get("accessToken")
        .and_then(|v| v.as_str())
        .or_else(|| data.get("access_token").and_then(|v| v.as_str()))
        .map(str::to_string)
    else {
        // 走到这儿 = 服务端说成功、但没有新 token。把**响应字段名**列出来，
        // 否则下次只能靠猜（是字段改名了，还是 `data` 整个为空）。
        let fields = |v: &Value| {
            v.as_object()
                .map(|m| m.keys().cloned().collect::<Vec<_>>().join(", "))
                .unwrap_or_else(|| "-".to_string())
        };
        return (
            account,
            Some(format!(
                "服务端回了成功码（code={code}）但响应里没有新的 accessToken。\
                 请求已发出、结果不确定（服务端可能已轮换令牌，重复提交会判令牌复用）。\
                 响应外层字段：[{}]；data 字段：[{}]。",
                fields(&resp),
                fields(&data)
            )),
        );
    };
    account["access_token"] = json!(new_at);
    let rotated_rt = data
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .or_else(|| data.get("refresh_token").and_then(|v| v.as_str()))
        .filter(|s| !s.trim().is_empty());
    match rotated_rt {
        Some(new_rt) => account["refresh_token"] = json!(new_rt),
        // 成功码却没回新 refresh_token：若是静默轮换，旧枚已被消费、下一轮刷新会被判复用。
        // 不改变行为（部分实现本就不轮换），但留一条诊断便于排查。
        None => crate::modules::diag_log::info(
            "workbuddy-credits",
            format!(
                "刷新响应未返回新的 refreshToken，沿用旧值 uid={}",
                str_at(&account, "uid")
            ),
        ),
    }
    // 官方只返回相对 expiresIn（秒），换算成绝对时间戳。
    let new_exp = workbuddy_auth::norm_ts(data.get("expiresAt").or_else(|| data.get("expires_at")))
        .or_else(|| {
            data.get("expiresIn")
                .and_then(|v| v.as_i64())
                .map(|e| now_ms() + e * 1000)
        });
    if let Some(v) = new_exp {
        account["expiresAt"] = json!(v);
    }
    let mut new_rt_exp =
        workbuddy_auth::norm_ts(data.get("refreshExpiresAt").or_else(|| data.get("refresh_expires_at")));
    if new_rt_exp.is_none() {
        new_rt_exp = workbuddy_auth::norm_ts(
            account
                .get("auth_raw")
                .and_then(|a| a.get("refreshExpiresAt")),
        );
    }
    if let Some(v) = new_rt_exp {
        account["refreshExpiresAt"] = json!(v);
    }
    account["refreshedAt"] = json!(now_ms());
    (account, None)
}

/// 惰性刷新的纯判定：`expiresAt` 缺失或剩余 < `LAZY_REFRESH_HOURS` 视为陈旧。
fn lazy_stale(exp: Option<i64>) -> bool {
    match exp {
        Some(e) => now_ms() >= e || e - now_ms() < LAZY_REFRESH_HOURS * 3600 * 1000,
        None => true,
    }
}

/// 惰性刷新（锁内版）：陈旧时经 [`refresh_account_locked`] 刷新（重读 + 刷新 + 落盘一体）。
///
/// ⚠️⚠️ 为什么不许拿快照直接刷（2026-12-21 排查确认的两个会话失效根因）：
/// ① 以前这里刷新成功后**不落盘** —— 轮换出的新 refresh_token 只活在本轮内存里，
///    账号库残留的是**已消费的旧令牌**，下次任何刷新都会被判成「令牌复用」而吊销整族；
/// ② 以前这里绕过同账号串行锁，与手动续期 / 401 重试并发时用同一枚旧令牌互刷。
/// 现在一律走锁内入口（重读 + 刷新 + 落盘一体）。
///
/// 刷新失败、账号档无法落盘（无 id / 已被删 / 写回失败）一律沿用快照旧令牌，
/// **不**退回快照直刷 —— 那样轮换出的新令牌无处落盘，等于主动烧掉一代轮换。
async fn ensure_fresh_token_locked(account: &CreditAccount) -> Value {
    let snapshot = account.raw.clone();
    if account.id.is_empty()
        || !lazy_stale(snapshot.get("expiresAt").and_then(|v| v.as_i64()))
        || str_at(&snapshot, "refresh_token").is_empty()
    {
        return snapshot;
    }
    let seen_at = str_at(&snapshot, "access_token");
    match refresh_account_locked_seen(&account.id, Some(&seen_at)).await {
        Ok((refreshed, None)) => refreshed,
        // 刷新被跳过 / 失败（客户端运行中 / 服务端拒绝 / 网络）：沿用快照继续查；
        // 若锁内已有别的路径刷新出另一枚 access_token，直接用那一枚（不再重刷）。
        Ok((latest, Some(_))) => {
            if !seen_at.is_empty() && str_at(&latest, "access_token") != seen_at {
                latest
            } else {
                snapshot
            }
        }
        // 账号档写不回去（已被删 / 写回失败）：同样沿用快照，避免拿旧令牌重试。
        Err(e) => {
            crate::modules::diag_log::error(
                "workbuddy-credits",
                format!("惰性刷新未能落盘（{}），本轮沿用账号库旧令牌：{e}", account.id),
            );
            snapshot
        }
    }
}

/// 自愈采用的登录态文件凭据落盘（只动凭据字段）。
///
/// 走 vault 的**条件写**：exp 比较与落盘在账号库写锁内一次完成 ——
/// 否则「比较通过」与「写回」之间并发路径可能刚好写入更新的一代，
/// 这里再落盘就把新代覆盖回旧代，下一轮刷新就是「令牌复用」。
fn persist_if_owned(account: &CreditAccount, refreshed: &Value) {
    if account.id.is_empty() {
        return;
    }
    let _ = workbuddy_vault::update_tokens_if(&account.id, refreshed, |current| {
        access_exp_ms(refreshed) > access_exp_ms(current)
    });
}

// 归一函数收编在 `workbuddy_auth::normalize_cred_ts`（switch 侧备份合并同用一份）。

// ---------------------------------------------------------------------------
// 账号 token：看 / 复制 / 续期
// ---------------------------------------------------------------------------
//
// 与 Trae 侧 `trae_remote::{account_token_info, refresh_account_token}` 是同一套语义，
// 差别只在鉴权方式：
//   - Trae：设备签名握手 `/trae/api/v3/oauth/ExchangeToken`；
//   - WorkBuddy：`POST {base}/v2/billing/meter/auth/token/refresh`，带
//     `X-Refresh-Token` + **`X-Auth-Refresh-Source: plugin`**（缺这个头网关会
//     判成另一个 client 来源并回 invalid_grant，见参考实现 refresh.rs）。
//
// ⚠️ 两个产品的「还剩多少天 / 要不要刷」判定都走 `config::days_left_ms`
//    与 `refresh_skip_days`，不许各写一份。

/// 续期门槛：access token 剩余 **> 该天数**时默认不刷新（不消耗 refreshToken 轮换代次）。
pub const TOKEN_REFRESH_THRESHOLD_DAYS: i64 = 7;

/// 续期门槛的**纯判定**（与网络无关，便于单测）。
///
/// 入参 `exp_ms` = access token 到期时间（**毫秒**）。返回 `Some(剩余天数)` = 跳过刷新；
/// `None` = 该刷新（已过期 / 剩余不足门槛 / `force`）。
///
/// ⚠️ 「跳过」不等于失败：调用方必须表达成 `Ok(refreshed = false)`，界面据此弹
///    「要不要强制刷新」确认窗。
pub fn refresh_skip_days(exp_ms: i64, force: bool) -> Option<i64> {
    if force || exp_ms <= now_ms() + TOKEN_REFRESH_THRESHOLD_DAYS * 86_400_000 {
        return None;
    }
    Some(config::days_left_ms(exp_ms))
}

/// 按账号 id 读**本工具账号库**里的原始账号档；不存在返回 `None`。
fn raw_account(id: &str) -> Option<Value> {
    workbuddy_vault::load_accounts()
        .into_iter()
        .find(|a| workbuddy_vault::account_id(a) == id)
}

/// access token 的到期时间（**毫秒**）：优先用账号库存的 `expiresAt`，
/// 缺了才回头解 JWT 的 `exp`。解不出返回 `0`。
fn access_exp_ms(acc: &Value) -> i64 {
    if let Some(ms) = acc.get("expiresAt").and_then(|v| v.as_i64()) {
        if ms > 0 {
            return crate::modules::jwt::normalize_ms(ms);
        }
    }
    crate::modules::jwt::exp_ms(&str_at(acc, "access_token"))
}

/// 刷新额度到期（`refreshExpiresAt`，毫秒）；没有返回 `0`。
fn refresh_exp_ms(acc: &Value) -> i64 {
    acc.get("refreshExpiresAt")
        .and_then(|v| v.as_i64())
        .map(crate::modules::jwt::normalize_ms)
        .filter(|v| *v > 0)
        .unwrap_or(0)
}

/// 界面「账号 token」弹窗要的数据：jwt 本体 + 有效期 + 能不能续期。**只读、不联网。**
pub fn account_token_info(account_id: &str) -> Result<Value, String> {
    let acc = raw_account(account_id).ok_or_else(|| {
        format!("账号库里没有 id 为 {account_id} 的账号（可能已被删除，刷新列表看看）。")
    })?;
    let state = token_state_of(&acc);
    let token = str_at(&acc, "access_token");
    let exp = access_exp_ms(&acc);
    let rt_exp = refresh_exp_ms(&acc);
    let has_rt = !str_at(&acc, "refresh_token").is_empty();
    Ok(json!({
        "ok": true,
        "id": account_id,
        "uid": str_at(&acc, "uid"),
        "name": workbuddy_accounts::label_for(&str_at(&acc, "uid")),
        "token": token,
        // ★ 导出 refresh token：账号卡片头像弹窗里可以复制到别处续期。
        //   只在**明文**时给：加密信封（`{"$wbEncrypted":…}`）本地解不开，导出去也用不了，
        //   给出去反而让人以为「拿到了一枚能用的 token」。
        "refreshToken": if has_rt && state == TokenState::Plain {
            json!(str_at(&acc, "refresh_token"))
        } else {
            Value::Null
        },
        "tokenExp": if exp > 0 { json!(exp) } else { Value::Null },
        "refreshExpiredAt": if rt_exp > 0 { json!(rt_exp) } else { Value::Null },
        // 「来源」在这里是**凭据形态**，不是文件——WorkBuddy 的账号档就在我们自己的库里。
        "source": state.as_str(),
        "blockedReason": match state {
            TokenState::Plain => Value::Null,
            TokenState::Envelope => json!(
                "该账号凭据是 WorkBuddy 加密信封（{\"$wbEncrypted\":…}），本地解不出明文，\
                 任何接口都会返回 401。用「扫码添加账号」重新扫码即可拿到明文凭据。"
            ),
            TokenState::Missing => json!("该账号没有采集到凭据（access_token 为空）。"),
        },
        // 能刷新的前提：有 refresh_token **且** access_token 是明文（信封没法当鉴权头）。
        "canRefresh": has_rt && state == TokenState::Plain,
        "thresholdDays": TOKEN_REFRESH_THRESHOLD_DAYS,
        "remainingDays": config::days_left_ms(exp),
    }))
}

/// 刷新账号 token（界面上的「刷新 token 有效期」）。
///
/// 门槛与 Trae 侧一致：剩余 > [`TOKEN_REFRESH_THRESHOLD_DAYS`] 天时**默认不刷新**
/// —— 但不是报错，而是 `{ ok: true, refreshed: false, reason: "fresh" }`，
/// 界面据此弹窗让用户自己决定要不要**强制刷新**（`force = true`）。
///
/// ⚠️ 「跳过」与「失败」必须长得不一样：跳过 = `Ok` + `refreshed:false`；
///    真失败（网络 / 服务端拒绝 / 落盘失败）一律 `Err`，界面照实原文显示。
// ---------------------------------------------------------------------------
// 同账号刷新串行（一次性轮换令牌的唯一护栏）
// ---------------------------------------------------------------------------

/// 刷新一个账号的令牌：**同账号串行 + 锁内重读账号库**。
///
/// ⚠️⚠️ 为什么必须这么写（2026-12-04 对照同类项目后补的护栏）：
/// WorkBuddy 的 `refresh_token` 是**一次性轮换**的 —— 用一次就作废，同时下发新的一枚。
/// 我们至少有三条路径会刷同一个账号：手动续期、积分查询遇 401、批量续期。
/// 它们各自拿着**调用方早先读出的快照**去刷；两条路径用同一枚旧令牌先后打过去，
/// 第二条会被上游判成「已作废的令牌又被使用」，上游于是把**整个令牌族**吊销，
/// 连第一条刚拿到的新令牌一起作废 ⇒ 用户看到「好几个账号同一秒全变成需重新登录」。
/// （同类项目 NextAgentX 2026-12-01 就是这么一次废掉 6 个账号的。）
///
/// 所以两条规矩：① 同账号同一时刻只允许一个刷新；② 进锁后**重读账号库**，
/// 用磁盘上最新的那枚令牌去刷 —— 等待者做的是合法轮换，而不是复用旧令牌。
// ---------------------------------------------------------------------------
// 刷新前回捕本机客户端更新代次 / 吊销退避 / 反向回写条件
// ---------------------------------------------------------------------------

/// 业务拒绝（12153 / 401 / 403）后，同一枚作废 refresh token 的退避时长：6 小时。
///
/// 参照同类项目（NextAgentX #317 / #326）现场：被吊销账号被自动链路反复拿同一枚旧 rt
/// 打上游（单账号 59~64 条 revoked 事件），除了制造无谓请求，还会不断强化上游的
/// 令牌复用判定。退避期内不再发刷新请求；令牌换掉（重新登录 / 回捕新代）后自然放行。
const REVOCATION_BACKOFF_MS: i64 = 6 * 3600 * 1000;

/// 裸 HTTP 401/403（无吊销措辞）的短防抖：10 分钟。
const BARE_HTTP_HOLD_MS: i64 = 10 * 60 * 1000;

/// 传输失败的退避时长：5 分钟。
///
/// 请求可能已到服务端并完成轮换、只是响应丢了（超时 / 断连）。此时账号库还留着旧 RT，
/// 立刻拿它重试就会被判「令牌复用」；短退避让后续自动查询不马上去撞，等用户手动重试前
/// 也有一道提示。
const TRANSPORT_BACKOFF_MS: i64 = 5 * 60 * 1000;

/// 「确定没发出去」的传输失败（纯建连失败：DNS / 连接被拒 / 代理死）防抖：60 秒。
///
/// 请求根本没离开本机 ⇒ refresh token 绝不可能被服务端消费，无需 5 分钟防重放；
/// 只留 60 秒防抖，避免自动流程对死网络连续撞门（对齐 xdpool 刷新三分类的 NotSent 档）。
const TRANSPORT_NOTSENT_HOLD_MS: i64 = 60 * 1000;

/// 刷新端点拒绝的归类（纯函数；对齐 xdpool 刷新三分类的 business 细分）。
enum RefreshRejection {
    /// 明确吊销措辞（12153 / revoked / invalid_grant / refresh token failed）。
    Revoked,
    /// HTTP 401/403 但 body **没有任何吊销措辞**（边缘网关 HTML / 空体）——
    /// 不判凭据死亡，只做短防抖。
    BareHttpAuth,
    /// 其它业务拒绝。
    Business,
}

fn classify_refresh_rejection(code: i64, msg: &str) -> RefreshRejection {
    let lower = msg.to_ascii_lowercase();
    let explicit_revoked = code == 12153
        || lower.contains("revoked")
        || lower.contains("invalid_grant")
        || lower.contains("refresh token failed");
    if explicit_revoked {
        RefreshRejection::Revoked
    } else if code == 401 || code == 403 {
        RefreshRejection::BareHttpAuth
    } else {
        RefreshRejection::Business
    }
}

/// 传输失败细分（纯函数）：超时/断连/残缺 = **结果不确定**（请求可能已到服务端并轮换，
/// ⇒ 全额 RT 防重放退避）；纯建连失败（DNS / 连接被拒 / 代理死）= 没发出去 ⇒ RT 安全。
///
/// 信封 `{"code":-1,"message":<reqwest 错误原文>}` 保留了错误文本，按文本嗅探。
fn transport_outcome_uncertain(err_text: &str) -> bool {
    let m = err_text.to_ascii_lowercase();
    ["timed out", "timeout", "connection closed", "connection reset", "broken pipe",
     "incomplete", "unexpected eof", "end of file"]
        .iter()
        .any(|k| m.contains(k))
}

/// 退避台账文件名（`store_dir()` 下）。只存令牌指纹与截止时刻，不存令牌原文。
const BACKOFF_STORE_FILE: &str = "workbuddy-refresh-backoff.json";

fn backoff_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn token_fingerprint(token: &str) -> String {
    if token.trim().is_empty() {
        return String::new();
    }
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    let out = h.finalize();
    out.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

fn backoff_store_path() -> PathBuf {
    config::store_dir().join(BACKOFF_STORE_FILE)
}

fn backoff_key(account: &Value) -> String {
    let uid = str_at(account, "uid");
    if !uid.is_empty() {
        format!("uid:{uid}")
    } else {
        format!("id:{}", str_at(account, "id"))
    }
}

fn load_backoff_entries() -> BTreeMap<String, Value> {
    let Ok(text) = std::fs::read_to_string(backoff_store_path()) else {
        return BTreeMap::new();
    };
    let Ok(root) = serde_json::from_str::<Value>(&text) else {
        return BTreeMap::new();
    };
    root.get("entries")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

fn save_backoff_entries(entries: &BTreeMap<String, Value>) {
    let root = json!({ "entries": entries });
    if let Ok(text) = serde_json::to_string_pretty(&root) {
        let path = backoff_store_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = config::atomic_write(&path, &text);
    }
}

/// 若账号仍处于刷新退避窗口且当前持有的正是那枚 RT，返回 `(截止时刻, 原因)`。
///
/// 原因：`revoked`（服务端判吊销）/ `transport`（请求结果未知）/ `persist_lost`
/// （已轮换但新令牌没写回账号库）—— 三者都不能再拿同一枚 RT 去刷。
fn refresh_backoff_hit(account: &Value, rt: &str, now: i64) -> Option<(i64, String)> {
    let _guard = backoff_lock().lock().ok()?;
    let entries = load_backoff_entries();
    let entry = entries.get(&backoff_key(account))?;
    let until = entry.get("coolingUntilMs").and_then(Value::as_i64)?;
    if now >= until {
        return None;
    }
    let fp = entry.get("rtFp").and_then(Value::as_str).unwrap_or("");
    if fp.is_empty() || token_fingerprint(rt) != fp {
        return None;
    }
    let kind = entry
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("revoked")
        .to_string();
    Some((until, kind))
}

fn mark_refresh_backoff(account: &Value, rt: &str, now: i64, kind: &str, hold_ms: i64) {
    let fp = token_fingerprint(rt);
    if fp.is_empty() {
        return;
    }
    let Ok(_guard) = backoff_lock().lock() else {
        return;
    };
    let mut entries = load_backoff_entries();
    entries.insert(
        backoff_key(account),
        json!({
            "revokedAt": now,
            "coolingUntilMs": now.saturating_add(hold_ms),
            "rtFp": fp,
            "kind": kind,
        }),
    );
    save_backoff_entries(&entries);
}

fn refresh_backoff_message(until: i64, kind: &str) -> String {
    let what = match kind {
        "transport" => {
            "上次刷新请求可能已到服务端但响应丢失，为避免拿旧令牌重试被判复用，暂停刷新"
        }
        "transport_not_sent" => {
            "上次刷新没发出去（建连失败，refresh token 未被消费），短暂防抖暂停刷新"
        }
        "bare_http" => "上次刷新被边缘网关裸 401 拒绝（未判吊销），短暂防抖暂停刷新",
        "persist_lost" => "上次刷新已成功但新凭据未能写回账号库，旧令牌不能再用，暂停刷新",
        _ => "凭据已被服务端吊销，暂停刷新",
    };
    format!(
        "{what}至 {} 后再试（同一枚 refresh token 不再重复请求；重新登录后可立即恢复）",
        fmt_backoff_time(until)
    )
}

fn clear_revocation_backoff(account: &Value) {
    let Ok(_guard) = backoff_lock().lock() else {
        return;
    };
    let mut entries = load_backoff_entries();
    if entries.remove(&backoff_key(account)).is_some() {
        save_backoff_entries(&entries);
    }
}

fn is_revoked_refresh_failure(why: &str) -> bool {
    let lower = why.to_lowercase();
    why.contains("登录已失效")
        || why.contains("12153")
        || lower.contains("invalid_grant")
        || lower.contains("revoked")
}

/// 传输层失败（请求没能完成交互）：服务端可能已轮换，需要短退避。
fn is_transport_refresh_failure(why: &str) -> bool {
    why.contains("请求没能与服务端完成交互")
        // 成功码却缺 token：请求已发出、结果不确定（服务端可能已轮换）⇒ 同走防重放退避。
        || why.contains("结果不确定")
}

/// 裸 HTTP 401/403（无吊销措辞）：不判吊销、不写吊销退避，只短防抖。
fn is_bare_http_auth_refresh_failure(why: &str) -> bool {
    why.contains("边缘网关裸 4")
}

/// 刷新前回捕本机 WorkBuddy 登录态里**同 uid 且更新一代**的凭据。
///
/// 为什么：refresh token 是一次性轮换的。客户端（或 CodeBuddy IDE / 扩展）先刷新后，
/// 账号库还停在旧代；此时直接拿旧代去刷会被判「令牌复用」并吊销整个令牌族（12153）。
/// 回捕到更新代次时直接采用并跳过本次网络刷新（对齐 NextAgentX refresh.rs 的
/// `reconcile_latest_client_credentials_for`）。
///
/// 只认明文 token，且到期时间必须严格晚于账号库当前代次（留 1 秒容差防亚秒抖动）；
/// 不满足一律返回 `None`，保持原逻辑，绝不把旧代误当新代。
fn adopt_newer_client_credentials(account: &Value) -> Option<Value> {
    let local = crate::modules::workbuddy_auth::import_from_auth_file()?;
    let uid = str_at(account, "uid");
    if uid.is_empty() || str_at(&local, "uid") != uid {
        return None;
    }
    let local_token = str_at(&local, "access_token");
    if local_token.is_empty() {
        return None; // 加密信封 / 空 token：无法作为明文请求头，不采用
    }
    let acc_exp = access_exp_ms(account);
    let local_exp = access_exp_ms(&local);
    if local_exp <= acc_exp.saturating_add(1000) {
        return None;
    }
    let local_rt = str_at(&local, "refresh_token");
    if str_at(account, "access_token") == local_token
        && str_at(account, "refresh_token") == local_rt
    {
        return None;
    }
    let mut updated = account.clone();
    updated["access_token"] = json!(local_token);
    if !local_rt.is_empty() {
        updated["refresh_token"] = json!(local_rt);
    }
    updated["expiresAt"] = json!(local_exp);
    if let Some(rexp) = local.get("refreshExpiresAt").and_then(Value::as_i64) {
        if rexp > 0 {
            updated["refreshExpiresAt"] = json!(rexp);
        }
    }
    updated["refreshedAt"] = json!(now_ms());
    if let Some(obj) = updated.as_object_mut() {
        obj.remove("authError");
        obj.remove("authErrorAt");
    }
    Some(updated)
}

fn fmt_backoff_time(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| d.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ms.to_string())
}

/// 客户端是否正在运行且当前登录的就是这个账号（两边共用同一枚一次性 refresh_token）。
///
/// 信封凭据无法被 adopt，所以客户端运行中工具侧刷新后两条链必然撕裂：上游只保留
/// 最近两代，再刷就会让客户端手里的旧代被推出窗口 → 判复用 → 整族吊销。
pub(crate) fn client_holds_account(account: &Value) -> bool {
    client_holds_uid(
        &str_at(account, "uid"),
        crate::modules::workbuddy_switch::is_running(),
        crate::modules::workbuddy_auth::current_uid().as_deref(),
    )
}

/// 纯判定：客户端是否在跑且登录的正是该 uid（uid 缺失时保守按「是」处理）。
fn client_holds_uid(uid: &str, client_running: bool, current_uid: Option<&str>) -> bool {
    if !client_running {
        return false;
    }
    if uid.is_empty() {
        return true;
    }
    current_uid == Some(uid)
}

pub async fn refresh_account_locked(account_id: &str) -> Result<(Value, Option<String>), String> {
    refresh_account_locked_seen(account_id, None).await
}

/// 锁内刷新：`seen_access` 是调用方读到的那枚 access_token。
///
/// 锁内重读账号库若已经换成另一枚（并发路径刚刷过），直接返回新凭据、**不再消耗下一代**；
/// 客户端正在运行并登录着该账号时拒绝网络刷新（避免与客户端争用一次性 RT）；
/// 同一枚 RT 在退避期内（吊销 / 传输未知 / 落盘丢失）不再重复请求。
async fn refresh_account_locked_seen(
    account_id: &str,
    seen_access: Option<&str>,
) -> Result<(Value, Option<String>), String> {
    // 门闩按「客户端 + 账号」分开，Trae / Qoder 用的是同一套（见 `modules::token_gate`）。
    let gate = crate::modules::token_gate::gate(&format!("workbuddy::{account_id}"));
    let _held = gate.lock().await;
    let latest = workbuddy_vault::find_account(account_id)
        .ok_or_else(|| format!("账号 {account_id} 不在账号库里（可能已被删除）"))?;

    // ⓪ 已由其他路径刷过（锁内重读的 access_token 变了）：直接采用，别再刷一代。
    if let Some(seen) = seen_access.filter(|s| !s.is_empty()) {
        let cur = str_at(&latest, "access_token");
        if !cur.is_empty() && cur != seen {
            return Ok((latest, None));
        }
    }

    // ⓪.5 先回捕本机客户端里可能更新的一代；有就直接采用并跳过网络刷新。
    if let Some(adopted) = adopt_newer_client_credentials(&latest) {
        workbuddy_vault::update_tokens(account_id, &adopted)
            .map_err(|e| format!("已回捕客户端新凭据，但写回账号库失败：{e}"))?;
        clear_revocation_backoff(&adopted);
        let mut adopted = adopted;
        adopted["authFileSync"] = json!({ "synced": true, "adoptedFromClient": true });
        crate::modules::diag_log::info(
            "workbuddy-credits",
            format!("已从本机登录态回捕更新代次，跳过网络刷新 uid={}", str_at(&adopted, "uid")),
        );
        return Ok((adopted, None));
    }

    // ⓪.6 客户端运行中且登录着该账号：绝不发起网络刷新（见 `client_holds_account`）。
    if client_holds_account(&latest) {
        // 区分两种情况：客户端登录态与账号库已是同一代（没有可同步的新凭据），
        // 还是文件里仍是更旧的一代（不能写回，只能等客户端下次续期）。
        let same_generation = crate::modules::workbuddy_auth::import_from_auth_file()
            .map(|local| {
                str_at(&local, "uid") == str_at(&latest, "uid")
                    && str_at(&local, "access_token") == str_at(&latest, "access_token")
                    && str_at(&local, "refresh_token") == str_at(&latest, "refresh_token")
            })
            .unwrap_or(false);
        crate::modules::diag_log::info(
            "workbuddy-credits",
            format!(
                "WorkBuddy 客户端运行中（当前账号 uid={}），跳过网络刷新 id={account_id} sameGeneration={same_generation}",
                str_at(&latest, "uid")
            ),
        );
        let why = if same_generation {
            "WorkBuddy 客户端正在运行并登录着这个账号，已读取本机登录态：与账号库是同一代 \
             token，暂无可同步的新凭据。客户端下次自动续期后（或重新登录后）再点「刷新 token \
             有效期」即可从登录态同步，无需退出客户端"
                .to_string()
        } else {
            "WorkBuddy 客户端正在运行并登录着这个账号，已跳过自动续期（双方争用一次性 \
             refresh_token 会被上游判复用而吊销会话）。请退出客户端后再刷新，\
             或用「切换账号」重写登录态后再试"
                .to_string()
        };
        return Ok((latest, Some(why)));
    }

    // ① 同一枚已作废 / 结果未知的 rt 在退避窗口内不再发请求。
    let rt_before = str_at(&latest, "refresh_token");
    if let Some((until, kind)) = refresh_backoff_hit(&latest, &rt_before, now_ms()) {
        return Ok((latest, Some(refresh_backoff_message(until, &kind))));
    }

    let (mut refreshed, why) = refresh_account_token(latest.clone()).await;
    if why.is_none() {
        // 锁内写回：否则后到的调用可能拿旧值把刚刷好的令牌覆盖回去。
        let mut persist_err = None;
        for attempt in 0..3 {
            match workbuddy_vault::update_tokens(account_id, &refreshed) {
                Ok(()) => {
                    persist_err = None;
                    break;
                }
                Err(e) => {
                    persist_err = Some(e);
                    if attempt < 2 {
                        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                    }
                }
            }
        }
        if let Some(e) = persist_err {
            // 刷新已成功 ⇒ 旧 RT 已被服务端消费、新 RT 只在内存里。绝不能让旧 RT 留给下一轮
            // （会触发令牌复用整族吊销）：用退避把旧 RT 锁死，并让用户重新登录。
            mark_refresh_backoff(
                &latest,
                &rt_before,
                now_ms(),
                "persist_lost",
                REVOCATION_BACKOFF_MS,
            );
            return Ok((
                refreshed,
                Some(format!(
                    "刷新成功但写回账号库失败（{e}）：旧令牌已被消费且新令牌无法保存，\
                     已暂停该账号刷新，请重新登录该账号"
                )),
            ));
        }
        clear_revocation_backoff(&refreshed);
        sync_current_login_file(&mut refreshed);
    } else if why
        .as_deref()
        .map(is_revoked_refresh_failure)
        .unwrap_or(false)
    {
        mark_refresh_backoff(&latest, &rt_before, now_ms(), "revoked", REVOCATION_BACKOFF_MS);
    } else if why
        .as_deref()
        .map(is_bare_http_auth_refresh_failure)
        .unwrap_or(false)
    {
        // 裸 401/403（HTML/空体、无吊销措辞）：不判吊销，只短防抖（xdpool 口径）。
        mark_refresh_backoff(&latest, &rt_before, now_ms(), "bare_http", BARE_HTTP_HOLD_MS);
    } else if why
        .as_deref()
        .map(is_transport_refresh_failure)
        .unwrap_or(false)
    {
        // 细分：超时/断连/残缺 = 结果不确定（5 分钟 RT 防重放）；
        // 纯建连失败 = RT 未被消费（60 秒防抖即可）。
        let uncertain = why
            .as_deref()
            .map(transport_outcome_uncertain)
            .unwrap_or(true);
        let (kind, hold) = if uncertain {
            ("transport", TRANSPORT_BACKOFF_MS)
        } else {
            ("transport_not_sent", TRANSPORT_NOTSENT_HOLD_MS)
        };
        mark_refresh_backoff(&latest, &rt_before, now_ms(), kind, hold);
    }
    Ok((refreshed, why))
}

// ---------------------------------------------------------------------------
// 切号前的凭据健康门禁
// ---------------------------------------------------------------------------

/// 切号前验证目标账号的 refresh_token 是否真的可用（在锁内真刷一次，落盘一体）。
///
/// 背景（2026-12-24 排查「武-5362 切过去弹回登录页」）：refresh_token 是一次性轮换的，
/// 账号库里残留的若是**已被消费的旧代**，客户端启动时自刷会被上游判「令牌复用」而
/// **吊销整个令族**（12153）—— 之后切号照写不误，客户端一启动就把身份注销、弹回
/// 登录页，用户只看到「切换成功 → 回到登录页」，完全无从排查。
///
/// 为什么必须**真刷**而不是只读探活（2026-12-24 实测）：
/// - access_token 是无状态 JWT，整族被吊销后 billing 接口照样放行（当天积分快照
///   就是拿死账号的 AT 查成功的）—— 探 AT 判不出「客户端一启动就弹登录页」；
/// - 客户端恢复会话时的自刷才是登录页的直接开关，自刷成功与否只取决于 RT；
/// - 而刷新走 [`refresh_account_locked`]（门闩 + 落盘一体）：RT 活着 ⇒ 新代已落盘，
///   切号写进登录态的就是最新一代，客户端启动自刷必成功；RT 死着 ⇒ 12153 就是
///   吊销的实锤，拦下来比让用户撞一次登录页强。每次切号刷一次 = 客户端启动本来
///   就要刷的那一次，只是把落盘点提前到了写登录态之前。
///
/// 放行条件（宁放行不误拦）：目标账号就是当前登录账号（客户端正拿着这批凭据在跑）、
/// AT/RT 缺失或为加密信封（探不了，交给切号原流程）、传输失败、客户端占用、
/// transport 退避、账号库异常 —— 都不拦。
pub async fn switch_credential_gate(account_id: &str) -> Result<(), String> {
    let base = workbuddy_vault::find_account(account_id)
        .ok_or_else(|| format!("账号不存在：{account_id}"))?;
    let uid = str_at(&base, "uid");

    // 目标账号就是当前登录账号：客户端正拿着这批凭据在跑，自刷只会误伤，直接放行。
    if !uid.is_empty()
        && crate::modules::workbuddy_auth::current_uid().as_deref() == Some(uid.as_str())
    {
        return Ok(());
    }
    if str_at(&base, "access_token").is_empty() || str_at(&base, "refresh_token").is_empty() {
        // 没有凭据 / RT 是加密信封（`str_at` 读不出明文）：探不了，交给切号原流程。
        return Ok(());
    }

    // 备份里若有**严格更新一代**的凭据，本次切换会写备份代（见 `switch_to` 步骤 0.5），
    // 账号库这枚旧 RT 判不了备份代的死活 —— 门禁让路，别拿账号库的旧代误拦。
    if !uid.is_empty() {
        if let Some(backup) = crate::modules::workbuddy_auth::latest_backup_for_uid(&uid) {
            if super::workbuddy_switch::token_exp_ms(&backup)
                > super::workbuddy_switch::token_exp_ms(&base) + 1000
            {
                return Ok(());
            }
        }
    }

    // 同一枚 RT 已在吊销 / 落盘丢失退避期内：不必再打一次服务端，直接拦。
    let rt = str_at(&base, "refresh_token");
    if let Some((until, kind)) = refresh_backoff_hit(&base, &rt, now_ms()) {
        if kind != "transport" {
            return Err(dead_credential_message(&base, &refresh_backoff_message(until, &kind)));
        }
        return Ok(());
    }

    // 锁内真刷（成功 ⇒ 新凭据已落盘，`switch_to` 重读账号库即得最新代）。
    match refresh_account_locked(account_id).await {
        Ok((_, None)) => Ok(()),
        Ok((_, Some(why))) if is_revoked_refresh_failure(&why) => {
            crate::modules::diag_log::warn(
                "workbuddy-switch-gate",
                format!("切号被拦：uid={uid} 刷新被判吊销：{why}"),
            );
            Err(dead_credential_message(&base, &why))
        }
        // 客户端占用 / 传输失败 / 退避中 / 账号库异常：不拦，交给切号原流程。
        Ok((_, Some(_))) => Ok(()),
        Err(_) => Ok(()),
    }
}

/// 拦截时的用户文案：说清「为什么切不了、该怎么恢复、其他账号不受影响」。
fn dead_credential_message(acc: &Value, reason: &str) -> String {
    let name = {
        let display = str_at(acc, "display_name");
        let nick = str_at(acc, "nickname");
        if !display.is_empty() {
            display
        } else if !nick.is_empty() {
            nick
        } else {
            let uid = str_at(acc, "uid");
            if uid.is_empty() {
                str_at(acc, "id")
            } else {
                uid.chars().take(8).collect()
            }
        }
    };
    format!(
        "账号「{name}」的登录凭据已被服务端吊销（{reason}），切上去客户端会立刻弹回登录页，\
         本次已取消切换：未写登录态、未结束客户端，其他账号不受影响。\
         请先在 WorkBuddy 客户端里重新登录这个账号，再用「扫码添加账号 / 导入当前登录态」更新本工具里的凭据，之后即可正常切换。"
    )
}


/// 刷新成功后，若该账号正是本机客户端的当前登录账号，把新凭据同步进登录态文件。
///
/// ⚠️ 为什么必须同步：客户端与账号库持有的是**同一枚**一次性 refresh_token ——
/// 新令牌只写账号库时，登录态文件里残留的是已消费的旧令牌，客户端随后
/// （重启 / 重读文件后）自刷会被上游判成「令牌复用」而吊销整族。
/// 同步走 `patch_auth_tokens_in_auth_file`（只换 token 字段，不整档重写），
/// 失败不阻断刷新，落诊断日志。结果记进 `refreshed["authFileSync"]` ——
/// `update_tokens` 只拷贝已知键，这个标记不会进账号库，仅供续期报告展示。
fn sync_current_login_file(refreshed: &mut Value) {
    let uid = str_at(refreshed, "uid");
    if uid.is_empty() || workbuddy_auth::current_uid().as_deref() != Some(uid.as_str()) {
        return;
    }
    // 退出标记还在 = 客户端已登出，别往登录态里写凭据。
    if !workbuddy_auth::is_logged_in() {
        return;
    }
    // ⚠️ 客户端运行中绝不回写：客户端内存里持有旧代，文件会被它内存态覆盖，且下次它拿旧代
    // 刷新 401 会主动 logout 吊销整个令牌族（NextAgentX #313 / #323 现场链路）。
    // 只在客户端未运行时把新代写回去，避免它下次冷启动拿旧代刷新。
    if crate::modules::workbuddy_switch::is_running() {
        refreshed["authFileSync"] = json!({ "synced": false, "skipped": "client_running" });
        crate::modules::diag_log::info(
            "workbuddy-credits",
            "WorkBuddy 客户端运行中，跳过登录态文件回写",
        );
        return;
    }
    // 文件已是同一代（或客户端自己已轮换出更新一代）时都不覆盖。
    if let Some(local) = workbuddy_auth::import_from_auth_file() {
        if str_at(&local, "uid") == uid {
            let same_tokens = str_at(&local, "refresh_token")
                == str_at(refreshed, "refresh_token")
                && str_at(&local, "access_token") == str_at(refreshed, "access_token");
            if same_tokens {
                refreshed["authFileSync"] = json!({ "synced": true, "alreadyCurrent": true });
                return;
            }
            if access_exp_ms(&local) > access_exp_ms(refreshed).saturating_add(1000) {
                refreshed["authFileSync"] = json!({ "synced": false, "skipped": "client_newer" });
                return;
            }
        }
    }
    refreshed["authFileSync"] = match workbuddy_auth::patch_auth_tokens_in_auth_file(refreshed, &uid)
    {
        Ok(()) => json!({ "synced": true }),
        Err(e) => {
            crate::modules::diag_log::error(
                "workbuddy-credits",
                format!("令牌已刷新并写回账号库，但同步登录态文件失败：{e}"),
            );
            json!({ "synced": false, "error": e })
        }
    };
}

/// 刷新/同步成功时给前端的统一返回形状（网络刷新与「读客户端登录态同步」共用）。
fn refresh_ok_payload(refreshed: &Value, force: bool, exp_before: i64) -> Value {
    let new_exp = access_exp_ms(refreshed);
    let new_rt_exp = refresh_exp_ms(refreshed);
    let val = |ms: i64| if ms > 0 { json!(ms) } else { Value::Null };
    let adopted_from_client = refreshed
        .get("authFileSync")
        .and_then(|s| s.get("adoptedFromClient"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let synced_file = refreshed
        .get("authFileSync")
        .and_then(|s| s.get("synced"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    json!({
        "ok": true,
        "refreshed": true,
        "force": force,
        "source": if adopted_from_client { "client_auth_file" } else { "refresh_endpoint" },
        "token": str_at(refreshed, "access_token"),
        "tokenExp": val(new_exp),
        "tokenExpBefore": val(exp_before),
        "refreshExpiredAt": val(new_rt_exp),
        "remainingDays": config::days_left_ms(new_exp),
        "updatedFiles": if synced_file {
            json!(["workbuddy-accounts.json", "workbuddy-desktop.info"])
        } else {
            json!(["workbuddy-accounts.json"])
        },
        "message": if adopted_from_client {
            "已从本机客户端登录态同步最新 token 到本工具账号库。"
        } else if synced_file {
            "已刷新，新 token 已写回本工具账号库与登录态文件。"
        } else {
            "已刷新，新 token 已写回本工具账号库。"
        },
    })
}

pub async fn refresh_account_token_info(account_id: &str, force: bool) -> Result<Value, String> {
    let mut acc = raw_account(account_id).ok_or_else(|| {
        format!("账号库里没有 id 为 {account_id} 的账号（可能已被删除，刷新列表看看）。")
    })?;
    // 历史账号档里可能还存着加密信封：先尝试用本机 WorkBuddy 客户端解成明文并写回。
    if token_state_of(&acc) == TokenState::Envelope {
        if let Some(at) = crate::modules::workbuddy_at_rest::plaintext_field(&acc, "access_token") {
            let rt = crate::modules::workbuddy_at_rest::plaintext_field(&acc, "refresh_token");
            let mut unlocked = acc.clone();
            unlocked["access_token"] = json!(at);
            if let Some(rt) = rt {
                unlocked["refresh_token"] = json!(rt);
            }
            workbuddy_vault::update_tokens(account_id, &unlocked)
                .map_err(|e| format!("已解出账号库里的加密凭据，但写回失败：{e}"))?;
            acc = unlocked;
        }
    }
    if token_state_of(&acc) != TokenState::Plain {
        return Err(match token_state_of(&acc) {
            TokenState::Envelope => "该账号凭据是 WorkBuddy 加密信封，本机解不出明文（未找到客户端或客户端已升级加密实现），无法续期；\
                 用「扫码添加账号」重新扫码即可"
                .to_string(),
            _ => "该账号没有采集到 access_token，无法续期".to_string(),
        });
    }
    if str_at(&acc, "refresh_token").is_empty() {
        return Err("该账号没有 refresh_token，无法续期；重新登录一次即可拿到。".to_string());
    }

    let exp = access_exp_ms(&acc);
    // 优先读本机客户端登录态：客户端自己续期出的更新一代直接同步——不走网络、
    // 不消耗一次性 refresh_token，也不受 7 天阈值限制（客户端可能刚续期到更晚）。
    if let Some(adopted) = adopt_newer_client_credentials(&acc) {
        workbuddy_vault::update_tokens(account_id, &adopted)
            .map_err(|e| format!("已读取本机登录态的新 token，但写回账号库失败：{e}"))?;
        clear_revocation_backoff(&adopted);
        let mut refreshed = adopted;
        refreshed["authFileSync"] = json!({ "synced": true, "adoptedFromClient": true });
        crate::modules::diag_log::info(
            "workbuddy-credits",
            format!("手动刷新：已从本机登录态同步更新一代 token id={account_id}"),
        );
        return Ok(refresh_ok_payload(&refreshed, force, exp));
    }
    if let Some(left) = refresh_skip_days(exp, force) {
        return Ok(json!({
            "ok": true,
            "refreshed": false,
            "reason": "fresh",
            "remainingDays": left,
            "thresholdDays": TOKEN_REFRESH_THRESHOLD_DAYS,
            "token": str_at(&acc, "access_token"),
            "tokenExp": if exp > 0 { json!(exp) } else { Value::Null },
            "message": format!("token 还剩 {left} 天（> {TOKEN_REFRESH_THRESHOLD_DAYS} 天），本次不刷新。"),
        }));
    }

    // ⚠️ 走串行入口：并发路径拿同一枚旧令牌会触发上游「整族吊销」。
    // 写回也在锁内完成（见 `refresh_account_locked_seen`），这里不再重复写。
    let seen_at = str_at(&acc, "access_token");
    let (refreshed, why) =
        refresh_account_locked_seen(account_id, Some(&seen_at)).await?;
    if let Some(why) = why {
        // 客户端运行中且两边已是同一代：不是失败，是「没有新凭据可同步」。
        if why.contains("同一代 token") {
            return Ok(json!({
                "ok": true,
                "refreshed": false,
                "reason": "client_same_generation",
                "source": "client_auth_file",
                "token": str_at(&refreshed, "access_token"),
                "tokenExp": if exp > 0 { json!(exp) } else { Value::Null },
                "remainingDays": config::days_left_ms(exp),
                "message": "已读取本机客户端登录态：与账号库是同一代 token，无需刷新；客户端下次自动续期后再点即可同步。",
            }));
        }
        return Err(format!("刷新失败：{why}"));
    }

    Ok(refresh_ok_payload(&refreshed, force, exp))
}

// ---------------------------------------------------------------------------
// 请求编排
// ---------------------------------------------------------------------------

/// 供「官方用量」模块复用：按账号选主机（web 端点 vs billing 主机）。
pub(crate) fn api_base_for_reuse(account: &Value) -> &'static str {
    api_base_for(account)
}

/// 供「官方用量」模块复用：带账号凭据的 POST（内部会处理 token 与 UA/头）。
pub(crate) async fn post_with_account_reuse(account: &Value, url: &str, body: Value) -> Value {
    post_with_account(account, url, body).await
}

async fn post_with_account(account: &Value, url: &str, body: Value) -> Value {
    let base = api_base_for(account);
    let headers = resource_auth_headers(account, base);
    let mut response = http_request(url, "POST", Some(body.clone()), Some(&headers)).await;
    if std::env::var("WB_CREDITS_DEBUG").is_ok() {
        eprintln!(
            "[credits] POST {url} -> {}",
            &serde_json::to_string(&response)
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect::<String>()
        );
    }
    // 网关在短时间内收到多个请求时会偶发直接断开连接（实测「error sending request」，
    // 隔一会儿重发就正常）。退避重试两次，别让一次抖动变成界面上的「查询失败」。
    for attempt in 1..=2 {
        if !is_transport_error(&response) {
            return response;
        }
        tokio::time::sleep(std::time::Duration::from_millis(400 * attempt)).await;
        response = http_request(url, "POST", Some(body.clone()), Some(&headers)).await;
    }
    response
}

fn paid_packages_body() -> Value {
    json!({
        "PageNumber": 1,
        "PageSize": 200,
        "Status": [0, 3],
        "PackageCodes": PAID_PACKAGE_CODES,
        "NeedRenewInfo": true,
    })
}

fn free_packages_body() -> Value {
    use chrono::Local;
    let now = Local::now();
    let start = now.date_naive().and_hms_opt(0, 0, 0).unwrap_or(now.naive_local());
    let end = now
        .date_naive()
        .and_hms_opt(23, 59, 59)
        .unwrap_or(now.naive_local());
    json!({
        "PageNumber": 1,
        "PageSize": 200,
        "Status": [0, 3],
        "SlicePeriodStartTime": start.format("%Y-%m-%d %H:%M:%S").to_string(),
        "SlicePeriodEndTime": end.format("%Y-%m-%d %H:%M:%S").to_string(),
        "PackageCodes": FREE_PACKAGE_CODES,
    })
}

async fn fetch_summary(account: &Value) -> Value {
    let url = format!("{}{RESOURCE_SUMMARY_PATH}", api_base_for(account));
    post_with_account(account, &url, json!({})).await
}

async fn fetch_paid(account: &Value) -> Value {
    let url = format!("{}{RESOURCE_PAID_PACKAGES_PATH}", api_base_for(account));
    post_with_account(account, &url, paid_packages_body()).await
}

async fn fetch_free(account: &Value) -> Value {
    let url = format!("{}{RESOURCE_FREE_PACKAGES_PATH}", api_base_for(account));
    post_with_account(account, &url, free_packages_body()).await
}

/// 旧接口回退（`/v2/billing/meter/get-user-resource`）。
async fn fetch_legacy(account: &Value) -> Value {
    use chrono::Local;
    let now = Local::now();
    let body = json!({
        "PageNumber": 1,
        "PageSize": 100,
        "ProductCode": PRODUCT_CODE,
        "Status": [0, 3],
        "PackageEndTimeRangeBegin": now.format("%Y-%m-%d %H:%M:%S").to_string(),
        "PackageEndTimeRangeEnd": (now + chrono::Duration::days(365 * 101))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
    });
    let url = format!("{}{CHECKIN_API_PREFIX}{USER_RESOURCE_SUFFIX}", api_base_for(account));
    post_with_account(account, &url, body).await
}

/// 三路响应 → 归一化资源列表；全不可用返回 `None`。
fn normalized_new_resources(
    summary: &Value,
    paid: &Value,
    free: &Value,
    now: i64,
) -> Option<Vec<Value>> {
    let summary_ok = is_success(summary) && has_resource_packages(summary);
    let paid_ok = is_success(paid) && has_resource_accounts(paid);
    let free_ok = is_success(free) && has_resource_accounts(free);
    if !(summary_ok || paid_ok || free_ok) {
        return None;
    }
    let summary_resources: Vec<Value> = if summary_ok {
        resource_packages(summary)
            .into_iter()
            .map(|r| resource_summary(r, now))
            .collect()
    } else {
        Vec::new()
    };
    let mut detail_resources = Vec::new();
    if paid_ok {
        detail_resources.extend(
            resource_accounts(paid)
                .into_iter()
                .map(|r| resource_summary(r, now)),
        );
    }
    if free_ok {
        detail_resources.extend(
            resource_accounts(free)
                .into_iter()
                .map(|r| resource_summary(r, now)),
        );
    }
    Some(merge_resources(summary_resources, detail_resources))
}

/// 明细优先：`summary` 里已出现在明细中的包不再重复计入。
fn merge_resources(summary_resources: Vec<Value>, detail_resources: Vec<Value>) -> Vec<Value> {
    let detail_codes: HashSet<String> = detail_resources
        .iter()
        .filter_map(|resource| {
            first_value(resource, &["packageCode", "PackageCode"])
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    let mut resources = detail_resources;
    resources.extend(summary_resources.into_iter().filter(|resource| {
        first_value(resource, &["packageCode", "PackageCode"])
            .and_then(Value::as_str)
            .map(|code| !detail_codes.contains(code))
            .unwrap_or(true)
    }));
    resources
}

/// 资源列表 → 最终结果（含各账号汇总统计）。
fn credit_result(resources: Vec<Value>, now: i64) -> Value {
    let total_remaining: f64 = resources
        .iter()
        .filter_map(|r| r.get("remaining").and_then(Value::as_f64))
        .sum();
    let total_capacity: f64 = resources
        .iter()
        .filter_map(|r| r.get("total").and_then(Value::as_f64))
        .sum();
    let soonest_expire_at = resources
        .iter()
        .filter(|r| r.get("remaining").and_then(Value::as_f64).unwrap_or(0.0) > 0.0)
        .filter_map(|r| r.get("expireAt").and_then(Value::as_i64))
        .min();
    let expiring_soon: Vec<Value> = resources
        .iter()
        .filter(|r| {
            r.get("expiringSoon").and_then(Value::as_bool) == Some(true)
                && r.get("remaining").and_then(Value::as_f64).unwrap_or(0.0) > 0.0
        })
        .cloned()
        .collect();
    let expiring_soon_remaining: f64 = expiring_soon
        .iter()
        .filter_map(|r| r.get("remaining").and_then(Value::as_f64))
        .sum();
    let expired_remaining: f64 = resources
        .iter()
        .filter(|r| r.get("expired").and_then(Value::as_bool) == Some(true))
        .filter_map(|r| r.get("remaining").and_then(Value::as_f64))
        .sum();
    let expired = resources
        .iter()
        .any(|r| r.get("expired").and_then(Value::as_bool) == Some(true));

    // 有效积分包：还有剩余、按到期时间升序（长期有效排最后）。
    // 参考实现的卡片统计用的就是这份列表 —— 已用完的包不该计入「N 个积分包」。
    let mut active: Vec<(usize, Value)> = resources
        .iter()
        .enumerate()
        .filter(|(_, r)| r.get("remaining").and_then(Value::as_f64).unwrap_or(0.0) > 0.0)
        .map(|(i, r)| (i, r.clone()))
        .collect();
    active.sort_by(|(li, l), (ri, r)| {
        let le = l.get("expireAt").and_then(Value::as_i64).unwrap_or(i64::MAX);
        let re = r.get("expireAt").and_then(Value::as_i64).unwrap_or(i64::MAX);
        le.cmp(&re).then(li.cmp(ri))
    });
    let active_resources: Vec<Value> = active.into_iter().map(|(_, r)| r).collect();

    json!({
        "totalCapacity": round2(total_capacity),
        "totalRemaining": round2(total_remaining),
        "expiringSoonRemaining": round2(expiring_soon_remaining),
        "expiredRemaining": round2(expired_remaining),
        "soonestExpireAt": soonest_expire_at,
        "expiringSoon": expiring_soon,
        "expired": expired,
        "packageCount": resources.len(),
        "activePackageCount": active_resources.len(),
        "resources": resources,
        "activeResources": active_resources,
        "updatedAt": now,
    })
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// 查询单个账号的积分。
/// 记一笔积分快照（每日收支趋势图的数据源）。
///
/// 只在 `query_account` **成功**后调：`totalRemaining` 是刚查到的真实值；
/// 模块内部 10 分钟节流，查失败 / 未知路径压根不会走到这里。
fn snapshot_point(account: &CreditAccount, out: &Value) {
    let Some(credits) = out.get("totalRemaining").and_then(Value::as_f64) else {
        return;
    };
    let uid = if account.uid.trim().is_empty() {
        &account.id
    } else {
        &account.uid
    };
    crate::modules::credit_snapshots::record(
        "workbuddy",
        uid,
        &account.name,
        credits,
        now_ms(),
    );
}

async fn query_account(account: &CreditAccount) -> Value {
    let now = now_ms();
    if let Some(reason) = account.blocked_reason() {
        return json!({
            "ok": false,
            "account": account.public_info(),
            "error": reason,
        });
    }

    // 惰性刷新（返回的账号可能换了新 token）：锁内刷新 + 锁内落盘，失败沿用快照。
    let mut working = ensure_fresh_token_locked(account).await;

    let (summary, paid, free) = tokio::join!(
        fetch_summary(&working),
        fetch_paid(&working),
        fetch_free(&working),
    );

    let mut refresh_attempted = false;
    let mut refresh_note: Option<String> = None;
    let mut refresh_skipped_by_client = false;
    let mut self_healed = false;
    let mut summary = summary;
    let mut paid = paid;
    let mut free = free;

    if is_unauthorized(&summary) || is_unauthorized(&paid) || is_unauthorized(&free) {
        if !str_at(&working, "refresh_token").is_empty() {
            // ⚠️ 同账号串行 + 锁内重读：积分查询与手动续期可能同时触发刷新，
            // 拿同一枚旧令牌并发去刷会被上游判成「令牌复用」并吊销整族。
            // 失败时**不再**退回快照直刷：刷新成功但写回失败时旧 RT 已被消费，
            // 再刷一次必判复用。
            let working_id = workbuddy_vault::account_id(&working);
            let (refreshed, why) = if working_id.is_empty() {
                (
                    working.clone(),
                    Some("账号档没有 id，无法在账号库里定位刷新（不会拿快照直刷）".to_string()),
                )
            } else {
                let seen_at = str_at(&working, "access_token");
                match refresh_account_locked_seen(&working_id, Some(&seen_at)).await {
                    Ok(v) => v,
                    Err(e) => {
                        crate::modules::diag_log::error(
                            "wb_credits",
                            format!("401 后刷新入口失败（不退回快照直刷）id={working_id}：{e}"),
                        );
                        (working.clone(), Some(e))
                    }
                }
            };
            if why.is_none() {
                working = refreshed;
                refresh_attempted = true;
                // 只重试失败的那几路，避免三路各自刷新互相覆盖 token。
                if is_unauthorized(&summary) {
                    summary = fetch_summary(&working).await;
                }
                if is_unauthorized(&paid) {
                    paid = fetch_paid(&working).await;
                }
                if is_unauthorized(&free) {
                    free = fetch_free(&working).await;
                }
            } else {
                let why_text = why.unwrap_or_default();
                refresh_skipped_by_client = why_text.contains("客户端正在运行");
                refresh_note = Some(why_text);
                // ★ 自愈：刷新失败 / 被跳过时，如果**本机客户端当前登录的就是这个 uid**，
                // 且文件里的凭据确实更新一代，直接采用它 —— 「在别处重新登录过」唯一能
                // 自动救回来的路径（refresh 报 `invalid_grant: issued before the user
                // session` 就是这种情况）。旧代不采用，否则会把已消费 RT 写回账号库。
                if let Some(mut fresh) = crate::modules::workbuddy_auth::import_from_auth_file() {
                    let want = working.get("uid").and_then(Value::as_str).map(str::to_string);
                    let got = fresh.get("uid").and_then(Value::as_str).map(str::to_string);
                    let newer =
                        access_exp_ms(&fresh) > access_exp_ms(&working).saturating_add(1000);
                    if want.is_some()
                        && want == got
                        && !str_at(&fresh, "access_token").is_empty()
                        && newer
                    {
                        crate::modules::workbuddy_auth::normalize_cred_ts(&mut fresh);
                        working = fresh;
                        refresh_attempted = true;
                        self_healed = true;
                        if is_unauthorized(&summary) {
                            summary = fetch_summary(&working).await;
                        }
                        if is_unauthorized(&paid) {
                            paid = fetch_paid(&working).await;
                        }
                        if is_unauthorized(&free) {
                            free = fetch_free(&working).await;
                        }
                    }
                }
            }
        }
    }

    // 刷新成功的凭据已在锁内落盘；这里只为「自愈采用登录态文件凭据」补写一次
    // （persist_if_owned 内部还会校验确实比账号库新才写）。
    if self_healed {
        persist_if_owned(account, &working);
    }

    if let Some(resources) = normalized_new_resources(&summary, &paid, &free, now) {
        let mut out = credit_result(resources, now);
        out["ok"] = json!(true);
        out["account"] = account.public_info();
        out["source"] = json!("summary");
        out["refreshed"] = json!(refresh_attempted);
        // 查得到积分 ⇒ 这枚凭据是好的，清掉以前记的失效标记。
        crate::modules::workbuddy_vault::mark_auth_error(&account.id, None);
        snapshot_point(account, &out);
        return out;
    }

    // 三路全废 → 旧的单接口回退。必须复用已经刷新过的账号，
    // 否则会用旧 refresh token 再刷一次并把刚落盘的新 token 覆盖成失效状态。
    let legacy = fetch_legacy(&working).await;
    if is_success(&legacy) && has_resource_accounts(&legacy) {
        let resources: Vec<Value> = resource_accounts(&legacy)
            .into_iter()
            .map(|r| resource_summary(r, now))
            .collect();
        let mut out = credit_result(resources, now);
        out["ok"] = json!(true);
        out["account"] = account.public_info();
        out["source"] = json!("legacy");
        out["refreshed"] = json!(refresh_attempted);
        crate::modules::workbuddy_vault::mark_auth_error(&account.id, None);
        snapshot_point(account, &out);
        return out;
    }

    // 404 说明两代接口都不认识这个账号档位；其余情况报原始错误更利于排查。
    // 刷新/自愈都试过仍然 401 ⇒ 会话在别处被重登作废（invalid_grant），自动救不回来。
    let still_unauthorized =
        is_unauthorized(&summary) || is_unauthorized(&paid) || is_unauthorized(&free);
    // ⚠️ 没有 refresh_token 的账号（手动粘贴的）不许说「refresh token 被作废」——
    //    它压根没有 refresh token，那句话只会把人引到「去点导入本机登录态」的死路上。
    let no_refresh = str_at(&working, "refresh_token").is_empty();
    let error = if still_unauthorized {
        let base = if no_refresh {
            "这枚 access_token 已被服务端判为失效（401）。该账号是手动添加的、没有 refresh_token，\
             本工具无法自动续期 ⇒ 请重新复制一枚 access_token 填进来；\
             想让它长期有效，添加时请一并粘贴 refresh_token（本工具会在快到期时自动续期）"
                .to_string()
        } else {
            "该账号的登录会话已被服务端吊销（refresh token 被作废）\
             ⇒ 请先确认该账号没有同时登录在官方客户端 / 其他电脑 / 其他工具（多端争用一次性 \
             refresh token 或上游风控都会触发吊销），再用「扫码添加账号」重新授权（或等本工具启动时自动导入本机登录态）"
                .to_string()
        };
        match &refresh_note {
            Some(note) if refresh_skipped_by_client => note.clone(),
            Some(note) => format!("{base}（本次续期：{note}）"),
            None => base,
        }
    } else if is_route_missing(&legacy) || is_route_missing(&summary) {
        "积分接口不可用（404）：该域名下没有当前的计费接口，可能账号档位不符".to_string()
    } else {
        response_error(&legacy)
    };
    // 401 落盘：账号池/账号页据此显示「不可用」，别让用户切到一个必然失败的号。
    // 客户端运行中跳过刷新导致的 401 不落盘（凭据本身未必失效，只是本轮没续期）。
    if still_unauthorized && !refresh_skipped_by_client {
        crate::modules::workbuddy_vault::mark_auth_error(
            &account.id,
            Some(if no_refresh {
                "手填的 access_token 已失效（401，且没有 refresh_token 可续期）"
            } else {
                "登录态已被服务端作废（401：可能被上游风控吊销或账号在别处重新登录过）"
            }),
        );
    }
    // 诊断日志：WorkBuddy 的「刷新失败 / 401」就终结在这里。
    // 记下 uid + 401 与否 + 是否试过续期，够判断是「凭据失效」还是「接口/网络问题」。
    crate::modules::diag_log::error(
        "wb_credits",
        format!(
            "刷新失败 uid={} id={} 401={} 试过续期={} 有refresh={} | {}",
            account.uid, account.id, still_unauthorized, refresh_attempted, !no_refresh, error
        ),
    );
    json!({
        "ok": false,
        "account": account.public_info(),
        "error": error,
    })
}

// ---------------------------------------------------------------------------
// 缓存与对外入口
// ---------------------------------------------------------------------------

/// 内存缓存 TTL：5 分钟内不重复联网（常量在文件头部 `CACHE_TTL_MS`）。
///
/// 磁盘缓存文件名（落在 `config::cache_dir()`）。
///
/// 意义：**跨进程重启**。上一次运行查到的积分随进程退出就没了，
/// 首屏只能等联网；落盘之后下次启动可以先渲染上次的数字，再后台刷新。
const CACHE_NAME: &str = "credits.json";
const CACHE_VERSION: u64 = 1;

#[derive(Clone)]
struct Cache {
    at: i64,
    items: Vec<Value>,
    errors: Vec<Value>,
}

static CACHE: OnceLock<Mutex<Option<Cache>>> = OnceLock::new();

fn cache() -> &'static Mutex<Option<Cache>> {
    CACHE.get_or_init(|| Mutex::new(None))
}

/// 读磁盘缓存（只读文件）。
fn disk_cache() -> Option<Cache> {
    let doc = config::read_cache_json(CACHE_NAME)?;
    if doc.get("version").and_then(Value::as_u64) != Some(CACHE_VERSION) {
        return None;
    }
    let at = doc.get("at").and_then(Value::as_i64)?;
    Some(Cache {
        at,
        items: doc.get("items").and_then(Value::as_array).cloned().unwrap_or_default(),
        errors: doc.get("errors").and_then(Value::as_array).cloned().unwrap_or_default(),
    })
}

/// 写磁盘缓存（失败只打印，绝不影响查询结果返回）。
fn persist_disk(c: &Cache) {
    config::write_cache_json(
        CACHE_NAME,
        &json!({ "version": CACHE_VERSION, "at": c.at, "items": c.items, "errors": c.errors }),
    );
}

/// 作废积分缓存（内存 + 磁盘）。
///
/// ⚠️ 判据只有一个：**账号库变了**。缓存存的是「当时那批账号的查询结果」，不同源就会出现
/// T41 那种自相矛盾 —— 自动搬完明文，卡片还挂着 5 分钟前的「加密信封、查询失败」。
///
/// 调用点集中在一处：`workbuddy_vault::save_accounts`（账号库的唯一写出口），
/// 所以导入/删除/改名/自动搬家都会自动跟上，不需要各调用点自己记。
pub fn clear_cache() {
    *cache().lock().unwrap() = None;
    config::clear_cache_json(CACHE_NAME);
}

/// 取当前缓存：内存优先，内存空则回落到磁盘并顺手灌进内存。
fn current_cache() -> Option<Cache> {
    {
        let guard = cache().lock().unwrap();
        if let Some(c) = guard.as_ref() {
            return Some(c.clone());
        }
    }
    let disk = disk_cache()?;
    let mut guard = cache().lock().unwrap();
    if guard.is_none() {
        *guard = Some(disk.clone());
    }
    Some(disk)
}

/// 汇总结果：`{ok, accounts, updatedAt, cached, summary}`。
fn pack(items: Vec<Value>, errors: Vec<Value>, at: i64, cached: bool) -> Value {
    let ok_items: Vec<&Value> = items.iter().filter(|i| i["ok"] == json!(true)).collect();
    let total_remaining: f64 = ok_items
        .iter()
        .filter_map(|i| i.get("totalRemaining").and_then(Value::as_f64))
        .sum();
    let total_capacity: f64 = ok_items
        .iter()
        .filter_map(|i| i.get("totalCapacity").and_then(Value::as_f64))
        .sum();
    json!({
        "ok": true,
        "accounts": items,
        "errors": errors,
        "updatedAt": at,
        "cached": cached,
        "summary": {
            "queried": items.len() + errors.len(),
            "succeeded": ok_items.len(),
            "failed": errors.len(),
            "totalCapacity": round2(total_capacity),
            "totalRemaining": round2(total_remaining),
        },
    })
}

/// 账号清单（只读，不发请求）。
pub fn accounts() -> Value {
    let list: Vec<Value> = collect_accounts().iter().map(|a| a.public_info()).collect();
    json!({
        "ok": true,
        "count": list.len(),
        "queryable": list.iter().filter(|a| a["queryable"] == json!(true)).count(),
        "accounts": list,
    })
}

/// 只读缓存（**不发请求**）：内存 → 磁盘 → 空。
///
/// 有数据时附带 `stale`（超过 5 分钟）与 `fromDisk`（来自上次运行落盘的结果），
/// 前端据此决定要不要显示「数据可能已过期」。
pub fn cached() -> Value {
    match current_cache() {
        Some(c) => {
            let mut out = pack(c.items.clone(), c.errors.clone(), c.at, true);
            out["stale"] = json!(now_ms() - c.at > CACHE_TTL_MS);
            out
        }
        None => json!({
            "ok": true,
            "accounts": [],
            "errors": [],
            "updatedAt": null,
            "cached": true,
            "empty": true,
            "summary": { "queried": 0, "succeeded": 0, "failed": 0 },
        }),
    }
}

/// 查询全部账号的积分。
///
/// `force = false` 时命中 5 分钟内缓存（含上次运行留下的磁盘缓存）直接返回；
/// `force = true` 强制重新查询。
pub async fn query_all(force: bool) -> Value {
    if !force {
        if let Some(c) = current_cache() {
            if now_ms() - c.at < CACHE_TTL_MS {
                return pack(c.items, c.errors, c.at, true);
            }
        }
    }

    let list = collect_accounts();
    let mut items = Vec::new();
    let mut errors = Vec::new();
    // 串行查询：并发会让多个账号同时刷新 token，且上游对同 IP 有频控。
    for account in &list {
        let result = query_account(account).await;
        if result["ok"] == json!(true) {
            items.push(result);
        } else {
            errors.push(json!({
                "id": account.id,
                "uid": account.uid,
                "name": account.name,
                "error": result.get("error").cloned().unwrap_or(json!("查询失败")),
            }));
        }
    }

    let at = now_ms();
    let fresh = Cache {
        at,
        items: items.clone(),
        errors: errors.clone(),
    };
    {
        let mut guard = cache().lock().unwrap();
        *guard = Some(fresh.clone());
    }
    // 立刻落盘：下次启动首屏可以直接用这份数字，不必等联网。
    persist_disk(&fresh);
    pack(items, errors, at, false)
}

/// 查询单个账号（不走缓存，也不写缓存）。
pub async fn query_one(id: &str) -> Value {
    let list = collect_accounts();
    let Some(account) = list.iter().find(|a| a.id == id) else {
        return json!({ "ok": false, "error": format!("账号不存在: {id}") });
    };
    query_account(account).await
}

/// 清空缓存（切换账号 / 重新登录后调用）。
pub fn invalidate() {
    let mut guard = cache().lock().unwrap();
    *guard = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum(total: f64, remain: f64, ded_end: &str, cycle_end: &str) -> Value {
        json!({
            "PackageCode": "P1",
            "PackageName": "平台奖励积分",
            "CycleCapacitySizePrecise": total,
            "CycleCapacityRemainPrecise": remain,
            "DeductionEndTime": ded_end,
            "CycleEndTime": cycle_end,
        })
    }

    #[test]
    fn lazy_stale_matches_24h_window() {
        let now = now_ms();
        assert!(lazy_stale(None), "缺 expiresAt 一律视为陈旧");
        assert!(lazy_stale(Some(now - 1)), "已过期视为陈旧");
        assert!(lazy_stale(Some(now + 23 * 3600 * 1000)), "剩余不足 24h 视为陈旧");
        assert!(!lazy_stale(Some(now + 25 * 3600 * 1000)), "剩余充足不刷新");
    }

    #[test]
    fn resource_summary_derives_used_when_missing() {
        let now = 1_791_000_000_000i64;
        let r = resource_summary(&sum(100.0, 30.0, "2026-10-18 18:28:00", "2026-10-10 00:00:00"), now);
        assert_eq!(r["total"], json!(100.0));
        assert_eq!(r["remaining"], json!(30.0));
        assert_eq!(r["used"], json!(70.0));
        assert_eq!(r["expiringSoon"], json!(false)); // 10 天后到期，不算近期
    }

    #[test]
    fn far_future_deduction_uses_cycle_end() {
        let now = 1_791_000_000_000i64;
        // DeductionEndTime 是 2049 占位值，比 CycleEndTime 晚 >365 天 → 改用周期结束
        let r = resource_summary(&sum(100.0, 100.0, "2049-12-31 23:59:59", "2026-10-20 00:00:00"), now);
        let exp = r["expireAt"].as_i64().expect("应解析出到期时间");
        // 2026-10-20 00:00:00 本地时间
        assert!(exp < now + 40 * 24 * 3600 * 1000, "应使用周期结束时间而非 2049");
    }

    #[test]
    fn far_future_expiry_becomes_null() {
        let now = 1_791_000_000_000i64;
        // 两个时间都在遥遥无期 → 视为长期有效
        let r = resource_summary(&sum(100.0, 100.0, "2049-12-31 23:59:59", "2049-01-01 00:00:00"), now);
        assert_eq!(r["expireAt"], Value::Null);
        assert_eq!(r["expiringSoon"], json!(false));
    }

    #[test]
    fn expiring_soon_is_flagged_within_seven_days() {
        // now 取 2026-10-10 本地午夜附近
        let now = parse_timestamp_ms(Some(&json!("2026-10-10 00:00:00"))).unwrap();
        let r = resource_summary(&sum(100.0, 50.0, "2026-10-14 09:24:00", ""), now);
        assert_eq!(r["expiringSoon"], json!(true));
        let r2 = resource_summary(&sum(100.0, 50.0, "2026-11-14 09:24:00", ""), now);
        assert_eq!(r2["expiringSoon"], json!(false));
    }

    #[test]
    fn expired_package_is_marked() {
        let now = parse_timestamp_ms(Some(&json!("2026-10-10 00:00:00"))).unwrap();
        let r = resource_summary(&sum(100.0, 50.0, "2026-10-01 00:00:00", ""), now);
        assert_eq!(r["expired"], json!(true));
    }

    #[test]
    fn merge_resources_prefers_detail_and_drops_duplicate_summary() {
        let detail = vec![json!({"packageCode": "A", "remaining": 10.0})];
        let summary = vec![
            json!({"packageCode": "A", "remaining": 99.0}),
            json!({"packageCode": "B", "remaining": 5.0}),
        ];
        let merged = merge_resources(summary, detail);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["remaining"], json!(10.0)); // 明细优先
        assert_eq!(merged[1]["packageCode"], json!("B"));
    }

    #[test]
    fn credit_result_sums_and_dedupes_expiring() {
        let now = 1_791_000_000_000i64;
        let resources = vec![
            json!({"remaining": 100.0, "total": 200.0, "expireAt": now + 1000, "expiringSoon": true, "expired": false}),
            json!({"remaining": 1.15, "total": 50.0, "expireAt": now - 1000, "expiringSoon": false, "expired": true}),
            json!({"remaining": 0.0, "total": 10.0, "expireAt": Value::Null, "expiringSoon": false, "expired": false}),
        ];
        let r = credit_result(resources, now);
        assert_eq!(r["totalRemaining"], json!(101.15));
        assert_eq!(r["totalCapacity"], json!(260.0));
        assert_eq!(r["expiringSoonRemaining"], json!(100.0));
        assert_eq!(r["expiredRemaining"], json!(1.15));
        assert_eq!(r["packageCount"], json!(3));
        assert_eq!(r["soonestExpireAt"], json!(now - 1000)); // 只看还有剩余的包
        // 有效积分包：已用完的（remaining = 0）排除，按到期时间升序（长期有效排最后）
        assert_eq!(r["activePackageCount"], json!(2));
        let active = r["activeResources"].as_array().unwrap();
        // 已过期但仍有剩余的那份排在最前（到期时间更早）
        assert_eq!(active[0]["expireAt"], json!(now - 1000));
        assert_eq!(active[1]["expireAt"], json!(now + 1000));
    }

    #[test]
    fn response_classification_matches_gateway_rules() {
        assert!(is_success(&json!({"code": 0, "data": {}})));
        assert!(is_success(&json!({"code": 200, "data": {}})));
        assert!(!is_success(&json!({"code": 401})));
        assert!(is_unauthorized(&json!({"code": 401})));
        assert!(is_unauthorized(&json!({"code": 403})));
        // WAF 10085 是客户端指纹拦截，不是 token 过期
        assert!(!is_unauthorized(&json!({"code": 10085})));
        assert!(is_route_missing(&json!({"code": 404})));
        assert!(is_route_missing(&json!({"data": {"code": "404"}})));
        // 只凭文案也要认出未授权
        assert!(is_unauthorized(&json!({"message": "登录状态已失效"})));
        // 业务报错不能误判成 401（否则每次查询都会白烧一代 refresh_token）
        assert!(!is_unauthorized(&json!({"message": "积分包已过期"})));
        assert!(!is_unauthorized(&json!({"message": "该活动登录已关闭"})));
    }

    #[test]
    fn client_holds_uid_skips_only_related_accounts() {
        assert!(!client_holds_uid("u1", false, Some("u1")));
        assert!(client_holds_uid("u1", true, Some("u1")));
        assert!(!client_holds_uid("u2", true, Some("u1")));
        assert!(client_holds_uid("", true, None), "缺 uid 时保守跳过");
    }

    #[test]
    fn normalize_cred_ts_upgrades_seconds_only() {
        // 函数本体收编到 `workbuddy_auth::normalize_cred_ts`，这里保留回归护栏
        let mut rec = json!({"expiresAt": 1800000000i64, "refreshExpiresAt": 1800090000000i64});
        crate::modules::workbuddy_auth::normalize_cred_ts(&mut rec);
        assert_eq!(rec["expiresAt"], json!(1800000000000i64));
        assert_eq!(rec["refreshExpiresAt"], json!(1800090000000i64));
    }

    #[test]
    fn backoff_messages_distinguish_kinds() {
        let until = 1_792_000_000_000i64;
        assert!(refresh_backoff_message(until, "transport").contains("响应丢失"));
        assert!(refresh_backoff_message(until, "revoked").contains("吊销"));
        assert!(refresh_backoff_message(until, "persist_lost").contains("写回账号库"));
        assert!(refresh_backoff_message(until, "transport_not_sent").contains("没发出去"));
        assert!(refresh_backoff_message(until, "bare_http").contains("裸 401"));
    }

    /// 刷新拒绝三分类（对齐 xdpool business 细分）：明确吊销措辞 → Revoked；
    /// HTTP 401/403 无吊销措辞 → BareHttpAuth（不判死）；其余 → Business。
    #[test]
    fn refresh_rejection_classifies_bare_http_auth_separately() {
        use RefreshRejection::*;
        // 明确吊销
        assert!(matches!(
            classify_refresh_rejection(12153, "refresh token revoked"),
            Revoked
        ));
        assert!(matches!(
            classify_refresh_rejection(200, "invalid_grant: token already used"),
            Revoked
        ));
        // 裸 HTTP 鉴权失败（边缘网关 HTML / 空体，无任何吊销措辞）
        assert!(matches!(
            classify_refresh_rejection(401, "<html>401 Authorization Required</html>"),
            BareHttpAuth
        ));
        assert!(matches!(classify_refresh_rejection(403, ""), BareHttpAuth));
        // 401 + 吊销措辞 → 仍是吊销
        assert!(matches!(
            classify_refresh_rejection(401, "refresh token failed: revoked"),
            Revoked
        ));
        // 其它业务拒绝
        assert!(matches!(
            classify_refresh_rejection(400, "bad request"),
            Business
        ));
    }

    /// 传输失败细分：超时/断连/残缺 = 结果不确定（RT 防重放）；
    /// 纯建连失败 = RT 未被消费（短防抖）。
    #[test]
    fn transport_outcome_split_uncertain_vs_not_sent() {
        // 结果不确定
        for t in [
            "error sending request: operation timed out",
            "connection closed before message completed",
            "connection reset by peer",
            "http parse error: incomplete message",
        ] {
            assert!(transport_outcome_uncertain(t), "应判不确定：{t}");
        }
        // 没发出去
        for t in [
            "error sending request for url (https://x): dns error",
            "proxy client creation failed",
            "连接被拒绝 (os error 111)",
        ] {
            assert!(!transport_outcome_uncertain(t), "应判没发出去：{t}");
        }
        // 失败原因 → 退避档位联动：不确定走 transport/5min，没发出去走 transport_not_sent
        let uncertain_why = "请求没能与服务端完成交互（https://x）：{\"code\":-1,\"message\":\"operation timed out\"}";
        assert!(is_transport_refresh_failure(uncertain_why));
        assert!(transport_outcome_uncertain(uncertain_why));
        let notsent_why =
            "请求没能与服务端完成交互（https://x）：{\"code\":-1,\"message\":\"dns error\"}";
        assert!(is_transport_refresh_failure(notsent_why));
        assert!(!transport_outcome_uncertain(notsent_why));
        // 成功码缺 token（结果不确定标记）也走防重放退避
        assert!(is_transport_refresh_failure(
            "服务端回了成功码（code=200）但响应里没有新的 accessToken。请求已发出、结果不确定（服务端可能已轮换令牌，重复提交会判令牌复用）。"
        ));
        // 裸 401 不判吊销（文案刻意避开 revoked/登录已失效/12153 等判据词）
        let bare_why = "疑似边缘网关裸 401（响应体未带任何吊销措辞，同账号其它请求可能仍正常）：不判凭据死亡，短暂防抖后可重试。上游原文：<html>401 Authorization Required</html>";
        assert!(!is_revoked_refresh_failure(bare_why));
        assert!(is_bare_http_auth_refresh_failure(bare_why));
        assert!(!is_transport_refresh_failure(bare_why));
    }

    #[test]
    fn account_paths_cover_wrapped_responses() {
        let flat = json!({"data": {"Accounts": [{"PackageCode": "A"}]}});
        assert_eq!(resource_accounts(&flat).len(), 1);
        let wrapped = json!({"data": {"data": {"Response": {"Data": {"Accounts": [{"x": 1}, {"x": 2}]}}}}});
        assert_eq!(resource_accounts(&wrapped).len(), 2);
        assert!(has_resource_accounts(&wrapped));

        let pkgs = json!({"data": {"data": {"Packages": [{"PackageCode": "P"}]}}});
        assert_eq!(resource_packages(&pkgs).len(), 1);
        assert!(has_resource_packages(&pkgs));
        assert!(!has_resource_accounts(&pkgs));
    }

    #[test]
    fn envelope_and_plain_tokens_are_distinguished() {
        let envelope = json!({"access_token": {"$wbEncrypted": 1, "envelope": "zzz"}});
        assert_eq!(token_state_of(&envelope), TokenState::Envelope);
        let plain = json!({"access_token": "eyJhbGciOi"});
        assert_eq!(token_state_of(&plain), TokenState::Plain);
        let none = json!({});
        assert_eq!(token_state_of(&none), TokenState::Missing);

        let acc = CreditAccount {
            id: "x".into(),
            uid: "u".into(),
            name: "n".into(),
            domain: String::new(),
            token_state: TokenState::Envelope,
            raw: envelope,
        };
        assert!(!acc.queryable());
        assert!(acc.blocked_reason().is_some());
        // 阻塞原因不能泄露凭据内容
        assert!(!acc.blocked_reason().unwrap().contains("zzz"));
        // 屏蔽原因要给得出下一步（自动导入 / 扫码），且**不许**指向已经不存在的按钮
        let reason = acc.blocked_reason().unwrap();
        assert!(reason.contains("扫码"), "要点明扫码这条路：{reason}");
        assert!(reason.contains("自动"), "要点明启动时会自动搬明文：{reason}");
        assert!(
            !reason.contains("导入参考工具账号"),
            "「导入参考工具账号」按钮已删除（T43 改为启动自动导入），提示不许指着它：{reason}"
        );
    }

    /// 护栏（T42）：积分链路**不许**再出现别的工具的账号库。
    ///
    /// 这条不是「顺便查一下」——2026-10-09 之前积分是跨库借读的，借读的代价是同一屏上
    /// 「提示说查不了」和「积分卡有数」两个数字打架，而且那个文件什么时候没由不得我们。
    /// 现在明文凭据只能靠 `workbuddy_vault::import_reference_accounts()` 一次性搬进来，
    /// 所以积分模块的源码里连那个路径的字样都不该有。
    #[test]
    fn credits_never_reference_the_other_tool_store() {
        let src = include_str!("workbuddy_credits.rs");
        // ⚠️ 判据串必须拼接，不能写成字面量：本测试的代码自己也在 `src` 里，
        // 写成字面量一定自命中（第一次就是这么红掉的）。
        let store = [".wb", "-switch"].concat();
        let helper = ["reference", "_accounts_path"].concat();
        assert!(
            !src.contains(&store),
            "积分模块不许再读别的工具的账号库（要明文请走一次性导入）"
        );
        assert!(
            !src.contains(&helper),
            "参考账号库路径只能出现在 workbuddy_vault 的一次性导入里"
        );
        // 反向自检：判据串得真的能在别处命中，否则这条护栏只是在自我安慰。
        assert!(
            include_str!("workbuddy_vault.rs").contains(&store),
            "判据串写错了：连合法读它的 vault 模块都命中不了"
        );
    }

    #[test]
    fn api_base_only_switches_between_official_origins() {
        assert_eq!(api_base_for(&json!({"domain": "www.codebuddy.cn"})), API_ENDPOINT);
        assert_eq!(api_base_for(&json!({"domain": "www.workbuddy.cn"})), WORKBUDDY_WEB_ENDPOINT);
        // 任意主机不能被拼进请求
        assert_eq!(api_base_for(&json!({"domain": "evil.example.com"})), API_ENDPOINT);
        assert_eq!(api_base_for(&json!({})), API_ENDPOINT);
    }

    #[test]
    fn refresh_headers_keep_the_plugin_source_header() {
        let h = refresh_headers(&json!({"access_token": "t", "uid": "u"}), "rt");
        assert_eq!(h.get("X-Auth-Refresh-Source").map(String::as_str), Some("plugin"));
        assert_eq!(h.get("X-Refresh-Token").map(String::as_str), Some("rt"));
        assert_eq!(h.get("Authorization").map(String::as_str), Some("Bearer t"));
    }

    /// ⚠️⚠️ 续期必须打 **`/v2/plugin`**，不是 `/v2/billing/meter`。
    ///
    /// 这是 T59 的根因：两个前缀一字之差，打错时服务端只回业务错误码，
    /// 表现成「刷新永远失败」。判据把**完整 URL** 钉死 —— 只断言「含某串」挡不住
    /// 「前缀被换成另一个同样合法的常量」。
    ///
    /// 反证：把 [`refresh_url`] 里的 [`PLUGIN_API_PREFIX`] 换回 [`CHECKIN_API_PREFIX`]
    /// ⇒ 三个断言当场全红。
    #[test]
    fn refresh_url_uses_the_plugin_prefix_not_the_billing_one() {
        let acc = json!({"uid": "u-1", "domain": "www.codebuddy.cn"});
        // WorkBuddy 5.13.2：续期统一走 www.workbuddy.cn（参考 #345）。
        assert_eq!(
            refresh_url(&acc),
            "https://www.workbuddy.cn/v2/plugin/auth/token/refresh"
        );
        assert_eq!(
            refresh_url(&json!({"uid": "u-2", "domain": "www.workbuddy.cn"})),
            "https://www.workbuddy.cn/v2/plugin/auth/token/refresh"
        );
        // 反面对照：账单前缀**绝不许**出现在续期 URL 里。
        assert!(
            !refresh_url(&acc).contains(CHECKIN_API_PREFIX),
            "续期 URL 里出现了账单前缀 {CHECKIN_API_PREFIX}"
        );
        assert!(refresh_url(&acc).contains(PLUGIN_API_PREFIX));
    }

    /// ⚠️ 单位一致性：`expiresAt` 是毫秒，判据也按毫秒 ⇒ 剩 5 天**必须**刷。
    ///
    /// 反证：把 `exp` 当秒用（`/ 1000` 之类）时剩余天数会变成 0，`Some(0)` ≠ `None` 当场失败。
    #[test]
    fn token_threshold_skips_only_when_still_fresh() {
        let days = |n: i64| now_ms() + n * 86_400_000;
        assert_eq!(refresh_skip_days(days(13), false), Some(13));
        assert_eq!(refresh_skip_days(days(8), false), Some(8));
        assert_eq!(refresh_skip_days(days(7), false), None, "正好 7 天不跳（判据是「大于 7 天」）");
        assert_eq!(refresh_skip_days(days(5), false), None, "剩 5 天要刷");
        assert_eq!(refresh_skip_days(days(-1), false), None, "已过期要刷");
        assert_eq!(refresh_skip_days(0, false), None, "解不出到期时间也要刷（不能装作还很新鲜）");
        assert_eq!(refresh_skip_days(days(365), true), None, "force 一律刷");
    }

    /// `expiresAt`（毫秒）优先；缺了才解 JWT 的 `exp`（秒）并归一化成毫秒。
    #[test]
    fn access_exp_prefers_stored_ms_then_falls_back_to_jwt() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        let ms = 1_792_286_574_000_i64;
        assert_eq!(access_exp_ms(&json!({"expiresAt": ms})), ms);
        // 库存的秒级值也要归一化，不能原样当毫秒用
        assert_eq!(access_exp_ms(&json!({"expiresAt": ms / 1000})), ms);

        let head = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(format!(r#"{{"exp":{}}}"#, ms / 1000).as_bytes());
        let acc = json!({ "access_token": format!("{head}.{body}.sig") });
        assert_eq!(access_exp_ms(&acc), ms);
        // 两个都没有 ⇒ 0（界面显示「解不出」，不假装有值）
        assert_eq!(access_exp_ms(&json!({"access_token": "nope"})), 0);
    }

    /// 信封 / 缺凭据的账号必须**看得出区别**：来源字段与阻断原因各说各的。
    #[test]
    fn token_state_of_distinguishes_envelope_from_missing() {
        assert_eq!(token_state_of(&json!({"access_token": "pt"})), TokenState::Plain);
        assert_eq!(
            token_state_of(&json!({"access_token": {"$wbEncrypted": "xxxx"}})),
            TokenState::Envelope
        );
        assert_eq!(token_state_of(&json!({"access_token": "  "})), TokenState::Missing);
        assert_eq!(token_state_of(&json!({})), TokenState::Missing);
    }

    #[test]
    fn paid_and_free_bodies_carry_package_codes() {
        let paid = paid_packages_body();
        assert!(paid["PackageCodes"].as_array().unwrap().len() >= 8);
        assert_eq!(paid["Status"], json!([0, 3]));
        let free = free_packages_body();
        assert!(free["PackageCodes"].as_array().unwrap().len() >= 10);
        assert!(free["SlicePeriodStartTime"].as_str().unwrap().ends_with("00:00:00"));
        assert!(free["SlicePeriodEndTime"].as_str().unwrap().ends_with("23:59:59"));
    }
}

#[cfg(test)]
mod refresh_export_probe {
    use super::*;

    /// 真机自检：确认 `account_token_info` 现在会带出 **refresh token 明文**
    /// （只打印长度与是否为空，不打印内容）。
    #[test]
    #[ignore]
    fn probe_token_info_has_refresh() {
        let accs = crate::modules::workbuddy_vault::load_accounts();
        let Some(first) = accs.first() else {
            eprintln!("账号库为空，跳过");
            return;
        };
        let id = crate::modules::workbuddy_vault::account_id(first);
        match account_token_info(&id) {
            Ok(v) => {
                let rt = v.get("refreshToken").and_then(Value::as_str);
                eprintln!(
                    "[probe] uid={:?} source={:?} access长度={:?} refresh={:?}",
                    v.get("uid").and_then(Value::as_str),
                    v.get("source").and_then(Value::as_str),
                    v.get("token").and_then(Value::as_str).map(|s| s.len()),
                    rt.map(|s| s.len())
                );
                assert!(
                    rt.map(|s| !s.is_empty()).unwrap_or(false),
                    "明文账号应能导出 refresh token"
                );
            }
            Err(e) => eprintln!("[probe] 读取失败：{e}"),
        }
    }
}
