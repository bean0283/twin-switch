//! WorkBuddy **官方**请求用量（近 N 天，按天/按模型）。
//!
//! ## 为什么要有它
//!
//! 我们的积分趋势一直是「相邻两次快照相减」的**推算值**：只能给出「这小时少了多少」，
//! 给不出「哪个模型、哪一次请求花掉的」。官方这条接口直接返回**逐条请求的积分消耗**，
//! 是唯一的账单级事实来源。
//!
//! 端点（两版共用同一路径，只有主机按账号域变）：
//!
//! ```text
//! POST {www.workbuddy.cn | www.workbuddy.ai}/billing/meter/get-user-request-usage
//! body { startTime: "YYYY-MM-DD 00:00:00", endTime: "YYYY-MM-DD 23:59:59",
//!        pageNum, pageSize }
//! resp { code: 0|200, data: { total, data: [ { requestId, credit, model, client, requestTime } ] } }
//! ```
//!
//! ## 三条纪律
//!
//! 1. **数字只来自官方**：解析不出 `credit` 的行直接丢，不补 0（补 0 会让「有消耗」
//!    和「没消耗」长得一样）。
//! 2. **缓存 10 分钟**：这个接口按页拉，一次 3000 行，进页面就拉会明显拖慢；
//!    但缓存必须带 `fetchedAt`，界面要能显示「数据是什么时候的」。
//! 3. **分页有上限**：最多 10 页，超了就标 `truncated: true` ——
//!    宁可说「只统计了前 3 万条」，也不要假装是全部。

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::TimeZone;
use serde_json::{json, Value};

use crate::modules::config::store_dir;
use crate::modules::workbuddy_credits;
use crate::modules::workbuddy_vault;

/// 官方接口单页条数（与参考实现一致；太大容易超时）。
const PAGE_SIZE: usize = 3000;
/// 最多拉几页。
const MAX_PAGES: usize = 10;
/// 缓存有效期。
const CACHE_TTL_MS: i64 = 10 * 60 * 1000;

fn cache_dir() -> PathBuf {
    store_dir().join("workbuddy-official-usage")
}

fn now_ms() -> i64 {
    chrono::Local::now().timestamp_millis()
}

/// 缓存的返回里带上来源，界面必须能区分「刚拉的」和「缓存」。
fn wrap(account_id: &str, body: Value, cached: bool, fetched_at: i64) -> Value {
    json!({
        "ok": true,
        "accountId": account_id,
        "cached": cached,
        "fetchedAt": fetched_at,
        "data": body,
    })
}

/// 拉取某账号最近 `days` 天的官方用量。
pub async fn fetch(account_id: &str, days: u32, force: bool) -> Result<Value, String> {
    let days = days.clamp(1, 31);
    let cache = cache_dir().join(format!("{}.json", sanitize(account_id)));
    if !force {
        if let Ok(text) = std::fs::read_to_string(&cache) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                let at = v.get("fetchedAt").and_then(Value::as_i64).unwrap_or(0);
                let same_days = v
                    .get("data")
                    .and_then(|d| d.get("days"))
                    .and_then(Value::as_u64)
                    .map(|d| d == days as u64)
                    .unwrap_or(false);
                if same_days && now_ms() - at < CACHE_TTL_MS {
                    return Ok(wrap(
                        account_id,
                        v.get("data").cloned().unwrap_or(Value::Null),
                        true,
                        at,
                    ));
                }
            }
        }
    }

    let account =
        workbuddy_vault::find_account(account_id).ok_or_else(|| "账号不存在".to_string())?;
    let base = workbuddy_credits::api_base_for_reuse(&account);
    let url = format!("{base}/billing/meter/get-user-request-usage");

    let today = chrono::Local::now().date_naive();
    let start = today - chrono::Duration::days(days as i64 - 1);
    let start_time = format!("{start} 00:00:00");
    let end_time = format!("{today} 23:59:59");

    let mut rows: Vec<Value> = Vec::new();
    let mut truncated = false;
    for page in 1..=MAX_PAGES {
        let resp = workbuddy_credits::post_with_account_reuse(
            &account,
            &url,
            json!({
                "startTime": start_time,
                "endTime": end_time,
                "pageNum": page,
                "pageSize": PAGE_SIZE,
            }),
        )
        .await;
        let code = resp
            .get("code")
            .and_then(Value::as_i64)
            .or_else(|| resp.get("code").and_then(Value::as_str).and_then(|s| s.parse().ok()));
        if !matches!(code, Some(0) | Some(200)) {
            // 第一页就失败 → 报错；后续页失败 → 返回已拿到的并标 truncated。
            if page == 1 {
                return Err(format!(
                    "官方用量接口返回异常：{}",
                    resp.get("message")
                        .or_else(|| resp.get("msg"))
                        .and_then(Value::as_str)
                        .unwrap_or("未知错误")
                ));
            }
            truncated = true;
            break;
        }
        let data = resp.get("data").cloned().unwrap_or(Value::Null);
        let page_rows = data
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let total_hint = data
            .get("total")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            })
            .unwrap_or(page_rows.len() as u64) as usize;
        let len = page_rows.len();
        rows.extend(page_rows);
        if len == 0 || rows.len() >= total_hint {
            break;
        }
        if page == MAX_PAGES {
            truncated = true;
        }
    }

    let body = aggregate(&rows, days, start, today, truncated);
    // 落缓存：先写 tmp 再 rename，避免半截 JSON 被下次读到。
    if let Some(d) = cache.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(
        cache.with_extension("json.tmp"),
        serde_json::to_string(&json!({ "fetchedAt": now_ms(), "data": body }))
            .unwrap_or_default(),
    );
    let _ = std::fs::rename(cache.with_extension("json.tmp"), &cache);
    Ok(wrap(account_id, body, false, now_ms()))
}

fn sanitize(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

/// 把官方行聚合成「按天 → 按模型」。
///
/// 行的形状：`{requestId, credit, model, client, requestTime}`。
/// **没有 `credit` 或 credit 非有限值的行一律丢弃** —— 宁可少算，不许把未知当 0。
fn aggregate(
    rows: &[Value],
    days: u32,
    start: chrono::NaiveDate,
    end: chrono::NaiveDate,
    truncated: bool,
) -> Value {
    let mut per_day: BTreeMap<String, (u64, f64, BTreeMap<String, (u64, f64)>)> = BTreeMap::new();
    let mut skipped = 0usize;
    for r in rows {
        let credit = r.get("credit").and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        });
        let Some(credit) = credit.filter(|c| c.is_finite() && *c >= 0.0) else {
            skipped += 1;
            continue;
        };
        let date = row_date(r);
        let Some(date) = date else {
            skipped += 1;
            continue;
        };
        let model = r
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("—")
            .to_string();
        let slot = per_day.entry(date).or_insert_with(|| (0, 0.0, BTreeMap::new()));
        slot.0 += 1;
        slot.1 += credit;
        let m = slot.2.entry(model).or_insert((0, 0.0));
        m.0 += 1;
        m.1 += credit;
    }

    let mut total_requests = 0u64;
    let mut total_credit = 0.0f64;
    let mut days_out: Vec<Value> = Vec::new();
    for (date, (requests, credit, models)) in &per_day {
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
        days_out.push(json!({
            "date": date,
            "requests": requests,
            "credit": round2(*credit),
            "models": model_rows,
        }));
    }
    days_out.sort_by(|a, b| {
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
        "totals": { "requests": total_requests, "credit": round2(total_credit) },
        "byDay": days_out,
    })
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// `requestTime` 的形态不止一种（epoch 毫秒 / `YYYY-MM-DD HH:MM:SS` / ISO）。
/// 认不出就返回 `None`（**不猜日期**：猜错会把消耗记到别的一天）。
fn row_date(r: &Value) -> Option<String> {
    let v = r.get("requestTime").or_else(|| r.get("request_time"))?;
    if let Some(n) = v.as_i64() {
        let ms = if n > 10_000_000_000 { n } else { n * 1000 };
        return chrono::Local
            .timestamp_millis_opt(ms)
            .single()
            .map(|t| t.format("%Y-%m-%d").to_string());
    }
    let s = v.as_str()?.trim();
    if s.len() >= 10 && s.as_bytes().get(4) == Some(&b'-') && s.as_bytes().get(7) == Some(&b'-') {
        return Some(s[..10].to_string());
    }
    if let Ok(n) = s.parse::<i64>() {
        let ms = if n > 10_000_000_000 { n } else { n * 1000 };
        return chrono::Local
            .timestamp_millis_opt(ms)
            .single()
            .map(|t| t.format("%Y-%m-%d").to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn d(s: &str) -> chrono::NaiveDate {
        chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    /// 真机探针：用本机已保存的 WB 账号拉一次官方用量。
    #[tokio::test]
    #[ignore]
    async fn probe_real_usage() {
        let accounts = workbuddy_vault::load_accounts();
        let Some(first) = accounts.first() else {
            println!("没有 WB 账号");
            return;
        };
        let id = workbuddy_vault::account_id(first);
        match fetch(&id, 7, true).await {
            Ok(v) => println!(
                "ok 账号={} 请求数={} 消耗={} 天数={} 截断={}",
                id,
                v["data"]["totals"]["requests"],
                v["data"]["totals"]["credit"],
                v["data"]["byDay"].as_array().map(|a| a.len()).unwrap_or(0),
                v["data"]["truncated"]
            ),
            Err(e) => println!("失败：{e}"),
        }
    }

    #[test]
    fn aggregate_groups_by_day_and_model() {
        let rows = vec![
            json!({"requestId":"a","credit":10,"model":"m1","requestTime":"2026-11-26 10:00:00"}),
            json!({"requestId":"b","credit":5.5,"model":"m1","requestTime":"2026-11-26 11:00:00"}),
            json!({"requestId":"c","credit":2,"model":"m2","requestTime":"2026-11-26 12:00:00"}),
            json!({"requestId":"d","credit":7,"model":"m1","requestTime":"2026-11-27 09:00:00"}),
        ];
        let v = aggregate(&rows, 31, d("2026-11-01"), d("2026-11-27"), false);
        assert_eq!(v["totals"]["requests"], 4);
        assert!((v["totals"]["credit"].as_f64().unwrap() - 24.5).abs() < 1e-9);
        // 按天倒序：11-27 在最前
        assert_eq!(v["byDay"][0]["date"], "2026-11-27");
        assert_eq!(v["byDay"][1]["date"], "2026-11-26");
        assert_eq!(v["byDay"][1]["requests"], 3);
    }

    #[test]
    fn aggregate_drops_rows_without_credit() {
        let rows = vec![
            json!({"credit":1,"model":"m","requestTime":"2026-11-26 10:00:00"}),
            json!({"model":"m","requestTime":"2026-11-26 10:00:00"}),      // 没有 credit
            json!({"credit":"bad","model":"m","requestTime":"2026-11-26"}), // credit 不是数字
            json!({"credit":1,"model":"m","requestTime":"看不懂"}),          // 时间认不出
        ];
        let v = aggregate(&rows, 7, d("2026-11-20"), d("2026-11-26"), false);
        assert_eq!(v["totals"]["requests"], 1, "只保留能算清的那一条");
        assert_eq!(v["skippedRows"], 3);
    }

    #[test]
    fn row_date_accepts_epoch_and_text() {
        let ms = chrono::Local
            .with_ymd_and_hms(2026, 11, 26, 12, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis();
        assert_eq!(row_date(&json!({"requestTime": ms})).as_deref(), Some("2026-11-26"));
        assert_eq!(
            row_date(&json!({"requestTime": "2026-11-26T12:00:00Z"})).as_deref(),
            Some("2026-11-26")
        );
        assert_eq!(row_date(&json!({"requestTime": "??"})), None);
    }

    #[test]
    fn truncated_flag_survives_aggregation() {
        let v = aggregate(&[], 31, d("2026-11-01"), d("2026-11-27"), true);
        assert_eq!(v["truncated"], true);
        assert_eq!(v["totals"]["requests"], 0, "空数据要如实是 0，而不是 null");
    }
}
