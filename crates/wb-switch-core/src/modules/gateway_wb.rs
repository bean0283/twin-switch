//! WorkBuddy 渠道适配层：**把第三方客户端（dsh 等）的请求伪装成官方客户端的正常会话**。
//!
//! ## 为什么需要（2026-10-29 真机实证，全部有 A/B 对照）
//!
//! WorkBuddy 的对话网关加了一层「渠道校验」，不通过就回：
//!
//! ```text
//! HTTP 400 {"code":"11128","msg":"Illegal API invocation from an unapproved channel",
//!           "displayTips":{"zh":"这次调用没通过渠道校验，可能不是官方客户端发出的…"}}
//! ```
//!
//! 排查过程（同一账号、同一模型、同一网关）：
//!
//! | 实验 | 结果 |
//! |---|---|
//! | 最小请求（system + user 各一句，两套头各试三个域名） | **200** |
//! | 被拒存档原样重发（565 KB / 108 条 / 33 工具 / 2 图） | 400 / 11128 |
//! | 去掉图片、去掉 tools、裁到 20 条、去 store/stream_options | 仍 400 / 11128 |
//! | 首条 system 换成一句中性话（历史全留） | **不再是 11128**（变成别的 400） |
//! | 只留 system + 最后一条 user | 仍 11128 |
//! | system 按段二分 → 定位到「…Web GUI… this GUI …」那两段 | 400 / 11128 |
//! | 这两段里的单句逐个试 | 全 200（**是组合特征，不是单个词**） |
//! | **整段 system 搬进首条 user，system 只留一句中性话** | **200** ✅ |
//!
//! 结论：**风控只看 `role: "system"` 的内容**，规则是「多个 harness 特征词/句式同时出现」
//! （组合命中，所以逐词中和必然漏）。因此最稳的做法不是在 system 里逐个躲关键词
//! （上游改一条规则就得重来），而是**把 system 的内容整体搬到 user 消息里**——
//! 模型照样能读到这些指令，上游的 system 风控则完全看不到它们。
//!
//! ## 另一个实证：官方头长什么样
//!
//! 从本机 WorkBuddy 客户端（`resources/app.asar`，5.9.3）里读出官方为「同一网关
//! 转发」准备的请求头构造（`buildVlmGatewayHeaders` / `applyGatewayHeaders`）：
//! `X-IDE-Type/Name/Version`、`X-Private-Data`、`X-Product`、`X-User-Id`、
//! `x-codebuddy-request`、`X-Agent-Intent/Purpose`、`X-Conversation-*`、
//! `traceparent` + `b3` + `X-B3-*`、双写 UA。本模块照抄这一套 —— 官方自己转发
//! 时带的就是这些，缺项越多越像「非官方渠道」。
//!
//! ## 多档 + 粘性（用户要求）
//!
//! 一个方案失败就换下一档，**第一个成功的记下来**（`~/.twin-switch/gateway-wb-variant.json`），
//! 后续同「作用域 + 模型」的请求直接走它，不再每轮都从第一档重试。
//! 该方案连续失败 3 次 ⇒ 自动作废重新探测（上游判据变了也能自己恢复）。

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

use crate::modules::config::{now_ms, store_dir};

/// 官方客户端版本兜底（运行时优先取本机已安装客户端版本，见
/// `workbuddy_device_token::effective_client_versions`）。**客户端升级后这里可保持不变**，
/// 仅在本机未安装客户端 / 测试构建时生效。
///
/// 取证方式：`C:\Program Files\WorkBuddy\resources\install-manifest.json` 的 `appVersion`。
pub const CLIENT_VERSION: &str = "5.13.2";
/// 官方客户端内置 CLI 版本（UA 第三段）兜底。
pub const CLIENT_CLI_VERSION: &str = "2.185.0";
/// 官方 WorkBuddy 5.13.2 桌面客户端 UA（双写 + CLI 三段）兜底。
pub const CLIENT_UA: &str = "WorkBuddy/5.13.2 WorkBuddy/5.13.2 CLI/2.185.0";

/// 一个伪装档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    /// 官方头 + system 深度清洗（保持 system 结构，只动可疑内容）。
    OfficialScrub,
    /// 官方头 + **system 搬进首条 user**（实证最稳，风控看不到 system）。
    SystemAsUser,
    /// 上面那档 + 历史裁剪（体积/条数风控兜底）。
    SystemAsUserTrim,
    /// 现状：最小头（UA + x-product），body 原样。兜底用。
    Legacy,
}

impl Variant {
    /// 稳定标识（写进粘性文件，**不要随手改名**，否则老记录全部失效）。
    pub fn key(self) -> &'static str {
        match self {
            Variant::OfficialScrub => "official_scrub",
            Variant::SystemAsUser => "system_as_user",
            Variant::SystemAsUserTrim => "system_as_user_trim",
            Variant::Legacy => "legacy",
        }
    }

    /// 给人看的一句话（报错与日志里要能说清「试过哪几档」）。
    pub fn label(self) -> &'static str {
        match self {
            Variant::OfficialScrub => "官方头+system清洗",
            Variant::SystemAsUser => "官方头+system搬进user",
            Variant::SystemAsUserTrim => "官方头+system搬进user+历史裁剪",
            Variant::Legacy => "最小头（旧方案）",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "official_scrub" => Some(Variant::OfficialScrub),
            "system_as_user" => Some(Variant::SystemAsUser),
            "system_as_user_trim" => Some(Variant::SystemAsUserTrim),
            "legacy" => Some(Variant::Legacy),
            _ => None,
        }
    }

    /// 探测顺序：**先轻后重**。
    ///
    /// `OfficialScrub` 最保守（语义结构不变，模型行为一致）先试；
    /// 它被拦（组合特征可能换位置）就上 `SystemAsUser`（实证可行，代价是 system 变成 user）；
    /// 还不行就再叠历史裁剪；最后回落到旧方案（万一上游对新增的头敏感）。
    pub fn order() -> &'static [Variant] {
        &[
            Variant::OfficialScrub,
            Variant::SystemAsUser,
            Variant::SystemAsUserTrim,
            Variant::Legacy,
        ]
    }
}

/// 判定「这是渠道校验拦截」（要换档重试）。
///
/// ⚠️ 只认这几种：上游文案改过（`unapproved channel` / `channel verification`），
/// 但业务码 `11128` 一直没变。**其它 400 不重试** —— 换档也救不了，只会白白多花额度。
pub fn is_channel_block(status: u16, text: &str) -> bool {
    if !(status == 400 || status == 403) {
        return false;
    }
    text.contains("11128") || text.contains("unapproved channel") || text.contains("channel verification")
}

/// 构造发往上游的请求头（`(name, value)` 有序表；后写覆盖先写）。
///
/// `OfficialScrub` / `SystemAsUser*` 用官方全套头；`Legacy` 保持旧行为不变。
pub fn headers(_variant: Variant, token: &str, uid: &str) -> Vec<(String, String)> {
    // ⚠️ 2026-12 起（issue #312）：CN 官方 5.13.2 客户端模型请求还带 `x-device-token`
    // （本机 turing-sdk 签发、约 5 分钟轮换）。不带该头的请求会被上游「先放行一次、
    // 随后吊销整条会话」→ 401/12153 `refresh token revoked`，连带桌面端被踢。
    // 取不到时回落「不附带」的旧形态（不伪造）。
    let device = crate::modules::workbuddy_device_token::current_token();
    headers_with_device_token(_variant, token, uid, device.as_deref())
}

/// 带头构造的纯函数（便于单测断言附带/不附带两种形态）。
fn headers_with_device_token(
    _variant: Variant,
    token: &str,
    uid: &str,
    device_token: Option<&str>,
) -> Vec<(String, String)> {
    // ⚠️ 2026-12-24（参考 issue #345 / WorkBuddy 5.13.2 客户端抓包）：
    // 旧的 web 风格头（Origin/Referer/Accept-Language/X-CodeBuddy-Request/X-Requested-With/
    // X-Private-Data/企业头）与 `WorkBuddy/5.9.3` UA 已不是客户端目前发送的形状，
    // 上游会「先 200 后立即 401」并吊销会话。所有档位统一发官方 5.13.2 桌面头；
    // 档位只保留请求体适配差异（system 清洗/搬运），不再靠换头兜底（换回旧头 = 触发 401）。
    //
    // 版本段优先取本机已安装客户端（`install-manifest.json` + `cli/package.json`），
    // 客户端升级后自动跟上；探测不到时回落编译期常量。
    let (app_ver, cli_ver) = crate::modules::workbuddy_device_token::effective_client_versions();
    let ua = format!("WorkBuddy/{app_ver} WorkBuddy/{app_ver} CLI/{cli_ver}");
    let mut h: Vec<(String, String)> = vec![
        ("content-type".into(), "application/json".into()),
        ("accept".into(), "application/json, text/event-stream".into()),
        ("authorization".into(), format!("Bearer {token}")),
        ("user-agent".into(), ua),
        ("x-agent-core".into(), "agent-cli".into()),
        ("x-agent-intent".into(), "craft".into()),
        ("x-agent-purpose".into(), "conversation".into()),
        ("x-agent-runtime".into(), "local-agent".into()),
        ("x-agent-type".into(), "main".into()),
        ("x-ide-name".into(), "WorkBuddy".into()),
        ("x-ide-type".into(), "WorkBuddy".into()),
        ("x-ide-version".into(), app_ver.clone()),
        ("x-domain".into(), "www.workbuddy.cn".into()),
        ("x-product".into(), "SaaS".into()),
        // —— 2027-01-01 借鉴 dsh-xdpool 实测的 5.13.2 CN 聊天头契约 ——
        // （contract 源：Ianzhyh/workbuddy-to-dsh v1.31.3 `buildChatHeaders`；
        //   xdpool 12-31「align CN 5.13.2 chat headers」提交实测边界：429 = 放行、
        //   400/11128 = 拦截。）官方聊天还带：X-Client-*（桌面身份三件套）、
        //   OpenAI Node SDK 7.39.0 的 X-Stainless-*（Electron 37.10.3 内置 Node
        //   v22.21.1）、X-Feature-Module。缺项越多越像「非官方渠道」。
        ("x-client-version".into(), app_ver.clone()),
        ("x-client-platform".into(), client_platform().into()),
        ("x-client-product".into(), "WorkBuddy".into()),
        ("x-feature-module".into(), String::new()),
        ("x-stainless-retry-count".into(), "0".into()),
        ("x-stainless-timeout".into(), "1200".into()),
        ("x-stainless-lang".into(), "js".into()),
        ("x-stainless-package-version".into(), "7.39.0".into()),
        ("x-stainless-os".into(), stainless_os().into()),
        ("x-stainless-arch".into(), stainless_arch().into()),
        ("x-stainless-runtime".into(), "node".into()),
        ("x-stainless-runtime-version".into(), "v22.21.1".into()),
    ];
    if let Some(tok) = device_token.map(str::trim).filter(|t| !t.is_empty()) {
        h.push(("x-device-token".into(), tok.to_string()));
    }
    if !uid.trim().is_empty() {
        h.push(("x-user-id".into(), uid.trim().to_string()));
        // X-Auth-Method/X-Userinfo：官方对 bearer 登录态成对发送（base64(JSON)）。
        h.push(("x-auth-method".into(), "bearer".into()));
        h.push(("x-userinfo".into(), chat_userinfo_header(uid.trim())));
    }
    // 会话头：X-Conversation-ID 由调用方按会话固定（见 `stable_conversation_id`），
    // 消息/请求/追踪 id 保持官方关系：X-Request-ID = X-Conversation-Message-ID（32 hex）、
    // X-Root-Request-ID = X-Conversation-Request-ID；trace 三元组同源 ——
    // traceId 32hex，span = 前 16 位，parent = 后 16 位（xdpool 实测官方形状）。
    let conv = uuid::Uuid::new_v4().to_string();
    let msg_id = uuid::Uuid::new_v4().simple().to_string();
    let req_id = uuid::Uuid::new_v4().simple().to_string();
    let trace = uuid::Uuid::new_v4().simple().to_string();
    let span = &trace[..16];
    let parent = &trace[16..];
    let baggage = chat_baggage(&conv, &req_id, now_ms());
    h.extend([
        ("x-conversation-id".into(), conv),
        ("x-conversation-message-id".into(), msg_id.clone()),
        ("x-conversation-request-id".into(), req_id.clone()),
        ("x-request-id".into(), msg_id),
        ("x-root-request-id".into(), req_id),
        ("x-trace-id".into(), trace.clone()),
        ("traceparent".into(), format!("00-{trace}-{span}-01")),
        ("b3".into(), format!("{trace}-{span}-1-{parent}")),
        ("x-b3-traceid".into(), trace.clone()),
        ("x-b3-parentspanid".into(), parent.to_string()),
        ("x-b3-spanid".into(), span.to_string()),
        ("x-b3-sampled".into(), "1".into()),
        ("baggage".into(), baggage),
    ]);
    h
}

/// 官方 `X-Userinfo`：`base64(JSON{uin, token_source})`（无 uid 时不发）。
fn chat_userinfo_header(uid: &str) -> String {
    use base64::Engine as _;
    let payload = json!({ "uin": uid, "token_source": "bearer" });
    base64::engine::general_purpose::STANDARD.encode(payload.to_string())
}

/// 官方 `main/client-identity.js` 的平台拼写（不是 Node 的 `win32`）。
fn client_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "windows",
        "macos" => "macos",
        "linux" => "linux",
        _ => "unknown",
    }
}

/// OpenAI Node SDK `X-Stainless-OS` 的取值。
fn stainless_os() -> &'static str {
    match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "MacOS",
        "linux" => "Linux",
        _ => "Other",
    }
}

/// OpenAI Node SDK `X-Stainless-Arch` 的取值。
fn stainless_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
}

/// W3C `baggage`，对齐官方 5.13.2 内置 CLI 聊天形状（xdpool `chatBaggage`）。
/// 超过 8192 字节时发空串（官方行为）。值段做 `encodeURIComponent` 等价转义。
fn chat_baggage(conv: &str, req_id: &str, send_ms: i64) -> String {
    let value = format!(
        "buddyId=,buddyName=,workbuddy.prompt_request_id={},workbuddy.client_send_time={},codebuddy.session_id={},workbuddy.client_platform=pc,codebuddy.conversation_request_id={},x-agent-intent=craft",
        encode_uri_component(req_id),
        encode_uri_component(&send_ms.to_string()),
        encode_uri_component(conv),
        encode_uri_component(req_id),
    );
    if value.len() <= 8192 {
        value
    } else {
        String::new()
    }
}

/// `encodeURIComponent` 等价的最小实现：保留 RFC 3986 unreserved 字符，其余按 UTF-8 百分号转义。
fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'*' | b'!' | b'\'' | b'(' | b')' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 会话级稳定的 `X-Conversation-ID`（UUIDv4 形状的确定性派生）。
///
/// 官方客户端**整段对话共用一个** X-Conversation-ID，每条消息只换
/// message/request/trace id；网关此前每请求随机生成会话 id 等于
/// 「每条消息都是一个全新会话」—— 多个账号高频出现「一次性会话」本身就是
/// 聚合风控特征（dsh-xdpool 实测口径：X-Conversation-ID 按会话保持稳定）。
///
/// 按 `(uid, 模型, 首条 user 消息指纹)` 确定性派生：同一段对话跨请求、
/// 跨网关重启拿到同一个 id；不同对话 / 不同账号互不串。无状态、无缓存表。
pub fn stable_conversation_id(uid: &str, model: &str, req: &Value) -> String {
    let first = first_user_fingerprint(req);
    uuid_from_seed(&format!("wb-conv|{uid}|{model}|{first}"))
}

/// 首条 user 消息的指纹（sha256 hex）。对话的「开场白」是会话身份最稳的锚点：
/// 同一对话的多轮请求首条消息不变，开场白一变就是新对话。
fn first_user_fingerprint(req: &Value) -> String {
    let mut hasher = Sha256::new();
    if let Some(msgs) = req.get("messages").and_then(Value::as_array) {
        let pick = msgs
            .iter()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            .or_else(|| msgs.first());
        if let Some(m) = pick {
            hasher.update(m.get("role").and_then(Value::as_str).unwrap_or("").as_bytes());
            match m.get("content") {
                Some(Value::String(s)) => hasher.update(s.as_bytes()),
                Some(Value::Array(parts)) => {
                    for p in parts {
                        hasher.update(p.to_string().as_bytes());
                    }
                }
                _ => {}
            }
        }
    }
    format!("{:x}", hasher.finalize())
}

/// sha256 种子 → UUIDv4 形状字符串（版本位 4、变体位 10xx），确定性且不像非随机 id。
fn uuid_from_seed(seed: &str) -> String {
    let mut h = Sha256::new();
    h.update(seed.as_bytes());
    let d = h.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&d[..16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(b).to_string()
}

/// 请求体适配的实测结果（日志/报错里要用「动了几处」，不写空话）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AdaptReport {
    /// 清洗掉的可疑片段数（品牌词 / GUI 段落 / 公开名前缀）。
    pub scrubbed: usize,
    /// system 是否被搬进 user。
    pub moved_to_user: bool,
    /// 裁掉的旧消息条数。
    pub trimmed: usize,
    /// 删掉的「客户端身份字段」个数（`user` / `store` / `stream_options` …）。
    pub dropped_fields: usize,
}

/// 对这些**顶层字段**，官方客户端要么根本不发、要么发的是它自己的值：
/// 原样转发等于把第三方客户端的身份与「非流式 / 存储」偏好一起送上去。
const DROP_FIELDS: [&str; 6] = [
    "store",
    "stream_options",
    "user",
    "metadata",
    "safety_identifier",
    "service_tier",
];

/// 对一个请求体做适配（原地改）。`public_model` 是客户端看到的模型名（可能带 `wb:` 前缀）。
pub fn adapt(body: &mut Value, variant: Variant, public_model: &str) -> AdaptReport {
    let mut rep = AdaptReport::default();
    let Some(obj) = body.as_object_mut() else {
        return rep;
    };
    // 身份字段：`legacy` 档完全不动（它要能当 A/B 对照的基准）。
    if variant != Variant::Legacy {
        for f in DROP_FIELDS {
            if obj.remove(f).is_some() {
                rep.dropped_fields += 1;
            }
        }
    }
    let Some(msgs) = obj.get_mut("messages").and_then(Value::as_array_mut) else {
        return rep;
    };

    match variant {
        Variant::Legacy => {}
        Variant::OfficialScrub => {
            rep.scrubbed += scrub_messages(msgs, public_model);
        }
        Variant::SystemAsUser | Variant::SystemAsUserTrim => {
            // ⚠️ **先搬再洗**：清洗会把 GUI 整段换成一句中性话，system 立刻缩到 200 字以下，
            // 那时再判「长 system 才搬」就永远不搬了（首版单测就是这么挂的）。
            // 判断要用客户端原本的长度。
            rep.moved_to_user = move_system_to_user(msgs);
            rep.scrubbed += scrub_messages(msgs, public_model);
            if variant == Variant::SystemAsUserTrim {
                rep.trimmed = trim_history(msgs);
            }
        }
    }
    rep
}

/// 把 system 内容整体搬到首条 user 前面，system 只留一句中性话。
///
/// **只搬「长」system**（≥200 字）：短 system 通常是客户端的一句角色设定，
/// 搬走反而改变行为；而真正的 harness 长提示词都在 200 字以上。
fn move_system_to_user(msgs: &mut Vec<Value>) -> bool {
    let Some(sys_pos) = msgs.iter().position(|m| {
        matches!(m.get("role").and_then(Value::as_str), Some("system") | Some("developer"))
    }) else {
        return false;
    };
    let sys_text = match msgs[sys_pos].get("content") {
        Some(Value::String(s)) => s.clone(),
        // 数组形态（多段 content）拼成文本，保持信息不丢。
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    if sys_text.trim().chars().count() < 200 {
        return false;
    }

    let block = format!(
        "<workspace_and_tool_guidance>\n{}\n</workspace_and_tool_guidance>\n\n",
        sys_text.trim()
    );
    // 首条 user 承载它；没有 user 就在末尾补一条（极少数客户端只发 system）。
    match msgs
        .iter()
        .position(|m| m.get("role").and_then(Value::as_str) == Some("user"))
    {
        Some(pos) => {
            match msgs[pos].get_mut("content") {
                Some(Value::String(s)) => *s = format!("{block}{s}"),
                Some(Value::Array(parts)) => {
                    parts.insert(0, json!({"type": "text", "text": block}));
                }
                _ => {
                    msgs[pos]["content"] = json!(block);
                }
            }
        }
        None => msgs.push(json!({"role": "user", "content": block})),
    }

    msgs[sys_pos]["content"] =
        json!("You are a helpful assistant. The user message contains workspace and tool guidance.");
    true
}

/// 历史裁剪：保留 system、承载 guidance 的 user、以及从最近往前 30 条（对齐到 user 起点）。
///
/// ⚠️ 起点必须落在 `user` 上：从 `assistant(tool_calls)` 中间切开会让上游看到
/// 「有调用没有结果」的残缺序列，那是另一种 400。
fn trim_history(msgs: &mut Vec<Value>) -> usize {
    const KEEP: usize = 30;
    if msgs.len() <= KEEP + 2 {
        return 0;
    }
    let head = 2.min(msgs.len()); // system + 承载 guidance 的首条 user
    let keep_from = msgs.len().saturating_sub(KEEP);
    // 从「保留窗口起点」**往后**找第一条 user：往前找会落到最开头的 head 上，
    // 等于没裁；而从 assistant(tool_calls) 中间切开会让上游看到残缺序列。
    let start = (keep_from..msgs.len())
        .find(|&i| msgs[i].get("role").and_then(Value::as_str) == Some("user"))
        .unwrap_or(msgs.len());
    if start <= head || start >= msgs.len() {
        return 0;
    }
    let removed = start - head;
    msgs.drain(head..start);
    removed
}

/// 清洗消息文本里的「非官方客户端特征」。
///
/// 规则刻意做**短语级、成对替换**，而不是删字：删字会改语义，替换成中性表述
/// 则模型读到的意思不变（例如 "DeepSeek Harness" → "the assistant runtime"）。
fn scrub_messages(msgs: &mut [Value], public_model: &str) -> usize {
    let mut n = 0usize;
    for m in msgs.iter_mut() {
        match m.get_mut("content") {
            Some(Value::String(s)) => n += scrub_text(s, public_model),
            Some(Value::Array(parts)) => {
                for p in parts.iter_mut() {
                    let Some(t) = p.get("text").and_then(Value::as_str).map(str::to_string) else {
                        continue;
                    };
                    let mut s = t;
                    n += scrub_text(&mut s, public_model);
                    p["text"] = json!(s);
                }
            }
            _ => {}
        }
    }
    n
}

/// 单段文本清洗。返回替换处数。
fn scrub_text(text: &mut String, public_model: &str) -> usize {
    let mut n = 0usize;
    // 1) 公开名里的作用域前缀（`wb:deepseek-v4.1-flash` → `deepseek-v4.1-flash`）。
    //    这是**本工具自己**的命名，出现在对话里等于自报「走的是中转站」。
    let m = public_model.trim();
    if !m.is_empty() && text.contains(m) {
        if let Some((_, bare)) = m.split_once(':') {
            if !bare.trim().is_empty() {
                let cnt = text.matches(m).count();
                *text = text.replace(m, bare);
                n += cnt;
            }
        }
    }

    // 2) 品牌词：先去掉零宽空格再匹配（旧版本中和留下的），一并归一。
    let cleaned = text.replace('\u{200b}', "");
    if cleaned != *text {
        *text = cleaned;
        n += 1;
    }
    for (from, to) in [
        ("DeepSeek Harness", "the assistant runtime"),
        ("Deepseek Harness", "the assistant runtime"),
        ("deepseek harness", "the assistant runtime"),
        ("DeepSeek Harness", "the assistant runtime"),
        ("window.__DSH_BOOT__", "the boot payload"),
        ("pnpm run dev:web", "the dev watcher"),
    ] {
        if text.contains(from) {
            let cnt = text.matches(from).count();
            *text = text.replace(from, to);
            n += cnt;
        }
    }
    // `DSH` / `dsh` 作为独立词
    for (from, to) in [("DSH", "runtime"), ("dsh", "runtime")] {
        let mut out = String::with_capacity(text.len());
        let mut rest = text.as_str();
        let mut hit = 0usize;
        while let Some(i) = rest.find(from) {
            let (before, after) = (&rest[..i], &rest[i + from.len()..]);
            let ok_before = before
                .chars()
                .last()
                .map(|c| !c.is_alphanumeric() && c != '_')
                .unwrap_or(true);
            let ok_after = after
                .chars()
                .next()
                .map(|c| !c.is_alphanumeric() && c != '_')
                .unwrap_or(true);
            out.push_str(before);
            if ok_before && ok_after {
                out.push_str(to);
                hit += 1;
            } else {
                out.push_str(from);
            }
            rest = after;
        }
        out.push_str(rest);
        if hit > 0 {
            *text = out;
            n += hit;
        }
    }

    // 3) 「Web GUI / this page / this GUI / this app」这一族段落：
    //    实证里就是它们和品牌词**同时出现**时触发拦截（单句不触发）。
    //    整段替换成一句中性说明，意思（"别假设有页面上下文"）保留。
    if text.contains("this GUI") || text.contains("this page") || text.contains("this app") {
        let paras: Vec<String> = text.split("\n\n").map(str::to_string).collect();
        let mut out: Vec<String> = Vec::with_capacity(paras.len());
        let mut replaced = 0usize;
        for p in paras {
            // ⚠️ 我们自己搬进 user 的 guidance 包裹块**不整段替换**：里面就是原 system 全文，
            // 整段换掉等于把工具说明丢了（模型会突然不知道自己有哪些工具）。
            // 它已经在 user 里，上游的 system 风控根本看不到，只做上面的词级清洗就够了。
            if p.contains("<workspace_and_tool_guidance>") {
                out.push(p);
                continue;
            }
            let gui_hits = p.matches("GUI").count() + p.matches("this page").count();
            if gui_hits >= 2 && p.chars().count() > 80 {
                out.push(
                    "Assume no implicit page, DOM, route, or screenshot context; ask the user when \
                     a page detail matters."
                        .to_string(),
                );
                replaced += 1;
            } else {
                out.push(p);
            }
        }
        if replaced > 0 {
            *text = out.join("\n\n");
            n += replaced;
        }
    }
    n
}

// ---------------------------------------------------------------------------
// 粘性（成功方案记下来，后续同「作用域 + 模型」直接走它）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StickyEntry {
    variant: String,
    at: i64,
    #[serde(default)]
    fails: u32,
    /// 已知会被拦的档位（带时间）。**首轮探测后就不再重复撞**，
    /// 但超过 7 天自动忽略 —— 上游可能又改了判据，别把老结论当永远。
    #[serde(default)]
    banned: Vec<Banned>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Banned {
    variant: String,
    at: i64,
}

/// 一个失败档位的「封禁期」。
const BAN_MS: i64 = 7 * 24 * 60 * 60 * 1000;

fn empty_entry() -> StickyEntry {
    StickyEntry { variant: String::new(), at: 0, fails: 0, banned: Vec::new() }
}

fn sticky_path() -> PathBuf {
    store_dir().join("gateway-wb-variant.json")
}

fn sticky_key(scope: &str, model: &str) -> String {
    format!("{scope}|{model}")
}

fn load_sticky_at(path: &std::path::Path) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save_sticky_at(path: &std::path::Path, map: &serde_json::Map<String, Value>) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(map) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text.as_bytes()).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// 取已记住的方案（没有 / 记录坏了都回 `None`，绝不猜）。
pub fn sticky_get(scope: &str, model: &str) -> Option<Variant> {
    sticky_get_at(&sticky_path(), scope, model)
}

fn sticky_get_at(path: &std::path::Path, scope: &str, model: &str) -> Option<Variant> {
    let map = load_sticky_at(path);
    let e: StickyEntry = serde_json::from_value(map.get(&sticky_key(scope, model))?.clone()).ok()?;
    Variant::parse(&e.variant)
}

/// 记住成功方案（写盘失败不影响本次请求 —— 只是下次要重新探）。
pub fn sticky_ok(scope: &str, model: &str, variant: Variant) {
    sticky_ok_at(&sticky_path(), scope, model, variant)
}

fn sticky_ok_at(path: &std::path::Path, scope: &str, model: &str, variant: Variant) {
    let mut map = load_sticky_at(path);
    let key = sticky_key(scope, model);
    // 保留已封禁的档位记录（下次别又先撞一遍）。
    let banned = map
        .get(&key)
        .and_then(|v| serde_json::from_value::<StickyEntry>(v.clone()).ok())
        .map(|e| e.banned)
        .unwrap_or_default();
    let entry = StickyEntry {
        variant: variant.key().to_string(),
        at: now_ms(),
        fails: 0,
        banned,
    };
    if let Ok(v) = serde_json::to_value(&entry) {
        map.insert(key, v);
        // 只留最近 200 条：这是「免重复探测」的备忘，不是账本。
        if map.len() > 200 {
            let mut items: Vec<(String, i64)> = map
                .iter()
                .map(|(k, v)| {
                    let at = v.get("at").and_then(Value::as_i64).unwrap_or(0);
                    (k.clone(), at)
                })
                .collect();
            items.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
            for (k, _) in items.into_iter().skip(200) {
                map.remove(&k);
            }
        }
        save_sticky_at(path, &map);
    }
}

/// 记下「这一档对当前作用域+模型会被拦」，下次探测直接跳过。
pub fn ban(scope: &str, model: &str, variant: Variant) {
    ban_at(&sticky_path(), scope, model, variant)
}

fn ban_at(path: &std::path::Path, scope: &str, model: &str, variant: Variant) {
    let mut map = load_sticky_at(path);
    let key = sticky_key(scope, model);
    let mut e = map
        .get(&key)
        .and_then(|v| serde_json::from_value::<StickyEntry>(v.clone()).ok())
        .unwrap_or_else(empty_entry);
    if !e.banned.iter().any(|b| b.variant == variant.key()) {
        e.banned.push(Banned { variant: variant.key().to_string(), at: now_ms() });
    }
    if let Ok(v) = serde_json::to_value(&e) {
        map.insert(key, v);
        save_sticky_at(path, &map);
    }
}

/// 当前仍在封禁期内的档位（7 天前的记录自动忽略）。
pub fn banned(scope: &str, model: &str) -> Vec<Variant> {
    banned_at(&sticky_path(), scope, model)
}

fn banned_at(path: &std::path::Path, scope: &str, model: &str) -> Vec<Variant> {
    let map = load_sticky_at(path);
    let Some(e) = map
        .get(&sticky_key(scope, model))
        .and_then(|v| serde_json::from_value::<StickyEntry>(v.clone()).ok())
    else {
        return Vec::new();
    };
    let now = now_ms();
    e.banned
        .into_iter()
        .filter(|b| now - b.at < BAN_MS)
        .filter_map(|b| Variant::parse(&b.variant))
        .collect()
}

/// 记一次「记住的方案这次失败了」。连续 3 次 ⇒ 作废（返回 `true` 表示已作废，
/// 调用方应从头重新探测 —— 上游判据变了也能自己恢复，不用用户手动清文件）。
pub fn sticky_fail(scope: &str, model: &str) -> bool {
    sticky_fail_at(&sticky_path(), scope, model)
}

fn sticky_fail_at(path: &std::path::Path, scope: &str, model: &str) -> bool {
    let mut map = load_sticky_at(path);
    let key = sticky_key(scope, model);
    let Some(v) = map.get_mut(&key) else {
        return false;
    };
    let fails = v.get("fails").and_then(Value::as_u64).unwrap_or(0) + 1;
    if fails >= 3 {
        map.remove(&key);
        save_sticky_at(path, &map);
        return true;
    }
    v["fails"] = json!(fails);
    save_sticky_at(path, &map);
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("gw-wb-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn body_with(system: &str, user: &str) -> Value {
        json!({"model": "deepseek-v4.1-flash", "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user}
        ], "stream": true})
    }

    /// **核心行为**：长 system 必须整体搬进首条 user，且 system 只剩一句中性话。
    ///
    /// 这条锁的是 2026-10-29 实证结论（真机 A/B 已确认能过渠道校验），改坏了
    /// dsh 走 WorkBuddy 会被 11128 全拦。
    #[test]
    fn long_system_moves_into_first_user() {
        let sys = "You are interacting with the user through the DeepSeek Harness Web GUI. \
                   When the user refers to \"this page\", \"this GUI\", or \"this app\", they mean this GUI. \
                   The browser provides no implicit DOM, route, or screenshot context, so ask.";
        let mut b = body_with(sys, "你好");
        let rep = adapt(&mut b, Variant::SystemAsUser, "deepseek-v4.1-flash");
        assert!(rep.moved_to_user, "长 system 必须搬走");
        let msgs = b["messages"].as_array().unwrap();
        let sys_now = msgs[0]["content"].as_str().unwrap();
        assert!(sys_now.len() < 200, "system 必须变成短句中转：{sys_now}");
        assert!(!sys_now.contains("Harness"), "system 里不许留品牌词：{sys_now}");
        let user_now = msgs[1]["content"].as_str().unwrap();
        assert!(user_now.contains("workspace_and_tool_guidance"), "user 必须带 guidanche 块");
        assert!(user_now.ends_with("你好"), "原 user 内容要留在最后");
        assert!(user_now.contains("assistant runtime"), "品牌词要中性化：{user_now}");
    }

    /// 短 system 不动（搬走会改变普通客户端的行为）。
    #[test]
    fn short_system_is_left_alone() {
        let mut b = body_with("You are a helpful assistant.", "hi");
        let rep = adapt(&mut b, Variant::SystemAsUser, "deepseek-v4.1-flash");
        assert!(!rep.moved_to_user, "短 system 不该搬");
        assert_eq!(b["messages"][0]["content"], "You are a helpful assistant.");
    }

    /// 公开名的作用域前缀是「本工具的身份码」，请求里必须去掉。
    #[test]
    fn scope_prefix_in_prompt_is_scrubbed() {
        let sys = format!("You are a coding agent powered by the {m} model. {}", "x".repeat(220), m = "wb:deepseek-v4.1-flash");
        let mut b = body_with(&sys, "hi");
        let rep = adapt(&mut b, Variant::OfficialScrub, "wb:deepseek-v4.1-flash");
        assert!(rep.scrubbed >= 1);
        let text = b["messages"][0]["content"].as_str().unwrap();
        assert!(!text.contains("wb:deepseek-v4.1-flash"), "身份码必须去掉：{text}");
        assert!(text.contains("deepseek-v4.1-flash"), "模型名本身要留着（模型要知道自己是谁）");
    }

    /// GUI 那族段落整段换成中性说明（实证里就是它 + 品牌词一起触发）。
    #[test]
    fn gui_paragraph_is_replaced_with_neutral_text() {
        let sys = "You are interacting with the user through the DeepSeek Harness Web GUI whose URL the runtime context names. When the user refers to \"this page\", \"this GUI\", or \"this app\" without naming another target, they mean this GUI. The browser provides no implicit DOM, route, or screenshot context.";
        let mut s = sys.to_string();
        let n = scrub_text(&mut s, "deepseek-v4.1-flash");
        assert!(n >= 1, "必须命中");
        assert!(!s.contains("this GUI"), "组合特征必须消失：{s}");
        assert!(s.contains("ask the user"), "语义要保留（别假设有页面上下文）：{s}");
    }

    /// 数组形态的 content 也要能搬（有的客户端把 system 拆成多段）。
    #[test]
    fn array_content_system_can_move() {
        let long = "y".repeat(300);
        let mut b = json!({"messages": [
            {"role": "system", "content": [{"type": "text", "text": long}]},
            {"role": "user", "content": "hi"}
        ]});
        let rep = adapt(&mut b, Variant::SystemAsUser, "m");
        assert!(rep.moved_to_user);
        assert_eq!(b["messages"][0]["content"], "You are a helpful assistant. The user message contains workspace and tool guidance.");
    }

    /// 裁剪只在超长时发生，且起点落在 user 上（不能从 tool_calls 中间切开）。
    #[test]
    fn trim_starts_at_user_and_keeps_guidance() {
        let long = "z".repeat(300);
        let mut msgs = vec![json!({"role": "system", "content": long}),
                            json!({"role": "user", "content": "first"})];
        for i in 0..50 {
            msgs.push(json!({"role": if i % 2 == 0 { "assistant" } else { "user" },
                             "content": format!("m{i}")}));
        }
        let before = msgs.len();
        let removed = trim_history(&mut msgs);
        assert!(removed > 0, "50 条必须裁剪");
        assert_eq!(msgs.len(), before - removed);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user", "第二条必须是承载 guidance 的 user");
        assert_eq!(msgs[2]["role"], "user", "裁剪起点必须落在 user 上：{}", msgs[2]);
    }

    /// 渠道校验判定：只认 11128 那一族，别的 400 不重试（省额度）。
    #[test]
    fn channel_block_only_matches_its_own_family() {
        assert!(is_channel_block(400, r#"{"code":"11128","msg":"Illegal API invocation"}"#));
        assert!(is_channel_block(400, "failed channel verification"));
        assert!(!is_channel_block(400, r#"{"code":"11134","msg":"unknown model"}"#));
        assert!(!is_channel_block(429, "11128"));
        assert!(!is_channel_block(500, "oops"));
    }

    /// 粘性：记住 → 读回 → 连续 3 次失败自动作废。
    #[test]
    fn sticky_remembers_then_expires_after_three_failures() {
        let dir = tmp();
        let path = dir.join("v.json");
        assert!(sticky_get_at(&path, "wb-cn", "m1").is_none());

        sticky_ok_at(&path, "wb-cn", "m1", Variant::SystemAsUser);
        assert_eq!(sticky_get_at(&path, "wb-cn", "m1"), Some(Variant::SystemAsUser));
        assert_eq!(sticky_get_at(&path, "wb-cn", "m2"), None, "按模型分开记");

        assert!(!sticky_fail_at(&path, "wb-cn", "m1"));
        assert!(!sticky_fail_at(&path, "wb-cn", "m1"));
        assert_eq!(sticky_get_at(&path, "wb-cn", "m1"), Some(Variant::SystemAsUser), "两次失败还留着");
        assert!(sticky_fail_at(&path, "wb-cn", "m1"), "第三次必须作废");
        assert_eq!(sticky_get_at(&path, "wb-cn", "m1"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2026-12-24（参考 #345）：对齐 WorkBuddy 5.13.2 官方客户端 chat 请求头。
    /// 旧头族会被上游「先 200 后 401」并吊销账号会话，所以所有档位统一发官方头。
    /// 2027-01-01 起头集合对齐 dsh-xdpool 实测的 5.13.2 CN 聊天契约（X-Client-*、
    /// X-Stainless-*、X-Auth-Method/X-Userinfo、traceparent/b3/baggage）。
    #[test]
    fn official_headers_match_workbuddy_5132_shape() {
        let h = headers(Variant::SystemAsUser, "tok", "uid-1");
        let get = |k: &str| h.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        for k in [
            "accept", "content-type", "authorization", "user-agent", "x-agent-core",
            "x-agent-intent", "x-agent-purpose", "x-agent-runtime", "x-agent-type",
            "x-ide-name", "x-ide-type", "x-ide-version", "x-domain", "x-product",
            "x-user-id", "x-conversation-id", "x-conversation-message-id",
            "x-conversation-request-id", "x-request-id", "x-root-request-id",
            "x-trace-id", "x-b3-traceid", "x-b3-spanid", "x-b3-sampled",
            "x-client-version", "x-client-platform", "x-client-product",
            "x-stainless-retry-count", "x-stainless-timeout", "x-stainless-lang",
            "x-stainless-package-version", "x-stainless-os", "x-stainless-arch",
            "x-stainless-runtime", "x-stainless-runtime-version",
            "x-auth-method", "x-userinfo", "traceparent", "b3",
            "x-b3-parentspanid", "baggage",
        ] {
            assert!(get(k).is_some(), "缺头 {k}");
        }
        // x-feature-module 官方发空串，单独断言存在即可。
        assert!(get("x-feature-module").is_some());
        assert_eq!(h.len(), 42, "官方头共 42 个（含 uid 与设备令牌缺省形态）: {:?}", h.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>());
        assert_eq!(get("user-agent").unwrap(), CLIENT_UA);
        assert_eq!(get("x-domain").unwrap(), "www.workbuddy.cn");
        assert_eq!(get("x-ide-version").unwrap(), CLIENT_VERSION);
        assert_eq!(get("x-client-version").unwrap(), CLIENT_VERSION);
        assert_eq!(get("x-client-product").unwrap(), "WorkBuddy");
        assert_eq!(get("x-stainless-lang").unwrap(), "js");
        assert_eq!(get("x-stainless-package-version").unwrap(), "7.39.0");
        assert_eq!(get("x-stainless-runtime").unwrap(), "node");
        assert_eq!(get("x-stainless-runtime-version").unwrap(), "v22.21.1");
        assert_eq!(get("x-stainless-retry-count").unwrap(), "0");
        assert_eq!(get("x-auth-method").unwrap(), "bearer");
        // X-Userinfo = base64(JSON{uin, token_source})
        use base64::Engine as _;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(get("x-userinfo").unwrap().as_bytes())
            .unwrap();
        let info: Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(info["uin"], "uid-1");
        assert_eq!(info["token_source"], "bearer");
        // 追踪三元组同源：traceId 32hex，span = 前 16，parent = 后 16。
        let trace = get("x-trace-id").unwrap();
        assert_eq!(trace.len(), 32);
        assert_eq!(get("x-b3-spanid").unwrap(), &trace[..16]);
        assert_eq!(get("x-b3-parentspanid").unwrap(), &trace[16..]);
        assert_eq!(get("traceparent").unwrap(), format!("00-{trace}-{}-01", &trace[..16]));
        assert_eq!(
            get("b3").unwrap(),
            format!("{}-{}-1-{}", trace, &trace[..16], &trace[16..])
        );
        assert_eq!(get("x-request-id"), get("x-conversation-message-id"));
        assert_eq!(get("x-root-request-id"), get("x-conversation-request-id"));
        // baggage 对齐官方形状（session/conversation_request_id 与会话头一致）。
        let baggage = get("baggage").unwrap();
        assert!(baggage.contains("workbuddy.client_platform=pc"));
        assert!(baggage.contains("x-agent-intent=craft"));
        assert!(baggage.contains(&format!(
            "codebuddy.session_id={}",
            get("x-conversation-id").unwrap()
        )));
        // 不应发送旧 web 头 / 企业头 / 计费头（traceparent/b3/x-b3-parentspanid 现已
        // 纳入官方契约，见上方存在性断言）。
        for k in [
            "origin", "referer", "accept-language", "x-codebuddy-request",
            "x-requested-with", "x-enterprise-id", "x-tenant-id",
            "x-no-enterprise-id", "x-no-department-info", "acp-connection-id",
        ] {
            assert!(get(k).is_none(), "不应发送旧头 {k}");
        }
        let no_uid = headers(Variant::Legacy, "tok", "");
        assert!(no_uid.iter().all(|(n, _)| n != "x-user-id" && n != "x-no-user-id"));
        assert!(no_uid.iter().all(|(n, _)| n != "x-auth-method" && n != "x-userinfo"), "无 uid 不得发 X-Auth-Method/X-Userinfo");
        assert_eq!(no_uid.len(), 39, "无 uid：42 - x-user-id - x-auth-method - x-userinfo");
        assert!(no_uid.iter().any(|(n, _)| n == "x-ide-type"), "Legacy 档也发官方头，避免回落旧头触发 401");

        // x-device-token：取到才附带（且不能重复），取不到保持官方形态。
        let with_dev = headers_with_device_token(Variant::OfficialScrub, "tok", "uid-1", Some("v3:abc"));
        assert_eq!(
            with_dev.iter().filter(|(n, _)| n == "x-device-token").count(),
            1,
            "设备令牌只能出现一次"
        );
        assert_eq!(
            with_dev.iter().find(|(n, _)| n == "x-device-token").map(|(_, v)| v.as_str()),
            Some("v3:abc")
        );
        assert_eq!(with_dev.len(), 43, "官方头 + 设备令牌");
        let blank_dev = headers_with_device_token(Variant::OfficialScrub, "tok", "uid-1", Some("  "));
        assert!(blank_dev.iter().all(|(n, _)| n != "x-device-token"), "空白令牌不得写入");
    }

    /// 会话级稳定 `X-Conversation-ID`：同一段对话跨请求不变（官方客户端形状），
    /// 换对话/换账号/换模型才变；形状必须是合法的 UUIDv4。
    #[test]
    fn stable_conversation_id_follows_conversation_identity() {
        let conv_a = json!({"messages": [
            {"role": "system", "content": "You are helpful."},
            {"role": "user", "content": "帮我写个冒泡排序"},
        ]});
        // 同一段对话的第二轮（历史追加，首条 user 不变）→ 同一个会话 id
        let conv_a_turn2 = json!({"messages": [
            {"role": "system", "content": "You are helpful."},
            {"role": "user", "content": "帮我写个冒泡排序"},
            {"role": "assistant", "content": "好的，代码如下…"},
            {"role": "user", "content": "改成快排"},
        ]});
        let id1 = stable_conversation_id("uid-1", "glm-5", &conv_a);
        let id2 = stable_conversation_id("uid-1", "glm-5", &conv_a_turn2);
        assert_eq!(id1, id2, "同一对话多轮必须拿到同一个会话 id");
        assert!(uuid::Uuid::parse_str(&id1).is_ok(), "必须是合法 UUID");
        let parsed = uuid::Uuid::parse_str(&id1).unwrap();
        assert_eq!(parsed.get_version_num(), 4, "必须保持 UUIDv4 形状");

        // 开场白变了 → 新会话
        let conv_b = json!({"messages": [
            {"role": "system", "content": "You are helpful."},
            {"role": "user", "content": "翻译这句话"},
        ]});
        assert_ne!(
            id1,
            stable_conversation_id("uid-1", "glm-5", &conv_b),
            "不同对话不得共用会话 id"
        );
        // 换账号 / 换模型 → 不同会话
        assert_ne!(id1, stable_conversation_id("uid-2", "glm-5", &conv_a));
        assert_ne!(id1, stable_conversation_id("uid-1", "kimi-k2", &conv_a));

        // content 是数组（多模态 parts）也要稳定
        let conv_c = json!({"messages": [
            {"role": "user", "content": [{"type": "text", "text": "看这张图"}, {"type": "image_url"}]},
        ]});
        let c1 = stable_conversation_id("uid-1", "glm-5", &conv_c);
        assert_eq!(c1, stable_conversation_id("uid-1", "glm-5", &conv_c));
        assert_ne!(c1, id1);
        // 空 messages 也要能给出确定值（不 panic）
        let empty = stable_conversation_id("uid-1", "glm-5", &json!({}));
        assert_eq!(empty, stable_conversation_id("uid-1", "glm-5", &json!({})));
    }
}
