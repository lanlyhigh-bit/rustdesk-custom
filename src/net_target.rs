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

/// 单地址 TCP 探测上限。并发执行，不叠加；兼顾无线首包抖动与冷启动在线查询响应速度。
const PROBE_TIMEOUT_MS: u64 = 500;
/// 非全局 IPv6 先连通时，给未完成的全局 IPv6 留的宽限窗口（Happy Eyeballs）。
const IPV6_GRACE_MS: u64 = 200;
/// 选址结果短期粘性缓存时长，避免高丢包无线下每次请求在 IPv4/IPv6 间反复横跳。
const CACHE_TTL: Duration = Duration::from_secs(30);
const CACHE_MAX_ENTRIES: usize = 64;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum AddrFilter {
    Any,
    V4,
    V6,
}

fn cache() -> &'static Mutex<HashMap<(String, AddrFilter), (SocketAddr, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, AddrFilter), (SocketAddr, Instant)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_get(target: &str, filter: AddrFilter) -> Option<SocketAddr> {
    let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
    let key = (target.to_owned(), filter);
    if let Some(&(addr, ts)) = map.get(&key) {
        if ts.elapsed() < CACHE_TTL {
            return Some(addr);
        }
        map.remove(&key);
    }
    None
}

fn cache_put(target: &str, filter: AddrFilter, addr: SocketAddr) {
    let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= CACHE_MAX_ENTRIES {
        map.retain(|_, (_, ts)| ts.elapsed() < CACHE_TTL);
    }
    map.insert((target.to_owned(), filter), (addr, Instant::now()));
}

/// 清空选址粘性缓存。网络切换、出口路由变化或连接失败重试前调用，避免沿用失效地址。
pub fn clear_cache() {
    let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
    map.clear();
}

/// 精确清除单个目标的选址缓存，避免单次连接失败后 30s 内反复撞向已失效地址。
pub fn invalidate(target: &str) {
    let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|(k, _), _| k != target);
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
    if let Some(cached) = cache_get(target, AddrFilter::Any) {
        return cached.to_string();
    }
    let addrs: Vec<SocketAddr> = match tokio::net::lookup_host(target).await {
        Ok(it) => it.collect(),
        Err(err) => {
            log::debug!("pick_reachable: lookup {target} failed: {err}");
            return target.to_owned();
        }
    };
    if addrs.len() <= 1 {
        return target.to_owned();
    }
    match probe_best_addr(&addrs).await {
        Some((idx, addr)) => {
            cache_put(target, AddrFilter::Any, addr);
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

/// 与 `pick_reachable` 类似，但优先选择与对端同协议族（`prefer_ipv4`）的可达地址。
///
/// 用于被控端响应打洞 / 局域网直连时连回 `hbbs`：确保用于打洞的本地 socket 地址族
/// 与 `peer_addr` 一致，避免拿 IPv6 本地地址去连 IPv4 对端导致打洞必败。
/// 若目标没有同协议族候选或全部不可达，自动回退常规 `pick_reachable`。
pub async fn pick_reachable_matching(target: &str, prefer_ipv4: bool) -> String {
    if should_skip_probe(target) {
        return target.to_owned();
    }
    let filter = if prefer_ipv4 {
        AddrFilter::V4
    } else {
        AddrFilter::V6
    };
    if let Some(cached) = cache_get(target, filter) {
        return cached.to_string();
    }
    let addrs: Vec<SocketAddr> = match tokio::net::lookup_host(target).await {
        Ok(it) => it.collect(),
        Err(err) => {
            log::debug!("pick_reachable_matching: lookup {target} failed: {err}");
            return target.to_owned();
        }
    };
    let matched: Vec<SocketAddr> = addrs
        .iter()
        .copied()
        .filter(|addr| addr.is_ipv4() == prefer_ipv4)
        .collect();
    if let Some((_, addr)) = probe_best_addr(&matched).await {
        cache_put(target, filter, addr);
        log::info!(
            "pick_reachable_matching({:?}): {target} -> {addr} (matched {} of {})",
            filter,
            matched.len(),
            addrs.len()
        );
        return addr.to_string();
    }
    pick_reachable(target).await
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

    #[test]
    fn sticky_cache_roundtrip_and_clear() {
        let target = "cache-unit-test.invalid:21116";
        let addr_v4: SocketAddr = "192.168.5.4:21116".parse().unwrap();
        let addr_v6: SocketAddr = "[2001:db8::1]:21116".parse().unwrap();

        clear_cache();
        assert_eq!(cache_get(target, AddrFilter::Any), None);

        cache_put(target, AddrFilter::Any, addr_v6);
        cache_put(target, AddrFilter::V4, addr_v4);
        assert_eq!(cache_get(target, AddrFilter::Any), Some(addr_v6));
        assert_eq!(cache_get(target, AddrFilter::V4), Some(addr_v4));
        assert_eq!(cache_get(target, AddrFilter::V6), None);

        clear_cache();
        assert_eq!(cache_get(target, AddrFilter::Any), None);
        assert_eq!(cache_get(target, AddrFilter::V4), None);
    }

    #[tokio::test]
    async fn pick_reachable_matching_prefers_requested_family() {
        clear_cache();
        let listener_v4 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener_v4.local_addr().unwrap().port();
        let target = format!("localhost:{port}");

        let picked = pick_reachable_matching(&target, true).await;
        let parsed: SocketAddr = picked.parse().unwrap();
        assert!(parsed.is_ipv4(), "expected IPv4 match, got {picked}");
        assert_eq!(parsed.port(), port);
        clear_cache();
    }
}
