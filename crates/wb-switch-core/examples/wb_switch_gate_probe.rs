//! 切号凭据健康门禁探针：对指定账号（默认武-5362）跑一遍
//! `workbuddy_credits::switch_credential_gate`，验证「死账号被拦、活账号放行」。
//!
//! ```bash
//! cargo run -p wb-switch-core --example wb_switch_gate_probe -- [accountId|uid|全部]
//! ```
//!
//! 行为：对目标账号做一次门禁调用（含锁内刷新）。凭据已死 ⇒ 返回拦截文案；
//! 凭据活着 ⇒ 刷新出的新代落盘账号库（与切号路径完全一致）。

use wb_switch_core::modules::{workbuddy_credits, workbuddy_vault};

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_default();
    let accounts = workbuddy_vault::load_accounts();
    let targets: Vec<serde_json::Value> = if arg.is_empty() || arg == "全部" {
        accounts
    } else {
        accounts
            .into_iter()
            .filter(|a| {
                a.get("id").and_then(|v| v.as_str()) == Some(arg.as_str())
                    || a.get("uid").and_then(|v| v.as_str()) == Some(arg.as_str())
                    || a.get("display_name").and_then(|v| v.as_str()) == Some(arg.as_str())
            })
            .collect()
    };
    if targets.is_empty() {
        println!("没有匹配的账号：{arg}");
        return;
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    for a in targets {
        let id = a.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let name = a
            .get("display_name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| a.get("nickname").and_then(|v| v.as_str()))
            .unwrap_or("(无名)")
            .to_string();
        let verdict = rt.block_on(workbuddy_credits::switch_credential_gate(&id));
        match verdict {
            Ok(()) => println!("✅ [{name}] 门禁放行（凭据可用，新代已落盘）"),
            Err(e) => println!("⛔ [{name}] 门禁拦截：{e}"),
        }
    }
}
