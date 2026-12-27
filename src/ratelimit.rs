use axum::http::HeaderMap;
use ipnet::IpNet;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const RATE_LIMIT: usize = 120;
const RATE_WINDOW: Duration = Duration::from_secs(60);
const AUTH_FAIL_LIMIT: usize = 10;
const AUTH_FAIL_WINDOW: Duration = Duration::from_secs(300);
const MAX_CLIENTS: usize = 16_384;

#[derive(Default)]
struct ClientWindow {
    requests: VecDeque<Instant>,
    failures: VecDeque<Instant>,
}

impl ClientWindow {
    fn prune(&mut self, now: Instant) {
        for (queue, window) in [
            (&mut self.requests, RATE_WINDOW),
            (&mut self.failures, AUTH_FAIL_WINDOW),
        ] {
            while queue
                .front()
                .is_some_and(|t| now.duration_since(*t) >= window)
            {
                queue.pop_front();
            }
        }
    }
}

#[derive(Default)]
struct Inner {
    clients: HashMap<IpAddr, ClientWindow>,
    last_cleanup: Option<Instant>,
}

#[derive(Default)]
pub struct RateLimiter {
    inner: Mutex<Inner>,
    proxies: Vec<IpNet>,
}

impl RateLimiter {
    pub fn with_proxies(config: &str) -> Result<Self, String> {
        let mut proxies = Vec::new();
        for item in config.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let net = item
                .parse::<IpNet>()
                .or_else(|_| item.parse::<IpAddr>().map(IpNet::from))
                .map_err(|_| "TRUSTED_PROXIES 必须是逗号分隔的 IP 或 CIDR")?;
            proxies.push(net);
        }
        Ok(Self {
            proxies,
            ..Self::default()
        })
    }

    /// 从直连地址向左回溯，遇到第一个不受信任的代理即停止。
    pub fn client_ip(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        let mut current = peer.to_canonical();
        let forwarded = headers.get_all("x-forwarded-for");
        let mut values = forwarded.iter();
        let Some(header) = values.next() else {
            return current;
        };
        if values.next().is_some() {
            return current;
        }
        let Ok(chain) = header.to_str() else {
            return current;
        };
        for raw in chain.rsplit(',') {
            if !self.proxies.iter().any(|net| net.contains(&current)) {
                break;
            }
            let Ok(ip) = raw.trim().parse::<IpAddr>() else {
                break;
            };
            current = ip.to_canonical();
        }
        current
    }

    pub fn allow(&self, ip: IpAddr) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let now = Instant::now();
        if inner
            .last_cleanup
            .is_none_or(|t| now.duration_since(t) >= RATE_WINDOW)
        {
            inner.clients.retain(|_, client| {
                client.prune(now);
                !client.requests.is_empty() || !client.failures.is_empty()
            });
            inner.last_cleanup = Some(now);
        }
        if inner.clients.len() >= MAX_CLIENTS && !inner.clients.contains_key(&ip) {
            return false;
        }
        let client = inner.clients.entry(ip).or_default();
        client.prune(now);
        if client.failures.len() >= AUTH_FAIL_LIMIT || client.requests.len() >= RATE_LIMIT {
            return false;
        }
        client.requests.push_back(now);
        true
    }

    pub fn record_failure(&self, ip: IpAddr) {
        if let Some(client) = self.inner.lock().unwrap().clients.get_mut(&ip) {
            let now = Instant::now();
            client.prune(now);
            if client.failures.len() < AUTH_FAIL_LIMIT {
                client.failures.push_back(now);
            }
        }
    }
}
