//! Qoder 流式「带工具 / 不带工具」对照实验（issue #31）。
//!
//! 目的：证明 **同一个上游、同一个账号、同一份 messages**，
//! 只在「有没有把 `tools` 发出去」这一点上不同，结果就天差地别：
//!   · 不带 tools → 模型只能回一句话（「流式一句话中断」的现象）
//!   · 带 tools   → 上游会给出 tool_calls
//!
//! 跑法：`cargo run -p wb-switch-core --example probe_qoder_tools`
//!
//! ⚠️ 会真实消耗一次极小的 Qoder 额度（两个请求）。

use std::time::Duration;

use serde_json::{json, Value};
use wb_switch_core::modules::gateway_stream::{Delta, Kind, StreamReader};
use wb_switch_core::modules::qoder_accounts;
use wb_switch_core::modules::qoder_realm::QoderRegion;
use wb_switch_core::modules::qoder_tools;

thread_local! {
    static MODEL: std::cell::RefCell<String> = std::cell::RefCell::new("gmodel".to_string());
    static REGION: std::cell::RefCell<QoderRegion> = std::cell::RefCell::new(QoderRegion::Cn);
    static ROUNDS: std::cell::RefCell<u32> = std::cell::RefCell::new(2);
}

fn tools_def() -> Value {
    json!([{
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "读取本地文本文件的内容（只读）",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "文件的绝对路径" }
                },
                "required": ["path"]
            }
        }
    }])
}

fn messages() -> Value {
    // Qoder 私有协议要求 content 是**数组**（字符串会回 4001）。
    json!([{
        "role": "user",
        "content": [{ "type": "text", "text": "用 read_file 工具读取 D:/htw/签到/README.md 的第一行，只回答那一行内容。" }]
    }])
}

struct Outcome {
    text_chars: usize,
    text_head: String,
    tool_calls: usize,
    finish: String,
    error: Option<String>,
}

async fn run_once(label: &str, with_tools: bool) -> Outcome {
    let model = MODEL.with(|v| v.borrow().clone());
    let region = REGION.with(|v| *v.borrow());
    let accounts = match qoder_accounts::list(region) {
        Ok(v) => v,
        Err(e) => {
            return Outcome { text_chars: 0, text_head: String::new(), tool_calls: 0, finish: String::new(), error: Some(format!("读账号失败：{e}")) }
        }
    };
    let Some(acc) = accounts.iter().find(|a| !a.disabled) else {
        return Outcome { text_chars: 0, text_head: String::new(), tool_calls: 0, finish: String::new(), error: Some("没有可用的 Qoder 账号".into()) };
    };
    let tools = tools_def();
    // ★ 这是对照的唯一变量：走修复后的判据 vs 完全不传。
    let arg = if with_tools {
        qoder_tools::tools_for_upstream(&tools)
    } else {
        None
    };
    eprintln!("[{label}] tools 发给上游？{}", arg.is_some());

    // 上游排队是常态（`QUEUED|秒|原因`）：照官方语义等一等再重试，别把排队当成失败。
    // 标记不一定在开头（外面可能包了「上游报错：」），用 `split_once` 取。
    let queue_secs = |e: &str| -> Option<u64> {
        let rest = e.split_once("QUEUED|")?.1;
        rest.split('|').next()?.trim().parse().ok()
    };
    let mut round = 0u32;
    let mut out = Outcome { text_chars: 0, text_head: String::new(), tool_calls: 0, finish: String::new(), error: None };
    loop {
        // 打开 + 读流放在同一个循环里：Qoder 的排队信息常在**流第一帧**才到
        // （`isQueued`），不在打开失败的返回里，所以两处都要能重试。
        let resp = match qoder_tools::chat_open(region, acc, &model, &model, &messages(), arg).await {
            Ok(r) => r,
            Err(e) => {
                let q = queue_secs(&e);
                if let Some(s) = q.filter(|_| round < ROUNDS.with(|v| *v.borrow())) {
                    let nap = s.clamp(5, 90);
                    eprintln!("[{label}] 打开时排队，等 {nap}s 后重试（第 {} 次）", round + 1);
                    round += 1;
                    tokio::time::sleep(Duration::from_secs(nap)).await;
                    continue;
                }
                out.error = Some(e);
                break;
            }
        };

        let mut reader = StreamReader::new(resp, Kind::Qoder).with_tools(&tools);
        let mut text = String::new();
        let mut queue_wait: Option<u64> = None;
        loop {
            match reader.next_batch().await {
                Ok(Some(batch)) => {
                    for d in batch {
                        match d {
                            Delta::Content(s) => text.push_str(&s),
                            Delta::ToolCall(_) => out.tool_calls += 1,
                            Delta::Finish(f) => out.finish = f,
                            _ => {}
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    queue_wait = queue_secs(&e);
                    if queue_wait.is_none() {
                        out.error = Some(e);
                    }
                    break;
                }
            }
        }
        if let Some(s) = queue_wait.filter(|_| round < ROUNDS.with(|v| *v.borrow())) {
            let nap = s.clamp(5, 90);
            eprintln!("[{label}] 流内排队，等 {nap}s 后重试（第 {} 次）", round + 1);
            round += 1;
            tokio::time::sleep(Duration::from_secs(nap)).await;
            continue;
        }
        out.text_chars = text.chars().count();
        out.text_head = text.chars().take(120).collect();
        break;
    }
    out
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    // 可选参数：`--model <代号>` / `--region cn|global` / `--rounds <次数>`
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let arg_of = |k: &str| argv.iter().position(|a| a == k).and_then(|i| argv.get(i + 1)).cloned();
    if let Some(m) = arg_of("--model") {
        MODEL.with(|v| *v.borrow_mut() = m);
    }
    if let Some(r) = arg_of("--region") {
        REGION.with(|v| *v.borrow_mut() = if r.eq_ignore_ascii_case("global") { QoderRegion::Global } else { QoderRegion::Cn });
    }
    if let Some(n) = arg_of("--rounds").and_then(|s| s.parse::<u32>().ok()) {
        ROUNDS.with(|v| *v.borrow_mut() = n);
    }
    // `--once`：只跑一次**非流式**（走 chat_complete_ex，它自己处理排队），
    // 用来确认「模型本身支持工具调用」，避免把排队误判成「不支持工具」。
    if argv.iter().any(|a| a == "--once") {
        let model = MODEL.with(|v| v.borrow().clone());
        let region = REGION.with(|v| *v.borrow());
        let accounts = qoder_accounts::list(region).unwrap_or_default();
        let Some(acc) = accounts.iter().find(|a| !a.disabled) else {
            println!("没有可用账号");
            return;
        };
        let tools = tools_def();
        println!("非流式请求（带 tools），上游排队时会自动等…");
        match qoder_tools::chat_complete_ex(region, acc, &model, &model, &messages(), Some(&tools)).await {
            Ok(v) => {
                let calls = v
                    .pointer("/choices/0/message/tool_calls")
                    .and_then(|c| c.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let txt = v
                    .pointer("/choices/0/message/content")
                    .and_then(|c| c.as_str())
                    .unwrap_or("")
                    .to_string();
                let finish = v.pointer("/choices/0/finish_reason").and_then(|c| c.as_str()).unwrap_or("");
                println!(
                    "非流式结果：tool_calls={calls} finish={finish:?} 正文{:?}",
                    txt.chars().take(160).collect::<String>()
                );
            }
            Err(e) => println!("非流式失败：{e}"),
        }
        return;
    }

    println!(
        "=== issue #31 对照实验：Qoder 流式是否把 tools 发给上游（模型 {} / 区域 {:?}） ===\n",
        MODEL.with(|v| v.borrow().clone()),
        REGION.with(|v| *v.borrow())
    );

    let without = tokio::time::timeout(Duration::from_secs(420), run_once("不带 tools", false))
        .await
        .unwrap_or(Outcome { text_chars: 0, text_head: String::new(), tool_calls: 0, finish: String::new(), error: Some("超时".into()) });
    println!(
        "[不带 tools] tool_calls={} finish={:?} 正文{}字 {:?}{}",
        without.tool_calls,
        without.finish,
        without.text_chars,
        without.text_head,
        without.error.as_deref().map(|e| format!(" 错误：{e}")).unwrap_or_default()
    );

    let with = tokio::time::timeout(Duration::from_secs(420), run_once("带 tools", true))
        .await
        .unwrap_or(Outcome { text_chars: 0, text_head: String::new(), tool_calls: 0, finish: String::new(), error: Some("超时".into()) });
    println!(
        "[带 tools]   tool_calls={} finish={:?} 正文{}字 {:?}{}",
        with.tool_calls,
        with.finish,
        with.text_chars,
        with.text_head,
        with.error.as_deref().map(|e| format!(" 错误：{e}")).unwrap_or_default()
    );

    println!("\n结论：");
    if with.tool_calls > 0 && without.tool_calls == 0 {
        println!("  ✅ 带 tools 才有 tool_calls —— 证明「流式不发 tools」正是回一句就停的原因。");
    } else if with.tool_calls == 0 && without.tool_calls == 0 {
        println!("  ⚠️ 两组都没有 tool_calls：模型可能选择不调用工具，换 Prompt 再试。");
    } else {
        println!("  ℹ️ 两组都有/都没有明显差异，看上面 finish 与正文判断。");
    }
}
