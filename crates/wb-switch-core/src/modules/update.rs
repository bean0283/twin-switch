//! 自动更新：检查公开 GitHub Releases 上的新版本。
//!
//! 版本检查**刻意不走 GitHub API**（`api.github.com` 对未认证请求限 60 次/小时/IP，
//! 一次误循环就会把配额打光），改用两条都不吃配额的路子：
//!
//! 1. **主端点**：release 资产里的 updater manifest（`latest.json`）。它挂在
//!    `releases/latest/download/` 下，就是普通的资产下载，不计 API 配额；
//! 2. **兜底端点**：请求 `/releases/latest` 但**不跟随重定向**，从 302 的
//!    `Location` 头（形如 `.../releases/tag/v0.2.0`）里解析 tag。
//!
//! 成功结果进程级缓存 6 小时（失败**不**缓存，否则一次网络抖动会冻住半小时）；
//! 用户手动点「检查更新」传 `force=true` 绕过缓存。
//!
//! 下载与安装**不在这里**：走 `tauri-plugin-updater` 的 Rust API（签名校验在
//! `Update::download` 内部完成），见 `src-tauri/src/update_service.rs`。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use crate::modules::config::{
    atomic_write, http_request_raw, now_ms, store_dir,
};

/// 应用当前版本（来自 `Cargo.toml` 的 `package.version`）。
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GITHUB_OWNER: &str = "bean0283";

/// GitHub 的公开加速镜像（前缀式：`{mirror}{完整 github url}`）。
///
/// 为什么需要：部分网络下 `github.com` 整站不可达（实测 2026-12 本机 SSH 22 与
/// HTTPS 443 都不通，只有 `ssh.github.com:443` 可用），更新检查与下载会**长时间挂住**，
/// 界面上表现为「点了检查更新就卡死、关不掉」。
///
/// 顺序即优先级：主站永远排第一，镜像只在前一个失败后才试。
/// 用户可以在 `update.json` 里用 `mirrors: [...]` 覆盖这份内置表。
/// 顺序按 **2026-12-14 本机实测**排的，不是凭印象：
/// - `gh-proxy.com`  ✅ 能取到 `releases/download/...` 的资产（9 MB 安装包 42 秒下完）
/// - `ghproxy.net`   ⚠️ 对 `api.github.com` 直接 403；资产路径未单独验证，留作备选
/// - `ghfast.top`    ❌ 直连超时
///
/// 换镜像时先手工验一次：`curl -sI {mirror}https://github.com/OWNER/REPO/releases/download/TAG/FILE`
pub const GITHUB_MIRRORS: &[&str] = &[
    "https://gh-proxy.com/",
    "https://ghproxy.net/",
    "https://ghfast.top/",
];

/// 当前生效的镜像前缀：配置里有就用配置的，否则用内置。
pub fn mirrors(cfg: &Value) -> Vec<String> {
    let from_cfg: Vec<String> = cfg
        .get("mirrors")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    // 统一成「以 / 结尾」：拼 URL 时不用再判。
                    if s.ends_with('/') {
                        s.to_string()
                    } else {
                        format!("{s}/")
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    if from_cfg.is_empty() {
        GITHUB_MIRRORS.iter().map(|s| s.to_string()).collect()
    } else {
        from_cfg
    }
}

/// 把一个 github URL 展开成「主站 + 各镜像」的候选表。
///
/// 只对 github.com 的地址做镜像拼接 —— 别的域名套前缀没意义，反而可能被镜像站拒。
pub fn with_mirrors(url: &str, mirrors: &[String]) -> Vec<String> {
    let mut out = vec![url.to_string()];
    if url.starts_with("https://github.com/") {
        for m in mirrors {
            out.push(format!("{m}{url}"));
        }
    }
    out
}
pub const GITHUB_REPO: &str = "twin-switch";

/// 成功结果缓存有效期（6 小时）。后台周期检查（30 分钟一轮）多数轮次命中缓存、
/// 不发网络请求；设置页 / 界面上手动点「检查更新」传 `force=true` 强制刷新。
const CACHE_TTL_SECS: i64 = 6 * 60 * 60;

/// 进程级内存缓存。**只缓存 `ok=true` 的结果**，失败不写缓存。
struct CachedCheck {
    checked_at: i64,
    value: Value,
}

static CACHE: Mutex<Option<CachedCheck>> = Mutex::new(None);

pub fn now_secs() -> i64 {
    now_ms() / 1000
}

/// 更新相关配置的落盘位置（`~/.twin-switch/update.json`）。
///
/// 目前只认一个字段 `proxy`：GitHub 在部分网络环境下直连不通时，
/// 手写 `{"proxy": "http://127.0.0.1:7890"}` 即可让检查与下载都走代理。
/// 文件不存在 = 直连，属正常情况。
pub fn update_config_file() -> PathBuf {
    store_dir().join("update.json")
}

/// 读取更新配置。**永不返回 token**：这是公开仓库，不需要也不需要凭据。
pub fn load_update_config() -> Value {
    let mut proxy = String::new();
    let f = update_config_file();
    if f.exists() {
        if let Ok(text) = std::fs::read_to_string(&f) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(value) = v.get("proxy").and_then(Value::as_str) {
                    proxy = value.trim().to_string();
                }
            }
        }
    }
    json!({ "owner": GITHUB_OWNER, "repo": GITHUB_REPO, "proxy": proxy })
}

/// 保存更新配置（界面暂未暴露入口，留给「网络设置」用）。
pub fn save_update_config(cfg: &Value) -> std::io::Result<()> {
    let proxy = cfg
        .get("proxy")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let clean = json!({ "owner": GITHUB_OWNER, "repo": GITHUB_REPO, "proxy": proxy });
    std::fs::create_dir_all(store_dir())?;
    atomic_write(
        &update_config_file(),
        &serde_json::to_string_pretty(&clean).unwrap_or_default(),
    )
}

fn version_tuple(v: &str) -> Vec<i64> {
    // 先截掉预发布 / 构建后缀：`1.2.3-beta.1` → `1.2.3`。
    //
    // 不截会出事：按 `.` 切之后 `-beta` 段虽然被丢弃，但它后面的 `.1` 会**补位成第三段**，
    // 于是 `0.2.0-beta.1` 被算成 `[0,2,1]` —— 反而比正式的 `0.2.0` 还大。
    // 本项目只发正式版，后缀一律不参与比较。
    let core = v.trim_start_matches('v');
    let core = core.split(['-', '+']).next().unwrap_or(core);
    core.split('.').filter_map(|x| x.parse::<i64>().ok()).collect()
}

/// 版本比较：`a > b` 返回 1，`a < b` 返回 -1，相等返回 0。
///
/// 按点分段转整数比较，段数不齐时缺的段按 0 补齐（`0.2` == `0.2.0`）；
/// 预发布 / 构建后缀整个截掉（`0.2.0-beta.1` == `0.2.0`）。
pub fn compare_versions(a: &str, b: &str) -> i64 {
    let ta = version_tuple(a);
    let tb = version_tuple(b);
    for i in 0..ta.len().max(tb.len()) {
        let x = ta.get(i).copied().unwrap_or(0);
        let y = tb.get(i).copied().unwrap_or(0);
        if x != y {
            return if x > y { 1 } else { -1 };
        }
    }
    0
}

/// updater manifest 的候选 URL（按优先级）。
///
/// 本项目的 manifest 只有合并版 `latest.json` 一份（Windows 单平台分发），
/// 但保留平台专名候选：将来若要分平台发，不必改客户端代码。
pub fn updater_manifest_urls(owner: &str, repo: &str, os: &str, arch: &str) -> Vec<String> {
    let os_slug = match os {
        "macos" | "darwin" => "macos",
        other => other,
    };
    let mut urls = vec![format!(
        "https://github.com/{owner}/{repo}/releases/latest/download/latest.json"
    )];
    urls.push(format!(
        "https://github.com/{owner}/{repo}/releases/latest/download/latest-{os_slug}-{arch}.json"
    ));
    urls.dedup();
    urls
}

/// 带镜像的 manifest 候选：**主站的两个在前，镜像按顺序跟在后面**。
///
/// 不按「镜像优先」排：能直连的用户不该多绕一跳（镜像站本身也可能慢或限流）。
pub fn updater_manifest_candidates(
    owner: &str,
    repo: &str,
    os: &str,
    arch: &str,
    mirrors: &[String],
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for url in updater_manifest_urls(owner, repo, os, arch) {
        for u in with_mirrors(&url, mirrors) {
            if !out.contains(&u) {
                out.push(u);
            }
        }
    }
    out
}

/// 检查阶段用的 HTTP 客户端：**单个源最多 `secs` 秒**。
///
/// 为什么要单独一个：通用客户端总超时 30 秒、连接 5 秒，而检查现在要依次试
/// 「主站 + N 个镜像」。GitHub 不可达时每个源都吃满 30 秒，用户看到的就是
/// 「点了检查更新，弹窗关不掉、程序像死了一样」（2026-12-14 反馈）。
/// 8 秒足够跑完一个 manifest 请求，失败就换下一个源。
///
/// ⚠️ `follow_redirects` 必须按用途分开：
/// - **manifest 要跟随**：镜像前缀站（实测 `gh-proxy.com` 2026-12-14）对
///   `.../releases/latest/download/latest.json` 回 **302 → release-assets.githubusercontent.com**。
///   不跟随就把 302 当成失败，3 个候选各白等 8 秒，镜像等于没接上。
/// - **`/releases/latest` 不跟随**：那条要读 302 的 `Location` 头解析 tag，
///   跟过去拿到的是几十 KB 的发布页 HTML。
fn quick_client(proxy: Option<&str>, secs: u64, follow_redirects: bool) -> Option<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(secs))
        .connect_timeout(std::time::Duration::from_secs(4))
        .redirect(if follow_redirects {
            // 镜像 → release-assets 一般一跳，留 5 跳余量（含个别镜像的二次跳转）。
            reqwest::redirect::Policy::limited(5)
        } else {
            reqwest::redirect::Policy::none()
        })
        .user_agent("TwinSwitch");
    if let Some(p) = proxy.map(str::trim).filter(|v| !v.is_empty()) {
        b = b.proxy(reqwest::Proxy::all(p).ok()?);
    }
    b.build().ok()
}

/// 主端点：拉取 updater manifest。成功返回解析后的 JSON（含 `version` / `pub_date`）。
async fn fetch_manifest_version(
    owner: &str,
    repo: &str,
    proxy: Option<&str>,
    mirrors: &[String],
) -> Result<Value, String> {
    let mut last_err = "更新清单解析失败".to_string();
    // 循环外只建一次：每个候选都新建 client 会重复加载根证书（3 个源 = 3 次初始化）。
    let Some(client) = quick_client(proxy, 8, true) else {
        return Err("无法创建检查客户端".to_string());
    };
    for url in updater_manifest_candidates(
        owner,
        repo,
        std::env::consts::OS,
        std::env::consts::ARCH,
        mirrors,
    ) {
        match client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<Value>().await {
                    Ok(v) => {
                        let version = v.get("version").and_then(|x| x.as_str()).unwrap_or("");
                        if !version.trim().is_empty() {
                            return Ok(v);
                        }
                        last_err = "更新清单里没有 version 字段".to_string();
                    }
                    Err(e) => last_err = format!("更新清单解析失败：{e}"),
                }
            }
            Ok(resp) => last_err = format!("HTTP {}", resp.status()),
            Err(e) => last_err = format!("{e}"),
        }
    }
    Err(last_err)
}

/// 兜底端点：请求 `/releases/latest`，读 302 的 `Location` 头解析 tag。
///
/// **必须禁止跟随重定向**：跟过去拿到的是发布页 HTML（几十 KB），既浪费流量又解析不出东西。
/// 成功返回 tag（如 `v0.2.0`），失败返回可读错误 + code（状态码或 -1）。
async fn fetch_latest_tag(
    owner: &str,
    repo: &str,
    proxy: Option<&str>,
    mirrors: &[String],
) -> Result<String, (String, i64)> {
    // 兜底端点也走镜像：主站不可达时这一条是最后的希望。
    let base = format!("https://github.com/{owner}/{repo}/releases/latest");
    let mut last: Option<(String, i64)> = None;
    for url in with_mirrors(&base, mirrors) {
        match fetch_latest_tag_one(&url, proxy).await {
            Ok(tag) => return Ok(tag),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| ("未找到可用的发布版本".to_string(), 404)))
}

/// 单个候选地址取 tag（[`fetch_latest_tag`] 的内部步骤，逐镜像调用）。
async fn fetch_latest_tag_one(url: &str, proxy: Option<&str>) -> Result<String, (String, i64)> {
    let mut headers = HashMap::new();
    headers.insert("Accept".to_string(), "text/html".to_string());
    headers.insert("User-Agent".to_string(), "TwinSwitch".to_string());
    let (status, resp_headers, body) =
        http_request_raw(&url, "GET", None, Some(&headers), proxy, false).await;

    if status == 0 {
        let msg = if body.trim().is_empty() {
            "网络请求失败".to_string()
        } else {
            body
        };
        return Err((msg, -1));
    }
    if status == 404 {
        // 没有正式 release，或仓库不存在。
        return Err(("未找到可用的发布版本".to_string(), 404));
    }
    let location = resp_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("location"))
        .map(|(_, v)| v.clone());
    let location = match location {
        Some(location) => location,
        None => {
            return Err((
                format!("无法获取发布页跳转地址（HTTP {status}）"),
                status as i64,
            ))
        }
    };
    let tag = location.rsplit('/').next().unwrap_or("").trim().to_string();
    if tag.is_empty() || !location.contains("/releases/tag/") {
        return Err(("无法解析发布版本标签".to_string(), -1));
    }
    Ok(tag)
}

/// 查询最新 Release 并与本地版本对比。
///
/// `force=true` 绕过缓存强制刷新（界面手动检查）；否则 6 小时内的成功结果直接返回，
/// 一个字节的网络请求都不发。主端点失败时自动走 302 兜底；两个都失败才报错。
pub async fn update_check(proxy: Option<&str>, force: bool) -> Value {
    if !force {
        if let Some(cached) = CACHE.lock().unwrap().as_ref() {
            if now_secs() - cached.checked_at < CACHE_TTL_SECS {
                return cached.value.clone();
            }
        }
    }

    let cfg = load_update_config();
    let owner = cfg
        .get("owner")
        .and_then(|v| v.as_str())
        .unwrap_or(GITHUB_OWNER)
        .to_string();
    let repo = cfg
        .get("repo")
        .and_then(|v| v.as_str())
        .unwrap_or(GITHUB_REPO)
        .to_string();
    let configured_proxy = cfg
        .get("proxy")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let proxy = proxy.or(configured_proxy);
    // 镜像表：配置覆盖优先，否则用内置（见 [`GITHUB_MIRRORS`]）。
    let mirrors = mirrors(&cfg);
    let release_url = format!("https://github.com/{owner}/{repo}/releases/latest");
    let current = APP_VERSION.to_string();

    // 主端点：updater manifest（release 资产下载，不计 GitHub API 配额）。
    if let Ok(manifest) = fetch_manifest_version(&owner, &repo, proxy, &mirrors).await {
        let version = manifest
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let latest = version.strip_prefix('v').unwrap_or(version).to_string();
        let tag = format!("v{latest}");
        let release_name = manifest
            .get("notes")
            .and_then(|v| v.as_str())
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(&tag)
            .to_string();
        let published_at = manifest
            .get("pub_date")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let value = json!({
            "ok": true,
            "current": current,
            "latest": latest,
            "latestTag": tag,
            "hasUpdate": compare_versions(&latest, &current) > 0,
            "releaseName": release_name,
            "releaseUrl": release_url,
            "publishedAt": published_at,
            "checkedAt": now_secs(),
        });
        *CACHE.lock().unwrap() = Some(CachedCheck {
            checked_at: now_secs(),
            value: value.clone(),
        });
        return value;
    }

    // 兜底端点：`/releases/latest` 的 302 Location 头（仅主端点失败时走）。
    match fetch_latest_tag(&owner, &repo, proxy, &mirrors).await {
        Ok(tag) => {
            let latest = tag.strip_prefix('v').unwrap_or(&tag).to_string();
            let value = json!({
                "ok": true,
                "current": current,
                "latest": latest,
                "latestTag": tag,
                "hasUpdate": compare_versions(&latest, &current) > 0,
                "releaseName": tag.clone(),
                "releaseUrl": release_url,
                "checkedAt": now_secs(),
            });
            *CACHE.lock().unwrap() = Some(CachedCheck {
                checked_at: now_secs(),
                value: value.clone(),
            });
            value
        }
        Err((msg, code)) => json!({
            "ok": false,
            "error": msg,
            "message": format!("{msg}（code={code}）"),
            "releaseUrl": release_url,
        }),
    }
}

#[cfg(test)]
mod mirror_tests {
    use super::*;

    /// 镜像候选：主站永远第一，镜像按表顺序跟在后面；非 github.com 的地址不套前缀。
    #[test]
    fn mirrors_appended_after_primary() {
        let ms = vec!["https://m1/".to_string(), "https://m2/".to_string()];
        let urls = with_mirrors("https://github.com/o/r/releases/latest/download/latest.json", &ms);
        assert_eq!(urls[0], "https://github.com/o/r/releases/latest/download/latest.json");
        assert_eq!(urls[1], "https://m1/https://github.com/o/r/releases/latest/download/latest.json");
        assert_eq!(urls[2], "https://m2/https://github.com/o/r/releases/latest/download/latest.json");

        // 非 github 域名：不拼接（套前缀没意义，还可能被镜像站拒）
        let other = with_mirrors("https://example.com/x.json", &ms);
        assert_eq!(other.len(), 1);
    }

    /// 配置能覆盖内置镜像表；空表 / 非法值回落内置。
    #[test]
    fn mirrors_config_overrides_builtin() {
        let cfg = serde_json::json!({ "mirrors": ["https://custom.example/"] });
        assert_eq!(mirrors(&cfg), vec!["https://custom.example/".to_string()]);

        // 没写结尾斜杠也会补上
        let cfg2 = serde_json::json!({ "mirrors": ["https://no-slash.example"] });
        assert_eq!(mirrors(&cfg2), vec!["https://no-slash.example/".to_string()]);

        // 空数组 → 内置
        let cfg3 = serde_json::json!({ "mirrors": [] });
        assert_eq!(mirrors(&cfg3).len(), GITHUB_MIRRORS.len());

        // 全空白 → 内置
        let cfg4 = serde_json::json!({ "mirrors": ["  ", ""] });
        assert_eq!(mirrors(&cfg4).len(), GITHUB_MIRRORS.len());
    }

    /// 完整候选表：两个 github 形态 × (1 主站 + N 镜像)，且去重。
    #[test]
    fn manifest_candidates_cover_all_sources() {
        let ms = vec!["https://m1/".to_string()];
        let c = updater_manifest_candidates("o", "r", "windows", "x86_64", &ms);
        // latest.json 与 latest-windows-x86_64.json 各 2 条（主站 + 1 镜像）
        assert_eq!(c.len(), 4, "实际：{c:?}");
        assert!(c[0].starts_with("https://github.com/"), "主站必须先试");
        assert_eq!(c.iter().filter(|u| u.contains("m1/")).count(), 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_versions_orders_semver() {
        assert_eq!(compare_versions("0.2.0", "0.2.0"), 0);
        assert_eq!(compare_versions("v0.2.1", "0.1.0"), 1);
        assert_eq!(compare_versions("0.1.0", "0.2.0"), -1);
        assert_eq!(compare_versions("1.0.0", "0.9.9"), 1, "跨大版本按数值比，不按字符串");
        assert_eq!(compare_versions("0.10.0", "0.9.0"), 1, "两位数是 10 不是 1");
        assert_eq!(compare_versions("0.2", "0.2.0"), 0, "段数不齐按 0 补齐");
        assert_eq!(
            compare_versions("0.2.0-beta.1", "0.2.0"),
            0,
            "预发布后缀整个截掉，不能把 `.1` 补位成第三段"
        );
        assert_eq!(compare_versions("0.10.0-beta.2", "0.9.9"), 1);
    }

    #[test]
    fn updater_manifest_urls_prefers_merged_then_platform() {
        let urls = updater_manifest_urls("bean0283", "twin-switch", "windows", "x86_64");
        assert_eq!(
            urls,
            vec![
                "https://github.com/bean0283/twin-switch/releases/latest/download/latest.json",
                "https://github.com/bean0283/twin-switch/releases/latest/download/latest-windows-x86_64.json",
            ]
        );
    }

    #[test]
    fn updater_manifest_urls_normalizes_darwin_to_macos() {
        let urls = updater_manifest_urls("bean0283", "twin-switch", "darwin", "aarch64");
        assert!(urls[1].ends_with("latest-macos-aarch64.json"), "{urls:?}");
    }

    #[test]
    fn version_constants_point_at_the_real_repo() {
        assert_eq!(GITHUB_OWNER, "bean0283");
        assert_eq!(GITHUB_REPO, "twin-switch");
        assert!(!APP_VERSION.is_empty());
    }

    /// 配置读取永不返回 token，且缺文件时给出默认 owner/repo。
    #[test]
    fn load_update_config_defaults_without_file() {
        let cfg = load_update_config();
        assert_eq!(cfg.get("owner").and_then(Value::as_str), Some(GITHUB_OWNER));
        assert_eq!(cfg.get("repo").and_then(Value::as_str), Some(GITHUB_REPO));
        assert!(cfg.get("token").is_none());
    }
}
