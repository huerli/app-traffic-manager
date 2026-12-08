use crate::{bypass::clash_api, policies::normalize_cidr};
use serde_yaml::Mapping;
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, ToSocketAddrs},
    path::Path,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Ord, PartialOrd, Eq, PartialEq)]
enum RecordType {
    A,
    Aaaa,
}

type Query = (String, RecordType);
type Answer = Result<(Vec<IpAddr>, Duration), String>;

const DNS_RETRY_INTERVAL: Duration = Duration::from_secs(15);
const ROUTE_EXPIRY_GRACE: Duration = Duration::from_secs(120);

struct CachedAnswer {
    ips: BTreeMap<IpAddr, Instant>,
    refresh_at: Instant,
}

impl CachedAnswer {
    fn record(&mut self, now: Instant, result: Answer) {
        self.ips.retain(|_, expires_at| *expires_at > now);
        match result {
            Ok((ips, ttl)) if !ips.is_empty() => {
                // DNS servers can rotate addresses or omit them in a single reply.
                // Keep each address through its own TTL and a bounded grace period.
                let expires_at = now + ttl + ROUTE_EXPIRY_GRACE;
                for ip in ips {
                    self.ips
                        .entry(ip)
                        .and_modify(|until| *until = (*until).max(expires_at))
                        .or_insert(expires_at);
                }
                self.refresh_at = now + (ttl / 2).min(Duration::from_secs(300));
            }
            _ => self.refresh_at = now + DNS_RETRY_INTERVAL,
        }
    }
}

#[derive(Default)]
pub struct DomainRoutes {
    cache: BTreeMap<Query, CachedAnswer>,
    queued: BTreeSet<Query>,
    pending: BTreeMap<Query, JoinHandle<Answer>>,
    answers: BTreeMap<Query, Answer>,
}

impl DomainRoutes {
    pub fn refresh(
        &mut self,
        domains: &BTreeSet<String>,
        config: &Mapping,
        clash: &Path,
        controller: Option<&str>,
        previous_routes: Option<&BTreeMap<String, Vec<String>>>,
        wait: bool,
    ) -> bool {
        self.cache.retain(|(name, _), _| domains.contains(name));
        self.queued.retain(|(name, _)| domains.contains(name));
        self.answers.retain(|(name, _), _| domains.contains(name));
        if domains.is_empty() {
            return true;
        }

        // Fix the set of due queries for this round. Retries and later expiries
        // belong to a new round, even if this round spans several watcher ticks.
        let round_in_progress = !self.queued.is_empty() || !self.pending.is_empty();
        let now = Instant::now();
        self.queued.extend(
            domains
                .iter()
                .flat_map(|name| [RecordType::A, RecordType::Aaaa].map(|kind| (name.clone(), kind)))
                .filter(|key| {
                    !self.pending.contains_key(key)
                        && !self.answers.contains_key(key)
                        && self.cache.get(key).is_none_or(|cached| {
                            !round_in_progress && cached.refresh_at <= now
                        })
                }),
        );

        loop {
            let finished: Vec<_> = self
                .pending
                .iter()
                .filter(|(_, job)| wait || job.is_finished())
                .map(|(key, _)| key.clone())
                .collect();
            for key in finished {
                let result = self
                    .pending
                    .remove(&key)
                    .unwrap()
                    .join()
                    .unwrap_or_else(|_| Err("DNS 查询线程异常退出".into()));
                if domains.contains(&key.0) {
                    self.answers.insert(key, result);
                }
            }

            while self.pending.len() < 4 {
                let Some(key) = self.queued.pop_first() else {
                    break;
                };
                let (name, record) = key.clone();
                let config = config.clone();
                let clash = clash.to_path_buf();
                let controller = controller.map(str::to_owned);
                self.pending.insert(
                    key,
                    thread::spawn(move || {
                        lookup(&config, &clash, controller.as_deref(), &name, record)
                    }),
                );
            }
            if !wait || self.pending.is_empty() {
                break;
            }
        }
        if !self.pending.is_empty() || !self.queued.is_empty() {
            return false;
        }
        // A common timestamp keeps equal TTLs aligned across query batches.
        let now = Instant::now();
        for (key, result) in std::mem::take(&mut self.answers) {
            let entry = self.cache.entry(key.clone()).or_insert_with(|| {
                let ips = if result.is_err() {
                    // A failed first lookup after a restart can reuse the
                    // last applied addresses for the normal grace period.
                    previous_routes
                        .and_then(|routes| routes.get(&key.0))
                        .into_iter()
                        .flatten()
                        .filter_map(|route| route.split_once('/')?.0.parse::<IpAddr>().ok())
                        .filter(|ip| ip.is_ipv4() == (key.1 == RecordType::A))
                        .map(|ip| (ip, now + ROUTE_EXPIRY_GRACE))
                        .collect()
                } else {
                    BTreeMap::new()
                };
                CachedAnswer { ips, refresh_at: now }
            });
            entry.record(now, result);
        }
        true
    }

    pub fn resolved(
        &self,
        domains: &BTreeSet<String>,
        config: &Mapping,
    ) -> BTreeMap<String, Vec<String>> {
        let dns = config.get("dns").and_then(serde_yaml::Value::as_mapping);
        let ranges: Vec<_> = ["fake-ip-range", "fake-ip-range6"]
            .into_iter()
            .filter_map(|key| dns?.get(key)?.as_str())
            .chain(["198.18.0.0/15", "2001:2::/48"])
            .filter_map(|range| {
                let (_, prefix) = range.split_once('/')?;
                let ipv6 = range.contains(':');
                Some((normalize_cidr(range, ipv6).ok()?, prefix, ipv6))
            })
            .collect();
        let now = Instant::now();
        let mut resolved: BTreeMap<String, Vec<String>> = domains
            .iter()
            .map(|name| (name.clone(), Vec::new()))
            .collect();
        for ((name, _), answer) in &self.cache {
            let Some(routes) = resolved.get_mut(name) else {
                continue;
            };
            for (ip, expires_at) in &answer.ips {
                if *expires_at <= now
                    || ranges.iter().any(|(network, prefix, ipv6)| {
                        *ipv6 == ip.is_ipv6()
                            && normalize_cidr(&format!("{ip}/{prefix}"), *ipv6)
                                .is_ok_and(|cidr| &cidr == network)
                    })
                {
                    continue;
                }
                routes.push(format!("{ip}/{}", if ip.is_ipv4() { 32 } else { 128 }));
            }
        }
        resolved
    }
}

fn lookup(
    config: &Mapping,
    clash: &Path,
    controller: Option<&str>,
    name: &str,
    record: RecordType,
) -> Answer {
    let ipv4 = matches!(record, RecordType::A);
    let dns = config.get("dns").and_then(serde_yaml::Value::as_mapping);
    if !dns.is_some_and(|dns| dns.get("enable").and_then(serde_yaml::Value::as_bool) == Some(true))
    {
        let ips: BTreeSet<_> = (name, 0)
            .to_socket_addrs()
            .map_err(|err| err.to_string())?
            .map(|addr| addr.ip())
            .filter(|&ip| usable_ip(ip, ipv4))
            .collect();
        return Ok((ips.into_iter().collect(), Duration::from_secs(60)));
    }
    let (kind, code) = match record {
        RecordType::A => ("A", 1),
        RecordType::Aaaa => ("AAAA", 28),
    };
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("name", name)
        .append_pair("type", kind)
        .finish();
    let reply = clash_api(
        config,
        clash,
        "GET",
        &format!("/dns/query?{query}"),
        None,
        controller,
    )?
    .ok_or("Mihomo 未返回 DNS 结果")?;
    match reply["Status"].as_u64() {
        Some(3) => return Ok((Vec::new(), Duration::from_secs(30))),
        Some(0) if reply["TC"].as_bool() != Some(true) => (),
        _ => return Err("Mihomo DNS 查询失败".into()),
    }
    let answers = reply["Answer"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut owner = name.trim_end_matches('.').to_ascii_lowercase();
    let mut ttl = 600;
    let mut seen = BTreeSet::new();
    let mut ips = BTreeSet::new();
    while seen.insert(owner.clone()) {
        let mut alias = None;
        for answer in answers.iter().filter(|answer| {
            answer["name"]
                .as_str()
                .is_some_and(|value| value.trim_end_matches('.').eq_ignore_ascii_case(&owner))
        }) {
            let data = answer["data"].as_str().unwrap_or("").trim();
            match answer["type"].as_u64() {
                Some(5) => alias = Some(data.trim_end_matches('.').to_ascii_lowercase()),
                Some(value) if value == code => {
                    if let Ok(ip) = data.parse::<IpAddr>() {
                        if usable_ip(ip, ipv4) {
                            ips.insert(ip);
                        }
                    }
                }
                _ => continue,
            }
            ttl = ttl.min(answer["TTL"].as_u64().unwrap_or(30));
        }
        let Some(next) = alias else { break };
        owner = next;
    }
    let ttl = if ips.is_empty() {
        30
    } else {
        ttl.clamp(10, 600)
    };
    Ok((ips.into_iter().collect(), Duration::from_secs(ttl)))
}

fn usable_ip(ip: IpAddr, ipv4: bool) -> bool {
    ip.is_ipv4() == ipv4
        && !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_multicast()
        && !matches!(ip, IpAddr::V4(ip) if ip.is_link_local() || ip.is_broadcast())
        && !matches!(ip, IpAddr::V6(ip) if ip.is_unicast_link_local() || ip.to_ipv4_mapped().is_some())
}
