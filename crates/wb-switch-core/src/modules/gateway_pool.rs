//! 积分共享 · 账号池与选号。
//!
//! 把三个产品的账号摊平成一个池子，按**「谁先过期就用谁」**排序
//! —— 这一条是用户要的核心：Trae / WorkBuddy / Qoder 谁的积分先到期，
//! 就让网关先花它的，避免积分过期作废。
//!
//! 数据来源（都是 0.3.x 已有的本机文件，不新增采集）：
//!
//! | 产品 | 账号 | 额度 | 到期 |
//! | --- | --- | --- | --- |
//! | Qoder | `qoder/accounts.{cn,global}.json` | `credits` | `credits_expire_at` |
//! | WorkBuddy | `workbuddy-accounts.json` | 未知（`None`，不编） | `expiresAt`（令牌到期） |
//! | Trae | `trae/vault/<client>/oauth_*/profile.json` | `credits` | `credit_packs[].expire_at` 最早值 |
//!
//! ⚠️ 两条判据：
//! 1. **额度未知 ≠ 为 0**：查不到就留 `None`，不许填 0（填 0 等于把一个能用的号永久排除）。
//! 2. **没有凭据的账号不进池**：否则选号会选到一个发不出请求的空壳。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::Serialize;
use serde_json::Value;

use crate::modules::config::store_dir;
use crate::modules::qoder_accounts::{self, QoderAccount};
use crate::modules::qoder_realm::QoderRegion;

/// 池子里的一个账号（界面与选号共用）。
#[derive(Debug, Clone, Serialize)]
pub struct PoolEntry {
    /// 全局唯一：产品 + 账号标识。
    pub key: String,
    /// `trae` / `workbuddy` / `qoder`
    pub product: String,
    /// `trae-cn` / `wb-cn` / `qoder-cn` …
    pub scope: String,
    pub label: String,
    /// 剩余额度；`None` = 未知。
    pub remaining: Option<f64>,
    /// 到期时间（毫秒）。`None` = 没有明确到期。
    pub expires_at: Option<i64>,
    /// 能不能用；不能时 `reason` 说明原因。
    pub usable: bool,
    pub reason: Option<String>,
    /// 用户是否在「账号池」里开放了这个账号（默认开放）。
    ///
    /// 关闭后：仍保留在账号池列表里（可随时重新开放），但**不参与任何选号 / 预览 /
    /// 换号 / 额度汇总**，也不会因为请求失败被冷却 —— 用来把不想动用的账号挡在池子外。
    pub open: bool,
    /// 冷却截止（毫秒）—— 上游报错后由 [`apply_error`] 写入，`None` = 没在冷却。
    pub cooldown_until: Option<i64>,
    /// 冷却的**原因类别**（`auth_dead` / `transient` / `balance_exhausted` / `rate_limited`）。
    ///
    /// ⚠️ 只给「几点恢复」是不够的：用户看到「3 分钟后恢复」根本判断不了
    /// 是该去重新登录（凭据死），还是什么都不用做（上游抖了一下）。
    pub cooldown_kind: Option<String>,
    /// **按模型**记的限额（照 changexbc/workbuddy-switch 的 `limits.rs` 台账口径）。
    ///
    /// 上游 429 说的通常是「这个号的这个模型今天用完了」，不是「这个号废了」——
    /// 只按号冷却会导致「一个模型用完就把整个号打进冷宫」，别的模型明明还能用。
    /// 这里逐条列出受限模型，选号时按当前请求的模型精确跳过。
    pub limited_models: Vec<ModelLimit>,
}

/// 一个账号在某个模型上的限额（`resetAt` 由上游文案给出）。
#[derive(Debug, Clone, Serialize)]
pub struct ModelLimit {
    pub model: String,
    /// 官方给的重置时刻（毫秒）。
    pub reset_at: i64,
    /// 冷却类型：`balance_exhausted` / `rate_limited` …
    pub kind: String,
}

impl PoolEntry {
    /// 紧迫度：越小越该先用。没有到期时间的排最后。
    fn urgency(&self) -> f64 {
        match self.expires_at {
            Some(ms) => ms as f64,
            None => f64::MAX,
        }
    }
}

// ---------------------------------------------------------------------------
// 会话粘性：同一段对话固定用同一个账号
// ---------------------------------------------------------------------------

/// 会话 → 账号 key 的绑定表（进程内）。
///
/// **为什么必须有这张表**：Trae 的上游会话 ID 由 `session_seed(model, uid, …)` 派生，
/// **uid 参与指纹**。所以同一段对话中途换号 ⇒ 上游认为「这是另一个会话」⇒ 前缀缓存全失效，
/// 而且用户会看到「会话像断了一样」（上下文还在，但上游那边的连续性是断的）。
///
/// 用户的原始要求就是这个：「如果是担心同一个会话，切换模型会出现会话中断，
/// 应当在新会话的时候就要切换」。于是规则定为：
/// * **一段对话第一次请求** → 按积分最早过期选号（省钱、先用快过期的）；
/// * **同一段对话后续请求** → 锁定第一次选中的那个账号，不换（除非它不可用/冷却）。
///
/// 会话指纹用 [`crate::modules::gateway_stream::session_seed`] 的**前两段**（模型 + 首条 user），
/// 不含 uid —— 正好就是「这段对话是谁」。
fn sticky_path() -> std::path::PathBuf {
    crate::modules::config::store_dir().join("gateway-sticky.json")
}

/// 进程内绑定表（读盘一次、写时落盘，重启后仍能接上同一段对话）。
fn sticky_map() -> &'static Mutex<HashMap<String, String>> {
    static MAP: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    MAP.get_or_init(|| {
        let loaded = std::fs::read_to_string(sticky_path())
            .ok()
            .and_then(|t| serde_json::from_str::<HashMap<String, String>>(&t).ok())
            .unwrap_or_default();
        Mutex::new(loaded)
    })
}

/// 绑定表上限：只留最近这么多段对话，避免无限增长（LRU 用「最近写入」近似）。
const STICKY_MAX: usize = 512;

/// 查这段对话绑定的账号 key。
pub fn sticky_lookup(conv: &str) -> Option<String> {
    sticky_map().lock().ok()?.get(conv).cloned()
}

/// 记下这段对话用的账号（覆盖写：换号后以最新的为准）。
pub fn sticky_bind(conv: &str, key: &str) {
    if conv.is_empty() || key.is_empty() {
        return;
    }
    let Ok(mut m) = sticky_map().lock() else { return };
    // 近似 LRU：超限时按插入顺序丢最早的一批（HashMap 无顺序，这里直接截断到上限的 3/4）。
    if m.len() >= STICKY_MAX && !m.contains_key(conv) {
        let keep: Vec<(String, String)> = m.iter().skip(m.len() / 4).map(|(k, v)| (k.clone(), v.clone())).collect();
        m.clear();
        m.extend(keep);
    }
    m.insert(conv.to_string(), key.to_string());
    if let Ok(text) = serde_json::to_string(&*m) {
        let _ = std::fs::write(sticky_path(), text);
    }
}

/// 忘掉这段对话的绑定（那个账号不可用时调用，下次重新按紧迫度选）。
pub fn sticky_forget(conv: &str) {
    let Ok(mut m) = sticky_map().lock() else { return };
    if m.remove(conv).is_some() {
        if let Ok(text) = serde_json::to_string(&*m) {
            let _ = std::fs::write(sticky_path(), text);
        }
    }
}

/// 账号池「开放」设置落盘文件（只存被关闭的账号 key，默认全部开放）。
const POOL_SETTINGS_FILE: &str = "gateway-pool-settings.json";

fn pool_settings_path() -> PathBuf {
    store_dir().join(POOL_SETTINGS_FILE)
}

/// 账号池开放状态缓存：`None` = 尚未读盘。
static DISABLED_KEYS: OnceLock<Mutex<Option<BTreeSet<String>>>> = OnceLock::new();

fn disabled_state() -> &'static Mutex<Option<BTreeSet<String>>> {
    DISABLED_KEYS.get_or_init(|| Mutex::new(None))
}

fn load_disabled_from(path: &Path) -> BTreeSet<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| {
            v.get("disabled").and_then(Value::as_array).map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn save_disabled_to(path: &Path, disabled: &BTreeSet<String>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败：{e}"))?;
    }
    let list: Vec<&String> = disabled.iter().collect();
    let text = serde_json::to_string_pretty(&serde_json::json!({
        "version": 1,
        "disabled": list,
    }))
    .map_err(|e| e.to_string())?;
    crate::modules::config::atomic_write(path, &text)
        .map_err(|e| format!("写 {} 失败：{e}", path.display()))
}

/// 纯状态变更（便于单测）：`open=true` 从关闭表移除，`false` 加入。
fn set_open_in(disabled: &mut BTreeSet<String>, key: &str, open: bool) {
    if open {
        disabled.remove(key);
    } else {
        disabled.insert(key.to_string());
    }
}

fn disabled_keys() -> BTreeSet<String> {
    let mut g = disabled_state().lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        *g = Some(load_disabled_from(&pool_settings_path()));
    }
    g.as_ref().cloned().unwrap_or_default()
}

/// 这个账号当前是否对网关开放（默认开放）。
pub fn is_open(key: &str) -> bool {
    !disabled_keys().contains(key)
}

/// 开放 / 关闭一个账号；返回落盘后的关闭列表。
pub fn set_open(key: &str, open: bool) -> Result<Vec<String>, String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("账号 key 不能为空".into());
    }
    let path = pool_settings_path();
    let mut g = disabled_state().lock().unwrap_or_else(|e| e.into_inner());
    let mut disabled = g.clone().unwrap_or_else(|| load_disabled_from(&path));
    set_open_in(&mut disabled, key, open);
    save_disabled_to(&path, &disabled)?;
    *g = Some(disabled.clone());
    Ok(disabled.into_iter().collect())
}

/// 全部账号（已排序：最紧迫在前）。
pub fn snapshot() -> Vec<PoolEntry> {
    let mut out = Vec::new();
    out.extend(qoder_entries());
    out.extend(workbuddy_entries());
    out.extend(trae_entries());
    // 「设为默认」的账号优先（用户显式指定过，就该先用它），其余按最紧迫。
    let defaults = [
        crate::modules::qoder_accounts::default_uid(
            crate::modules::qoder_realm::QoderRegion::Cn,
        ),
        crate::modules::qoder_accounts::default_uid(
            crate::modules::qoder_realm::QoderRegion::Global,
        ),
    ];
    let is_default = |e: &PoolEntry| {
        defaults
            .iter()
            .flatten()
            .any(|d| e.key.ends_with(&format!(":{d}")))
    };

    // ★ 策略是「按优先级」时，列表顺序 = 用户拖出来的顺序（未排过的排在后面，仍按最早过期）。
    //
    // 为什么列表要跟着策略走：界面这句话是「账号池的顺序决定新对话用谁」——
    // 如果选了优先级、列表却还按过期时间排，用户拖完看到的顺序与实际派单对不上，
    // 就成了「界面说一套、实际走另一套」（这类问题在本项目出现过多次）。
    if crate::modules::gateway_routing::current().policy
        == crate::modules::gateway_routing::CreditPolicy::Priority
    {
        out.sort_by(|a, b| {
            let (ra, rb) = (
                crate::modules::gateway_priority::rank(&a.key).unwrap_or(usize::MAX),
                crate::modules::gateway_priority::rank(&b.key).unwrap_or(usize::MAX),
            );
            b.usable
                .cmp(&a.usable)
                .then_with(|| ra.cmp(&rb))
                .then_with(|| a.expires_at.unwrap_or(i64::MAX).cmp(&b.expires_at.unwrap_or(i64::MAX)))
        });
        return with_cooldowns(out, None);
    }

    out.sort_by(|a, b| {
        // ⚠️⚠️ **紧迫度优先于「默认账号」**（2026-10-26 用户实测纠正）。
        //
        // 原来的顺序是「可用的 → 默认账号 → 紧迫度」，于是「设为默认」的号永远排在
        // 所有快过期的号前面 —— 用户看到的现象正是「积分没有按最早过期的消耗，
        // 反而一直消耗当前登录的那个号」（Qoder 切号时会 `set_default`）。
        // 积分的意义就是**先用会过期的**，让默认账号压过它等于把这条规则废掉。
        // 现在：可用的在前 → 越紧迫越靠前 → 只有到期时间完全相同时才让默认账号占先。
        b.usable
            .cmp(&a.usable)
            .then_with(|| {
                a.urgency()
                    .partial_cmp(&b.urgency())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| is_default(b).cmp(&is_default(a)))
    });
    with_cooldowns(out, None)
}

/// 只有可用的（**且用户已开放** —— 关闭的账号绝不能被选号 / 预览 / 换号看到）。
pub fn usable() -> Vec<PoolEntry> {
    snapshot()
        .into_iter()
        .filter(|e| e.usable && e.open)
        .collect()
}

// ---------------------------------------------------------------- 积分保底

/// 积分保底线：余额低于它的账号，**不再派新请求**。
///
/// ## 为什么要这条线
///
/// 选号只看「谁的积分最快要过期」，于是一个只剩 5 分的号照样会被派付费请求。
/// 打穿之后这个号当天就废了 —— 连免费模型都回 402（额度彻底归零），
/// 而用户根本不知道是哪一次请求把它打穿的。
///
/// 留一点底，让账号还能「活着」：查额度、跑免费模型、等次日重置。
///
/// ## 取值
///
/// 默认 100（参考实现的实测结论同量级）；可用 `TWIN_CREDIT_FLOOR` 覆盖，
/// 设 `0` 等于关闭这条规则。
pub fn credit_floor() -> f64 {
    std::env::var("TWIN_CREDIT_FLOOR")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(100.0)
}

/// 这个账号是不是「低于保底线」。
///
/// ⚠️ **额度未知（`None`）不算低于**：没查过额度不等于没钱，
/// 把它排除会让「刚加进来还没查额度」的号彻底无法使用。
pub fn below_floor(e: &PoolEntry, floor: f64) -> bool {
    floor > 0.0 && e.remaining.map(|r| r < floor).unwrap_or(false)
}

/// 选出真正可派单的池子：优先只用「还在保底线之上」的账号。
///
/// 若**所有**可用账号都低于保底线，则退回用全部可用账号 ——
/// 用户此刻要的是回答，不是让请求失败。但会返回 `true` 表示「已放宽」，
/// 调用方据此在指标里留痕（否则「为什么派给了只剩 5 分的号」永远查不到）。
pub fn usable_above_floor() -> (Vec<PoolEntry>, bool) {
    let all = usable();
    let floor = credit_floor();
    if floor <= 0.0 {
        return (all, false);
    }
    let above: Vec<PoolEntry> = all.iter().filter(|e| !below_floor(e, floor)).cloned().collect();
    if above.is_empty() && !all.is_empty() {
        return (all, true);
    }
    (above, false)
}


// ---------------------------------------------------------------- 错误反馈
//
// 照参考实现（buddy-switch-gateway/src/qoder/pool.rs）的四类处理：
// 上游报错后把**冷却**写回内存表，下次选号跳过 —— 否则同一个请求失败后，
// 下一个请求还会选同一个账号再撞一次。


/// 冷却表落盘位置。
fn cooldowns_path() -> std::path::PathBuf {
    crate::modules::config::store_dir().join("gateway-cooldowns.json")
}

/// JSON 里存的是字符串，读回来要还原成静态串（kind 只用于展示）。
fn kind_static(kind: &str) -> &'static str {
    match kind {
        "auth_dead" => "auth_dead",
        "balance_exhausted" => "balance_exhausted",
        "rate_limited" => "rate_limited",
        _ => "transient",
    }
}

/// key = 池条目 key（`qoder:<id>` …），value = (解冻时刻, 冷却类型)。
///
/// ⚠️⚠️ **必须跨进程重启活下来**：以前这张表只在内存里，重开程序就清空 ——
/// 刚被上游限流的号立刻又变成「最紧迫、最该先用」，预览照样选中它，用户看到的
/// 就是「说好的换号呢，预览还是那个被限制的账号」（2026-10-24 用户实测两次）。
fn cooldowns() -> &'static Mutex<HashMap<String, (i64, &'static str)>> {
    static T: OnceLock<Mutex<HashMap<String, (i64, &'static str)>>> = OnceLock::new();
    T.get_or_init(|| {
        let mut map: HashMap<String, (i64, &'static str)> = HashMap::new();
        if let Ok(text) = std::fs::read_to_string(cooldowns_path()) {
            if let Ok(serde_json::Value::Object(obj)) =
                serde_json::from_str::<serde_json::Value>(&text)
            {
                let now = now_ms();
                for (k, item) in obj {
                    let until = item.get("until").and_then(|x| x.as_i64()).unwrap_or(0);
                    // 过期的不留：盘上越攒越多没有意义。
                    if until <= now {
                        continue;
                    }
                    let kind = item
                        .get("kind")
                        .and_then(|x| x.as_str())
                        .unwrap_or("transient");
                    map.insert(k, (until, kind_static(kind)));
                }
            }
        }
        Mutex::new(map)
    })
}

/// 把当前冷却表写回磁盘（只留未过期的）。
fn persist_cooldowns(map: &HashMap<String, (i64, &'static str)>) {
    use serde_json::json;
    let now = now_ms();
    let mut obj = serde_json::Map::new();
    for (k, (until, kind)) in map {
        // `{key}#err` 是「最后一次错误」的展示用记录（见 [`mark_last_error`]），
        // 不是选号依据 —— 写进盘只会让冷却表越来越脏。
        if *until > now && !k.contains("#err") {
            obj.insert(k.clone(), json!({ "until": until, "kind": kind }));
        }
    }
    let path = cooldowns_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(&obj) {
        let _ = std::fs::write(path, text);
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 下一个每日重置窗口（**10:00 UTC+8** = 02:00 UTC，Qoder 的额度每天这时重置）。
fn next_reset_window(now: i64) -> i64 {
    const DAY: i64 = 86_400_000;
    const RESET_AT_UTC: i64 = 2 * 3_600_000;
    let today_utc0 = now.div_euclid(DAY) * DAY;
    let today_reset = today_utc0 + RESET_AT_UTC;
    if now < today_reset { today_reset } else { today_reset + DAY }
}

/// 上游报错后的反馈。返回 `Some((解冻时刻, 类型))` 表示已置冷却；
/// `None` 表示这**不该冷却**（客户端参数错 / 上游排队），调用方只需如实回错。
///
/// 四类（与参考实现同口径）：
/// - `401/403`：凭据死 → 冷却 30 分钟；
/// - `402`：余额耗尽 → **停到下一个每日重置窗口**（短冷却毫无意义，几分钟后又撞）；
/// - `429`：限流 → 冷却 60 秒；
/// - body 含 `10605` / `isQueued`：上游**排队** → 不冷却（账号没问题）；
/// - `5xx` / 传输层（status 0）→ 短冷却 60 秒；其余 4xx → 不冷却。
/// 从上游文案里抠出「何时重置」（`将在 2026-10-24 22:04:42 UTC+8 重置`）。
///
/// 抠不到返回 `None`（调用方按 1 小时兜底）。留 1 分钟余量：正好卡在重置那一秒
/// 发请求，服务端往往还没翻转。
fn reset_at_from_hint(text: &str) -> Option<i64> {
    // ⚠️ 不再靠「将在」定位：真实文案有三种写法都出现过 ——
    //   ① `…将在 2026-10-25 11:12:02 UTC+8 重置，您也可以切换其他模型继续使用。`
    //   ② `…将于 2026-10-25 11:12:02 重置`
    //   ③ JSON 里直接给 `"resetTime":"2026-10-25T11:12:02"`
    // 只要整段里出现一个时间戳，就拿它当重置时刻 —— 引导词变了也不会瞎。
    let flat: String = text
        .chars()
        .map(|c| match c {
            '/' => '-',   // 2026/10/25 → 2026-10-25
            'T' => ' ',   // ISO 的 2026-10-25T11:12:02
            _ => c,
        })
        .collect();
    let chars: Vec<char> = flat.chars().collect();
    for start in 0..chars.len() {
        if !chars[start].is_ascii_digit() {
            continue;
        }
        // 左边界不能还是数字：避免从 `01a16cf7…` 这种长串中间切出假年份。
        if start > 0 && chars[start - 1].is_ascii_digit() {
            continue;
        }
        for len in [19usize, 18, 17, 16] {
            if start + len > chars.len() {
                continue;
            }
            let cand: String = chars[start..start + len].iter().collect();
            let Some(naive) = parse_stamp(&cand) else {
                continue;
            };
            // ⚠️ **优先用文案里的 `UTC+8`**，而不是本机时区。
            // 上游是固定 UTC+8 给的时间，以前按 `chrono::Local` 解释 —— 只有在
            // 恰好 UTC+8 的机器上才对，换台机器就把「11:12 恢复」算成别的时刻。
            let ms = match parse_utc_offset(&flat) {
                Some(offset_ms) => naive.and_utc().timestamp_millis() - offset_ms,
                None => match naive.and_local_timezone(chrono::Local).single() {
                    Some(local) => local.timestamp_millis(),
                    None => continue,
                },
            };
            // 留 1 分钟余量：正好卡在重置那一秒发请求，服务端往往还没翻转。
            return Some(ms + 60_000);
        }
    }
    None
}

/// 文案里的 `UTC±H[:MM]` 偏移（毫秒）。
///
/// 上游两种写法都出现过：`UTC+8`、`UTC+08:00`。抠不到就返回 `None`，
/// 由调用方回落到本机时区（**不是**默认 +8 —— 宁可承认不知道）。
fn parse_utc_offset(text: &str) -> Option<i64> {
    let index = text.find("UTC")?;
    let rest = &text[index + 3..];
    let sign = match rest.chars().next()? {
        '+' => 1i64,
        '-' => -1i64,
        _ => return None,
    };
    let digits: String = rest[1..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ':')
        .collect();
    let (hours, minutes) = match digits.split_once(':') {
        Some((h, m)) => (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?),
        None => match digits.len() {
            1 | 2 => (digits.parse::<i64>().ok()?, 0),
            4 => (
                digits[..2].parse::<i64>().ok()?,
                digits[2..].parse::<i64>().ok()?,
            ),
            _ => return None,
        },
    };
    Some(sign * (hours * 3600 + minutes * 60) * 1000)
}

fn parse_stamp(s: &str) -> Option<chrono::NaiveDateTime> {
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return Some(dt);
        }
    }
    None
}

/// 这个错误是不是**请求本身**的问题（跟账号健不健康无关）。
///
/// 命中就做两件事：**不冷却账号**、**不换号重试**。
///
/// ## 为什么单独做成一个函数
///
/// 之前这些是「碰巧」不罚的：`classify` 的 `match http_status` 里 4xx 落到 `_ => None`。
/// 一旦以后有人把 400 也纳进冷却范围（看起来很像「合理的补全」），
/// 下面这些本来无害的错误会立刻开始封号，而且没有任何测试会红。
///
/// ## 收录的判据
///
/// - 上下文/提示词超长：换号换不掉 token 数
/// - `11101`：非流式请求不支持（是我们发错了形状）
/// - 内容策略拦截：是**这句话**被拦，不是这个号坏了
pub fn is_request_fault(body_hint: &str) -> bool {
    if is_context_overflow(body_hint) {
        return true;
    }
    // Trae 2026-12-26 起的端点/请求形状拒绝：换号、冷却、标凭据失效都不对
    // （同一账号官方客户端正常；一次请求换 3 个号只会把健康号全都误标 auth_dead）。
    if is_endpoint_rejected(body_hint) {
        return true;
    }
    let h = body_hint.to_ascii_lowercase();
    h.contains("11101")                      // non-stream chat request is not supported
        || h.contains("11115")               // prompt is too long / 超长
        || h.contains("prompt is too long")
        || h.contains("content_filter")      // 内容过滤
        || h.contains("content policy")
        || h.contains("inappropriate content")
        || body_hint.contains("内容安全")
        || body_hint.contains("包含敏感")
        || body_hint.contains("不符合规范")
}

/// 记录一次上游失败并置冷却。
///
/// **记账粒度按失败性质分叉**（这是「换号换得对不对」的分水岭）：
/// - `balance_exhausted` / `rate_limited` → 记到 **(账号, 模型)** 上。
///   上游原话就是「…重置，**您也可以切换其他模型继续使用**」—— 限的是模型不是账号，
///   按整号停会把一个还能用别的模型的号白白关掉。
/// - `auth_dead` / `transient` → 记到**整号**上。凭据死了、网络炸了跟模型无关。
pub fn apply_error(
    key: &str,
    http_status: u16,
    body_hint: &str,
    model: Option<&str>,
) -> Option<(i64, &'static str)> {
    // 已关闭的账号本来就不参与网关派单，失败也不该记冷却：否则重新打开时会带着
    // 一段「本不该发生」的冷却期被拦住（2027-01-01 审查 #31）。
    let open = is_open(key);
    apply_error_with(open, key, http_status, body_hint, model)
}

fn apply_error_with(
    open: bool,
    key: &str,
    http_status: u16,
    body_hint: &str,
    model: Option<&str>,
) -> Option<(i64, &'static str)> {
    if !open {
        return None;
    }
    let (until, kind) = classify(http_status, body_hint, now_ms())?;
    let scoped_model = cooldown_scope(kind, model);
    if let Ok(mut m) = cooldowns().lock() {
        m.insert(cooldown_key(key, scoped_model), (until, kind));
        persist_cooldowns(&m);
    }
    Some((until, kind))
}

/// 这次失败该记在模型上还是整个号上（`None` = 整号）。
fn cooldown_scope<'a>(kind: &str, model: Option<&'a str>) -> Option<&'a str> {
    match kind {
        // 上游明说「您也可以切换其他模型继续使用」⇒ 只是这个模型的额度问题。
        "balance_exhausted" | "rate_limited" => model,
        // 凭据死 / 传输炸跟模型无关：锁整个号，别让别的模型去白撞一次 401。
        _ => None,
    }
}

/// 「上游在排队」的唯一判据。
///
/// ⚠️ 三处必须同源：冷却归类（[`classify`]）、是否换号（`gateway_server::should_failover`）、
/// 以及文案展示。以前只认 `10605` / `isQueued`，而 Qoder 私有协议回的是
/// `QUEUED|30|上游排队中…`（我们已经把信封里的 `isQueued` 转成了这句中文标记），
/// 于是排队被当成 429 限流：既冷却了账号，又换了一轮号（2026-10-24 实测）。
pub fn is_queued_hint(text: &str) -> bool {
    let m = text.to_ascii_lowercase();
    m.contains("10605") || m.contains("isqueued") || m.contains("queued") || text.contains("排队")
}

/// Trae 端点级 / 请求形状级拒绝（`4011 access_rejected [U002]`）。
///
/// 同类项目实测（NextAgentX #347/#367、dsh-connect-trae #153/#162）：
/// 同一账号在官方客户端与签到接口均正常，换其它账号仍被同样拒绝；它不是凭据失效，
/// 也不是账号限流。调用方必须据此**不换号、不冷却账号、不标凭据失效**。
pub fn is_endpoint_rejected(text: &str) -> bool {
    let m = text.to_ascii_lowercase();
    m.contains("access_rejected")
        || m.contains("u002")
        || m.contains("\"code\":4011")
        || m.contains("code 4011")
        || (m.contains("4011") && m.contains("403"))
}

/// 「WorkBuddy 风控拒绝」的唯一判据（业务码 `11140` / `11141`）。///
/// 同类项目实测（dsh-xdpool `workbuddy-auth-policy.ts`）：`11140/11141` 是上游
/// 按**身份/设备/行为**给出的风控信号，不是凭据失效也不是限流。正确处理是
/// **不换号、不扩散**（换号会把观察信号带到池里其它健康账号），只冷却这个号。
pub fn is_risk_blocked(text: &str) -> bool {
    wb_code_present(text, "11140") || wb_code_present(text, "11141")
}

/// 风控拒绝的冷却时长（同类项目口径 12h）。
const RISK_BLOCK_COOLDOWN_MS: i64 = 12 * 60 * 60_000;

/// 在**宽松文本**里找一个业务码：必须带「code 上下文」或被引号包住。
///
/// ⚠️ 上游错误尾部常带 `01a16cf7…/71e874b5-…` 这类 hex id，裸 `contains("11140")`
/// 会把 UUID 子串误当风控码。这里要求码的前一个字符是引号/冒号/空白/`e`（code），
/// 后一个字符不是字母数字（排除 `111401` 这类更长数字与 hex 片段）。
fn wb_code_present(hint: &str, code: &str) -> bool {
    let bytes = hint.as_bytes();
    let mut start = 0usize;
    while let Some(off) = hint[start..].find(code) {
        let i = start + off;
        let end = i + code.len();
        let before_ok = i == 0
            || matches!(
                bytes[i - 1],
                b'"' | b'\'' | b':' | b' ' | b'\t' | b'e' | b'E'
            );
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = end;
    }
    false
}

/// 「确定性会话吊销」判据：上游明确说这枚会话/令牌族已作废。
///
/// 三种来源（对齐 dsh-xdpool `isRiskChatSessionRefusal` 与 NextAgentX #351）：
/// - 业务码 `12153`（`refresh token revoked`，HTTP 200/401 都可能出现）；
/// - 文案 `Offline user session not found`；
/// - 401 响应头 `www-authenticate` 的 `Session has been revoked`
///   （body 只有一张边缘网关 HTML 时唯一的信号，由 `annotate` 折进 message）。
///
/// ⚠️ `12153` 用带边界的码匹配（[`wb_code_present`]），裸 `contains` 会把
/// 请求 id hex 里的子串误当吊销。
pub fn is_deterministic_session_revocation(text: &str) -> bool {
    let m = text.to_ascii_lowercase();
    wb_code_present(text, "12153")
        || m.contains("offline user session not found")
        || m.contains("session has been revoked")
}

// ---------------------------------------------------------------------------
// WorkBuddy CN 池级熔断（对齐 dsh-xdpool `workbuddy-risk-circuit` 12-31 强化版）
// ---------------------------------------------------------------------------
//
// 60 秒窗口内 **≥2 个不同账号** 出现确定性吊销（12153 / Offline user session /
// www-authenticate 吊销信号）⇒ 上游正在成批作废会话，此时继续派发只会一个号接一个
// 号地送上去被吊。熔断：暂停 CN 派发 120 秒，到期惰性恢复。只记录在内存里：
// 不落盘、不跨进程连坐、不影响手动卡片管理与其它渠道。

const WB_BREAKER_WINDOW_MS: i64 = 60_000;
const WB_BREAKER_HOLD_MS: i64 = 120_000;

fn wb_breaker_state() -> &'static Mutex<(BTreeMap<String, i64>, BTreeMap<String, i64>)> {
    static CELL: OnceLock<Mutex<(BTreeMap<String, i64>, BTreeMap<String, i64>)>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new((BTreeMap::new(), BTreeMap::new())))
}

/// 熔断纯逻辑（便于单测）：返回「这次调用**刚触发**了熔断」。
/// 同一账号窗口内重复命中只算 1 个号；触发后清空窗口重新计。
fn wb_breaker_record(
    hits: &mut BTreeMap<String, i64>,
    until: &mut BTreeMap<String, i64>,
    account: &str,
    now: i64,
) -> bool {
    if until.get("cn").copied().unwrap_or(0) > now {
        return false; // 已在熔断中：不计数、不延长
    }
    hits.retain(|_, at| now - *at < WB_BREAKER_WINDOW_MS);
    hits.insert(account.to_string(), now);
    if hits.len() >= 2 {
        hits.clear();
        until.insert("cn".to_string(), now + WB_BREAKER_HOLD_MS);
        return true;
    }
    false
}

/// CN 池熔断剩余毫秒数（0 = 未熔断）。只作用于 WorkBuddy 国内作用域。
pub fn wb_breaker_remaining(scope: &str, now: i64) -> i64 {
    if scope_alias(scope) != "wb-cn" {
        return 0;
    }
    let Ok(state) = wb_breaker_state().lock() else {
        return 0;
    };
    let u = state.1.get("cn").copied().unwrap_or(0);
    if u <= now {
        0
    } else {
        u - now
    }
}

/// 记录一次国内账号的确定性吊销；返回「这次**刚触发**了池熔断」（调用方据此告警一次）。
pub fn record_wb_deterministic_revocation(scope: &str, account: &str, now: i64) -> bool {
    if scope_alias(scope) != "wb-cn" {
        return false;
    }
    let Ok(mut state) = wb_breaker_state().lock() else {
        return false;
    };
    // 借模式：对元组的两个字段同时可变借用必须先拆开。
    let (hits, until_map) = &mut *state;
    wb_breaker_record(hits, until_map, account, now)
}

/// 上游说「上下文太长」——**与账号无关**，换号 / 重试都不会变好。
///
/// 2026-11-02 用户实测：一段超长上下文被 Trae 回 `code 4026: your context length has
/// exceeded the maximum limit`，网关按 5xx 规则连换 3 个号，全是同一个错；
/// 客户端又把 502 当成可重试错误，自动重试了 5 轮。**换号换不掉 token 数。**
///
/// 判据包括各家说法：Trae `4026` / OpenAI `context_length_exceeded` /
/// Anthropic `prompt is too long` / 通用 `context window`、`too many tokens`。
pub fn is_context_overflow(text: &str) -> bool {
    let m = text.to_ascii_lowercase();
    m.contains("4026")
        || m.contains("context length")
        || m.contains("context_length_exceeded")
        || m.contains("maximum context")
        || m.contains("context window")
        || m.contains("too many tokens")
        || m.contains("prompt is too long")
        || m.contains("input is too long")
        || m.contains("max_tokens")
            && m.contains("exceed")
        || (text.contains("上下文") && (text.contains("超") || text.contains("过长")))
}

/// 纯判定：这次失败该冷却多久、算什么类型（不碰任何全局状态，便于单测）。
fn classify(http_status: u16, body_hint: &str, now: i64) -> Option<(i64, &'static str)> {
    // 排队（10605 / isQueued）通常裹在 401/403 信封里 —— 必须先查它，
    // 否则会把「账号没问题、只是排队」误判成「凭据死」打死。
    let hint = body_hint.to_ascii_lowercase();
    if is_queued_hint(body_hint) {
        return None;
    }

    // 请求本身的问题（超长 / 形状错 / 被内容策略拦）⇒ 账号是健康的，**一律不罚**。
    // 这条必须在配额判断之前：11115「prompt is too long」的字样里也带 "too long"，
    // 被后面那些宽松的关键词匹配到就会误锁一个健康账号。
    if is_request_fault(body_hint) {
        return None;
    }

    // ★★ 额度 / 频率耗尽：**按上游给的重置时间**冷却，不能一律 60 秒。
    //
    // 实测两种文案：
    //   Trae `6804`：「您的使用量已超出频率限制，将在 2026-10-24 22:04:42 UTC+8 重置」
    //   WorkBuddy 429：「您的使用量已超出频率限制，将在 2026-10-25 11:12:02 UTC+8 重置，
    //                    您也可以切换其他模型继续使用。 (01a16cf7…/71e874b5-…)」
    // 都是**当日额度用完**，60 秒后再试必然还是 429。以前按 429 记 60 秒，
    // 于是「自动换号」在第一轮之后又回到这个号，用户看到的就是「说好的换号呢，
    // 预览还选它」（2026-10-24 用户实测两次）。
    //
    // 判据放宽成「能解析出重置时刻就当额度耗尽」：不再挑文案里的关键词，
    // 上游换个说法（`将于…` / JSON `resetTime`）也不会退化成 60 秒。
    // ★ Qoder 额度耗尽是 **403 + code 112 + pricingUrl**（2026-11-06 实测）：
    //   {"code":"112","message":"{\"pricingUrl\":\"https://qoder.com.cn/pricing?client=qoder\"}"}
    // 它一个「额度」字样都没有，会掉进下面的 `403 => auth_dead`（锁 30 分钟 +
    // 界面显示「凭据失效」，用户以为要去重新登录）—— 实际只是这个号用完了。
    let qoder_exhausted = hint.contains("\"code\":\"112\"")
        || hint.contains("pricingurl")
        || hint.contains("pricing?client=");
    if qoder_exhausted {
        return Some((next_reset_window(now), "balance_exhausted"));
    }

    let quota_words = hint.contains("6804")
        || hint.contains("频率限制")
        || body_hint.contains("使用量已超出")
        || body_hint.contains("额度不足")
        || body_hint.contains("额度已用完")
        || body_hint.contains("余额不足")
        || hint.contains("quota exceeded");
    if let Some(until) = reset_at_from_hint(body_hint) {
        if quota_words || matches!(http_status, 402 | 429) {
            return Some((until, "balance_exhausted"));
        }
    }
    if quota_words {
        // 说了额度但没说什么时候恢复：按 1 小时兜底（绝不编一个精确时间出来）。
        return Some((now + 60 * 60_000, "balance_exhausted"));
    }

    // ★ WorkBuddy `11128 Illegal API invocation from an unapproved channel`：
    // 上游按**频道/账号**校验，换一份同样的请求体、换一个号就正常（2026-10-26 真机探针
    // 7 种请求形状全部 200，只有这条错误凭空出现）。所以它是**账号级**判据：
    // 记 10 分钟整号冷却（`auth_dead` 会锁整个号），期间直接跳过它、自动换号。
    //
    // 为什么不记更长（比如 30 分钟，与 401 一致）：万一是「请求形状」引起的，
    // 一次长锁会把本来好好的号封半小时；10 分钟足够躲过一轮，也不会长期误伤。
    if hint.contains("11128") || hint.contains("unapproved channel") {
        return Some((now + 10 * 60_000, "auth_dead"));
    }

    // ★ WorkBuddy 风控拒绝（11140 / 11141）：上游按**身份/设备/行为**判定请求异常，
    // 它和 11128 的本质区别是 —— 11128 换个号就正常，风控拒绝**换号也救不了**，
    // 而且换号只会把「上游正在观察哪些请求可疑」的信号扩散到池里其它健康账号
    // （同类项目 dsh-xdpool 的口径：`11140/11141 → risk_blocked` 冷却 12h、
    // 不换号、不记 credentialDead）。冷却记录的是这个号暂时别去撞。
    if is_risk_blocked(body_hint) {
        return Some((now + RISK_BLOCK_COOLDOWN_MS, "risk_blocked"));
    }

    match http_status {
        0 => Some((now + 60_000, "transient")),
        401 | 403 => Some((now + 30 * 60_000, "auth_dead")),
        402 => Some((next_reset_window(now), "balance_exhausted")),
        429 => Some((now + 60_000, "rate_limited")),
        500..=599 => Some((now + 60_000, "transient")),
        _ => None,
    }
}

/// 冷却键：`{账号key}` = 整号级（凭据死 / 传输炸）；`{账号key}@{模型}` = 只锁这个模型。
///
/// 抄自 changexbc/workbuddy-switch 的台账口径：它的键是 `(账号, 模型)`。
/// 我们额外保留整号级 —— 401 / 网络错跟模型无关，锁整个号才对。
fn cooldown_key(key: &str, model: Option<&str>) -> String {
    match model {
        Some(m) if !m.trim().is_empty() => format!("{key}@{}", m.trim()),
        _ => key.to_string(),
    }
}

/// 条目当前是否在冷却中。
///
/// `model` 为 `Some` 时同时认「该模型的冷却」和「整号冷却」，取较晚的那个 ——
/// 两个都指向同一个事实：这个号现在接不了这个请求。
pub fn cooling_until(key: &str, model: Option<&str>) -> Option<i64> {
    let now = now_ms();
    let Ok(m) = cooldowns().lock() else {
        return None;
    };
    let get = |k: String| -> Option<i64> {
        m.get(&k)
            .copied()
            .filter(|(until, _)| *until > now)
            .map(|(until, _)| until)
    };
    let whole = get(key.to_string());
    match model {
        Some(name) => match (whole, get(cooldown_key(key, Some(name)))) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        },
        None => whole,
    }
}

/// 冷却的**原因类别**（与 `classify` 的返回值同源，别再各写一套）。
pub fn cooling_kind(key: &str, model: Option<&str>) -> Option<&'static str> {
    let now = now_ms();
    let m = cooldowns().lock().ok()?;
    let pick = |k: String| -> Option<&'static str> {
        m.get(&k).filter(|(until, _)| *until > now).map(|(_, kind)| *kind)
    };
    match model {
        Some(name) => pick(cooldown_key(key, Some(name))).or_else(|| pick(key.to_string())),
        None => pick(key.to_string()),
    }
}

/// 某账号所有**模型级**限额（界面展示「哪些模型要等到几点」）。
pub fn model_limits(key: &str) -> Vec<ModelLimit> {
    let now = now_ms();
    let prefix = format!("{key}@");
    let Ok(m) = cooldowns().lock() else {
        return Vec::new();
    };
    let mut out: Vec<ModelLimit> = m
        .iter()
        .filter(|(k, _)| k.starts_with(&prefix))
        .filter(|(_, (until, _))| *until > now)
        .map(|(k, (until, kind))| ModelLimit {
            model: k[prefix.len()..].to_string(),
            reset_at: *until,
            kind: (*kind).to_string(),
        })
        .collect();
    // 最早解锁的排前面（最有行动价值）—— 与参考实现的排序一致。
    out.sort_by_key(|l| l.reset_at);
    out
}

pub fn now_ms_pub() -> i64 {
    now_ms()
}

/// 记录最后一次上游错误（给「积分共享」页展示：谁、何时、为什么被冷却）。
pub fn mark_last_error(key: &str, message: &str, kind: &str, seconds_left: i64) {
    let Ok(mut m) = cooldowns().lock() else { return };
    m.insert(
        format!("{key}#err"),
        (
            now_ms() + seconds_left * 1000,
            // 以前这里只认 auth_dead、其余一律 transient —— 于是界面上
            // 「额度用完」和「网络抖一下」长得一模一样，用户没法判断该不该换号。
            kind_static(kind),
        ),
    );
    if let Ok(mut g) = LAST_ERROR.get_or_init(|| Mutex::new(String::new())).lock() {
        *g = format!("{key}｜{kind}｜{seconds_left}s｜{message}");
    }
}

static LAST_ERROR: OnceLock<Mutex<String>> = OnceLock::new();

/// 最后一次上游错误（`None` = 还没发生过）。
pub fn last_error() -> Option<String> {
    let g = LAST_ERROR.get_or_init(|| Mutex::new(String::new())).lock().ok()?;
    (!g.is_empty()).then(|| g.clone())
}

/// 冷却中的条目排到最后；`usable` 不动（冷却不等于账号坏了，界面要能看到）。
///
/// `model` = 当前要用的模型：给了就按「整号冷却 或 该模型冷却」算有效冷却，
/// 这样「只在这个模型上被限」的号会被排到后面，而它在别的模型上仍然能用。
fn with_cooldowns(mut entries: Vec<PoolEntry>, model: Option<&str>) -> Vec<PoolEntry> {
    let disabled = disabled_keys();
    for e in entries.iter_mut() {
        e.open = !disabled.contains(&e.key);
        e.cooldown_until = cooling_until(&e.key, model);
        e.cooldown_kind = cooling_kind(&e.key, model).map(str::to_string);
        e.limited_models = model_limits(&e.key);
    }
    entries.sort_by(|a, b| {
        a.cooldown_until
            .unwrap_or(0)
            .cmp(&b.cooldown_until.unwrap_or(0))
            .then_with(|| b.usable.cmp(&a.usable))
    });
    entries
}

// ---------------------------------------------------------------- Qoder

fn qoder_entries() -> Vec<PoolEntry> {
    let Ok(list) = qoder_accounts::list_all() else {
        return Vec::new();
    };
    list.into_iter()
        .map(|a: QoderAccount| {
            let usable = a.is_usable();
            PoolEntry {
                key: format!("qoder:{}", a.id),
                product: "qoder".into(),
                scope: format!("qoder-{}", a.region.as_str()),
                label: a.label(),
                remaining: a.credits,
                expires_at: a.credits_expire_at,
                usable,
                open: true,
                cooldown_until: None,
                cooldown_kind: None,
                limited_models: Vec::new(),
                reason: if usable {
                    None
                } else if a.disabled {
                    Some("已停用｜到账号页重新启用该账号".into())
                } else {
                    Some("还没有凭据｜用「扫码添加账号」重新授权，或「导入账号包」搬一份进来".into())
                },
            }
        })
        .collect()
}

// ---------------------------------------------------------------- WorkBuddy

/// 从 0.3.4 已有的额度缓存里取 WorkBuddy 的「剩余 / 积分到期」。
///
/// 缓存由账号页的「查额度」写（`workbuddy_credits`），这里**只读**。
/// 取不到就返回空表 —— 池子里仍然显示「未知」，绝不填 0。
fn workbuddy_credit_map() -> std::collections::BTreeMap<String, (Option<f64>, Option<i64>)> {
    let mut out = std::collections::BTreeMap::new();
    let v = crate::modules::workbuddy_credits::cached();
    let Some(list) = v.get("accounts").and_then(Value::as_array) else {
        return out;
    };
    for item in list {
        if item.get("ok").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let remaining = item.get("totalRemaining").and_then(Value::as_f64);
        // `soonestExpireAt` 是上游算好的「最早作废时间」，比我们自己扫 activeResources 可靠。
        let expires = item.get("soonestExpireAt").and_then(Value::as_i64);
        // ⚠️ 账号信息嵌在 `account` 里（不是条目顶层）——踩过一次：顶层取 uid 恒为 None，
        //    结果池子里永远匹配不上、全显示「未知」。
        let Some(acc) = item.get("account") else {
            continue;
        };
        for key in ["uid", "id"] {
            if let Some(k) = acc.get(key).and_then(Value::as_str) {
                if !k.is_empty() {
                    out.insert(k.to_string(), (remaining, expires));
                }
            }
        }
    }
    out
}

fn workbuddy_entries() -> Vec<PoolEntry> {
    let path: PathBuf = store_dir().join("workbuddy-accounts.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(list) = v.get("accounts").and_then(Value::as_array) else {
        return Vec::new();
    };

    let credits = workbuddy_credit_map();

    list.iter()
        .filter_map(|item| {
            let uid = item.get("uid").and_then(Value::as_str)?.to_string();
            let acc_id = item.get("id").and_then(Value::as_str).unwrap_or_default();
            let domain = item.get("domain").and_then(Value::as_str).unwrap_or_default();
            let scope = if domain.contains("cn") { "wb-cn" } else { "wb-global" };
            let label = item
                .get("nickname")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&uid)
                .to_string();
            let token = item
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or_default();
            // 额度到期优先于「登录态到期」——「谁先过期用谁」比的是积分。
            let token_expires = item.get("expiresAt").and_then(Value::as_i64);
            let credit = credits.get(&uid).or_else(|| credits.get(acc_id));
            let remaining = credit.and_then(|c| c.0);
            let expires_at = credit.and_then(|c| c.1).or(token_expires);
            let now = qoder_accounts::now_ms();
            let expired = expires_at.map(|t| t <= now).unwrap_or(false);
            // ★ 服务端已作废的凭据：`exp` 还在未来（被踢下线时不会改 exp），
            //   但这种号切过去必然 401 ⇒ 不能算「可用」（真机：130****9226 到期 21 天后却已失效）。
            //   结论保留 7 天；过期后允许重新验证一次（用户可能已经重新登录过）。
            let auth_error = item
                .get("authError")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let auth_error_at = item.get("authErrorAt").and_then(Value::as_i64).unwrap_or(0);
            let revoked = auth_error.is_some() && now - auth_error_at < 7 * 86_400_000;
            let usable = !token.trim().is_empty() && !expired && !revoked;
            Some(PoolEntry {
                key: format!("workbuddy:{uid}"),
                product: "workbuddy".into(),
                scope: scope.into(),
                label,
                remaining,
                expires_at,
                usable,
                open: true,
                cooldown_until: None,
                cooldown_kind: None,
                limited_models: Vec::new(),
                reason: if usable {
                    None
                } else if revoked {
                    Some(format!(
                        "{}，需重新登录",
                        auth_error.unwrap_or("登录态已被服务端作废")
                    ))
                } else if expired {
                    Some("登录态已过期｜重新登录该账号后重试".into())
                } else {
                    Some("还没有凭据｜用「扫码添加账号」重新授权，或「导入账号包」搬一份进来".into())
                },
            })
        })
        .collect()
}

// ---------------------------------------------------------------- Trae

/// 一个 Trae 账号**真正能被网关使用**的凭据（唯一出口）。
///
/// ⚠️⚠️ 这张结构存在的理由，是 2026-10-26 的一次真实事故：
/// 积分池判断「这个号能不能用」看的是 `oauth.json` 里有没有 `privateKeyPEM`，
/// 而真正发请求要的是 `User/globalStorage/storage.json` 里能解开的 `iCubeAuthInfo`
/// —— **两个判据不同源**。于是池子把「有私钥但没有登录态」的号当成可用、按紧迫度选中，
/// 发出去却 502「找不到账号 xxx 的可用登录态」，连换 3 个号全失败。
///
/// 更隐蔽的一层：**uid 解析也有两套**。池子用「meta → profile → 解 JWT → 目录名」四段回退，
/// 而旧的 `trae_cred` 只认 meta/oauth.id；`solo-cn/oauth_717036` 的 meta 里没有
/// `verified_uid`，池子能解出 842681600717036，发送端却解不出 ⇒ 按 uid 找不到。
///
/// 所以现在只留**一个**函数：uid + jwt + 设备标识一起给，池子和发送端都只认它。
pub struct TraeLogin {
    pub uid: String,
    pub jwt: String,
    pub device_id: String,
    pub machine_id: String,
    /// 账号目录（取 profile.json 算额度/到期用）。
    pub dir: std::path::PathBuf,
}

/// 扫 vault 下所有 Trae 账号目录（`trae-cn` / `solo-cn`）。
fn trae_vault_dirs() -> Vec<std::path::PathBuf> {
    let vault = store_dir().join("trae").join("vault");
    let mut dirs = Vec::new();
    // ⚠️ 2026-10-26 用户决定：**弃用 solo-cn**，网关只认 trae-cn。
    // 老机器上可能还留着 solo-cn 目录，但它的账号与 trae-cn 是同一批（uid 相同），
    // 两边都扫只会让同一个号出现两次、并让「按 uid 取凭据」取到缺 meta 的那一份。
    for client in ["trae-cn"] {
        let Ok(rd) = std::fs::read_dir(vault.join(client)) else {
            continue;
        };
        for e in rd.flatten() {
            if e.path().is_dir() {
                dirs.push(e.path());
            }
        }
    }
    dirs
}

/// 解析某个账号目录的 uid（四段回退，顺序不能乱）。
///
/// ⚠️ 这个顺序就是池子原来那套：`meta.verified_uid` → `profile.user_id` →
/// 从 `storage.json` 的 JWT 里取 → 目录名兜底。**发送端必须用同一个结果**，
/// 否则「池子按 uid 选中的号」在发送端找不到（2026-10-26 的事故）。
fn trae_dir_uid(dir: &std::path::Path) -> String {
    let meta = read_json(&dir.join("meta.json"));
    let profile = read_json(&dir.join("profile.json"));
    let oauth = read_json(&dir.join("oauth.json"));
    meta.as_ref()
        .and_then(|v| v.get("verified_uid"))
        .and_then(|v| {
            v.as_i64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_string))
        })
        .or_else(|| {
            // ⚠️ `user_id` 在真实 profile.json 里有**两种类型**：数字（`925158341882023`）
            // 和字符串（同一份文件被不同版本写成 `"925158341882023"`）。
            // 原来只认 `as_i64`，字符串就会被跳过、一路掉到目录名兜底
            // （实测 `oauth_882023` 因此变成 `trae:oauth_882023`，与账号页的 uid 对不上）。
            profile
                .as_ref()
                .and_then(|v| v.get("user_id"))
                .and_then(|v| {
                    v.as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(str::to_string))
                })
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            oauth
                .as_ref()
                .and_then(|v| v.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| uid_from_storage(dir))
        .unwrap_or_else(|| {
            dir.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        })
}

/// 一个账号目录能否产出可用凭据 ⇒ `Some(TraeLogin)`。
///
/// `None` 的三种原因（都算「不可用」，但界面要把原因说清）：
/// 没有 `storage.json` / 里面没有 `iCubeAuthInfo://icube.cloudide` / 解得开但 token 空。
pub fn trae_vault_login(dir: &std::path::Path) -> Option<TraeLogin> {
    let oauth = read_json(&dir.join("oauth.json"));
    let storage = read_json(&dir.join("User").join("globalStorage").join("storage.json"))?;
    let enc = storage
        .get("iCubeAuthInfo://icube.cloudide")
        .and_then(Value::as_str)?;
    let auth = crate::modules::trae_km::decrypt_km_json(enc)?;
    let token = auth.get("token").and_then(Value::as_str)?;
    let jwt = crate::modules::trae_km::strip_cloud_prefix(token).to_string();
    if jwt.is_empty() {
        return None;
    }
    Some(TraeLogin {
        uid: trae_dir_uid(dir),
        jwt,
        // ⚠️ 真实 `oauth.json` 里 `deviceId` 是**字符串**（`"2081789759006043"`）。
        // 原来只认 `as_i64` ⇒ 一直取到空串 ⇒ `x-device-id` 头是空的。
        // 上游对这个头有要求（缺了会回 9004 一类），空着发出去等于白撞。
        device_id: oauth
            .as_ref()
            .and_then(|v| v.get("deviceId"))
            .and_then(|v| {
                v.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(str::to_string))
            })
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
        machine_id: oauth
            .as_ref()
            .and_then(|v| v.get("machineId"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        dir: dir.to_path_buf(),
    })
}

/// 全部**可用**的 Trae 登录态（按 uid 去重，先出现的优先）。
pub fn trae_logins() -> Vec<TraeLogin> {
    let mut out: Vec<TraeLogin> = Vec::new();
    for dir in trae_vault_dirs() {
        let Some(login) = trae_vault_login(&dir) else {
            continue;
        };
        if out.iter().any(|x| x.uid == login.uid) {
            continue;
        }
        out.push(login);
    }
    out
}

fn trae_entries() -> Vec<PoolEntry> {
    let now = qoder_accounts::now_ms();
    let mut out: Vec<PoolEntry> = Vec::new();

    // ⚠️ 目录枚举与凭据判定都走 `trae_vault_dirs` / `trae_vault_login`
    // （solo-cn 已弃用，见 `trae_vault_dirs` 的注释）。
    //
    // 2026-10-26 事故复盘：这里原来自己再枚举一遍 vault、自己 match 客户端名、
    // 自己判断「有没有凭据」，与发送端各有一套 ⇒ 池子选中了发不出去的号，
    // 网关连换 3 个号全 502。**枚举、uid、凭据三者现在都只有一个出口。**
    for dir in trae_vault_dirs() {
        let profile = read_json(&dir.join("profile.json"));
        let oauth = read_json(&dir.join("oauth.json"));

        let uid = trae_dir_uid(&dir);

        let label = profile
            .as_ref()
            .and_then(|v| v.get("screen_name"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Trae {uid}"));

        let remaining = profile
            .as_ref()
            .and_then(|v| v.get("credits"))
            .and_then(Value::as_f64)
            .map(|v| (v * 100.0).round() / 100.0);

        // ⚠️ 只算**有余额**的包：`credit_packs` 里混着大量已经用完的空包（remaining=0），
        // 它们的 `expire_at` 常常就在几小时后 —— 取最小值会把「已用完的包明天过期」
        // 显示成「这个账号的积分 10 小时后到期」（用户实测对不上）。
        let expires_at = profile
            .as_ref()
            .and_then(|v| v.get("credit_packs"))
            .and_then(Value::as_array)
            .and_then(|packs| {
                packs
                    .iter()
                    .filter(|p| p.get("remaining").and_then(Value::as_f64).unwrap_or(0.0) > 0.0)
                    .filter_map(|p| p.get("expire_at").and_then(Value::as_i64))
                    .min()
            })
            .or_else(|| {
                oauth
                    .as_ref()
                    .and_then(|v| v.get("expiredAt"))
                    .and_then(Value::as_str)
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|t| t.timestamp_millis())
            });

        // ⚠️⚠️ 「可用」必须等于「**真能发出去**」。
        // 旧判据是「oauth.json 里有 privateKeyPEM」—— 那只是**签名私钥**，
        // 真正发请求要的是 storage.json 里能解开的 jwt。实测 `oauth_717036`
        // 有私钥却解不出登录态 ⇒ 池子把它当可用、按紧迫度选中、发出去 502。
        let has_cred = trae_vault_login(&dir).is_some();
        let expired = expires_at.map(|t| t <= now).unwrap_or(false);

        out.push(PoolEntry {
            key: format!("trae:{uid}"),
            product: "trae".into(),
            scope: "trae-cn".into(),
            label,
            remaining,
            expires_at,
            usable: has_cred && !expired,
            open: true,
            reason: if !has_cred {
                Some("缺少可用登录态｜到 Trae 账号页用「扫码添加账号」重新授权这个账号".into())
            } else if expired {
                Some("积分已过期｜重新登录该账号刷新额度，或换用其它账号".into())
            } else {
                None
            },
            cooldown_until: None,
            cooldown_kind: None,
            limited_models: Vec::new(),
        });
    }
    // 同一个 uid 可能出现在多个目录（历史遗留的 solo-cn 副本）：按 uid 去重，
    // 保留剩余更高的一条。
    out.sort_by(|a, b| {
        b.remaining
            .partial_cmp(&a.remaining)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut seen = std::collections::BTreeSet::new();
    out.retain(|e| seen.insert(e.key.clone()));
    out
}


/// 从 `storage.json` 的登录态里解出 JWT，再取 uid。
///
/// 只在 meta / profile 都拿不到 uid 时用；解不开就返回 None（调用方回退目录名）。
fn uid_from_storage(dir: &std::path::Path) -> Option<String> {
    let storage = read_json(&dir.join("User").join("globalStorage").join("storage.json"))?;
    let enc = storage
        .get("iCubeAuthInfo://icube.cloudide")
        .and_then(Value::as_str)?;
    let auth = crate::modules::trae_km::decrypt_km_json(enc)?;
    let token = auth.get("token").and_then(Value::as_str)?;
    let trimmed = crate::modules::trae_km::strip_cloud_prefix(token);
    crate::modules::trae_km::jwt_user_id(trimmed)
}

fn read_json(path: &std::path::Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

// ---------------------------------------------------------------- 选号

/// 一次选号的结果（给界面预览，也供网关内部使用）。
#[derive(Debug, Clone, Serialize)]
pub struct Selection {
    pub model: String,
    /// 这次允许的作用域（带前缀时只有一个）。
    pub candidates: Vec<String>,
    pub picked: Option<PoolEntry>,
    /// 为什么没选出来。
    pub reason: Option<String>,
}

/// 模型名 → 候选作用域。
///
/// - 带 `作用域:` 前缀：**只认那一个**（锁死，不会被紧迫度带走）
/// - 裸模型名：查 `models.json`（`{"trae-cn":["glm-5"]}`），返回所有提供它的作用域
/// 作用域**短别名**（用户手打友好）：
/// `trae` → `trae-cn`、`wb` → `wb-cn`、`qoder` → `qoder-cn`；
/// 国际版用 `-g` 后缀：`trae-g` / `wb-g` / `qoder-g`。
///
/// 全称永远有效；别名只是省打字，且**必须在解析前缀时归一化**，
/// 否则 `wb:glm-5.3` 会被当成未知作用域。
pub fn scope_alias(scope: &str) -> &str {
    match scope {
        "trae" => "trae-cn",
        "trae-g" => "trae-global",
        "wb" => "wb-cn",
        "wb-g" => "wb-global",
        "qoder" => "qoder-cn",
        "qoder-g" => "qoder-global",
        other => other,
    }
}

/// 明确由某一家产品**专有**的模型：归一化名 → 允许的作用域。
///
/// 为什么要在目录之外再钉一遍：模型目录由 GitHub 同步 + 本机扫描/手动添加，
/// 一旦清单里被写进别家作用域，`deepseek-v4.1-flash-1214` 这种 Trae 专有模型
/// 在 Trae 账号池失败时就会被轮询到 WorkBuddy 账号池 —— 上游必然回
/// `11102 model not found`，既浪费请求，又可能因错误请求把正常账号拉进冷却。
/// （2027-01-01 用户明确要求：Trae 专有模型失败后不得跨到 WorkBuddy 账号池。）
///
/// 只列真正跨产品不共用的模型；共用的同名模型（如 `deepseek-v4.1-flash`）不在此表，
/// 继续按目录允许跨产品选号。
const EXCLUSIVE_MODEL_SCOPES: &[(&str, &[&str])] = &[
    ("deepseekv41flash1214", &["trae-cn"]),
];

/// 查模型是否被限定在固定作用域（仅归一化名精确命中；共用/未知模型返回 None）。
fn exclusive_scopes_for(model: &str) -> Option<&'static [&'static str]> {
    let want = normalize_model_key(model);
    EXCLUSIVE_MODEL_SCOPES
        .iter()
        .find(|(name, _)| *name == want)
        .map(|(_, scopes)| *scopes)
}

pub fn resolve_scopes(model: &str) -> Result<(String, Vec<String>), String> {
    let model = model.trim();
    if model.is_empty() {
        return Err("模型名不能为空".into());
    }
    if let Some((ns, rest)) = model.split_once(':') {
        let ns = scope_alias(ns.trim());
        if rest.trim().is_empty() {
            return Err(format!("{ns} 后面没有模型名"));
        }
        if !is_known_scope(ns) {
            return Err(format!(
                "未知作用域 {ns}（可用：trae-cn / trae-global / wb-cn / wb-global / qoder-cn / qoder-global，\
                 或短别名 trae / trae-g / wb / wb-g / qoder / qoder-g）"
            ));
        }
        let bare = rest.trim().to_string();
        // ① 专有模型硬约束：如 deepseek-v4.1-flash-1214 只能走 trae-cn，
        //    任何别家前缀（例如 `wb:`）一律拒绝，绝不落进别家账号池。
        if let Some(allowed) = exclusive_scopes_for(&bare) {
            if !allowed.iter().any(|s| *s == ns) {
                return Err(format!(
                    "模型 {bare} 是 {} 专有模型，不能使用 {ns} 账号池（已拒绝，不会轮询到其他产品）",
                    allowed.join(" / ")
                ));
            }
        }
        // ② 目录校验：模型确实存在于目录、但不在前缀指定的作用域里 ⇒ 拒绝。
        //    防止「Trae 专有模型失败后，客户端/调用方改带 wb: 前缀重试」把请求送进
        //    WorkBuddy 账号池（上游只回 11102 模型不存在，却会污染池子/冷却）。
        //    目录里完全没有的未知模型仍放行（允许用户用 `作用域:新模型名` 试新模型）。
        let rows = crate::modules::gateway_models::catalog_rows(None);
        let (_canon, present) = match_scopes_in_rows(&rows, &bare);
        if !present.is_empty() && !present.iter().any(|s| s == ns) {
            return Err(format!(
                "模型 {bare} 不在 {ns} 的模型清单里（仅支持 {}），已拒绝：不会改派到其他产品的账号池",
                present.join(" / ")
            ));
        }
        return Ok((bare, vec![ns.to_string()]));
    }

    let catalog = catalog();
    if catalog.is_empty() {
        return Err(
            "模型目录为空：请在 ~/.twin-switch/models.json 里登记（例如 {\"trae-cn\":[\"glm-5\"]}），\
             或写成 作用域:模型"
                .into(),
        );
    }
    // 清单三元组（作用域 / 代号 / 公开名）—— 与界面分组、`/v1/models` 同一个出口。
    // Qoder 的公开名是客户端里显示的名字（`GLM-5.3`），代号 `gmodel` 不外露。
    let rows = crate::modules::gateway_models::catalog_rows(None);
    let (canonical, mut scopes) = match_scopes_in_rows(&rows, model);
    if scopes.is_empty() {
        let known = rows
            .iter()
            .map(|(scope, _, public)| format!("{scope}:{public}"))
            .collect::<Vec<_>>()
            .join("、");
        return Err(format!("模型 {model:?} 不在模型目录里。已知：{known}"));
    }
    // 专有模型硬约束：即使目录里（GitHub 同步/手动添加/本机扫描）被写进了别的作用域，
    // 也只允许派到归属作用域（例如 1214 只认 trae-cn），失败换号也只在它自己的池子里。
    let lookup_name = canonical.clone().unwrap_or_else(|| model.to_string());
    if let Some(allowed) = exclusive_scopes_for(&lookup_name) {
        scopes.retain(|s| allowed.iter().any(|a| a == s));
        if scopes.is_empty() {
            return Err(format!(
                "模型 {lookup_name} 是 {} 专有模型，当前候选作用域里没有它（不会派到其他产品账号池）",
                allowed.join(" / ")
            ));
        }
    }
    Ok((canonical.unwrap_or_else(|| model.to_string()), scopes))
}

/// 按模型名在一份目录行里找候选作用域（纯函数，单测直接喂合成行）。
///
/// 三层匹配**取并集**，不再「先命中哪层就停」：
/// - ① 代号精确匹配（`glm-5.3`）
/// - ② 公开名精确匹配（Qoder 的 `GLM-5.3`）
/// - ③ 归一化指纹匹配（大小写 / 连字符差异，`GLM-5.3` ⇔ `glm-5.3`）
///
/// 为什么必须并集（issue #37）：Qoder 对外叫 `GLM-5.3`（公开名大写），Trae / WorkBuddy
/// 的代号是 `glm-5.3`。以前 ② 命中 Qoder 就 return，只留 `qoder-cn`；用户账号库里早已
/// 没有 Qoder 号时，预览/网关就恒报「候选作用域 qoder-cn 里没有可用账号」，哪怕
/// Trae / WorkBuddy 账号都好好的。同名的模型本来就该跨产品选号（裸名规则），
/// 不能因为某一家展示名正好大小写不同就把候选池缩成一家。
///
/// 返回 `(规范名, 作用域列表)`；规范名仅用于展示与日志，发上游前仍按作用域各自
/// 做 `upstream_model` 转换（Qoder `GLM-5.3` → `gmodel`，Trae `GLM-5.3` → `glm-5.3`）。
fn match_scopes_in_rows(
    rows: &[(String, String, String)],
    model: &str,
) -> (Option<String>, Vec<String>) {
    let mut scopes: Vec<String> = Vec::new();
    let mut canonical: Option<String> = None;
    let mut push = |scope: &str, canonical_candidate: Option<String>| {
        if !scopes.iter().any(|s| s == scope) {
            scopes.push(scope.to_string());
        }
        if canonical.is_none() {
            if let Some(c) = canonical_candidate {
                canonical = Some(c);
            }
        }
    };

    // ① 代号精确匹配
    for (scope, code, public) in rows {
        if code == model {
            push(scope, Some(public.clone()));
        }
    }
    // ② 公开名精确匹配（Qoder 客户端里那个名字）
    for (scope, _, public) in rows {
        if public == model {
            push(scope, Some(model.to_string()));
        }
    }
    // ③ 归一化命中（大小写 / 连字符差异；无论前面是否命中都要并入，见函数注释）
    let want = normalize_model_key(model);
    if !want.is_empty() {
        for (scope, code, public) in rows {
            if normalize_model_key(code) == want || normalize_model_key(public) == want {
                push(scope, Some(public.clone()));
            }
        }
    }
    scopes.sort();
    scopes.dedup();
    (canonical, scopes)
}

/// 模型名的归一化指纹：只留字母数字并小写。
///
/// 用途：用户从客户端抄来的名字和上游清单常差在大小写或连字符上 ——
/// `DeepSeek-V4-Flash` / `deepseek_v4_flash` / `deepseek-v4-flash` 应该被认成同一个。
///
/// ⚠️ 界面（`GatewayPage.tsx` 的分组）抄的是同一条规则 —— 改这里必须同步改前端，
/// 否则「通用模型」里会出现两个只差大小写的同名条目。
pub fn normalize_model_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn is_known_scope(s: &str) -> bool {
    matches!(
        s,
        "wb-cn" | "wb-global" | "trae-cn" | "trae-global" | "qoder-cn" | "qoder-global"
    )
}

/// 读模型目录（空 = 没登记）。
///
/// ⚠️ 唯一出口是 `gateway_models::load_effective()`：`models.json` 已升级成
/// `defaults` + `user` 两段（GitHub 同步只覆盖前者、用户手动添加的永不覆盖），
/// 这里不能再自己解析那份文件 —— 否则用户加的模型会被静默忽略。
pub fn catalog() -> Vec<(String, Vec<String>)> {
    crate::modules::gateway_models::load_effective()
        .into_iter()
        .collect()
}

/// 选号：在候选作用域里挑**最紧迫且可用**的一个。
pub fn preview(model: &str) -> Result<Selection, String> {
    let (bare, scopes) = resolve_scopes(model)?;
    let mut pool = usable();
    let now = now_ms();
    // 同 `ordered_candidates`：预览必须按**这个模型**的有效冷却挑，否则会给用户
    // 展示一个「其实用不了」的号（2026-10-24 用户实测：预览还显示被限制的账号）。
    for e in pool.iter_mut() {
        e.cooldown_until = cooling_until(&e.key, Some(&bare));
        e.limited_models = model_limits(&e.key);
    }
    // 冷却中的放最后（不是排除：全部在冷却时宁可等最早解冻的，也别误报「没有账号」）。
    let mut candidates: Vec<&PoolEntry> = pool.iter().filter(|e| scopes.contains(&e.scope)).collect();
    candidates.sort_by(|a, b| {
        a.cooldown_until
            .unwrap_or(0)
            .cmp(&b.cooldown_until.unwrap_or(0))
    });
    let picked = candidates
        .iter()
        .find(|e| e.cooldown_until.unwrap_or(0) <= now)
        .or_else(|| candidates.first())
        .cloned()
        .cloned();
    let reason = if picked.is_none() {
        Some(format!("候选作用域 {} 里没有可用账号", scopes.join(" / ")))
    } else {
        picked
            .as_ref()
            .filter(|p| p.cooldown_until.unwrap_or(0) > now)
            .map(|p| {
                let until = p.cooldown_until.unwrap_or(0);
                format!(
                    "{} 正在冷却（{} 秒后解冻），这次只能先用它；换号会优先挑别的账号",
                    p.label,
                    ((until - now) / 1000).max(0)
                )
            })
    };
    Ok(Selection { model: bare, candidates: scopes, picked, reason })
}

/// **一个请求内的换号顺序**：同 [`preview`] 的排序，但返回**全部**候选账号。
///
/// 为什么需要它：`preview` 只给「这一次挑谁」。而实际上游会临时拒绝某个账号
/// （最典型的就是 Trae 的 `HTTP 429 / code 6804「使用量已超出频率限制」`，
/// 以及某个号的额度当天耗尽）—— 这时**同一个请求**就该换下一个号继续，
/// 而不是把 429 原样抛给用户让他手动再点一次。
///
/// 排序：**没在冷却的在前**（同组内保持 `snapshot()` 的紧迫度顺序），
/// 冷却中的排后面兜底 —— 全在冷却时仍然会试（宁可用最早解冻的，也别直接报「没有账号」）。
pub fn ordered_candidates(model: &str) -> Result<Vec<PoolEntry>, String> {
    let (bare, scopes) = resolve_scopes(model)?;
    let now = now_ms();
    let mut out: Vec<PoolEntry> = usable()
        .into_iter()
        .filter(|e| scopes.contains(&e.scope))
        // ⚠️ **已知余额 <= 0 的号不再参与派单**。
        //
        // 为什么必须在这里拦、不能靠失败后换号：Qoder 的流是**懒打开**的
        // （`qoder_stream` 把 open 塞进闭包，等响应体被 poll 时才真发请求），
        // 上游的「额度用完 403」因此发生在**已经决定用这个号之后** ——
        // 那时字节都开始往客户端走了，换号这条路已经断了（2026-11-06 实测：
        // 一个 0 分号被选中，旁边还有 1600 分的号干看着，failovers=0 直接失败）。
        //
        // 余额未知（None）不能排除：没查过 ≠ 没钱。
        // 阈值用 `<= 0` 而不是保底线：这里只挡「确定一点都没有」的，
        // 更保守的保底由 `usable_above_floor` 负责（那是产品策略，这是正确性）。
        .filter(|e| e.remaining.map(|r| r > 0.0).unwrap_or(true))
        .collect();
    // ⚠️ 必须用**这次请求的模型**重算有效冷却：`usable()` 里算的是整号级，
    // 而「只在这个模型上被限」的号在那里看起来毫无问题，会被排到队首再撞一次。
    for e in out.iter_mut() {
        e.cooldown_until = cooling_until(&e.key, Some(&bare));
        e.limited_models = model_limits(&e.key);
    }
    // stable sort：只按「是否冷却」分组，组内顺序（紧迫度）不变。
    out.sort_by_key(|e| e.cooldown_until.unwrap_or(0) > now);
    Ok(out)
}

/// 某个账号成功过一次 ⇒ 撤掉它的冷却，别让一次偶发失败把它按 60 秒。
///
/// 整号级与该模型的冷却一起撤：既然这一次通了，说明两级的判断都过期了。
pub fn clear_cooldown(key: &str, model: Option<&str>) {
    if let Ok(mut m) = cooldowns().lock() {
        let mut changed = m.remove(key).is_some();
        if let Some(name) = model {
            changed = m.remove(&cooldown_key(key, Some(name))).is_some() || changed;
        }
        if changed {
            persist_cooldowns(&m);
        }
    }
}

/// Qoder 区域 → 作用域字符串（界面展示用）。
pub fn qoder_scope(region: QoderRegion) -> String {
    format!("qoder-{}", region.as_str())
}

#[cfg(test)]
mod qoder_quota_tests {
    use super::*;

    /// Qoder 的额度耗尽长这样：403 + code 112 + pricingUrl，**没有「额度」字样**。
    /// 以前会掉进 `403 => auth_dead`：锁 30 分钟、界面显示「凭据失效」，
    /// 用户跑去重新登录也解决不了（本来只是这个号用完了）。
    #[test]
    fn qoder_403_quota_is_balance_not_auth() {
        let body = r#"{"code":"112","message":"{\"pricingUrl\":\"https://qoder.com.cn/pricing?client=qoder\"}"}"#;
        let (until, kind) = classify(403, body, now_ms()).expect("必须产生冷却");
        assert_eq!(kind, "balance_exhausted", "应判为额度耗尽，不是凭据死");
        assert!(until > now_ms(), "要有一个未来的恢复时间");
    }

    /// 真正的 401 仍然是凭据问题（别把上面那条放宽成「403 一律不罚」）。
    #[test]
    fn real_401_still_means_auth() {
        assert_eq!(classify(401, "unauthorized", now_ms()).unwrap().1, "auth_dead");
    }
}

#[cfg(test)]
mod floor_tests {
    use super::*;

    fn entry(remaining: Option<f64>) -> PoolEntry {
        PoolEntry {
            key: "workbuddy:u1".into(),
            product: "workbuddy".into(),
            scope: "wb-cn".into(),
            label: "u1".into(),
            remaining,
            expires_at: None,
            usable: true,
            open: true,
            reason: None,
            cooldown_until: None,
            cooldown_kind: None,
            limited_models: Vec::new(),
        }
    }

    /// 低于保底线要被排除；额度未知不能排除（没查过 ≠ 没钱）。
    #[test]
    fn below_floor_only_when_known_and_low() {
        assert!(below_floor(&entry(Some(5.0)), 100.0));
        assert!(!below_floor(&entry(Some(150.0)), 100.0));
        assert!(!below_floor(&entry(None), 100.0), "额度未知不该被当成 0");
        // 关掉保底（floor=0）时谁都不算低
        assert!(!below_floor(&entry(Some(0.0)), 0.0));
    }

    /// 「请求本身的问题」不罚账号 —— 这条以前是**碰巧**成立的（4xx 落到 `_ => None`），
    /// 一旦有人把 4xx 纳进冷却范围就会静默开始封号，所以钉死。
    #[test]
    fn request_faults_never_cool_down() {
        for hint in [
            "Trae 上游报错 code 4026: context length has exceeded",
            r#"{"code":11115,"msg":"prompt is too long: 1395254 tokens"}"#,
            r#"{"code":"11101","msg":"Non-stream chat request is currently not supported"}"#,
            "content_filter triggered",
            // Trae 2026-12-26 端点级拒绝：不是凭据失效，也绝不能冷却账号/换号
            r#"Trae 上游返回 HTTP 403：{"code":4011,"message":"access_rejected [U002]"}"#,
            "HTTP 403 access_rejected [U002]",
        ] {
            assert!(is_request_fault(hint), "应判为请求问题：{hint}");
            assert_eq!(
                classify(400, hint, now_ms()),
                None,
                "请求问题不该产生冷却：{hint}"
            );
        }
        // 真实 403 原文（没有 4011 / access_rejected 字样）仍是账号级失败
        assert!(classify(403, "forbidden", now_ms()).is_some());
        assert!(is_endpoint_rejected("access_rejected [U002]"));
        assert!(!is_endpoint_rejected("invalid token"));
    }

    /// 真·账号问题仍要冷却（别把上面的放宽做成「什么都不罚」）。
    #[test]
    fn real_account_faults_still_cool_down() {
        assert!(classify(401, "invalid token", now_ms()).is_some());
        assert!(classify(500, "internal error", now_ms()).is_some());
    }
}

#[cfg(test)]
mod tests {

    /// 回归（2026-10-26 事故）：**有私钥但解不出登录态**的号，积分池必须判为不可用。
    ///
    /// 事故现象：池子按紧迫度选中了 `oauth_717036`（它有 `privateKeyPEM`），
    /// 真正发请求时需要 `storage.json` 里的 jwt，那份解不出来 ⇒ 502
    /// 「找不到账号 842681600717036 的可用 Trae 登录态」，连换 3 个号全失败。
    #[test]
    fn trae_login_requires_decryptable_storage_auth() {
        let dir = std::env::temp_dir().join(format!("trae-login-probe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("User").join("globalStorage")).expect("建目录");
        // 只有签名私钥，没有可解开的授权条目 —— 正是出事的那种号
        std::fs::write(
            dir.join("oauth.json"),
            r#"{"privateKeyPEM":"-----BEGIN PRIVATE KEY-----","deviceId":6200000000000001}"#,
        )
        .expect("写 oauth");
        std::fs::write(
            dir.join("User").join("globalStorage").join("storage.json"),
            r#"{"other":"x"}"#,
        )
        .expect("写 storage");
        assert!(
            trae_vault_login(&dir).is_none(),
            "解不出 jwt 就不许判为可用，否则又会选中一个发不出去的号"
        );

        // 补上能解开的授权条目才可用 —— 但本测试不构造真实密文，
        // 因此只断言「没有条目 ⇒ None」这条硬判据（剩下的由真机验证覆盖）。
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 回归：uid 解析必须与池子/发送端**同一套回退顺序**（meta → profile → oauth.id → 目录名）。
    #[test]
    fn trae_dir_uid_falls_back_in_one_order() {
        let dir = std::env::temp_dir().join(format!("trae-uid-probe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建目录");
        let name = dir.file_name().unwrap().to_string_lossy().to_string();

        // 什么都没有 ⇒ 目录名兜底
        assert_eq!(trae_dir_uid(&dir), name);

        // 只有 oauth.id ⇒ 用 oauth.id
        std::fs::write(dir.join("oauth.json"), r#"{"id":"888800001111"}"#).unwrap();
        assert_eq!(trae_dir_uid(&dir), "888800001111");

        // profile.user_id 优先于 oauth.id
        std::fs::write(dir.join("profile.json"), r#"{"user_id":222233334444}"#).unwrap();
        assert_eq!(trae_dir_uid(&dir), "222233334444", "数字 uid 会被转成字符串");

        // meta.verified_uid 最优先（这才是权威值）
        std::fs::write(dir.join("meta.json"), r#"{"verified_uid":842681600717036}"#).unwrap();
        assert_eq!(trae_dir_uid(&dir), "842681600717036");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 排序：**最早过期的必须排最前**，不能被「默认账号」压过去。
    ///
    /// 这正是 2026-10-26 用户实测的问题：明明有个号积分 11-01 就过期，
    /// 消耗却一直落在当前登录（默认）的那个号上。
    #[test]
    fn soonest_expiry_beats_default_account() {
        let mk = |key: &str, exp: Option<i64>| PoolEntry {
            key: key.to_string(),
            product: "trae".to_string(),
            scope: "trae-cn".to_string(),
            label: key.to_string(),
            remaining: Some(100.0),
            expires_at: exp,
            usable: true,
            open: true,
            reason: None,
            cooldown_until: None,
            cooldown_kind: None,
            limited_models: Vec::new(),
        };
        let mut list = vec![
            // 默认账号：到期最晚
            mk("trae:default", Some(1_800_000_000_000)),
            mk("trae:soon", Some(1_790_000_000_000)),
            mk("trae:none", None),
        ];
        // 与 `snapshot()` 里的比较器同序（这里不依赖磁盘，只验排序规则本身）
        let is_default = |k: &str| k == "trae:default";
        list.sort_by(|a, b| {
            b.usable
                .cmp(&a.usable)
                .then_with(|| {
                    a.urgency()
                        .partial_cmp(&b.urgency())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| is_default(&b.key).cmp(&is_default(&a.key)))
        });
        assert_eq!(list[0].key, "trae:soon", "最早过期的必须排第一");
        assert_eq!(list[1].key, "trae:default", "默认账号只能排在它后面");
        assert_eq!(list[2].key, "trae:none", "没有到期时间的排最后");
    }

    /// 会话粘性：同一段对话查得到、换号后能覆盖；清掉之后查不到。
    #[test]
    fn sticky_binds_and_forgets() {
        let conv = "test-conv-sticky-001";
        sticky_forget(conv);
        assert_eq!(sticky_lookup(conv), None);
        sticky_bind(conv, "trae:aaa");
        assert_eq!(sticky_lookup(conv), Some("trae:aaa".to_string()));
        // 换号 ⇒ 覆盖（以最新为准，不是"保留第一个"）
        sticky_bind(conv, "trae:bbb");
        assert_eq!(sticky_lookup(conv), Some("trae:bbb".to_string()));
        sticky_forget(conv);
        assert_eq!(sticky_lookup(conv), None);
    }

    /// 空键不许写进表（否则会把无关对话粘到同一个号上）。
    #[test]
    fn sticky_ignores_empty() {
        sticky_bind("", "trae:aaa");
        assert_eq!(sticky_lookup(""), None);
        sticky_bind("x", "");
        assert_eq!(sticky_lookup("x"), None);
    }
    use super::*;

    /// 上游文案里的「将在 2026-10-24 22:04:42 UTC+8 重置」要能抠出来 ——
    /// 抠得到才能把「当日额度用完」钉到重置时刻，而不是 60 秒后又去撞它。
    #[test]
    fn reset_time_is_parsed_from_upstream_hint() {
        let hint = r#"{"code":6804,"msg":"您的使用量已超出频率限制，将在 2026-10-24 22:04:42 UTC+8 重置"}"#;
        let at = reset_at_from_hint(hint).expect("应当解析出重置时间");
        let expect = chrono::NaiveDateTime::parse_from_str("2026-10-24 22:04:42", "%Y-%m-%d %H:%M:%S")
            .unwrap()
            .and_local_timezone(chrono::Local)
            .single()
            .unwrap()
            .timestamp_millis()
            + 60_000;
        assert_eq!(at, expect, "留 1 分钟余量");
        // 抠不到就交回 None，由调用方按 1 小时兜底（绝不编一个时间出来）
        assert!(reset_at_from_hint("没有时间的一段话").is_none());
    }

    #[test]
    fn unknown_scope_is_rejected_not_guessed() {
        assert!(resolve_scopes("nope:glm-5").is_err());
        assert!(resolve_scopes("trae-cn:").is_err());
        assert!(resolve_scopes("   ").is_err());
    }

    #[test]
    fn short_aliases_map_to_real_scopes() {
        assert_eq!(resolve_scopes("wb:glm-5.3").unwrap().1, vec!["wb-cn".to_string()]);
        assert_eq!(resolve_scopes("trae:glm-5.3").unwrap().1, vec!["trae-cn".to_string()]);
        assert_eq!(
            resolve_scopes("qoder-g:qmodel").unwrap().1,
            vec!["qoder-global".to_string()]
        );
        assert_eq!(resolve_scopes("wb-g:x").unwrap().1, vec!["wb-global".to_string()]);
    }

    #[test]
    fn explicit_prefix_locks_to_one_scope() {
        let (model, scopes) = resolve_scopes("trae-cn:glm-5").unwrap();
        assert_eq!(model, "glm-5");
        assert_eq!(scopes, vec!["trae-cn".to_string()]);
    }

    /// 2027-01-01 用户要求：`deepseek-v4.1-flash-1214` 是 Trae 专有模型，
    /// 失败/重试时绝不能轮询到 WorkBuddy 账号池（`wb:` 前缀必须直接拒绝）。
    #[test]
    fn exclusive_trae_model_never_routes_to_workbuddy_pool() {
        assert_eq!(
            exclusive_scopes_for("deepseek-v4.1-flash-1214").map(|s| s.to_vec()),
            Some(vec!["trae-cn"])
        );
        assert_eq!(
            exclusive_scopes_for("DeepSeek-V4.1-Flash-1214").map(|s| s.to_vec()),
            Some(vec!["trae-cn"])
        );
        // 共用的不带后缀模型不受限
        assert!(exclusive_scopes_for("deepseek-v4.1-flash").is_none());
        for m in [
            "wb:deepseek-v4.1-flash-1214",
            "wb-cn:deepseek-v4.1-flash-1214",
            "wb-g:deepseek-v4.1-flash-1214",
        ] {
            let err = resolve_scopes(m).unwrap_err();
            assert!(err.contains("专有"), "应明确说明专有模型被拒：{err}");
        }
        // Trae 自己仍可用，且锁在 trae-cn
        let (bare, scopes) = resolve_scopes("trae:deepseek-v4.1-flash-1214").unwrap();
        assert_eq!(bare, "deepseek-v4.1-flash-1214");
        assert_eq!(scopes, vec!["trae-cn".to_string()]);
    }

    #[test]
    fn pool_open_settings_roundtrip_and_default_open() {
        let dir = std::env::temp_dir().join(format!("pool-open-probe-{}", uuid::Uuid::new_v4()));
        let path = dir.join("gateway-pool-settings.json");
        std::fs::create_dir_all(&dir).unwrap();
        // 文件不存在 → 默认全部开放（空关闭表）
        assert!(load_disabled_from(&path).is_empty());
        let mut disabled = BTreeSet::new();
        set_open_in(&mut disabled, "workbuddy:bad", false);
        set_open_in(&mut disabled, "trae:good", false);
        set_open_in(&mut disabled, "workbuddy:bad", true);
        save_disabled_to(&path, &disabled).unwrap();
        let back = load_disabled_from(&path);
        assert_eq!(back, BTreeSet::from(["trae:good".to_string()]));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// #31：已关闭的账号不参与失败冷却（也不写全局冷却表）。
    #[test]
    fn closed_account_skips_failure_cooldown() {
        let key = format!("trae:closed-probe-{}", uuid::Uuid::new_v4());
        // 关闭账号：401 也不记账，冷却表里查不到
        assert_eq!(
            apply_error_with(false, &key, 401, "invalid token", Some("m")),
            None
        );
        assert!(cooling_until(&key, None).is_none());
        assert!(cooling_until(&key, Some("m")).is_none());
        // 同一组参数对开放账号的归类口径没被改坏（只验纯函数 classify，不写盘）
        assert_eq!(
            classify(401, "invalid token", now_ms()).map(|(_, k)| k),
            Some("auth_dead")
        );
    }

    /// issue #37：`GLM-5.3`（Qoder 公开名）在 Trae / WorkBuddy 的代号是 `glm-5.3`。
    /// 裸名必须把三家作用域都列为候选，不能只锁在 qoder-cn。
    #[test]
    fn bare_public_name_unions_normalized_scopes() {
        let rows = vec![
            ("qoder-cn".to_string(), "gmodel".to_string(), "GLM-5.3".to_string()),
            ("qoder-global".to_string(), "gmodel".to_string(), "GLM-5.3".to_string()),
            ("trae-cn".to_string(), "glm-5.3".to_string(), "glm-5.3".to_string()),
            ("trae-global".to_string(), "glm-5.3".to_string(), "glm-5.3".to_string()),
            ("wb-cn".to_string(), "glm-5.3".to_string(), "glm-5.3".to_string()),
        ];
        let (canonical, scopes) = match_scopes_in_rows(&rows, "GLM-5.3");
        assert_eq!(canonical.as_deref(), Some("GLM-5.3"));
        assert_eq!(
            scopes,
            vec![
                "qoder-cn".to_string(),
                "qoder-global".to_string(),
                "trae-cn".to_string(),
                "trae-global".to_string(),
                "wb-cn".to_string(),
            ],
            "裸名应跨所有同名作用域，而不是只留 qoder"
        );
        // 小写代号同样要并进 Qoder 的公开名
        let (_, lower) = match_scopes_in_rows(&rows, "glm-5.3");
        assert!(lower.contains(&"qoder-cn".to_string()));
        assert!(lower.contains(&"trae-cn".to_string()));
        // 未知模型仍是空集（由 resolve_scopes 报错）
        let (_, none) = match_scopes_in_rows(&rows, "no-such-model");
        assert!(none.is_empty());
    }

    #[test]
    fn known_scopes_cover_all_six() {
        for s in ["wb-cn", "wb-global", "trae-cn", "trae-global", "qoder-cn", "qoder-global"] {
            assert!(is_known_scope(s), "{s}");
        }
        assert!(!is_known_scope("wb-cn-x"));
    }

    /// 2026-10-24 用户贴回来的**上游原文**（WorkBuddy 网关实拍）——
    /// 逐字抄进来当判据，别再凭记忆写一个理想化的版本。
    const REAL_WB_429: &str = "上游返回 HTTP 429（上游限流 / 当日额度用完）：\
        您的使用量已超出频率限制，将在 2026-10-25 11:12:02 UTC+8 重置，\
        您也可以切换其他模型继续使用。 (01a16cf737ce75ba.../71e874b5-2357-41f9-bfa5-825ffbf2bdfe)";

    #[test]
    fn real_upstream_429_parks_the_account_until_its_reset_time() {
        // ⚠️ `now` 必须**固定在文案里的重置时刻之前**（这里取 2026-10-24 12:00 UTC+8）。
        //
        // 原来用的是 `Local::now()` —— 那是个时间炸弹：断言「冷却必须超过 60 秒」
        // 在 2026-10-25 11:12 之后必然失败（重置时刻已经过去），而那时它跟真的
        // 回归长得一模一样。2026-10-26 起这条一直在报错、掩盖真失败，就是它。
        // 判据本身（钉在上游给的重置时刻）与被测代码无关，所以固定 now 完全够用。
        let now = chrono::NaiveDate::from_ymd_opt(2026, 10, 24)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
            - 8 * 3_600_000;
        let (until, kind) = classify(429, REAL_WB_429, now).expect("额度耗尽必定要冷却");
        assert_eq!(kind, "balance_exhausted", "不该退化成 60 秒的 rate_limited");
        // ⚠️ 期望值按文案里的 **UTC+8** 算，不看本机时区 —— 换台机器（UTC+0 / UTC-5）
        // 这个断言也必须成立，否则「11:12 恢复」会被人家的本地时区解释成别的时刻。
        let expect = chrono::NaiveDate::from_ymd_opt(2026, 10, 25)
            .unwrap()
            .and_hms_opt(11, 12, 2)
            .unwrap()
            .and_utc()
            .timestamp_millis()
            - 8 * 3_600_000
            + 60_000;
        assert_eq!(until, expect, "应当钉在上游给的重置时刻（按 UTC+8，留 1 分钟余量）");
        // 关键：不能只停 60 秒 —— 那 60 秒后又会挑回这个号。
        assert!(until - now > 60_000, "必须超过 60 秒，否则换号等于没换");
    }

    #[test]
    fn utc_offset_is_read_from_the_text_not_from_the_machine_timezone() {
        assert_eq!(parse_utc_offset("2026-10-25 11:12:02 UTC+8 重置"), Some(8 * 3_600_000));
        assert_eq!(parse_utc_offset("will reset at 2026-10-25 11:12:02 UTC+08:00"), Some(8 * 3_600_000));
        assert_eq!(parse_utc_offset("UTC-5"), Some(-5 * 3_600_000));
        assert_eq!(parse_utc_offset("UTC+05:30"), Some(5 * 3_600_000 + 30 * 60_000));
        // 没有时区就承认不知道，不默认 +8。
        assert_eq!(parse_utc_offset("2026-10-25 11:12:02"), None);
    }

    /// 冷却键必须能区分「整号」和「某个模型」：前者锁整个号，后者只锁一个模型。
    /// 这是「一个模型用完不该把整个号打进冷宫」的唯一判据。
    /// 记账粒度：额度/限流只锁模型，凭据死锁整个号。
    ///
    /// 反例就在用户贴的上游原文里：「…重置，**您也可以切换其他模型继续使用**」——
    /// 若按整号停，一个还能用别的模型的号会被白白关到明天。
    #[test]
    fn quota_errors_lock_the_model_but_auth_errors_lock_the_account() {
        let m = Some("deepseek-v4.1-flash");
        assert_eq!(cooldown_scope("balance_exhausted", m), m);
        assert_eq!(cooldown_scope("rate_limited", m), m);
        assert_eq!(cooldown_scope("auth_dead", m), None);
        assert_eq!(cooldown_scope("transient", m), None);
        // 没有模型名时退化成整号级（不能记到 `@` 这种空模型上）。
        assert_eq!(cooldown_scope("balance_exhausted", None), None);
    }

    #[test]
    fn cooldown_key_separates_account_wide_from_per_model() {
        assert_eq!(cooldown_key("workbuddy:abc", None), "workbuddy:abc");
        assert_eq!(
            cooldown_key("workbuddy:abc", Some("deepseek-v4.1-flash")),
            "workbuddy:abc@deepseek-v4.1-flash"
        );
        // 空白模型名当成整号级（不能生成 `workbuddy:abc@` 这种半截键）。
        assert_eq!(cooldown_key("workbuddy:abc", Some("   ")), "workbuddy:abc");
        // 两个模型的键互不相同 —— 只锁一个不会误伤另一个。
        assert_ne!(
            cooldown_key("k", Some("a")),
            cooldown_key("k", Some("b"))
        );
    }

    #[test]
    fn reset_stamp_is_found_without_the_will_reset_wording() {
        // JSON resetTime（ISO 风格 T 分隔）
        assert!(reset_at_from_hint(r#"{"resetTime":"2026-10-25T11:12:02"}"#).is_some());
        // 「将于」
        assert!(reset_at_from_hint("您的额度已用完，将于 2026-10-25 11:12:02 重置").is_some());
        // 斜杠 + 单数字月日
        assert!(reset_at_from_hint("quota exceeded, resets at 2026/10/5 9:03:01").is_some());
        // 长十六进制串里的假年份不能当成时间
        assert!(reset_at_from_hint("trace 01a16cf737ce75ba71e874b5").is_none());
        // 完全没时间 → None（由调用方按 1 小时兜底，绝不编）
        assert!(reset_at_from_hint("service unavailable").is_none());
    }

    #[test]
    fn error_feedback_puts_each_kind_in_its_lane() {
        let now = now_ms();
        // 429 且文案没说额度 → 60 秒档
        let (until, kind) = classify(429, "too many requests", now).unwrap();
        assert_eq!(kind, "rate_limited");
        assert!((until - now - 60_000).abs() < 2_000);
        // 401 → 30 分钟档
        let (until, kind) = classify(401, "", now).unwrap();
        assert_eq!(kind, "auth_dead");
        assert!((until - now - 30 * 60_000).abs() < 2_000);
        // 排队（10605）→ 不冷却
        assert!(classify(403, "code 10605 isQueued", now).is_none());
        // 客户端参数错 → 不冷却
        assert!(classify(400, "bad request", now).is_none());
        // WorkBuddy 频道校验（11128）→ 账号级 10 分钟（不是 400 那种「不冷却」）
        let (until, kind) = classify(
            400,
            r#"{"code":"11128","msg":"Illegal API invocation from an unapproved channel"}"#,
            now,
        )
        .expect("11128 必须冷却这个号，否则下一个请求还会撞它");
        assert_eq!(kind, "auth_dead");
        assert!((until - now - 10 * 60_000).abs() < 2_000);
        // 402 → 停到下一个重置窗口。
        //
        // ⚠️⚠️ 这里**不能断言「至少停 1 小时」**：重置窗口固定是 UTC 02:00，
        // 每天 UTC 01:00–02:00 那一小时里，下一个窗口只剩不到 60 分钟
        // （2026-11-01 09:1x GMT+8 = UTC 01:1x 实测就是这条断言红的）。
        // 断言要表达的是「停到下一个窗口」，那就直接和 `next_reset_window` 比。
        let (until, kind) = classify(402, "", now).unwrap();
        assert_eq!(kind, "balance_exhausted");
        assert!(until > now, "402 必须停在未来，不能是过去时刻");
        assert_eq!(
            until,
            next_reset_window(now),
            "402 应精确停在每日重置窗口（UTC 02:00）"
        );
        assert!(
            until <= now + 86_400_000,
            "最多停一天：超过说明窗口算错了"
        );
        // 额度不足但上游没说时间 → 1 小时兜底，不编精确时刻
        let (until, kind) = classify(403, "额度不足", now).unwrap();
        assert_eq!(kind, "balance_exhausted");
        assert!((until - now - 3_600_000).abs() < 2_000);
    }

    /// WorkBuddy 风控拒绝（11140/11141）→ 12h 整号冷却、risk_blocked 类型；
    /// 且 UUID/hex 片段里的 `11140` 子串不得误判（错误尾部常带请求 id）。
    #[test]
    fn wb_risk_codes_classify_and_reject_spurious_hex() {
        let now = now_ms();
        // 真实形状：JSON code 字符串
        let body = r#"{"code":"11140","msg":"request blocked by risk control"}"#;
        let (until, kind) = classify(403, body, now).expect("11140 必须被识别");
        assert_eq!(kind, "risk_blocked");
        assert!((until - now - RISK_BLOCK_COOLDOWN_MS).abs() < 2_000);
        // 数字 code 形态
        assert!(classify(403, r#"{"code":11141,"message":"risk"}"#, now).is_some());
        // 文案形态
        assert!(classify(403, "code 11140: request rejected", now).is_some());
        // ⚠️ 误报防线：hex id / UUID 里的子串不算
        assert!(!is_risk_blocked(
            "HTTP 403：{\"code\":\"-1\"}（01a16cf711140abc…/71e874b5-…）"
        ));
        assert!(!is_risk_blocked("id=111401 trace=511140f2"));
        assert!(!is_risk_blocked(""));
    }

    /// `wb_code_present` 的边界：带 code 上下文才算，裸数字串不算。
    #[test]
    fn wb_code_present_requires_code_context() {
        assert!(wb_code_present(r#""code":"11140""#, "11140"));
        assert!(wb_code_present("code:11141", "11141"));
        assert!(wb_code_present("code 11140", "11140"));
        assert!(wb_code_present("CODE11140", "11140"));
        // hex 片段前后都是字母数字 → 不算
        assert!(!wb_code_present("abc11140def", "11140"));
        assert!(!wb_code_present("x11140y", "11140"));
        // 更长数字 111401 → 不算
        assert!(!wb_code_present("value 111401", "11140"));
        // 码结尾在串尾或标点前 → 算
        assert!(wb_code_present("...code 11140", "11140"));
        assert!(wb_code_present("code 11140,", "11140"));
    }

    /// 池级熔断纯逻辑：60 秒窗口 2 个不同账号触发、同账号重复只算 1 个、
    /// 熔断中不延长、到期后重新计。
    #[test]
    fn wb_breaker_trips_on_two_accounts_in_window() {
        let mut hits = BTreeMap::new();
        let mut until = BTreeMap::new();
        let t0 = now_ms();
        // 第 1 个号：不触发
        assert!(!wb_breaker_record(&mut hits, &mut until, "wb:acc-a", t0));
        // 同一账号窗口内重复：仍只算 1 个号，不触发
        assert!(!wb_breaker_record(&mut hits, &mut until, "wb:acc-a", t0 + 30_000));
        // 第 2 个不同账号：触发
        assert!(wb_breaker_record(&mut hits, &mut until, "wb:acc-b", t0 + 40_000));
        // 熔断中：不计数、不延长
        assert!(!wb_breaker_record(&mut hits, &mut until, "wb:acc-c", t0 + 60_000));
        assert!(!until.contains_key("acc-c"));
        // 到期后：窗口已清空，重新计（熔断在 t0+40s 触发，到期 = 触发时刻 + 120s）
        let t1 = t0 + 40_000 + WB_BREAKER_HOLD_MS + 1_000;
        assert!(!wb_breaker_record(&mut hits, &mut until, "wb:acc-d", t1));
        assert!(wb_breaker_record(&mut hits, &mut until, "wb:acc-e", t1 + 1_000));
        // 60 秒外的旧命中过期：隔 61 秒的第二不触发
        let mut hits2 = BTreeMap::new();
        let mut until2 = BTreeMap::new();
        assert!(!wb_breaker_record(&mut hits2, &mut until2, "wb:acc-x", t0));
        assert!(!wb_breaker_record(&mut hits2, &mut until2, "wb:acc-y", t0 + 61_000));
    }

    /// 确定性吊销判据：12153 带边界匹配（hex 子串不算）、两种文案、
    /// www-authenticate 注记信号都算；普通 401/11128 不算。
    #[test]
    fn deterministic_revocation_matches_codes_with_boundary() {
        assert!(is_deterministic_session_revocation(
            r#"{"code":12153,"message":"refresh token revoked"}"#
        ));
        assert!(is_deterministic_session_revocation(
            "[www-authenticate: Session has been revoked] 401 Authorization Required"
        ));
        assert!(is_deterministic_session_revocation(
            "上游 HTTP 401：Offline user session not found"
        ));
        // hex 片段里的 12153 子串不算
        assert!(!is_deterministic_session_revocation("trace 512153f4"));
        assert!(!is_deterministic_session_revocation("id=1215310"));
        // 普通失败不算
        assert!(!is_deterministic_session_revocation("HTTP 401: unauthorized"));
        assert!(!is_deterministic_session_revocation(
            r#"{"code":"11128","msg":"Illegal API invocation"}"#
        ));
        assert!(!is_deterministic_session_revocation(""));
    }

    /// 「上下文超长」必须能被认出来：它决定要不要换号、要不要冷却账号。
    #[test]
    fn detects_context_overflow_across_vendors() {
        let cases = [
            "code 4026: We're sorry, your context length has exceeded the maximum limit.",
            "context_length_exceeded",
            "prompt is too long: 250000 tokens > 200000 maximum",
            "This model's maximum context length is 128000 tokens",
            "too many tokens in request",
            "上下文超出上限",
        ];
        for c in cases {
            assert!(is_context_overflow(c), "应识别为上下文超长：{c}");
        }
        // 别把「额度」和「排队」误伤成上下文问题（那两类换号是有意义的）
        for c in [
            "quota exceeded",
            "429 rate limit",
            "code 10605 isQueued",
            "余额不足",
            "invalid api key",
        ] {
            assert!(!is_context_overflow(c), "不该误判：{c}");
        }
    }

    #[test]
    fn urgency_sorts_missing_expiry_last() {
        let mk = |expires_at: Option<i64>| PoolEntry {
            key: "k".into(), product: "p".into(), scope: "s".into(), label: "l".into(),
            remaining: None, expires_at, usable: true, open: true, reason: None, cooldown_until: None, cooldown_kind: None,
            limited_models: Vec::new(),
        };
        assert!(mk(Some(100)).urgency() < mk(Some(200)).urgency());
        assert!(mk(Some(200)).urgency() < mk(None).urgency());
    }
}

#[cfg(test)]
mod lock_scope_probe {
    use super::*;

    /// 真机自检：通用模型「裸名」会跨产品选号；带前缀「锁死」只留那一家。
    #[test]
    #[ignore]
    fn probe_lock_scope() {
        for m in [
            "deepseek-v4.1-flash",
            "wb:deepseek-v4.1-flash",
            "trae:deepseek-v4.1-flash",
        ] {
            match preview(m) {
                Ok(sel) => eprintln!(
                    "[probe] {m} → 候选={:?} 选中={:?}",
                    sel.candidates,
                    sel.picked.as_ref().map(|p| format!("{} / {}", p.label, p.scope))
                ),
                Err(e) => eprintln!("[probe] {m} → 失败：{e}"),
            }
        }
    }
}

#[cfg(test)]
mod pool_dump_probe {
    use super::*;

    /// 只读探针：打印池子里每个账号的 usable / reason / 冷却 / 限额。
    #[test]
    #[ignore]
    fn probe_dump_pool() {
        for e in snapshot() {
            if e.product != "trae" {
                continue;
            }
            println!(
                "{} scope={} usable={} reason={:?} cooldown_until={:?} remaining={:?} limits={}",
                e.key, e.scope, e.usable, e.reason, e.cooldown_until, e.remaining,
                e.limited_models.len()
            );
        }
    }
}

#[cfg(test)]
mod cand_probe {
    use super::*;

    /// 只读探针：看某个模型实际会拿到几个候选账号（换号能力取决于这个数）。
    #[test]
    #[ignore]
    fn probe_candidates() {
        for m in ["qoder:GLM-5.3-Flash", "trae:glm-5.3-flash"] {
            match ordered_candidates(m) {
                Ok(v) => {
                    println!("{m}: {} 个候选", v.len());
                    for e in v {
                        println!("   {} usable={} cd={:?} remaining={:?}", e.key, e.usable, e.cooldown_until, e.remaining);
                    }
                }
                Err(e) => println!("{m}: 解析失败 {e}"),
            }
        }
    }
}
