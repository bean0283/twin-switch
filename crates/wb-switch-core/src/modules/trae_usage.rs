//! Trae **官方**逐条用量（近 N 天，按天 × 模型）。
//!
//! ## 接口（2026-11-27 由真实抓包确认）
//!
//! ```text
//! POST https://api.trae.cn/trae/api/v1/pay/query_user_usage_group_by_session
//! body { start_time: <秒>, end_time: <秒>, page_size, page_num, usage_type: [7] }
//! resp { total, user_usage_group_by_sessions: [ {
//!          usage_time, model_name, credits_float, billing_sources,
//!          user_input_preview, usage_group_details: [ { extra_info: {input_token, output_token…} } ]
//!        } ] }
//! ```
//!
//! ⚠️ 两点容易踩：
//! 1. 是 **v1**（不是 v2）。v2 那一族只有额度汇总，没有逐条明细；
//! 2. `usage_time` 是**秒**，不是毫秒 —— 当毫秒用会把记录甩到 1970 年。
//!
//! ## 与 WB 那份的差异
//!
//! Trae 的行里还有 token 数（`extra_info`），所以这里额外聚合 input/output tokens；
//! 单位是「积分」（credits_float），与 WB 的 credit 同义，可直接并排展示。

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::TimeZone;
use serde_json::{json, Value};

use crate::modules::config::{http_request, store_dir};
use crate::modules::trae_vault;

const USAGE_PATH: &str = "/trae/api/v1/pay/query_user_usage_group_by_session";
const HOST: &str = "https://api.trae.cn";
const PAGE_SIZE: usize = 50;
const MAX_PAGES: usize = 10;
const CACHE_TTL_MS: i64 = 10 * 60 * 1000;

fn cache_dir() -> PathBuf {
    store_dir().join("trae-official-usage")
}

fn now_ms() -> i64 {
    chrono::Local::now().timestamp_millis()
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

/// 拉取某账号最近 `days` 天的官方用量。
pub async fn fetch(
    client_key: &str,
    account_id: &str,
    days: u32,
    force: bool,
) -> Result<Value, String> {
    let days = days.clamp(1, 31);
    let cache = cache_dir().join(format!("{}_{}.json", sanitize(client_key), sanitize(account_id)));
    if !force {
        if let Ok(text) = std::fs::read_to_string(&cache) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                let at = v.get("fetchedAt").and_then(Value::as_i64).unwrap_or(0);
                let same = v
                    .get("data")
                    .and_then(|d| d.get("days"))
                    .and_then(Value::as_u64)
                    .map(|d| d == days as u64)
                    .unwrap_or(false);
                if same && now_ms() - at < CACHE_TTL_MS {
                    return Ok(json!({
                        "ok": true, "platform": "trae", "accountId": account_id,
                        "cached": true, "fetchedAt": at,
                        "data": v.get("data").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
    }

    let dir = trae_vault::account_dir(client_key, account_id);
    let oauth: Value = std::fs::read_to_string(dir.join("oauth.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .ok_or_else(|| "账号目录里没有 oauth.json（这个账号可能只是切换载体，没有网页凭证）".to_string())?;
    let token = oauth
        .get("token")
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_start_matches("Cloud-IDE-JWT ").to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "账号没有可用 token".to_string())?;
    let device = oauth
        .get("deviceId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut headers = std::collections::HashMap::new();
    headers.insert("authorization".to_string(), format!("Cloud-IDE-JWT {token}"));
    headers.insert("x-device-id".to_string(), device);
    headers.insert("x-device-type".to_string(), "windows".to_string());
    headers.insert("x-user-region".to_string(), "CN".to_string());
    headers.insert("x-market-client-id".to_string(), "VSCode 1.107.1".to_string());
    headers.insert("x-app-version".to_string(), "3.4.13".to_string());
    headers.insert("app-version".to_string(), "3.4.13".to_string());
    headers.insert("package-type".to_string(), "stable_cn".to_string());
    headers.insert("accept-language".to_string(), "zh-CN".to_string());

    let now = chrono::Local::now();
    let start = now - chrono::Duration::days(days as i64 - 1);
    let start_ts = start
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|t| chrono::Local.from_local_datetime(&t).single())
        .map(|t| t.timestamp())
        .unwrap_or(0);
    let end_ts = now.timestamp();

    let mut rows: Vec<Value> = Vec::new();
    let mut truncated = false;
    for page in 1..=MAX_PAGES {
        let j = http_request(
            &format!("{HOST}{USAGE_PATH}"),
            "POST",
            Some(json!({
                "start_time": start_ts,
                "end_time": end_ts,
                "page_size": PAGE_SIZE,
                "page_num": page,
                "usage_type": [7],
            })),
            Some(&headers),
        )
        .await;
        if page == 1 && !j.is_object() {
            return Err("上游没有返回 JSON（可能 token 失效）".into());
        }
        let arr = j
            .get("user_usage_group_by_sessions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let total_hint = j
            .get("total")
            .and_then(Value::as_u64)
            .unwrap_or(arr.len() as u64) as usize;
        let len = arr.len();
        rows.extend(arr);
        if len == 0 || rows.len() >= total_hint {
            break;
        }
        if page == MAX_PAGES {
            truncated = true;
        }
    }

    let data = aggregate(&rows, days, start.date_naive(), now.date_naive(), truncated);
    if let Some(d) = cache.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(
        cache.with_extension("tmp"),
        serde_json::to_string(&json!({ "fetchedAt": now_ms(), "data": data })).unwrap_or_default(),
    );
    let _ = std::fs::rename(cache.with_extension("tmp"), &cache);

    Ok(json!({
        "ok": true, "platform": "trae", "accountId": account_id,
        "cached": false, "fetchedAt": now_ms(), "data": data,
    }))
}

/// 把官方行聚合成「按天 → 按模型」。
///
/// 兼容两种形状：会话级（`user_usage_group_by_sessions`）与明细级；
/// **拿不到 `usage_time` 或额度不合法的行一律丢弃并计数**（不补 0）。
fn aggregate(
    rows: &[Value],
    days: u32,
    start: chrono::NaiveDate,
    end: chrono::NaiveDate,
    truncated: bool,
) -> Value {
    let mut per_day: BTreeMap<String, (u64, f64, i64, i64, BTreeMap<String, (u64, f64)>)> =
        BTreeMap::new();
    let mut skipped = 0usize;
    let mut total_in = 0i64;
    let mut total_out = 0i64;

    for r in rows {
        let ts = r
            .get("usage_time")
            .or_else(|| r.get("usageTime"))
            .and_then(|v| v.as_i64());
        let Some(ts) = ts else {
            skipped += 1;
            continue;
        };
        // 秒 vs 毫秒：Trae 给的是秒。
        let ms = if ts > 10_000_000_000 { ts } else { ts * 1000 };
        let Some(dt) = chrono::Local.timestamp_millis_opt(ms).single() else {
            skipped += 1;
            continue;
        };
        let credit = r
            .get("credits_float")
            .or_else(|| r.get("amount_float"))
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c >= 0.0);
        let Some(credit) = credit else {
            skipped += 1;
            continue;
        };
        let model = r
            .get("model_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("—")
            .to_string();

        // token 数在明细里，可能有多条
        let (mut in_tok, mut out_tok) = (0i64, 0i64);
        if let Some(details) = r.get("usage_group_details").and_then(Value::as_array) {
            for d in details {
                if let Some(extra) = d.get("extra_info") {
                    in_tok += extra.get("input_token").and_then(Value::as_i64).unwrap_or(0);
                    out_tok += extra.get("output_token").and_then(Value::as_i64).unwrap_or(0);
                }
            }
        }
        total_in += in_tok;
        total_out += out_tok;

        let date = dt.format("%Y-%m-%d").to_string();
        let slot = per_day
            .entry(date)
            .or_insert_with(|| (0, 0.0, 0, 0, BTreeMap::new()));
        slot.0 += 1;
        slot.1 += credit;
        slot.2 += in_tok;
        slot.3 += out_tok;
        let m = slot.4.entry(model).or_insert((0, 0.0));
        m.0 += 1;
        m.1 += credit;
    }

    let mut total_requests = 0u64;
    let mut total_credit = 0.0f64;
    let mut by_day: Vec<Value> = Vec::new();
    for (date, (requests, credit, in_tok, out_tok, models)) in &per_day {
        total_requests += requests;
        total_credit += credit;
        let mut model_rows: Vec<Value> = models
            .iter()
            .map(|(m, (n, c))| json!({ "model": m, "requests": n, "credit": round2(*c) }))
            .collect();
        model_rows.sort_by(|a, b| {
            b["credit"]
                .as_f64()
                .unwrap_or(0.0)
                .partial_cmp(&a["credit"].as_f64().unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        by_day.push(json!({
            "date": date,
            "requests": requests,
            "credit": round2(*credit),
            "inputTokens": in_tok,
            "outputTokens": out_tok,
            "models": model_rows,
        }));
    }
    by_day.sort_by(|a, b| {
        b["date"]
            .as_str()
            .unwrap_or("")
            .cmp(a["date"].as_str().unwrap_or(""))
    });

    json!({
        "days": days,
        "from": start.to_string(),
        "to": end.to_string(),
        "rows": rows.len(),
        "skippedRows": skipped,
        "truncated": truncated,
        "totals": {
            "requests": total_requests,
            "credit": round2(total_credit),
            "inputTokens": total_in,
            "outputTokens": total_out,
        },
        "byDay": by_day,
    })
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(y: i32, m: u32, d: u32, h: u32) -> i64 {
        chrono::Local
            .with_ymd_and_hms(y, m, d, h, 0, 0)
            .single()
            .unwrap()
            .timestamp()
    }

    /// 真机探针：用本机已登录的 Trae 账号拉一次官方用量。
    #[tokio::test]
    #[ignore]
    async fn probe_real_trae_usage() {
        let ids = crate::modules::trae_vault::list_vault_accounts("trae-cn");
        let Some(id) = ids.first() else {
            println!("没有 trae-cn 账号");
            return;
        };
        match fetch("trae-cn", id, 7, true).await {
            Ok(v) => println!(
                "ok 账号={} 请求数={} 消耗={} token={}/{} 天数={} 跳过={}",
                id,
                v["data"]["totals"]["requests"],
                v["data"]["totals"]["credit"],
                v["data"]["totals"]["inputTokens"],
                v["data"]["totals"]["outputTokens"],
                v["data"]["byDay"].as_array().map(|a| a.len()).unwrap_or(0),
                v["data"]["skippedRows"],
            ),
            Err(e) => println!("失败：{e}"),
        }
    }

    #[test]
    fn aggregates_by_day_and_model_with_tokens() {
        let rows = vec![
            json!({"usage_time": at(2026,11,27,18), "model_name":"GLM-5.3-Flash",
                   "credits_float": 231.76,
                   "usage_group_details":[{"extra_info":{"input_token":100,"output_token":20}}]}),
            json!({"usage_time": at(2026,11,27,9), "model_name":"GLM-5.3-Flash",
                   "credits_float": 10.0,
                   "usage_group_details":[{"extra_info":{"input_token":5,"output_token":6}}]}),
            json!({"usage_time": at(2026,11,25,22), "model_name":"Other",
                   "credits_float": 113.17, "usage_group_details": []}),
        ];
        let v = aggregate(&rows, 7, chrono::NaiveDate::from_ymd_opt(2026,11,21).unwrap(),
                          chrono::NaiveDate::from_ymd_opt(2026,11,27).unwrap(), false);
        assert_eq!(v["totals"]["requests"], 3);
        assert!((v["totals"]["credit"].as_f64().unwrap() - 354.93).abs() < 1e-6);
        assert_eq!(v["totals"]["inputTokens"], 105);
        assert_eq!(v["totals"]["outputTokens"], 26);
        assert_eq!(v["byDay"][0]["date"], "2026-11-27");
        assert_eq!(v["byDay"][0]["requests"], 2);
        assert_eq!(v["byDay"][1]["date"], "2026-11-25");
    }

    #[test]
    fn seconds_are_not_mistaken_for_millis() {
        // 秒级时间戳当毫秒用会落到 1970；这里断言日期是 2026 年。
        let row = json!({"usage_time": at(2026,11,27,12), "model_name":"m", "credits_float":1.0});
        let v = aggregate(&[row], 7, chrono::NaiveDate::from_ymd_opt(2026,11,21).unwrap(),
                          chrono::NaiveDate::from_ymd_opt(2026,11,27).unwrap(), false);
        assert_eq!(v["byDay"][0]["date"], "2026-11-27");
    }

    #[test]
    fn rows_without_time_or_credit_are_dropped() {
        let rows = vec![
            json!({"model_name":"m","credits_float":1.0}),                       // 没时间
            json!({"usage_time": at(2026,11,27,12),"model_name":"m"}),           // 没额度
            json!({"usage_time": at(2026,11,27,12),"model_name":"m","credits_float":-1.0}), // 负数
        ];
        let v = aggregate(&rows, 7, chrono::NaiveDate::from_ymd_opt(2026,11,21).unwrap(),
                          chrono::NaiveDate::from_ymd_opt(2026,11,27).unwrap(), false);
        assert_eq!(v["totals"]["requests"], 0);
        assert_eq!(v["skippedRows"], 3);
    }
}
