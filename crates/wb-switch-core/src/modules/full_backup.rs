//! 全量备份 / 恢复（issue #33）：**三产品账号 + 设置 + 模型清单**一次打包，跨电脑迁移。
//!
//! ## 为什么单独一个模块
//!
//! 现在「导出账号包」是**按产品分开**的（Trae / WorkBuddy / Qoder 各一个入口，加账号都要挨个点）；
//! 换机时还漏了 `settings.json`（路径偏好、开关、勾选状态）和 `models.json`。这里把它们收进一个文件。
//!
//! ## ⚠️ 明文凭据
//!
//! 账号包必须**自包含**（换机后另一台没有原机器的 DPAPI 密钥），所以 token 是明文写在备份文件里的。
//! 这一点必须在界面和返回值里写明 —— 备份文件等于「账号密码本」，别放网盘公开目录。
//!
//! ## 导入策略（不许静默覆盖）
//!
//! - 账号：**合并**（按身份去重；已存在的更新凭据，新的新增）。要整库替换请用各产品自己的「导入账号包 replace」。
//! - 设置：**整份覆盖**，但覆盖前先把本机旧 `settings.json` 备份一份（`settings.json.bak-<ts>`）。
//! - 模型清单：**不覆盖** —— `models.json` 三段里 `local` 是本机识别结果，跨机直接覆盖会把
//!   这台机器的识别冲掉（2026-10-30 踩过两次，`MEMORY` 有记录）。导入时如实报告「未恢复」。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

use crate::modules::config::{atomic_write, data_subdir, DataKind};
use crate::modules::settings;
use crate::modules::{gateway_models, qoder_accounts, qoder_realm::QoderRegion, trae_vault, workbuddy_vault};

const BACKUP_FORMAT: &str = "twinswitch-backup";
const BACKUP_VERSION: u32 = 1;

fn read_json_file(path: &std::path::Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn data_dir() -> Result<PathBuf, String> {
    let dir = data_subdir(DataKind::Exports, &["backup"]);
    std::fs::create_dir_all(&dir).map_err(|e| format!("建备份目录失败：{e}"))?;
    Ok(dir)
}

/// 导出全量备份到 `~/.twin-switch/exports/backup/twinswitch-backup-<ts>.json`。
pub fn export_all() -> Result<Value, String> {
    // ---- Trae（国内 + 国际，各自一套账号库）----
    let mut trae = serde_json::Map::new();
    let mut trae_count = 0usize;
    for ck in ["trae-cn", "trae-intl"] {
        let ids = trae_vault::list_vault_accounts(ck);
        let mut accounts = Vec::new();
        let mut failed = Vec::new();
        for id in &ids {
            match trae_vault::export_account(ck, id) {
                Ok(v) => accounts.push(v),
                Err(e) => failed.push(json!({ "id": id, "error": e })),
            }
        }
        trae_count += accounts.len();
        trae.insert(
            ck.into(),
            json!({ "accounts": accounts, "failed": failed }),
        );
    }

    // ---- WorkBuddy ----
    let wb = workbuddy_vault::export_accounts();
    let wb_count = wb
        .get("accounts")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);

    // ---- Qoder（国内 / 国际两个账号文件）----
    let mut qoder = serde_json::Map::new();
    let mut qoder_count = 0usize;
    for (name, region) in [("cn", QoderRegion::Cn), ("global", QoderRegion::Global)] {
        let list = qoder_accounts::list(region).unwrap_or_default();
        qoder_count += list.len();
        qoder.insert(name.into(), json!(list));
    }

    // ---- 设置 ----
    let settings = read_json_file(&settings::settings_path());

    // ---- 模型清单（整份带出去；导入时不覆盖本机，见模块头）----
    let models = read_json_file(&gateway_models::models_file());

    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let filename = format!("twinswitch-backup-{stamp}.json");
    let path = data_dir()?.join(&filename);

    let payload = json!({
        "format": BACKUP_FORMAT,
        "version": BACKUP_VERSION,
        "exported_at": chrono::Local::now().to_rfc3339(),
        "app_version": env!("CARGO_PKG_VERSION"),
        "accounts": {
            "trae": Value::Object(trae),
            "workbuddy": wb,
            "qoder": Value::Object(qoder),
        },
        "settings": settings,
        "models": models,
    });

    let text = serde_json::to_string_pretty(&payload).map_err(|e| format!("序列化失败：{e}"))?;
    // 用 `atomic_write`：中途失败不留半截文件（半截备份比没有更糟）。
    atomic_write(&path, &text).map_err(|e| format!("写备份文件失败：{e}"))?;

    Ok(json!({
        "path": path.display().to_string(),
        "filename": filename,
        "counts": {
            "trae": trae_count,
            "workbuddy": wb_count,
            "qoder": qoder_count,
            "total": trae_count + wb_count + qoder_count,
        },
        "hasSettings": settings.is_some(),
        "hasModels": models.is_some(),
        // ⚠️ 明文提醒：界面必须把这句话展示给用户，不能只写「导出成功」。
        "note": "备份文件含明文登录凭据（换机恢复必须自包含），请妥善保管",
    }))
}

/// 从备份文件路径导入（读文件后走 [`import_all_text`]）。
pub fn import_all(path: &str) -> Result<Value, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("读备份文件失败：{e}"))?;
    import_all_text(&text)
}

/// 从备份 JSON 文本导入（账号合并、设置覆盖、模型清单不覆盖）。
///
/// 拆出文本版是因为前端走 `<input type=file>` + `file.text()`，拿不到真实路径。
pub fn import_all_text(text: &str) -> Result<Value, String> {
    let data: Value = serde_json::from_str(text).map_err(|e| format!("备份文件不是合法 JSON：{e}"))?;

    let fmt = data.get("format").and_then(Value::as_str).unwrap_or("");
    if fmt != BACKUP_FORMAT {
        return Err(format!(
            "不是 TwinSwitch 全量备份文件（format={fmt:?}，期望 {BACKUP_FORMAT}）"
        ));
    }
    let ver = data.get("version").and_then(Value::as_u64).unwrap_or(0) as u32;
    if ver > BACKUP_VERSION {
        return Err(format!(
            "备份文件版本 {ver} 比本程序支持的 {BACKUP_VERSION} 新，请先升级程序再导入"
        ));
    }

    let accounts = data.get("accounts").cloned().unwrap_or_else(|| json!({}));

    // ---- Trae ----
    let mut trae_new = 0usize;
    let mut trae_updated = 0usize;
    let mut trae_failed: Vec<Value> = Vec::new();
    if let Some(trae) = accounts.get("trae").and_then(Value::as_object) {
        for ck in ["trae-cn", "trae-intl"] {
            let Some(list) = trae
                .get(ck)
                .and_then(|v| v.get("accounts"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            // 先取现有 uid 集合：判定「新增」还是「更新」（import_account 自己会按 uid 合并）。
            let existing: Vec<String> = trae_vault::list_vault_accounts(ck)
                .iter()
                .filter_map(|id| trae_vault::export_account(ck, id).ok())
                .filter_map(|v| v.get("uid").and_then(Value::as_str).map(String::from))
                .collect();
            for acc in list {
                let uid = acc.get("uid").and_then(Value::as_str).unwrap_or("").to_string();
                let was_existing = !uid.is_empty() && existing.contains(&uid);
                match trae_vault::import_account(ck, acc, None) {
                    Ok((_id, _rows)) => {
                        if was_existing {
                            trae_updated += 1;
                        } else {
                            trae_new += 1;
                        }
                    }
                    Err(e) => trae_failed.push(json!({
                        "client": ck,
                        "uid": uid,
                        "error": e,
                    })),
                }
            }
        }
    }

    // ---- WorkBuddy（批量合并，按身份去重）----
    let wb_payload = accounts.get("workbuddy").cloned().unwrap_or(Value::Null);
    let wb_res = if wb_payload
        .get("accounts")
        .and_then(Value::as_array)
        .map(|a| a.is_empty())
        .unwrap_or(true)
    {
        json!({ "created": 0, "updated": 0, "skipped": 0 })
    } else {
        workbuddy_vault::import_accounts(&wb_payload, None)?
    };

    // ---- Qoder（按 region 逐个 add；同 uid 已存在则记 skipped，不报错中断）----
    let mut qoder_new = 0usize;
    let mut qoder_skipped = 0usize;
    let mut qoder_failed: Vec<Value> = Vec::new();
    if let Some(qoder) = accounts.get("qoder").and_then(Value::as_object) {
        for (name, region) in [("cn", QoderRegion::Cn), ("global", QoderRegion::Global)] {
            let Some(list) = qoder.get(name).and_then(Value::as_array) else {
                continue;
            };
            let existing: HashMap<String, ()> = qoder_accounts::list(region)
                .unwrap_or_default()
                .into_iter()
                .map(|a| (a.uid, ()))
                .collect();
            for raw in list {
                match serde_json::from_value::<qoder_accounts::QoderAccount>(raw.clone()) {
                    Ok(acc) => {
                        if existing.contains_key(&acc.uid) {
                            qoder_skipped += 1;
                        } else {
                            match qoder_accounts::add(acc) {
                                Ok(_) => qoder_new += 1,
                                Err(e) => qoder_failed.push(json!({ "region": name, "error": e })),
                            }
                        }
                    }
                    Err(e) => qoder_failed.push(json!({ "region": name, "error": format!("解析失败：{e}") })),
                }
            }
        }
    }

    // ---- 设置：整份覆盖（先备份本机旧文件）----
    let settings_restored = if let Some(new_settings) = data.get("settings").filter(|v| !v.is_null()) {
        let path_buf = settings::settings_path();
        let backup_path = path_buf.with_extension(format!(
            "json.bak-{}",
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        ));
        if path_buf.is_file() {
            let _ = std::fs::copy(&path_buf, &backup_path);
        }
        let text = serde_json::to_string_pretty(new_settings)
            .map_err(|e| format!("设置序列化失败：{e}"))?;
        atomic_write(&path_buf, &text).map_err(|e| format!("写设置失败：{e}"))?;
        true
    } else {
        false
    };

    Ok(json!({
        "ok": true,
        "trae": { "created": trae_new, "updated": trae_updated, "failed": trae_failed },
        "workbuddy": wb_res,
        "qoder": { "created": qoder_new, "skipped": qoder_skipped, "failed": qoder_failed },
        "settingsRestored": settings_restored,
        // 模型清单刻意不覆盖（会冲掉本机识别结果）
        "modelsRestored": false,
        "modelsNote": "模型清单未覆盖：备份里的 models.json 已保留在文件里，但本机识别结果（local 段）不该被跨机覆盖",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 非法 JSON / 非本工具格式 / 版本超前 —— 都要拒绝，且**不能**碰到本机账号库。
    #[test]
    fn import_all_text_rejects_bad_input() {
        assert!(import_all_text("not json").unwrap_err().contains("合法 JSON"));
        assert!(import_all_text(r#"{"format":"something-else","version":1}"#)
            .unwrap_err()
            .contains("不是 TwinSwitch 全量备份文件"));
        assert!(import_all_text(r#"{"format":"twinswitch-backup","version":99}"#)
            .unwrap_err()
            .contains("版本"));
    }
}
