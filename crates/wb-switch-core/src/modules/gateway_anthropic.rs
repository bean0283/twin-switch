//! Anthropic Messages 协议 ↔ 我们的 OpenAI 兼容管线。
//!
//! ## 为什么值得做
//!
//! Claude Code、Cursor 等客户端说的是 Anthropic 的 `/v1/messages`。它们的用户
//! 没法直接用我们的网关（我们的入口只有 `/v1/chat/completions`）。
//! 这一层只做**协议翻译**，不碰选号/冷却/计费 —— 那些仍然走既有的 chat 管线，
//! 保证两条协议看到的是同一套账号与同一份用量账本。
//!
//! ## 翻译的三条纪律
//!
//! 1. **不认识的内容宁可报错，也不静默丢**：例如 `content` 里出现未知 block 类型，
//!    直接回 `invalid_request_error`。静默丢掉会让模型"答非所问"，用户却找不到原因。
//! 2. **system 是独立字段**：Anthropic 的 `system`（可能是块数组）要转成
//!    OpenAI 的 `messages[0].role=system`，不能塞进 user 里。
//! 3. **流式事件必须成套**：`message_start → content_block_start → delta… →
//!    content_block_stop → message_delta → message_stop`。缺一个客户端会挂住。

use serde_json::{json, Value};

/// Anthropic 请求 → OpenAI chat completions 请求。
pub fn request_to_openai(anth: &Value) -> Result<Value, String> {
    let model = anth
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "缺少 model".to_string())?;

    let mut messages: Vec<Value> = Vec::new();

    // system：字符串或块数组（只取 text 块）
    if let Some(sys) = anth.get("system") {
        let text = blocks_text(sys)?;
        if !text.trim().is_empty() {
            messages.push(json!({ "role": "system", "content": text }));
        }
    }

    let arr = anth
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| "缺少 messages".to_string())?;
    for m in arr {
        let role = m
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| "messages[].role 缺失".to_string())?;
        if role != "user" && role != "assistant" {
            return Err(format!("不支持的消息角色：{role}"));
        }
        let content = match m.get("content") {
            Some(Value::String(s)) => Value::String(s.clone()),
            Some(Value::Array(_)) => Value::String(blocks_text(m.get("content").unwrap())?),
            _ => return Err("messages[].content 缺失或类型不对".into()),
        };
        messages.push(json!({ "role": role, "content": content }));
    }

    let mut out = json!({ "model": model, "messages": messages });
    if let Some(v) = anth.get("max_tokens") {
        out["max_tokens"] = v.clone();
    }
    if let Some(v) = anth.get("temperature") {
        out["temperature"] = v.clone();
    }
    if let Some(v) = anth.get("top_p") {
        out["top_p"] = v.clone();
    }
    if let Some(v) = anth.get("stop_sequences") {
        out["stop"] = v.clone();
    }
    if let Some(v) = anth.get("stream").and_then(Value::as_bool) {
        out["stream"] = json!(v);
    }
    // 工具：input_schema → parameters（字段名只差这一个）
    if let Some(tools) = anth.get("tools").and_then(Value::as_array) {
        let mapped: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.get("name").cloned().unwrap_or(Value::Null),
                        "description": t.get("description").cloned().unwrap_or(Value::Null),
                        "parameters": t.get("input_schema").cloned().unwrap_or(json!({"type":"object"})),
                    }
                })
            })
            .collect();
        if !mapped.is_empty() {
            out["tools"] = json!(mapped);
        }
    }
    Ok(out)
}

/// Anthropic 的 content 既可能是字符串，也可能是 `[{type:"text",text:"…"}]`。
/// **未知块类型报错**（不静默丢）。
fn blocks_text(v: &Value) -> Result<String, String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Array(blocks) => {
            let mut parts: Vec<String> = Vec::new();
            for b in blocks {
                let ty = b.get("type").and_then(Value::as_str).unwrap_or("");
                match ty {
                    "text" => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            parts.push(t.to_string());
                        }
                    }
                    // 图片/文档等暂不支持：明确报错，别把二进制当文本塞进去。
                    other => {
                        return Err(format!(
                            "暂不支持的 content 块类型：{}（当前只支持 text）",
                            if other.is_empty() { "未知" } else { other }
                        ))
                    }
                }
            }
            Ok(parts.join("\n"))
        }
        _ => Err("content 类型不支持".into()),
    }
}

/// OpenAI 响应 → Anthropic message。
pub fn response_from_openai(oai: &Value, model: &str) -> Value {
    let choice = oai
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or(Value::Null);
    let text = choice
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let stop = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let usage = oai.get("usage").cloned().unwrap_or(Value::Null);
    json!({
        "id": oai.get("id").cloned().unwrap_or_else(|| json!(format!("msg_{}", short_id()))),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{ "type": "text", "text": text }],
        "stop_reason": map_stop(stop),
        "stop_sequence": Value::Null,
        "usage": {
            "input_tokens": usage.get("prompt_tokens").and_then(Value::as_i64).unwrap_or(0),
            "output_tokens": usage.get("completion_tokens").and_then(Value::as_i64).unwrap_or(0),
        },
    })
}

fn map_stop(finish: &str) -> Value {
    match finish {
        "stop" => json!("end_turn"),
        "length" => json!("max_tokens"),
        "tool_calls" => json!("tool_use"),
        "" => Value::Null,
        _ => json!("end_turn"),
    }
}

fn short_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}", n)
}

/// OpenAI SSE → Anthropic SSE 的状态机。
///
/// 喂进来的是**原始 SSE 文本**（可能一段里有多行、也可能行被切断），
/// 返回的也是原始 SSE 文本。这样上层只需要 `push(&str) -> String`。
#[derive(Default)]
pub struct SseTranslator {
    model: String,
    id: String,
    started: bool,
    stopped: bool,
    buffer: String,
    output_tokens: i64,
    input_tokens: i64,
    block_open: bool,
}

impl SseTranslator {
    pub fn new(model: &str) -> Self {
        Self {
            model: model.to_string(),
            id: format!("msg_{}", short_id()),
            ..Default::default()
        }
    }

    /// 喂一段文本，返回要写给客户端的 Anthropic SSE（可能为空）。
    pub fn push(&mut self, chunk: &str) -> String {
        self.buffer.push_str(chunk);
        let mut out = String::new();
        loop {
            let Some(idx) = self.buffer.find('\n') else { break };
            let line = self.buffer[..idx].trim_end_matches('\r').to_string();
            self.buffer.drain(..=idx);
            self.line(&line, &mut out);
        }
        out
    }

    /// 上游结束时调用：补齐未闭合的事件。
    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        if !self.started {
            self.start(&mut out);
        }
        if !self.stopped {
            self.stop(&mut out, "end_turn");
        }
        out
    }

    fn line(&mut self, line: &str, out: &mut String) {
        let Some(rest) = line.strip_prefix("data:") else {
            return;
        };
        let payload = rest.trim();
        if payload.is_empty() {
            return;
        }
        if payload == "[DONE]" {
            if !self.stopped {
                self.stop(out, "end_turn");
            }
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        if !self.started {
            self.start(out);
        }
        // 用量（有的上游最后一块才给）
        if let Some(u) = v.get("usage") {
            self.input_tokens = u
                .get("prompt_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(self.input_tokens);
            self.output_tokens = u
                .get("completion_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(self.output_tokens);
        }
        let choice = v
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(Value::Null);
        if let Some(delta) = choice.get("delta") {
            if let Some(t) = delta.get("content").and_then(Value::as_str) {
                if !t.is_empty() {
                    self.open_block(out);
                    out.push_str(&sse(
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": 0,
                            "delta": { "type": "text_delta", "text": t },
                        }),
                    ));
                }
            }
        }
        if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
            if !fr.is_empty() && !self.stopped {
                self.stop(out, map_stop(fr).as_str().unwrap_or("end_turn"));
            }
        }
    }

    fn start(&mut self, out: &mut String) {
        self.started = true;
        out.push_str(&sse(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": self.id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.model,
                    "content": [],
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": { "input_tokens": self.input_tokens, "output_tokens": 0 },
                },
            }),
        ));
    }

    fn open_block(&mut self, out: &mut String) {
        if self.block_open {
            return;
        }
        self.block_open = true;
        out.push_str(&sse(
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "text", "text": "" },
            }),
        ));
    }

    fn stop(&mut self, out: &mut String, reason: &str) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.open_block(out);
        out.push_str(&sse(
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ));
        out.push_str(&sse(
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": reason, "stop_sequence": Value::Null },
                "usage": { "output_tokens": self.output_tokens },
            }),
        ));
        out.push_str(&sse("message_stop", json!({ "type": "message_stop" })));
    }
}

fn sse(event: &str, data: Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_maps_system_and_messages() {
        let anth = json!({
            "model": "claude-x",
            "system": [{"type":"text","text":"你是助手"}],
            "messages": [
                {"role":"user","content":[{"type":"text","text":"你好"}]},
                {"role":"assistant","content":"在"}
            ],
            "max_tokens": 128,
            "stream": true
        });
        let o = request_to_openai(&anth).unwrap();
        assert_eq!(o["model"], "claude-x");
        assert_eq!(o["messages"][0]["role"], "system");
        assert_eq!(o["messages"][0]["content"], "你是助手");
        assert_eq!(o["messages"][1]["content"], "你好");
        assert_eq!(o["stream"], true);
        assert_eq!(o["max_tokens"], 128);
    }

    #[test]
    fn unknown_block_type_is_rejected_not_dropped() {
        let anth = json!({
            "model": "m",
            "messages": [{"role":"user","content":[{"type":"image","source":{}}]}]
        });
        let err = request_to_openai(&anth).unwrap_err();
        assert!(err.contains("暂不支持"), "要明说不支持哪种块：{err}");
    }

    #[test]
    fn response_maps_stop_reason_and_usage() {
        let oai = json!({
            "id": "chatcmpl-1",
            "choices": [{"message":{"role":"assistant","content":"答案"},"finish_reason":"length"}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7}
        });
        let a = response_from_openai(&oai, "claude-x");
        assert_eq!(a["type"], "message");
        assert_eq!(a["content"][0]["text"], "答案");
        assert_eq!(a["stop_reason"], "max_tokens");
        assert_eq!(a["usage"]["input_tokens"], 11);
        assert_eq!(a["usage"]["output_tokens"], 7);
    }

    #[test]
    fn sse_translator_emits_ordered_events() {
        let mut t = SseTranslator::new("claude-x");
        let mut out = t.push("data: {\"choices\":[{\"delta\":{\"content\":\"你\"}}]}\n\n");
        out.push_str(&t.push("data: {\"choices\":[{\"delta\":{\"content\":\"好\"},\"finish_reason\":\"stop\"}]}\n\n"));
        out.push_str(&t.push("data: [DONE]\n\n"));
        out.push_str(&t.finish());

        let order: Vec<&str> = out
            .lines()
            .filter_map(|l| l.strip_prefix("event: "))
            .collect();
        assert_eq!(
            order,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert!(out.contains("\"text\":\"你\""));
        assert_eq!(order.iter().filter(|e| **e == "message_stop").count(), 1);
    }

    #[test]
    fn sse_translator_handles_split_lines() {
        let mut t = SseTranslator::new("m");
        // 一条 data 被切成两段喂进来，也必须正确解析
        let a = t.push("data: {\"choices\":[{\"delta\":{\"con");
        let b = t.push("tent\":\"x\"}}]}\n\n");
        let all = format!("{a}{b}");
        assert!(all.contains("text_delta"));
        assert!(all.contains("\"text\":\"x\""));
    }

    #[test]
    fn finish_is_idempotent() {
        let mut t = SseTranslator::new("m");
        let _ = t.push("data: {\"choices\":[{\"delta\":{\"content\":\"a\"},\"finish_reason\":\"stop\"}]}\n\n");
        let extra = t.finish();
        assert!(extra.is_empty(), "已经收尾了不该重复发 message_stop：{extra}");
    }
}
