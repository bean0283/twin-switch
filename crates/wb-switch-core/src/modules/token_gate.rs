//! 同账号刷新的**串行门闩**（一次性轮换令牌的唯一护栏）。
//!
//! ## 为什么需要
//!
//! Trae / WorkBuddy / Qoder 的 `refresh_token` 都是**一次性轮换**的：用一次就作废，
//! 同时下发新的一枚。而每家都有不止一条路径会去刷同一个账号 ——
//! 手动续期、积分/额度查询遇 401、批量续期、切号前的保活。
//!
//! 它们各自拿着**调用方早先读出的快照**去刷。两条路径用同一枚旧令牌先后打过去，
//! 第二条会被上游判成「已作废的令牌又被使用」，上游于是把**整个令牌族**吊销，
//! 连第一条刚拿到的新令牌一起作废 —— 用户看到的是「好几个账号同一秒全变成需重新登录」。
//!
//! 同类项目 NextAgentX 在 2026-12-01 就是这么一次废掉 6 个账号的（对方发布说明原文：
//! 「两个缺陷叠加：会刷新同一账号的路径有四个，它们之间没有串行；每次刷新用的又是
//! 调用方早先读出的快照」）。workbuddy-shift 0.7.4 修的是同一件事。
//!
//! ## 用法
//!
//! ```ignore
//! let gate = token_gate::gate(&format!("{client_key}::{account_id}"));
//! let _held = gate.lock().await;
//! // ⚠️ 进锁之后**必须重读**账号档，用磁盘上最新的那枚令牌去刷。
//! let latest = read_account(account_id)?;
//! let refreshed = refresh(latest).await?;
//! write_back(refreshed)?;   // 写回也在锁内，否则后到的调用会用旧值覆盖
//! ```
//!
//! 锁按「客户端 + 账号」分开：不同账号、不同客户端互不阻塞，批量续期不会被拖成串行。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

static GATES: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();

/// 取某个账号的刷新门闩。同一 `key` 永远拿到同一把锁。
///
/// `key` 建议写成 `"{clientKey}::{accountId}"`：同名的账号 id 在不同客户端上可能是
/// 不同的人（Trae 的账号库与 WorkBuddy 的账号库完全独立）。
pub fn gate(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    let table = GATES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = table.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 并发行为：同 key 的临界区**严格串行**（同时最多一个在里），这是防「令牌族吊销」的
    /// 核心契约 —— 只测「拿到同一把锁」不够，锁可能是空的。
    #[tokio::test(flavor = "current_thread")]
    async fn same_key_runs_one_at_a_time() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let active = std::sync::Arc::new(AtomicUsize::new(0));
        let peak = std::sync::Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..5 {
            let g = gate("serial::u1");
            let a = active.clone();
            let p = peak.clone();
            handles.push(tokio::spawn(async move {
                let _held = g.lock().await;
                let now = a.fetch_add(1, Ordering::SeqCst) + 1;
                p.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                a.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 1, "同 key 必须严格串行，否则并发刷新会撞出令牌复用");
    }

    /// 同一个 key 必须拿到**同一把**锁（否则等于没串行）；不同 key 必须是两把。
    #[test]
    fn same_key_shares_one_gate_and_different_keys_do_not() {
        let a = gate("trae-cn::u1");
        let b = gate("trae-cn::u1");
        let c = gate("trae-cn::u2");
        assert!(Arc::ptr_eq(&a, &b), "同 key 必须是同一把锁");
        assert!(!Arc::ptr_eq(&a, &c), "不同 key 不能共用一把锁");
    }
}
