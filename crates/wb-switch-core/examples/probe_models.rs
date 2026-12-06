//! 本机模型识别：从 Trae / WorkBuddy / Qoder 各自的来源扫一遍模型清单。
//!
//! 结果按「只并集、不覆盖」并入 `models.json` 的 `local` 段（见 `gateway_models::merge_local`），
//! `defaults`（GitHub 那份）与 `user`（手动添加）都不动。
//!
//! 跑法：`cargo run -p wb-switch-core --example probe_models`
//!
//! ⚠️ 会联网（Qoder 走线上接口、WorkBuddy 走本机服务），并写 `~/.twin-switch/models.json`。

#[tokio::main(flavor = "current_thread")]
async fn main() {
    println!("=== 本机模型识别 ===\n");
    let (models, reports) =
        wb_switch_core::modules::gateway_models::discover_and_save().await;
    println!("共识别 {} 个模型\n", models.len());
    for r in &reports {
        println!("{}", serde_json::to_string_pretty(r).unwrap_or_else(|_| "{}".into()));
    }
}
