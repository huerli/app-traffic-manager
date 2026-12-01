//! Policy validation, normalization (IDNA domains, IPv4/IPv6 CIDR), and process matching.

use crate::runtime_paths::canonical_match;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuleItem {
    #[serde(rename = "type")]
    pub rule_type: String,
    pub value: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub real_ip: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_bypass: bool,
}

impl RuleItem {
    pub fn is_direct_domain(&self) -> bool {
        self.target == "DIRECT" && matches!(self.rule_type.as_str(), "DOMAIN" | "DOMAIN-SUFFIX")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Policies {
    #[serde(default)]
    pub apps: Vec<RuleItem>,
    #[serde(default = "default_true")]
    pub rustdesk_bypass: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<RuleItem>,
}

fn default_true() -> bool {
    true
}

impl Default for Policies {
    fn default() -> Self {
        Self {
            apps: Vec::new(),
            rustdesk_bypass: true,
            domains: Vec::new(),
        }
    }
}

pub fn normalize_cidr(input: &str, expected_v6: bool) -> Result<String, String> {
    let raw = input.trim();
    let (ip_str, prefix_opt) = match raw.split_once('/') {
        Some((a, b)) => (a.trim(), Some(b.trim())),
        None => (raw, None),
    };
    let addr: IpAddr = ip_str
        .parse()
        .map_err(|_| "请输入有效的 IP 地址或 CIDR 网段".to_string())?;
    match addr {
        IpAddr::V4(v4) => {
            if expected_v6 {
                return Err("IP-CIDR6 仅支持 IPv6".into());
            }
            let prefix: u8 = match prefix_opt {
                Some(p) => p
                    .parse::<u8>()
                    .ok()
                    .filter(|&v| v <= 32)
                    .ok_or("请输入有效的 IP 地址或 CIDR 网段")?,
                None => {
                    if v4.octets()[3] == 0 {
                        24
                    } else {
                        32
                    }
                }
            };
            let bits = u32::from(v4);
            let mask = if prefix == 0 {
                0
            } else {
                !0u32 << (32 - prefix)
            };
            let net = Ipv4Addr::from(bits & mask);
            Ok(format!("{net}/{prefix}"))
        }
        IpAddr::V6(v6) => {
            if !expected_v6 {
                return Err("IP-CIDR 仅支持 IPv4".into());
            }
            let prefix: u8 = match prefix_opt {
                Some(p) => p
                    .parse::<u8>()
                    .ok()
                    .filter(|&v| v <= 128)
                    .ok_or("请输入有效的 IP 地址或 CIDR 网段")?,
                None => 128,
            };
            let bits = u128::from(v6);
            let mask = if prefix == 0 {
                0
            } else {
                !0u128 << (128 - prefix)
            };
            let net = Ipv6Addr::from(bits & mask);
            Ok(format!("{net}/{prefix}"))
        }
    }
}

pub fn direct_routes(policies: &Policies) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for rule in &policies.domains {
        if (rule.rule_type != "IP-CIDR" && rule.rule_type != "IP-CIDR6")
            || rule.target != "DIRECT"
        {
            continue;
        }
        let expected_v6 = rule.rule_type == "IP-CIDR6";
        if let Ok(cidr) = normalize_cidr(&rule.value, expected_v6) {
            if seen.insert(cidr.clone()) {
                result.push(cidr);
            }
        }
    }
    result
}

fn valid_domain_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    if !bytes[bytes.len() - 1].is_ascii_lowercase() && !bytes[bytes.len() - 1].is_ascii_digit() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn has_forbidden_rule_chars(s: &str) -> bool {
    s.bytes().any(|b| b == b',' || b < 0x20 || b == 0x7f)
}

pub fn validate_policies(
    value: &Value,
    groups: &[String],
    proxies: &[String],
    previous: Option<&Policies>,
) -> Result<Policies, String> {
    let obj = value.as_object().ok_or("应用规则格式不正确")?;
    let raw_apps = obj
        .get("apps")
        .and_then(Value::as_array)
        .ok_or("应用规则格式不正确")?;
    if raw_apps.len() > 128 {
        return Err("最多保存 128 条应用规则".into());
    }
    let mut bypass = obj
        .get("rustdesk_bypass")
        .and_then(Value::as_bool)
        .ok_or("RustDesk 绕过 TUN 开关格式不正确")?;

    let mut targets: HashSet<&str> = HashSet::new();
    targets.insert("DIRECT");
    for g in groups {
        targets.insert(g.as_str());
    }
    for p in proxies {
        targets.insert(p.as_str());
    }

    let mut retained: HashSet<(&str, &str, &str, &str)> = HashSet::new();
    if let Some(prev) = previous {
        for r in &prev.apps {
            retained.insert(("apps", r.rule_type.as_str(), r.value.as_str(), r.target.as_str()));
        }
        for r in &prev.domains {
            retained.insert((
                "domains",
                r.rule_type.as_str(),
                r.value.as_str(),
                r.target.as_str(),
            ));
        }
    }

    let mut apps = Vec::with_capacity(raw_apps.len());
    let mut seen_apps = HashSet::new();
    for app in raw_apps {
        let a = app.as_object().ok_or("仅支持进程名称或完整路径")?;
        let rtype = a
            .get("type")
            .and_then(Value::as_str)
            .ok_or("仅支持进程名称或完整路径")?;
        if rtype != "PROCESS-NAME" && rtype != "PROCESS-PATH" {
            return Err("仅支持进程名称或完整路径".into());
        }
        let raw_name = a
            .get("value")
            .and_then(Value::as_str)
            .ok_or("进程名称或路径不能为空，且不能包含逗号或控制字符")?;
        let name = raw_name.trim();
        if name.is_empty() || raw_name.len() > 1024 || has_forbidden_rule_chars(raw_name) {
            return Err("进程名称或路径不能为空，且不能包含逗号或控制字符".into());
        }
        let target = a
            .get("target")
            .and_then(Value::as_str)
            .ok_or("请选择当前存在的代理组、代理节点或直连")?;
        if !targets.contains(target) && !retained.contains(&("apps", rtype, name, target)) {
            return Err("请选择当前存在的代理组、代理节点或直连".into());
        }
        let key = (rtype.to_string(), canonical_match(name, rtype));
        if !seen_apps.insert(key) {
            return Err("同一个进程不能重复添加规则".into());
        }
        let leaf = name
            .replace('\\', "/")
            .rsplit('/')
            .next()
            .unwrap_or(name)
            .to_ascii_lowercase();
        if (leaf == "rustdesk" || leaf == "rustdesk.exe") && target != "DIRECT" {
            bypass = false;
        }
        apps.push(RuleItem {
            rule_type: rtype.to_string(),
            value: name.to_string(),
            target: target.to_string(),
            real_ip: false,
            auto_bypass: false,
        });
    }

    let mut normalized_domains = Vec::new();
    if let Some(raw_domains_val) = obj.get("domains") {
        let raw_domains = raw_domains_val
            .as_array()
            .ok_or("域名规则必须为列表，最多 128 条")?;
        if raw_domains.len() > 128 {
            return Err("域名规则必须为列表，最多 128 条".into());
        }
        let mut seen_domains = HashSet::new();
        for rule in raw_domains {
            let r = rule
                .as_object()
                .ok_or("请选择有效的域名或 IP/CIDR 规则")?;
            let rtype = r
                .get("type")
                .and_then(Value::as_str)
                .ok_or("请选择有效的域名或 IP/CIDR 规则")?;
            if !matches!(rtype, "DOMAIN" | "DOMAIN-SUFFIX" | "IP-CIDR" | "IP-CIDR6") {
                return Err("请选择有效的域名或 IP/CIDR 规则".into());
            }
            let raw_val = r
                .get("value")
                .and_then(Value::as_str)
                .ok_or("请输入有效域名")?
                .trim();
            let normalized = if rtype == "IP-CIDR" || rtype == "IP-CIDR6" {
                normalize_cidr(raw_val, rtype == "IP-CIDR6")?
            } else {
                let trimmed = raw_val.trim_end_matches('.');
                let ascii = idna::domain_to_ascii(trimmed)
                    .map_err(|_| "请输入有效域名".to_string())?
                    .to_ascii_lowercase();
                if ascii.len() > 253
                    || !ascii.contains('.')
                    || !ascii.split('.').all(valid_domain_label)
                {
                    return Err("请输入域名，不含协议、端口或页面路径".into());
                }
                ascii
            };
            let target = r
                .get("target")
                .and_then(Value::as_str)
                .ok_or("请选择当前存在的代理组、代理节点或直连")?;
            if !targets.contains(target)
                && !retained.contains(&("domains", rtype, normalized.as_str(), target))
            {
                return Err("请选择当前存在的代理组、代理节点或直连".into());
            }
            let key = (rtype.to_string(), normalized.clone());
            if !seen_domains.insert(key) {
                return Err("同一个域名不能重复添加规则".into());
            }
            let real_ip = r
                .get("real_ip")
                .map(|value| value.as_bool().ok_or("返回真实 IP 开关格式不正确"))
                .transpose()?
                .unwrap_or(false);
            let auto_bypass = r
                .get("auto_bypass")
                .map(|value| value.as_bool().ok_or("自动绕过 TUN 开关格式不正确"))
                .transpose()?
                .unwrap_or(false);
            let rule = RuleItem {
                rule_type: rtype.to_string(),
                value: normalized,
                target: target.to_string(),
                real_ip,
                auto_bypass,
            };
            if (real_ip || auto_bypass) && !rule.is_direct_domain() {
                return Err("仅直连域名规则支持返回真实 IP 或自动绕过 TUN".into());
            }
            normalized_domains.push(rule);
        }
    }

    Ok(Policies {
        apps,
        rustdesk_bypass: bypass,
        domains: normalized_domains,
    })
}

pub fn matches_connection(app_type: &str, app_value: &str, meta: &Value) -> bool {
    let candidate = if app_type == "PROCESS-PATH" {
        meta["processPath"].as_str().unwrap_or("")
    } else {
        meta["process"].as_str().unwrap_or("")
    };
    canonical_match(candidate, app_type) == canonical_match(app_value, app_type)
}

pub fn policies_to_json(p: &Policies) -> Value {
    json!({
        "apps": p.apps,
        "rustdesk_bypass": p.rustdesk_bypass,
        "domains": p.domains,
    })
}
