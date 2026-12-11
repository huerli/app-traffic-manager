//! RustDesk peer learning, Clash Verge YAML/Script.js management, and Clash API client.

use crate::{
    domain_routes::DomainRoutes,
    policies::{direct_routes, Policies},
    runtime_paths::{clash_roots, default_data_dir, rustdesk_configs, rustdesk_logs, APP_NAMES},
};
use chrono::DateTime;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    io::{Read, Seek, SeekFrom},
    net::{IpAddr, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DOMAIN_ROUTE_APPLY_INTERVAL: Duration = Duration::from_secs(60);

pub const BEGIN_MARK: &str = "// BEGIN RUSTDESK_AUTO_BYPASS";
pub const END_MARK: &str = "// END RUSTDESK_AUTO_BYPASS";
pub const DEFAULT_RULES: &[&str] = &[
    "PROCESS-NAME,rustdesk,DIRECT",
    "PROCESS-NAME,rustdesk.exe,DIRECT",
    "PROCESS-NAME,RustDesk,DIRECT",
];
pub const BUILTIN_TARGETS: &[&str] = &[
    "DIRECT",
    "REJECT",
    "REJECT-DROP",
    "PASS",
    "COMPATIBLE",
    "GLOBAL",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub clash_dir: String,
    #[serde(default)]
    pub log_dirs: Vec<String>,
    #[serde(default = "default_interval")]
    pub interval_seconds: u64,
    #[serde(default = "default_ttl_days")]
    pub peer_ttl_days: u64,
    #[serde(default = "default_max_peers")]
    pub max_peers: usize,
    #[serde(default)]
    pub controller: Option<String>,
    #[serde(default = "default_web_port")]
    pub web_port: u16,
}

fn default_interval() -> u64 {
    5
}
fn default_ttl_days() -> u64 {
    7
}
fn default_max_peers() -> usize {
    64
}
fn default_web_port() -> u16 {
    17891
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WatcherState {
    #[serde(default)]
    pub peers: HashMap<String, f64>,
    #[serde(default)]
    pub managed_routes: Vec<String>,
    #[serde(default)]
    pub managed_config_routes: Vec<String>,
    #[serde(default)]
    pub managed_rules: Vec<String>,
    #[serde(default)]
    pub managed_fake_ip_filters: Vec<String>,
    #[serde(default)]
    pub domain_routes: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default)]
    pub tun_update_pending: bool,
    #[serde(default)]
    pub tun_verge_restart_required: bool,
}

pub fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn atomic_write(path: &Path, data: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("无效文件路径")?;
    let temp = path.with_file_name(format!("{file_name}.rd-tmp"));
    fs::write(&temp, data.as_bytes()).map_err(|e| format!("写入临时文件失败：{e}"))?;
    fs::rename(&temp, path).map_err(|e| format!("原子替换文件失败：{e}"))?;
    Ok(())
}

pub fn read_yaml(path: &Path) -> Result<serde_yaml::Mapping, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let val: serde_yaml::Value =
        serde_yaml::from_str(trimmed).map_err(|e| format!("解析 YAML 失败（{}）：{e}", path.display()))?;
    match val {
        serde_yaml::Value::Null => Ok(serde_yaml::Mapping::new()),
        serde_yaml::Value::Mapping(m) => Ok(m),
        _ => Err(format!("Expected YAML mapping: {}", path.display())),
    }
}

pub fn yaml_str<'a>(map: &'a serde_yaml::Mapping, key: &str) -> Option<&'a str> {
    map.get(serde_yaml::Value::String(key.to_string()))
        .and_then(serde_yaml::Value::as_str)
}

pub fn yaml_groups(config: &serde_yaml::Mapping) -> Vec<String> {
    let mut out = Vec::new();
    let Some(seq) = config
        .get(serde_yaml::Value::String("proxy-groups".into()))
        .and_then(serde_yaml::Value::as_sequence)
    else {
        return out;
    };
    for item in seq {
        if let Some(name) = item
            .as_mapping()
            .and_then(|m| yaml_str(m, "name"))
            .filter(|s| !s.is_empty() && !s.bytes().any(|b| b == b',' || b < 0x20 || b == 0x7f))
        {
            out.push(name.to_string());
        }
    }
    out
}

pub fn proxy_names(config: &serde_yaml::Mapping) -> Vec<String> {
    let groups: HashSet<String> = yaml_groups(config).into_iter().collect();
    let builtins: HashSet<&str> = BUILTIN_TARGETS.iter().copied().collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let Some(seq) = config
        .get(serde_yaml::Value::String("proxies".into()))
        .and_then(serde_yaml::Value::as_sequence)
    else {
        return out;
    };
    for item in seq {
        if let Some(name) = item.as_mapping().and_then(|m| yaml_str(m, "name")) {
            if !name.is_empty()
                && !groups.contains(name)
                && !builtins.contains(name)
                && !name.bytes().any(|b| b == b',' || b < 0x20 || b == 0x7f)
                && seen.insert(name.to_string())
            {
                out.push(name.to_string());
            }
        }
    }
    out
}

pub fn is_global_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            if v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
            {
                return false;
            }
            // CGNAT 100.64.0.0/10, 0.0.0.0/8, benchmark 198.18.0.0/15, reserved >=240
            if a == 0 || (a == 100 && (64..=127).contains(&b)) || (a == 198 && (b == 18 || b == 19)) || a >= 240 {
                return false;
            }
            if a == 192 && b == 0 && c == 0 {
                return false;
            }
            true
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unicast_link_local()
                || v6.is_unique_local()
            {
                return false;
            }
            let seg = v6.segments();
            // Documentation 2001:db8::/32
            if seg[0] == 0x2001 && seg[1] == 0x0db8 {
                return false;
            }
            true
        }
    }
}

pub fn public_ip(value: &str) -> Option<String> {
    let cleaned = value.trim().trim_start_matches('[').trim_end_matches(']');
    let ip: IpAddr = cleaned.parse().ok()?;
    if is_global_ip(ip) {
        Some(ip.to_string())
    } else {
        None
    }
}

pub fn parse_events(text: &str, now: f64, ttl: f64) -> HashMap<String, f64> {
    static EVENT_RE: OnceLock<Regex> = OnceLock::new();
    static STAMP_RE: OnceLock<Regex> = OnceLock::new();
    let event_re = EVENT_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:Punch (?:tcp|udp) hole to|create_relay requested from|Connection opened from|peer address:|Hole Punched [^=\r\n]{1,128}\s*=)\s+(\[[0-9a-fA-F:]+\]|[0-9.]+):\d+",
        )
        .unwrap()
    });
    let stamp_re = STAMP_RE.get_or_init(|| {
        Regex::new(r"^\[(\d{4}-\d\d-\d\d \d\d:\d\d:\d\d(?:\.\d+)? ?[+-]\d\d:\d\d)\]").unwrap()
    });

    let mut result: HashMap<String, f64> = HashMap::new();
    for line in text.lines() {
        let (Some(ev), Some(st)) = (event_re.captures(line), stamp_re.captures(line)) else {
            continue;
        };
        let ts_raw = st.get(1).map(|m| m.as_str()).unwrap_or("");
        let normalized_ts = ts_raw.replace(' ', "T");
        let parsed = DateTime::parse_from_rfc3339(&normalized_ts)
            .or_else(|_| DateTime::parse_from_str(ts_raw, "%Y-%m-%d %H:%M:%S%.f %:z"))
            .or_else(|_| DateTime::parse_from_str(ts_raw, "%Y-%m-%d %H:%M:%S%.f%:z"));
        let Ok(dt) = parsed else {
            continue;
        };
        let seen = dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64 / 1e9);
        if let Some(ip) = ev.get(1).and_then(|m| public_ip(m.as_str())) {
            if seen >= now - ttl && seen <= now + 300.0 {
                let capped = seen.min(now);
                result
                    .entry(ip)
                    .and_modify(|e| *e = e.max(capped))
                    .or_insert(capped);
            }
        }
    }
    result
}

pub fn detect_clash() -> Result<PathBuf, String> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for root in clash_roots() {
        for name in APP_NAMES {
            let p = root.join(name);
            if p.join("profiles/Script.js").is_file() && p.join("clash-verge.yaml").is_file() {
                let canon = fs::canonicalize(&p).unwrap_or(p);
                if seen.insert(canon.clone()) {
                    found.push(canon);
                }
            }
        }
    }
    if found.len() != 1 {
        return Err(format!(
            "无法唯一确定 Clash Verge 配置目录（找到 {} 个候选），请手动指定 clash_dir。",
            found.len()
        ));
    }
    Ok(found.remove(0))
}

pub fn resolve_rustdesk_servers() -> Vec<String> {
    static SERVER_RE: OnceLock<Regex> = OnceLock::new();
    let re = SERVER_RE.get_or_init(|| {
        Regex::new(r#"(?m)^\s*(?:rendezvous_server|custom-rendezvous-server|relay-server)\s*=\s*['"]([^'"]+)['"]"#)
            .unwrap()
    });
    let mut result = HashSet::new();
    for path in rustdesk_configs() {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        for cap in re.captures_iter(text) {
            let value = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let Ok(parsed) = url::Url::parse(&format!("http://{value}")) else {
                continue;
            };
            let Some(host) = parsed.host_str() else {
                continue;
            };
            if let Ok(addrs) = (host, 0u16).to_socket_addrs() {
                for sa in addrs {
                    if is_global_ip(sa.ip()) {
                        result.insert(sa.ip().to_string());
                    }
                }
            }
        }
    }
    let mut list: Vec<String> = result.into_iter().collect();
    list.sort();
    list
}

fn clash_client() -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
}

fn send_clash_request(
    request: reqwest::blocking::RequestBuilder,
    body: Option<&Value>,
    secret: &str,
) -> Result<reqwest::blocking::Response, reqwest::Error> {
    let mut request = request.header("Content-Type", "application/json");
    if !secret.is_empty() {
        request = request.bearer_auth(secret);
    }
    if let Some(body) = body {
        request = request.json(body);
    }
    request.send()
}

fn read_clash_response(response: reqwest::blocking::Response) -> Result<Option<Value>, String> {
    let status = response.status();
    if !status.is_success() {
        return Err(format!("Clash API returned HTTP {}", status.as_u16()));
    }
    let bytes = response
        .bytes()
        .map_err(|e| format!("读取 Clash API 响应失败：{e}"))?;
    if bytes.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| format!("Clash API 响应不是有效 JSON：{e}"))
}

pub fn clash_api(
    config: &serde_yaml::Mapping,
    clash: &Path,
    method: &str,
    endpoint: &str,
    body: Option<&Value>,
    override_ctrl: Option<&str>,
) -> Result<Option<Value>, String> {
    let mut secret = yaml_str(config, "secret").unwrap_or("").to_string();
    let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;

    #[cfg(unix)]
    if override_ctrl.is_none() {
        let socket_path = yaml_str(config, "external-controller-unix");
        let target_url = format!("http://localhost{endpoint}");
        for socket in crate::runtime_paths::socket_candidates(socket_path, clash) {
            if !socket.exists() {
                continue;
            }
            let client = clash_client()
                .unix_socket(socket)
                .build()
                .map_err(|e| e.to_string())?;
            match send_clash_request(client.request(method.clone(), &target_url), body, &secret) {
                Ok(response) => return read_clash_response(response),
                Err(e) if e.is_connect() => continue,
                Err(e) => return Err(format!("无法通过 Unix socket 请求 Clash API：{e}")),
            }
        }
    }

    let mut address = override_ctrl
        .map(str::to_string)
        .or_else(|| yaml_str(config, "external-controller").map(str::to_string));
    if address.as_deref().unwrap_or("").is_empty() && clash.join("config.yaml").is_file() {
        if let Ok(base) = read_yaml(&clash.join("config.yaml")) {
            address = yaml_str(&base, "external-controller").map(str::to_string);
            if secret.is_empty() {
                secret = yaml_str(&base, "secret").unwrap_or("").to_string();
            }
        }
    }
    let addr = address
        .filter(|s| !s.trim().is_empty())
        .ok_or("No local Clash API. Enable a loopback external-controller or set controller in settings.json.")?;
    let full = if addr.contains("://") {
        addr
    } else {
        format!("http://{addr}")
    };
    let parsed = url::Url::parse(&full).map_err(|e| format!("Controller 地址无效：{e}"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("Controller must use http or https".into());
    }
    let host = parsed.host_str().unwrap_or("");
    if !matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") {
        return Err("Controller must listen on loopback; use 127.0.0.1:PORT".into());
    }
    let target_url = format!("{}{}", parsed.origin().ascii_serialization(), endpoint);
    let client = clash_client().build().map_err(|e| e.to_string())?;
    let response = send_clash_request(client.request(method, &target_url), body, &secret)
        .map_err(|e| format!("无法连接 Clash API：{e}"))?;
    read_clash_response(response)
}

pub fn script_wrapper(routes: &[String], rules: &[String], real_ip_domains: &[(&str, &str)]) -> String {
    let routes_json = serde_json::to_string(routes).unwrap_or_else(|_| "[]".into());
    let rules_json = serde_json::to_string(rules).unwrap_or_else(|_| "[]".into());
    let real_ip_json = serde_json::to_string(real_ip_domains).unwrap_or_else(|_| "[]".into());
    format!(
        "\n{BEGIN_MARK}\n\
const __rustdeskOriginalMain = main;\n\
main = function(config, profileName) {{\n\
  config = __rustdeskOriginalMain(config, profileName) || config;\n\
  config.tun = config.tun || {{}};\n\
  config.tun[\"route-exclude-address\"] = [...new Set([\n\
    ...(config.tun[\"route-exclude-address\"] || []), ...{routes_json}\n\
  ])];\n\
  const realIpDomains = {real_ip_json};\n\
  const dns = config.dns;\n\
  if (realIpDomains.length && dns && dns.enable !== false && dns[\"enhanced-mode\"] === \"fake-ip\") {{\n\
    const mode = dns[\"fake-ip-filter-mode\"] || \"blacklist\";\n\
    const baseline = dns[\"fake-ip-filter\"] ?? [];\n\
    if (Array.isArray(baseline) && (mode === \"blacklist\" || mode === \"rule\")) {{\n\
      const wanted = realIpDomains.map(([type, domain]) => mode === \"rule\"\n\
        ? `${{type}},${{domain}},real-ip` : type === \"DOMAIN-SUFFIX\" ? `+.${{domain}}` : domain);\n\
      const added = [...new Set(wanted)].filter(entry => !baseline.includes(entry));\n\
      if (added.length) dns[\"fake-ip-filter\"] = [...added, ...baseline];\n\
    }}\n\
  }}\n\
  // Rules are global but profiles have different groups/nodes. Drop rules whose\n\
  // target is absent here instead of failing validation for the whole profile.\n\
  const targets = new Set([\"DIRECT\", \"REJECT\", \"REJECT-DROP\", \"PASS\", \"COMPATIBLE\", \"GLOBAL\",\n\
    ...(config.proxies || []).map(p => p && p.name).filter(Boolean),\n\
    ...(config[\"proxy-groups\"] || []).map(g => g && g.name).filter(Boolean)]);\n\
  const injected = {rules_json}.filter(rule => targets.has(rule.slice(rule.lastIndexOf(\",\") + 1)));\n\
  config.rules = [...injected, ...(config.rules || []).filter(r => !{rules_json}.includes(r))];\n\
  return config;\n\
}};\n\
{END_MARK}\n"
    )
}

fn update_fake_ip_filters(
    config: &mut serde_yaml::Mapping,
    domains: &[(&str, &str)],
    previous: &[String],
) -> (bool, Vec<String>) {
    use serde_yaml::Value as Yaml;

    let Some(dns) = config.get_mut("dns").and_then(Yaml::as_mapping_mut) else {
        return (false, Vec::new());
    };
    let original = match dns.get("fake-ip-filter") {
        Some(Yaml::Sequence(entries)) => entries.clone(),
        None | Some(Yaml::Null) => Vec::new(),
        _ => return (false, Vec::new()),
    };
    let mut baseline = original.clone();
    for entry in previous {
        if let Some(index) = baseline.iter().position(|value| value.as_str() == Some(entry)) {
            baseline.remove(index);
        }
    }

    let mode = dns
        .get("fake-ip-filter-mode")
        .and_then(Yaml::as_str)
        .filter(|mode| !mode.is_empty())
        .unwrap_or("blacklist");
    let mut managed = Vec::new();
    if dns.get("enable").and_then(Yaml::as_bool) != Some(false)
        && dns.get("enhanced-mode").and_then(Yaml::as_str) == Some("fake-ip")
        && matches!(mode, "blacklist" | "rule")
    {
        for &(kind, domain) in domains {
            let entry = match (mode, kind) {
                ("rule", _) => format!("{kind},{domain},real-ip"),
                (_, "DOMAIN-SUFFIX") => format!("+.{domain}"),
                _ => domain.to_string(),
            };
            if !managed.contains(&entry) && !baseline.iter().any(|v| v.as_str() == Some(&entry)) {
                managed.push(entry);
            }
        }
    }
    let updated: Vec<_> = managed
        .iter()
        .cloned()
        .map(Yaml::String)
        .chain(baseline)
        .collect();
    let changed = updated != original;
    if changed {
        dns.insert(Yaml::from("fake-ip-filter"), Yaml::Sequence(updated));
    }
    (changed, managed)
}

fn strip_managed_block(script: &str) -> String {
    static BLOCK_RE: OnceLock<Regex> = OnceLock::new();
    let re = BLOCK_RE.get_or_init(|| {
        Regex::new(&format!(
            r"(?s)\n?{}.*?{}\n?",
            regex::escape(BEGIN_MARK),
            regex::escape(END_MARK)
        ))
        .unwrap()
    });
    let replaced = re.replace_all(script, "\n");
    format!("{}\n", replaced.trim_end())
}

fn collect_current_logs(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_current_logs(&p, out);
        } else if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            let lower = name.to_ascii_lowercase();
            if lower.contains("current") && lower.ends_with(".log") {
                out.push(p);
            }
        }
    }
}

pub fn initialize_data_dir(data: &Path, clash_override: Option<&Path>) -> Result<(), String> {
    fs::create_dir_all(data).map_err(|e| format!("创建数据目录失败：{e}"))?;
    let settings_path = data.join("settings.json");
    if settings_path.exists() {
        return Ok(());
    }
    let clash = match clash_override {
        Some(p) => p.to_path_buf(),
        None => detect_clash()?,
    };
    if !clash.join("profiles/Script.js").is_file() || !clash.join("clash-verge.yaml").is_file() {
        return Err("请选择包含 clash-verge.yaml 和 profiles/Script.js 的 Clash Verge 配置目录。".into());
    }
    let settings = Settings {
        clash_dir: clash.to_string_lossy().into_owned(),
        log_dirs: rustdesk_logs()
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        interval_seconds: 5,
        peer_ttl_days: 7,
        max_peers: 64,
        controller: None,
        web_port: 17891,
    };
    let text = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;
    atomic_write(&settings_path, &text)
}

pub fn load_web_port(data: &Path) -> Result<u16, String> {
    let path = data.join("settings.json");
    if !path.exists() {
        return Ok(17891);
    }
    let settings: Settings = serde_json::from_str(
        &fs::read_to_string(&path).map_err(|e| format!("读取 settings.json 失败：{e}"))?,
    )
    .map_err(|e| format!("解析 settings.json 失败：{e}"))?;
    if settings.web_port < 1024 {
        return Err("web_port 必须在 1024 到 65535 之间。".into());
    }
    Ok(settings.web_port)
}

pub struct Watcher {
    pub data: PathBuf,
    pub settings: Settings,
    pub clash: PathBuf,
    pub state_path: PathBuf,
    pub state: WatcherState,
    pub policies_path: PathBuf,
    pub policies: Policies,
    pub last_error: Option<String>,
    offsets: HashMap<PathBuf, u64>,
    pub server_cache: Vec<String>,
    server_at: f64,
    domain_routes: DomainRoutes,
    last_domain_route_apply: Option<Instant>,
}

impl Watcher {
    pub fn open(data: &Path) -> Result<Self, String> {
        let settings_text = fs::read_to_string(data.join("settings.json"))
            .map_err(|e| format!("读取 settings.json 失败：{e}"))?;
        let settings: Settings =
            serde_json::from_str(&settings_text).map_err(|e| format!("解析 settings.json 失败：{e}"))?;
        let clash = PathBuf::from(&settings.clash_dir);
        let state_path = data.join("state.json");
        let state = if state_path.exists() {
            fs::read_to_string(&state_path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        } else {
            WatcherState::default()
        };
        let policies_path = data.join("policies.json");
        let policies = if policies_path.exists() {
            fs::read_to_string(&policies_path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        } else {
            Policies::default()
        };
        Ok(Self {
            data: data.to_path_buf(),
            settings,
            clash,
            state_path,
            state,
            policies_path,
            policies,
            last_error: None,
            offsets: HashMap::new(),
            server_cache: Vec::new(),
            server_at: 0.0,
            domain_routes: DomainRoutes::default(),
            last_domain_route_apply: None,
        })
    }

    pub fn save_state(&self) -> Result<(), String> {
        let text = serde_json::to_string_pretty(&self.state).map_err(|e| e.to_string())?;
        atomic_write(&self.state_path, &text)
    }

    pub fn save_policies(&self) -> Result<(), String> {
        let text = serde_json::to_string_pretty(&self.policies).map_err(|e| e.to_string())?;
        atomic_write(&self.policies_path, &text)
    }

    pub fn scan(&mut self) -> Vec<String> {
        let now = now_unix();
        let ttl = (self.settings.peer_ttl_days.max(1) as f64) * 86400.0;
        let mut log_paths = Vec::new();
        for root in &self.settings.log_dirs {
            collect_current_logs(Path::new(root), &mut log_paths);
        }
        log_paths.sort();
        log_paths.dedup();

        for path in log_paths {
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let len = meta.len();
            let mut offset = self
                .offsets
                .get(&path)
                .copied()
                .unwrap_or_else(|| len.saturating_sub(524_288));
            if len < offset {
                offset = 0;
            }
            let Ok(mut file) = fs::File::open(&path) else {
                continue;
            };
            if file.seek(SeekFrom::Start(offset)).is_err() {
                continue;
            }
            let mut buf = vec![0u8; 524_288];
            let Ok(n) = file.read(&mut buf) else {
                continue;
            };
            buf.truncate(n);
            let end = buf.iter().rposition(|&b| b == b'\n').map(|i| i + 1).unwrap_or(0);
            self.offsets.insert(path, offset + end as u64);
            let chunk_text = String::from_utf8_lossy(&buf[..end]);
            for (ip, seen) in parse_events(&chunk_text, now, ttl) {
                self.state
                    .peers
                    .entry(ip)
                    .and_modify(|e| *e = e.max(seen))
                    .or_insert(seen);
            }
        }

        let mut kept: Vec<(String, f64)> = self
            .state
            .peers
            .iter()
            .filter(|(ip, &seen)| now - seen <= ttl && public_ip(ip).is_some())
            .map(|(ip, &seen)| (ip.clone(), seen))
            .collect();
        kept.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        kept.truncate(self.settings.max_peers.max(1));
        self.state.peers = kept.into_iter().collect();

        if now - self.server_at > 300.0 {
            self.server_cache = resolve_rustdesk_servers();
            self.server_at = now;
        }

        let mut ips = HashSet::new();
        if self.policies.rustdesk_bypass {
            for ip in self.state.peers.keys() {
                ips.insert(ip.clone());
            }
            for ip in &self.server_cache {
                ips.insert(ip.clone());
            }
        }
        let mut routes: Vec<String> = ips
            .into_iter()
            .map(|ip| {
                if ip.contains(':') {
                    format!("{ip}/128")
                } else {
                    format!("{ip}/32")
                }
            })
            .collect();
        routes.sort();
        routes
    }

    pub fn apply(&mut self, routes: &[String], uninstall: bool) -> Result<(), String> {
        self.apply_with_dns(routes, uninstall, false)
    }

    pub fn apply_once(&mut self, routes: &[String]) -> Result<(), String> {
        self.apply_with_dns(routes, false, true)
    }

    fn apply_with_dns(
        &mut self,
        routes: &[String],
        uninstall: bool,
        wait_for_dns: bool,
    ) -> Result<(), String> {
        let script_path = self.clash.join("profiles/Script.js");
        let config_path = self.clash.join("clash-verge.yaml");
        let raw_script = fs::read_to_string(&script_path)
            .map_err(|e| format!("读取 Script.js 失败：{e}"))?;
        let old_script = raw_script.strip_prefix('\u{feff}').unwrap_or(&raw_script);
        let base_script = strip_managed_block(old_script);
        let mut config = read_yaml(&config_path)?;
        let dns = config.get("dns").and_then(serde_yaml::Value::as_mapping);
        let whitelist = dns.is_some_and(|dns| {
            yaml_str(dns, "enhanced-mode") == Some("fake-ip")
                && yaml_str(dns, "fake-ip-filter-mode") == Some("whitelist")
        });
        let automatic_domains: BTreeSet<_> = self
            .policies
            .domains
            .iter()
            .filter(|rule| !uninstall && !whitelist && rule.auto_bypass && rule.is_direct_domain())
            .filter(|rule| {
                self.policies.domains.iter().find(|candidate| {
                    match candidate.rule_type.as_str() {
                        "DOMAIN" => candidate.value == rule.value,
                        "DOMAIN-SUFFIX" => candidate.value == rule.value
                            || rule.value.strip_suffix(&candidate.value)
                                .is_some_and(|prefix| prefix.ends_with('.')),
                        _ => false,
                    }
                }).is_some_and(|first| first.target == "DIRECT")
            })
            .map(|rule| rule.value.clone())
            .collect();
        let dns_ready = self.domain_routes.refresh(
            &automatic_domains,
            &config,
            &self.clash,
            self.settings.controller.as_deref(),
            self.state.domain_routes.as_ref(),
            wait_for_dns,
        );
        let applied_domain_routes = self.state.domain_routes.as_ref();
        // A short-TTL DNS pool can return a new IP every round. Keep the first
        // exclusions live while collecting later answers for the next update.
        let cooldown = !wait_for_dns
            && self.last_domain_route_apply.is_some_and(|last| {
                last.elapsed() < DOMAIN_ROUTE_APPLY_INTERVAL
            })
            && applied_domain_routes.is_some_and(|applied| {
                applied.iter().any(|(name, routes)| {
                    automatic_domains.contains(name) && !routes.is_empty()
                })
            });
        let domain_routes = if dns_ready && !cooldown {
            self.domain_routes.resolved(&automatic_domains, &config)
        } else if let Some(applied) = applied_domain_routes {
            applied.iter()
                .filter(|(name, _)| automatic_domains.contains(*name))
                .map(|(name, routes)| (name.clone(), routes.clone()))
                .collect()
        } else {
            // Older state files only track the combined exclusions. Leave them
            // in place until the first DNS round can attribute routes by domain.
            return self.save_state();
        };

        let mut desired_rules = Vec::new();
        let mut seen_rule = HashSet::new();
        for rule in &self.policies.domains {
            let line = format!("{},{},{}", rule.rule_type, rule.value, rule.target);
            if seen_rule.insert(line.clone()) {
                desired_rules.push(line);
            }
        }
        for app in &self.policies.apps {
            let line = format!("{},{},{}", app.rule_type, app.value, app.target);
            if seen_rule.insert(line.clone()) {
                desired_rules.push(line);
            }
        }
        for &r in DEFAULT_RULES {
            if seen_rule.insert(r.to_string()) {
                desired_rules.push(r.to_string());
            }
        }

        let desired_routes: Vec<String> = if uninstall {
            Vec::new()
        } else {
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            for r in routes.iter()
                .chain(direct_routes(&self.policies).iter())
                .chain(domain_routes.values().flatten())
            {
                if seen.insert(r.clone()) {
                    out.push(r.clone());
                }
            }
            out
        };

        let mut real_ip_domains: Vec<_> = self
            .policies
            .domains
            .iter()
            .filter(|rule| !uninstall && rule.real_ip && rule.is_direct_domain())
            .map(|rule| (rule.rule_type.as_str(), rule.value.as_str()))
            .collect();
        real_ip_domains.extend(
            domain_routes.iter()
                .filter(|(_, routes)| !routes.is_empty())
                .map(|(name, _)| ("DOMAIN", name.as_str())),
        );
        let new_script = if uninstall {
            base_script.clone()
        } else {
            format!(
                "{base_script}{}",
                script_wrapper(&desired_routes, &desired_rules, &real_ip_domains)
            )
        };

        let original_filters = config.get("dns")
            .and_then(|dns| dns.get("fake-ip-filter"))
            .and_then(serde_yaml::Value::as_sequence)
            .into_iter()
            .flatten()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        let (filters_changed, managed_filters) =
            update_fake_ip_filters(&mut config, &real_ip_domains, &self.state.managed_fake_ip_filters);
        let mut valid_targets: HashSet<String> = BUILTIN_TARGETS.iter().map(|s| (*s).to_string()).collect();
        for g in yaml_groups(&config) {
            valid_targets.insert(g);
        }
        for p in proxy_names(&config) {
            valid_targets.insert(p);
        }
        let active_rules: Vec<String> = desired_rules
            .iter()
            .filter(|r| {
                r.rsplit(',')
                    .next()
                    .map(|t| valid_targets.contains(t))
                    .unwrap_or(false)
            })
            .cloned()
            .collect();

        let previous_routes: HashSet<&str> = self
            .state
            .managed_routes
            .iter()
            .map(String::as_str)
            .collect();
        let original_routes: Vec<String> = config
            .get(serde_yaml::Value::String("tun".into()))
            .and_then(serde_yaml::Value::as_mapping)
            .and_then(|t| t.get(serde_yaml::Value::String("route-exclude-address".into())))
            .and_then(serde_yaml::Value::as_sequence)
            .map(|seq| {
                seq.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let baseline_routes: Vec<String> = original_routes
            .iter()
            .filter(|r| !previous_routes.contains(r.as_str()))
            .cloned()
            .collect();
        let desired_route_set: HashSet<&str> = desired_routes.iter().map(String::as_str).collect();
        let mut new_routes: Vec<String> = original_routes
            .iter()
            .filter(|r| {
                !previous_routes.contains(r.as_str()) || desired_route_set.contains(r.as_str())
            })
            .cloned()
            .collect();
        for r in &desired_routes {
            if !new_routes.contains(r) {
                new_routes.push(r.clone());
            }
        }

        let owned_rules: HashSet<&str> = self.state.managed_rules.iter().map(String::as_str).collect();
        let original_rules: Vec<String> = config
            .get(serde_yaml::Value::String("rules".into()))
            .and_then(serde_yaml::Value::as_sequence)
            .map(|seq| {
                seq.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let baseline_rules: Vec<String> = original_rules
            .iter()
            .filter(|r| !owned_rules.contains(r.as_str()))
            .cloned()
            .collect();
        let new_rules = if uninstall {
            baseline_rules.clone()
        } else {
            let mut merged = Vec::new();
            let mut seen = HashSet::new();
            for r in active_rules.iter().chain(baseline_rules.iter()) {
                if seen.insert(r.clone()) {
                    merged.push(r.clone());
                }
            }
            merged
        };

        let base_config_sync = plan_base_config_sync(
            &self.clash,
            &desired_routes,
            &self.state.managed_config_routes,
            uninstall,
        )?;
        let base_config_changed = base_config_sync.as_ref().is_some_and(|sync| sync.changed);
        let next_managed_config_routes = base_config_sync
            .as_ref()
            .map(|sync| sync.managed_routes.clone())
            .unwrap_or_default();

        let tun_routes_changed = new_routes != original_routes;
        let domain_routes_changed = applied_domain_routes != Some(&domain_routes);
        let changed = filters_changed || tun_routes_changed || new_rules != original_rules;
        if !changed
            && !base_config_changed
            && new_script == old_script
            && !self.state.tun_update_pending
            && !self.state.tun_verge_restart_required
        {
            let previous = self.state.clone();
            self.state.domain_routes = Some(domain_routes);
            self.state.managed_config_routes = next_managed_config_routes;
            self.state.tun_update_pending = false;
            self.state.tun_verge_restart_required = false;
            if let Err(err) = self.save_state() {
                self.state = previous;
                return Err(err);
            }
            return Ok(());
        }

        // Changing the exclusion list recreates Mihomo's TUN listener, even
        // through PATCH. Let Verge pick up the generated script on its next load.
        let defer_tun_update = if tun_routes_changed {
            let live = clash_api(
                &config,
                &self.clash,
                "GET",
                "/configs",
                None,
                self.settings.controller.as_deref(),
            )?;
            live.as_ref().and_then(|v| v["tun"]["enable"].as_bool()) != Some(false)
                || config.get("tun").and_then(|tun| tun.get("enable"))
                    .and_then(serde_yaml::Value::as_bool) == Some(true)
        } else {
            false
        };

        if !self.data.join("Script.js.original").exists() {
            atomic_write(&self.data.join("Script.js.original"), old_script)?;
        }

        let tun_key = serde_yaml::Value::String("tun".into());
        let tun_entry = config
            .entry(tun_key)
            .or_insert_with(|| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
        if let Some(tun_map) = tun_entry.as_mapping_mut() {
            tun_map.insert(
                serde_yaml::Value::String("route-exclude-address".into()),
                serde_yaml::Value::Sequence(
                    new_routes
                        .iter()
                        .map(|s| serde_yaml::Value::String(s.clone()))
                        .collect(),
                ),
            );
        }
        config.insert(
            serde_yaml::Value::String("rules".into()),
            serde_yaml::Value::Sequence(
                new_rules
                    .iter()
                    .map(|s| serde_yaml::Value::String(s.clone()))
                    .collect(),
            ),
        );
        let payload = serde_yaml::to_string(&config).map_err(|e| e.to_string())?;

        if changed && !tun_routes_changed {
            clash_api(
                &config,
                &self.clash,
                "GET",
                "/version",
                None,
                self.settings.controller.as_deref(),
            )?;
        }

        let old_state = self.state.clone();
        let baseline_route_set: HashSet<&str> = baseline_routes.iter().map(String::as_str).collect();
        let baseline_rule_set: HashSet<&str> = baseline_rules.iter().map(String::as_str).collect();
        // Clash Verge Rev enforces any `tun.route-exclude-address` key saved in
        // config.yaml (even `[]`) over Script.js using its in-memory copy until
        // Verge restarts.
        let verge_dropped_exclusions = !old_state.tun_update_pending
            && !old_state.managed_routes.is_empty()
            && old_state
                .managed_routes
                .iter()
                .any(|r| desired_route_set.contains(r.as_str()) && !original_routes.contains(r));
        let verge_restart_required = defer_tun_update
            && (base_config_changed
                || old_state.tun_verge_restart_required
                || verge_dropped_exclusions);

        self.state.managed_routes = desired_routes
            .iter()
            .filter(|r| !baseline_route_set.contains(r.as_str()))
            .cloned()
            .collect();
        self.state.managed_config_routes = next_managed_config_routes;
        self.state.managed_fake_ip_filters = managed_filters;
        self.state.domain_routes = Some(domain_routes);
        self.state.managed_rules = if uninstall {
            Vec::new()
        } else {
            active_rules
                .iter()
                .filter(|r| !baseline_rule_set.contains(r.as_str()))
                .cloned()
                .collect()
        };
        self.state.tun_update_pending = defer_tun_update;
        self.state.tun_verge_restart_required = verge_restart_required;
        if defer_tun_update {
            // Both the current configuration and the new script can still
            // contribute entries until Verge regenerates its configuration.
            retain_owned_entries(
                &mut self.state.managed_routes,
                &old_state.managed_routes,
                &original_routes,
            );
            retain_owned_entries(
                &mut self.state.managed_rules,
                &old_state.managed_rules,
                &original_rules,
            );
            retain_owned_entries(
                &mut self.state.managed_fake_ip_filters,
                &old_state.managed_fake_ip_filters,
                &original_filters,
            );
        }
        if let Err(err) = self.save_state().and_then(|_| {
            if new_script != old_script {
                atomic_write(&script_path, &new_script)?;
            }
            if let Some(sync) = base_config_sync.as_ref().filter(|s| s.changed) {
                atomic_write(&sync.path, &sync.updated_raw)?;
            }
            Ok(())
        }) {
            if new_script != old_script {
                let _ = atomic_write(&script_path, old_script);
            }
            if let Some(sync) = base_config_sync.as_ref().filter(|s| s.changed) {
                let _ = atomic_write(&sync.path, &sync.original_raw);
            }
            self.state = old_state;
            let _ = self.save_state();
            return Err(err);
        }

        if changed && !defer_tun_update {
            if let Err(err) = clash_api(
                &config,
                &self.clash,
                "PUT",
                "/configs?force=true",
                Some(&json!({ "payload": payload })),
                self.settings.controller.as_deref(),
            )
            .and_then(|_| atomic_write(&config_path, &payload))
            {
                if new_script != old_script {
                    let _ = atomic_write(&script_path, old_script);
                }
                if let Some(sync) = base_config_sync.as_ref().filter(|s| s.changed) {
                    let _ = atomic_write(&sync.path, &sync.original_raw);
                }
                self.state = old_state;
                let _ = self.save_state();
                return Err(err);
            }
        }
        if tun_routes_changed && domain_routes_changed {
            self.last_domain_route_apply = Some(Instant::now());
        }
        if let Some(sync) = base_config_sync.as_ref().filter(|s| s.changed) {
            let msg = match sync.action {
                BaseConfigAction::RemovedEmpty => {
                    "Removed empty tun.route-exclude-address from Clash Verge config.yaml"
                }
                BaseConfigAction::Synced => {
                    "Synced tun.route-exclude-address in Clash Verge config.yaml"
                }
                BaseConfigAction::Restored => {
                    "Restored tun.route-exclude-address in Clash Verge config.yaml"
                }
            };
            crate::log_event(&self.data, msg);
        }
        if defer_tun_update {
            if verge_restart_required
                && (!old_state.tun_verge_restart_required || base_config_changed)
            {
                crate::log_event(
                    &self.data,
                    "Clash Verge overrode Script.js TUN exclusions; restart Clash Verge once to apply saved exclusions",
                );
            } else if !old_state.tun_update_pending || new_script != old_script {
                crate::log_event(
                    &self.data,
                    "Saved TUN exclusions for the next Verge configuration load",
                );
            }
        } else if tun_routes_changed {
            crate::log_event(
                &self.data,
                &format!(
                    "Applied TUN exclusions: {} -> {} addresses (automatic domain routes changed: {domain_routes_changed})",
                    original_routes.len(),
                    new_routes.len(),
                ),
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BaseConfigAction {
    RemovedEmpty,
    Synced,
    Restored,
}

struct BaseConfigSync {
    path: PathBuf,
    original_raw: String,
    updated_raw: String,
    managed_routes: Vec<String>,
    changed: bool,
    action: BaseConfigAction,
}

/// Keeps Clash Verge's `config.yaml` compatible with Script.js TUN exclusions.
///
/// Clash Verge Rev treats any `tun.route-exclude-address` key present in
/// `config.yaml` (including an empty `[]` written by its TUN dialog) as an
/// authoritative GUI field and discards the value computed by `Script.js`.
/// When no user-defined entries exist in `config.yaml`, remove the key so
/// `Script.js` remains authoritative across reloads; when the user configured
/// custom entries in `config.yaml`, preserve them and sync Flow's exclusions
/// alongside them.
fn plan_base_config_sync(
    clash: &Path,
    desired_routes: &[String],
    previous_managed: &[String],
    uninstall: bool,
) -> Result<Option<BaseConfigSync>, String> {
    let path = clash.join("config.yaml");
    if !path.is_file() {
        return Ok(None);
    }
    let original_raw =
        fs::read_to_string(&path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    let mut map = read_yaml(&path)?;
    let tun_key = serde_yaml::Value::String("tun".into());
    let route_key = serde_yaml::Value::String("route-exclude-address".into());
    let Some(tun_map) = map.get_mut(&tun_key).and_then(serde_yaml::Value::as_mapping_mut) else {
        return Ok(None);
    };
    let Some(existing_value) = tun_map.get(&route_key) else {
        return Ok(None);
    };

    let (was_null, original_entries) = match existing_value {
        serde_yaml::Value::Null => (true, Vec::new()),
        serde_yaml::Value::Sequence(seq) => {
            let mut items = Vec::with_capacity(seq.len());
            for item in seq {
                let Some(text) = item.as_str() else {
                    return Ok(None);
                };
                items.push(text.to_string());
            }
            (false, items)
        }
        _ => return Ok(None),
    };

    let previous_set: HashSet<&str> = previous_managed.iter().map(String::as_str).collect();
    let baseline: Vec<String> = original_entries
        .iter()
        .filter(|r| !previous_set.contains(r.as_str()))
        .cloned()
        .collect();

    if uninstall {
        if previous_managed.is_empty() {
            return Ok(None);
        }
        let changed = if baseline.is_empty() {
            tun_map.remove(&route_key);
            true
        } else {
            let changed = was_null || baseline != original_entries;
            if changed {
                tun_map.insert(
                    route_key,
                    serde_yaml::Value::Sequence(
                        baseline
                            .iter()
                            .map(|s| serde_yaml::Value::String(s.clone()))
                            .collect(),
                    ),
                );
            }
            changed
        };
        let updated_raw = if changed {
            format!(
                "# Generated by Clash Verge\n\n{}",
                serde_yaml::to_string(&map).map_err(|e| e.to_string())?
            )
        } else {
            original_raw.clone()
        };
        return Ok(Some(BaseConfigSync {
            path,
            original_raw,
            updated_raw,
            managed_routes: Vec::new(),
            changed,
            action: BaseConfigAction::Restored,
        }));
    }

    if baseline.is_empty() {
        if desired_routes.is_empty() && previous_managed.is_empty() {
            return Ok(None);
        }
        tun_map.remove(&route_key);
        let updated_raw = format!(
            "# Generated by Clash Verge\n\n{}",
            serde_yaml::to_string(&map).map_err(|e| e.to_string())?
        );
        return Ok(Some(BaseConfigSync {
            path,
            original_raw,
            updated_raw,
            managed_routes: Vec::new(),
            changed: true,
            action: BaseConfigAction::RemovedEmpty,
        }));
    }

    let desired_set: HashSet<&str> = desired_routes.iter().map(String::as_str).collect();
    let mut merged: Vec<String> = original_entries
        .iter()
        .filter(|r| !previous_set.contains(r.as_str()) || desired_set.contains(r.as_str()))
        .cloned()
        .collect();
    for r in desired_routes {
        if !merged.contains(r) {
            merged.push(r.clone());
        }
    }
    let baseline_set: HashSet<&str> = baseline.iter().map(String::as_str).collect();
    let managed_routes: Vec<String> = desired_routes
        .iter()
        .filter(|r| !baseline_set.contains(r.as_str()))
        .cloned()
        .collect();
    let changed = was_null || merged != original_entries;
    let updated_raw = if changed {
        tun_map.insert(
            route_key,
            serde_yaml::Value::Sequence(
                merged
                    .iter()
                    .map(|s| serde_yaml::Value::String(s.clone()))
                    .collect(),
            ),
        );
        format!(
            "# Generated by Clash Verge\n\n{}",
            serde_yaml::to_string(&map).map_err(|e| e.to_string())?
        )
    } else {
        original_raw.clone()
    };
    Ok(Some(BaseConfigSync {
        path,
        original_raw,
        updated_raw,
        managed_routes,
        changed,
        action: BaseConfigAction::Synced,
    }))
}

fn retain_owned_entries(entries: &mut Vec<String>, previous: &[String], current: &[String]) {
    for entry in current {
        if previous.contains(entry) && !entries.contains(entry) {
            entries.push(entry.clone());
        }
    }
}

pub fn doctor_report(data: &Path) -> Result<Value, String> {
    let settings: Settings = serde_json::from_str(
        &fs::read_to_string(data.join("settings.json"))
            .map_err(|e| format!("读取 settings.json 失败：{e}"))?,
    )
    .map_err(|e| format!("解析 settings.json 失败：{e}"))?;
    let clash = PathBuf::from(&settings.clash_dir);
    let url = format!("http://127.0.0.1:{}/", settings.web_port);
    let readable_logs: Vec<String> = settings
        .log_dirs
        .iter()
        .filter(|p| fs::read_dir(p).is_ok())
        .cloned()
        .collect();
    let mut report = json!({
        "version": crate::runtime_paths::VERSION,
        "platform": crate::runtime_paths::platform_name(),
        "dashboard": url,
        "data_dir": data,
        "clash_dir": settings.clash_dir,
        "readable_log_dirs": readable_logs,
        "api_connected": false,
    });
    match read_yaml(&clash.join("clash-verge.yaml")).and_then(|cfg| {
        let live = clash_api(&cfg, &clash, "GET", "/version", None, settings.controller.as_deref())?;
        Ok((cfg, live))
    }) {
        Ok((cfg, live)) => {
            report["api_connected"] = json!(true);
            report["core_version"] = live
                .as_ref()
                .and_then(|v| v.get("version"))
                .cloned()
                .unwrap_or(Value::Null);
            report["mode"] = json!(yaml_str(&cfg, "mode").unwrap_or("rule"));
            report["process_mode"] = json!(yaml_str(&cfg, "find-process-mode").unwrap_or("strict"));
        }
        Err(e) => {
            report["error"] = json!(e);
        }
    }
    Ok(report)
}

pub fn default_data() -> PathBuf {
    default_data_dir()
}
