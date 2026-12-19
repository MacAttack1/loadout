//! Shared HTTP client (custom DNS, timeouts, UA) and a global token-bucket rate limiter.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use hickory_resolver::{
    config::{NameServerConfigGroup, ResolverConfig, ResolverOpts},
    TokioAsyncResolver,
};
use parking_lot::Mutex;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

use crate::config::Settings;

struct CustomDns(TokioAsyncResolver);

impl Resolve for CustomDns {
    fn resolve(&self, name: Name) -> Resolving {
        let r = self.0.clone();
        Box::pin(async move {
            let lookup = r.lookup_ip(name.as_str()).await?;
            let addrs: Addrs = Box::new(lookup.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect::<Vec<_>>().into_iter());
            Ok(addrs)
        })
    }
}

pub fn build_client(s: &Settings) -> anyhow::Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .user_agent(&s.network.user_agent)
        .connect_timeout(Duration::from_secs(s.network.connect_timeout_secs.max(1)))
        .read_timeout(Duration::from_secs(s.network.rw_timeout_secs.max(1)))
        .cookie_store(true)
        .pool_max_idle_per_host(s.network.max_connection_per_server.max(1) as usize);

    if !s.dns.use_system {
        let ips: Vec<IpAddr> = [&s.dns.primary, &s.dns.secondary]
            .iter()
            .filter_map(|a| a.trim().parse().ok())
            .collect();
        if !ips.is_empty() {
            let group = NameServerConfigGroup::from_ips_clear(&ips, 53, true);
            let cfg = ResolverConfig::from_parts(None, vec![], group);
            let resolver = TokioAsyncResolver::tokio(cfg, ResolverOpts::default());
            b = b.dns_resolver(Arc::new(CustomDns(resolver)));
        }
    }
    Ok(b.build()?)
}

/// Token bucket shared by every built-in download. `rate == 0` means unlimited.
pub struct RateLimiter {
    state: Mutex<(f64, Instant)>,
    rate: Mutex<u64>,
}

impl RateLimiter {
    pub fn new(rate: Option<u64>) -> Arc<Self> {
        Arc::new(Self { state: Mutex::new((0.0, Instant::now())), rate: Mutex::new(rate.unwrap_or(0)) })
    }

    pub fn set_rate(&self, rate: Option<u64>) {
        *self.rate.lock() = rate.unwrap_or(0);
    }

    /// Wait until `bytes` may be consumed.
    pub async fn acquire(&self, bytes: usize) {
        loop {
            let rate = *self.rate.lock();
            if rate == 0 {
                return;
            }
            let wait = {
                let mut st = self.state.lock();
                let now = Instant::now();
                let elapsed = now.duration_since(st.1).as_secs_f64();
                st.0 = (st.0 + elapsed * rate as f64).min(rate as f64); // burst = 1s
                st.1 = now;
                if st.0 >= bytes as f64 || st.0 >= rate as f64 {
                    st.0 -= bytes as f64;
                    None
                } else {
                    Some(Duration::from_secs_f64((bytes as f64 - st.0) / rate as f64))
                }
            };
            match wait {
                None => return,
                Some(d) => tokio::time::sleep(d.min(Duration::from_millis(250))).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn limiter_rate() {
        let l = super::RateLimiter::new(Some(2 << 20));
        let t = std::time::Instant::now();
        let mut tasks = vec![];
        let total = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        for _ in 0..4 {
            let (l, total) = (l.clone(), total.clone());
            tasks.push(tokio::spawn(async move {
                while t.elapsed().as_secs_f64() < 1.5 {
                    let n = 16384;
                    l.acquire(n).await;
                    if t.elapsed().as_secs_f64() < 1.5 {
                        total.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }));
        }
        for t in tasks { t.await.unwrap(); }
        let mb = total.load(std::sync::atomic::Ordering::Relaxed) as f64 / (1 << 20) as f64;
        eprintln!("moved {mb:.2} MiB in 1.5s at 2 MiB/s");
        assert!(mb < 3.4, "limiter let through {mb} MiB");
    }
}
