//! 定制（2026-10-23）：域名解析结果择优。
//!
//! 上游 `hbb_common::socket_client::test_target` 在 TCP 探测失败后只取
//! `lookup_host(target).next()`，即 DNS 返回的**第一个**地址——既不校验可达性，
//! 也没有 fallback。当同一个域名同时有 A（IPv4）与 AAAA（IPv6）、而客户端
//! 所在网络只有其中一种协议真正可用时，选错就表现为「解析成功但一直未就绪 /
//! 连不上」，且 60s 后的 rebind 仍按同样顺序再选一次。
//!
//! 这里在主仓库侧加一层并发探测：所有解析结果同时试 TCP，取第一个可达的；
//! 只有一个候选、本身是 IP 字面量、或全部不可达时原样返回，行为与改造前一致
//! （不新增失败模式，也不改变 relay/打洞的协议语义）。

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use hbb_common::{
    config::{use_ws, Config},
    futures::stream::{FuturesUnordered, StreamExt},
    log, tokio,
};

/// 单地址 TCP 探测上限。并发执行，不叠加。
const PROBE_TIMEOUT_MS: u64 = 300;
/// 非全局 IPv6 先连通时，给未完成的全局 IPv6 留的宽限窗口（Happy Eyeballs）。
const IPV6_GRACE_MS: u64 = 80;
/// 按地址族择优解析的 DNS 超时上限，避免旁路由/弱网 DNS 抖动把打洞拖卡数秒。
const FAMILY_LOOKUP_TIMEOUT_MS: u64 = 800;
/// 按地址族择优结果的内存缓存 TTL（秒）。
const FAMILY_CACHE_TTL_SECS: u64 = 60;

type FamilyCacheMap = HashMap<(String, bool), (String, Instant)>;

fn family_cache() -> &'static Mutex<FamilyCacheMap> {
    static CACHE: OnceLock<Mutex<FamilyCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_get_family(target: &str, want_ipv4: bool) -> (Option<String>, Option<String>) {
    let guard = family_cache().lock().unwrap_or_else(|e| e.into_inner());
    match guard.get(&(target.to_owned(), want_ipv4)) {
        Some((addr, ts)) if ts.elapsed() < Duration::from_secs(FAMILY_CACHE_TTL_SECS) => {
            (Some(addr.clone()), None)
        }
        Some((addr, _)) => (None, Some(addr.clone())),
        None => (None, None),
    }
}

fn cache_put_family(target: &str, want_ipv4: bool, resolved: String) {
    let mut guard = family_cache().lock().unwrap_or_else(|e| e.into_inner());
    guard.insert((target.to_owned(), want_ipv4), (resolved, Instant::now()));
}

fn warm_family_cache(target: &str, addrs: &[SocketAddr]) {
    let mut guard = family_cache().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if let Some(v4) = addrs.iter().find(|a| a.is_ipv4()) {
        guard.insert((target.to_owned(), true), (v4.to_string(), now));
    }
    if let Some(v6) = addrs
        .iter()
        .find(|a| crate::common::is_global_ipv6(a))
        .or_else(|| addrs.iter().find(|a| a.is_ipv6()))
    {
        guard.insert((target.to_owned(), false), (v6.to_string(), now));
    }
}

/// 把 `host[:port]` 变成当前网络下可达的 `ip:port`。
///
/// 返回值为字符串，直接喂给 `connect_tcp` / `new_udp_for` 等上游函数；
/// 因为这些函数对 IP 字面量不再做 DNS 解析，等价于把选择权从系统解析顺序
/// 收回到「谁先连得通」。
/// 代理、WebSocket/TLS（需要保留域名做 SNI 与证书校验）以及 IP 字面量直接原样返回。
pub async fn pick_reachable(target: &str) -> String {
    if should_skip_probe(target) {
        return target.to_owned();
    }
    let addrs: Vec<SocketAddr> = match tokio::net::lookup_host(target).await {
        Ok(it) => it.collect(),
        Err(err) => {
            log::debug!("pick_reachable: lookup {target} failed: {err}");
            return target.to_owned();
        }
    };
    warm_family_cache(target, &addrs);
    if addrs.len() <= 1 {
        return target.to_owned();
    }
    match probe_best_addr(&addrs).await {
        Some((idx, addr)) => {
            log::info!(
                "pick_reachable: {target} -> {addr} (candidate {} of {})",
                idx + 1,
                addrs.len()
            );
            addr.to_string()
        }
        None => {
            log::debug!(
                "pick_reachable: no reachable candidate among {} for {target}, keep as is",
                addrs.len()
            );
            target.to_owned()
        }
    }
}

/// 按目标地址族（`want_ipv4`）从 `target` 的 DNS 候选中择优返回 `ip:port`。
///
/// 已停用（3.0.3）：手机报上来的 `peer_addr` 是它自己的局域网 IPv4，并不代表它会从
/// IPv4 连入；强制同族会让被控端通告不可达的 IPv4 `local_addr`。仅保留供测试与后续参考。
///
/// 典型场景：被控端默认以 IPv6 注册到 `hbbs`，但局域网或纯 IPv4 控制端发起的
/// `PunchHole` / `FetchLocalAddr` 携带的是 IPv4 地址。若被控端仍用 IPv6 连 `hbbs`
/// 建打洞 socket，跨地址族打洞必败并被迫回落中继；按对端地址族选同族 `hbbs` 地址
/// 即可拿到同族 `local_addr`，实现局域网/公网 IPv4 毫秒级直连。
/// 若 `target` 没有匹配地址族的记录，则原样返回（不破坏纯 IPv6 环境）。
pub async fn pick_reachable_for_family(target: &str, want_ipv4: bool) -> String {
    if should_skip_probe(target) {
        return target.to_owned();
    }
    let (fresh, stale) = cache_get_family(target, want_ipv4);
    if let Some(hit) = fresh {
        return hit;
    }
    let lookup_res = tokio::time::timeout(
        Duration::from_millis(FAMILY_LOOKUP_TIMEOUT_MS),
        tokio::net::lookup_host(target),
    )
    .await;
    let all_addrs: Vec<SocketAddr> = match lookup_res {
        Ok(Ok(it)) => it.collect(),
        Ok(Err(err)) => {
            log::debug!("pick_reachable_for_family: lookup {target} failed: {err}");
            return stale.unwrap_or_else(|| target.to_owned());
        }
        Err(_) => {
            log::debug!("pick_reachable_for_family: lookup {target} timed out");
            return stale.unwrap_or_else(|| target.to_owned());
        }
    };
    warm_family_cache(target, &all_addrs);
    let addrs: Vec<SocketAddr> = all_addrs
        .into_iter()
        .filter(|a| a.is_ipv4() == want_ipv4)
        .collect();
    if addrs.is_empty() {
        return stale.unwrap_or_else(|| target.to_owned());
    }
    let picked = if addrs.len() == 1 {
        addrs[0].to_string()
    } else {
        match probe_best_addr(&addrs).await {
            Some((_, addr)) => addr.to_string(),
            None => addrs[0].to_string(),
        }
    };
    cache_put_family(target, want_ipv4, picked.clone());
    picked
}

/// 并发 TCP 探测候选地址并短路择优：
/// - 全局单播 IPv6（2000::/3）优先，避免隧道/旁路由 split DNS 将内网 A/ULA 源地址 SNAT 导致打洞失败；
/// - 一旦全局 IPv6 连通立即返回，无需等待其他不可达候选超时；
/// - 若非全局 IPv6 先连通，仅在仍有未完成全局 IPv6 探测时额外等待至多 `IPV6_GRACE_MS`。
async fn probe_best_addr(addrs: &[SocketAddr]) -> Option<(usize, SocketAddr)> {
    let mut pending_global_v6 = addrs
        .iter()
        .filter(|addr| crate::common::is_global_ipv6(addr))
        .count();

    let mut probes: FuturesUnordered<_> = addrs
        .iter()
        .enumerate()
        .map(|(idx, addr)| {
            let addr = *addr;
            let is_g6 = crate::common::is_global_ipv6(&addr);
            async move {
                let ok = tokio::time::timeout(
                    Duration::from_millis(PROBE_TIMEOUT_MS),
                    tokio::net::TcpStream::connect(addr),
                )
                .await
                .map(|r| r.is_ok())
                .unwrap_or(false);
                (idx, addr, is_g6, ok)
            }
        })
        .collect();

    let mut fallback: Option<(usize, SocketAddr)> = None;
    let mut grace_deadline: Option<tokio::time::Instant> = None;

    loop {
        let next_item = if let Some(deadline) = grace_deadline {
            match tokio::time::timeout_at(deadline, probes.next()).await {
                Ok(item) => item,
                Err(_) => return fallback,
            }
        } else {
            probes.next().await
        };

        let Some((idx, addr, is_g6, ok)) = next_item else {
            return fallback;
        };

        if is_g6 {
            pending_global_v6 = pending_global_v6.saturating_sub(1);
        }

        if ok {
            if is_g6 {
                return Some((idx, addr));
            }
            if fallback.map(|(best_idx, _)| idx < best_idx).unwrap_or(true) {
                fallback = Some((idx, addr));
            }
            if pending_global_v6 == 0 {
                return fallback;
            }
            if grace_deadline.is_none() {
                grace_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(IPV6_GRACE_MS));
            }
        } else if fallback.is_some() && pending_global_v6 == 0 {
            return fallback;
        }
    }
}

fn should_skip_probe(target: &str) -> bool {
    Config::is_proxy() || use_ws() || has_url_scheme(target) || is_ip_literal(target)
}

fn has_url_scheme(target: &str) -> bool {
    target.contains("://")
}

fn is_ip_literal(target: &str) -> bool {
    if target.parse::<SocketAddr>().is_ok() {
        return true;
    }
    target
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_probe_for_ip_literals_and_schemes() {
        assert!(is_ip_literal("127.0.0.1:21116"));
        assert!(is_ip_literal("[2001:db8::1]:21116"));
        assert!(is_ip_literal("2001:db8::1"));
        assert!(!is_ip_literal("example.com:21116"));
        assert!(has_url_scheme("wss://example.com/ws"));
        assert!(has_url_scheme("ws://example.com:21116"));
        assert!(!has_url_scheme("example.com:21116"));
    }

    #[tokio::test]
    async fn probe_short_circuits_without_waiting_full_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reachable = listener.local_addr().unwrap();
        // RFC 5737 TEST-NET-1: 不可达地址（通常会卡到超时或被拒绝）
        let unreachable: SocketAddr = "192.0.2.1:9".parse().unwrap();

        let start = tokio::time::Instant::now();
        let picked = probe_best_addr(&[unreachable, reachable]).await;
        let elapsed = start.elapsed();

        assert_eq!(picked, Some((1, reachable)));
        // 没有全局 IPv6 候选时，连通后应立即短路，远小于 PROBE_TIMEOUT_MS
        assert!(
            elapsed < Duration::from_millis(200),
            "expected short-circuit, got {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn pick_reachable_for_family_preserves_ip_literal_and_scheme() {
        assert_eq!(
            pick_reachable_for_family("127.0.0.1:21116", true).await,
            "127.0.0.1:21116"
        );
        assert_eq!(
            pick_reachable_for_family("wss://example.com/ws", true).await,
            "wss://example.com/ws"
        );
    }

    #[tokio::test]
    async fn pick_reachable_for_family_hits_warm_cache_without_dns() {
        let fake_host = "cache-only-test.invalid:21116";
        let v4: SocketAddr = "192.0.2.10:21116".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::10]:21116".parse().unwrap();
        warm_family_cache(fake_host, &[v4, v6]);

        assert_eq!(
            pick_reachable_for_family(fake_host, true).await,
            "192.0.2.10:21116"
        );
        assert_eq!(
            pick_reachable_for_family(fake_host, false).await,
            "[2001:db8::10]:21116"
        );
    }
}
