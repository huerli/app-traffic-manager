//! WebDAV policy snapshot synchronization with strong ETag optimistic concurrency.

use crate::{
    bypass::{atomic_write, proxy_names, read_yaml, yaml_groups, Watcher},
    policies::{policies_to_json, validate_policies, Policies},
};
use base64::Engine;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::Read,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const LIMIT: usize = 262_144;

#[derive(Debug, Clone)]
pub enum SyncErr {
    Error(String),
    Conflict(String),
}

impl SyncErr {
    pub fn message(&self) -> &str {
        match self {
            SyncErr::Error(s) | SyncErr::Conflict(s) => s,
        }
    }
    pub fn is_conflict(&self) -> bool {
        matches!(self, SyncErr::Conflict(_))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WebDavConfig {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default = "default_dir")]
    pub directory: String,
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub auto_upload: bool,
}

fn default_dir() -> String {
    "flow-sync".into()
}
fn default_profile() -> String {
    "default".into()
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncStatus {
    pub message: String,
    pub last_sync: Option<u64>,
    pub last_action: Option<String>,
}

impl Default for SyncStatus {
    fn default() -> Self {
        Self {
            message: "尚未同步".into(),
            last_sync: None,
            last_action: None,
        }
    }
}

fn canonical_json(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonical_json(v));
            }
            let mut out = serde_json::Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonical_json).collect()),
        other => other.clone(),
    }
}

pub fn digest_json(val: &Value) -> String {
    let text = serde_json::to_string(&canonical_json(val)).unwrap_or_default();
    let mut h = Sha256::new();
    h.update(text.as_bytes());
    format!("{:x}", h.finalize())
}

pub fn portable_policies(policies: &Policies) -> Value {
    json!({
        "apps": policies.apps,
        "domains": policies.domains,
    })
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn encode_segment(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub struct WebDavSync {
    path: PathBuf,
    config: Mutex<WebDavConfig>,
    status: Mutex<SyncStatus>,
    operation: Mutex<()>,
    known_remote: Mutex<Option<String>>,
    uploaded: Mutex<Option<String>>,
}

impl WebDavSync {
    pub fn new(data_dir: &std::path::Path) -> Self {
        let path = data_dir.join("webdav.json");
        let config = if path.exists() {
            fs::read_to_string(&path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        } else {
            WebDavConfig::default()
        };
        Self {
            path,
            config: Mutex::new(config),
            status: Mutex::new(SyncStatus::default()),
            operation: Mutex::new(()),
            known_remote: Mutex::new(None),
            uploaded: Mutex::new(None),
        }
    }

    pub fn public_json(&self) -> Value {
        let cfg = self.config.lock().unwrap().clone();
        let st = self.status.lock().unwrap().clone();
        json!({
            "config": {
                "url": cfg.url,
                "username": cfg.username,
                "directory": cfg.directory,
                "profile": cfg.profile,
                "auto_upload": cfg.auto_upload,
            },
            "has_password": !cfg.password.is_empty(),
            "status": st,
        })
    }

    fn save(&self, value: &Value) -> Result<Value, SyncErr> {
        let prev = self.config.lock().unwrap().clone();
        let read_str = |key: &str, default: &str| -> Result<String, SyncErr> {
            match value.get(key) {
                None => Ok(default.to_string()),
                Some(v) => v
                    .as_str()
                    .filter(|s| s.len() <= 2048)
                    .map(|s| s.trim().to_string())
                    .ok_or_else(|| SyncErr::Error("同步设置格式不正确。".into())),
            }
        };
        let url_str = read_str("url", "")?;
        let username = read_str("username", "")?;
        let raw_dir = read_str("directory", "flow-sync")?;
        let raw_profile = read_str("profile", "default")?;

        let parsed = url::Url::parse(&url_str)
            .map_err(|_| SyncErr::Error("请输入完整的 HTTP 或 HTTPS WebDAV 地址，不要在地址中包含账号密码。".into()))?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(SyncErr::Error(
                "请输入完整的 HTTP 或 HTTPS WebDAV 地址，不要在地址中包含账号密码。".into(),
            ));
        }

        let clean_path = |raw: &str, single: bool| -> Result<String, SyncErr> {
            let parts: Vec<&str> = raw.trim_matches('/').split('/').collect();
            if parts.is_empty()
                || !parts.iter().all(|p| {
                    !p.is_empty()
                        && *p != "."
                        && *p != ".."
                        && !p.contains('\\')
                        && !p.bytes().any(|b| b < 32)
                })
            {
                return Err(SyncErr::Error("远程目录与配置档名称不能为空，也不能包含相对路径。".into()));
            }
            if single && parts.len() != 1 {
                return Err(SyncErr::Error("配置档名称不能包含斜杠。".into()));
            }
            Ok(parts.join("/"))
        };

        let directory = clean_path(&raw_dir, false)?;
        let profile = clean_path(&raw_profile, true)?;
        let password = match value.get("password") {
            None => prev.password,
            Some(v) => v
                .as_str()
                .filter(|s| s.len() <= 4096)
                .map(str::to_string)
                .ok_or_else(|| SyncErr::Error("密码格式不正确。".into()))?,
        };
        let auto_upload = value.get("auto_upload").and_then(Value::as_bool) == Some(true);

        let next = WebDavConfig {
            url: url_str,
            username,
            directory,
            profile,
            password,
            auto_upload,
        };
        let encoded = serde_json::to_string(&next).map_err(|e| SyncErr::Error(e.to_string()))?;
        atomic_write(&self.path, &encoded).map_err(SyncErr::Error)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
        }
        *self.config.lock().unwrap() = next;
        *self.known_remote.lock().unwrap() = None;
        *self.uploaded.lock().unwrap() = None;
        self.status.lock().unwrap().message = "同步设置已保存".into();
        Ok(self.public_json())
    }

    fn urls(&self) -> Result<(Vec<String>, String), SyncErr> {
        let cfg = self.config.lock().unwrap().clone();
        if cfg.url.is_empty() {
            return Err(SyncErr::Error("请先保存 WebDAV 设置。".into()));
        }
        let mut base = format!("{}/", cfg.url.trim_end_matches('/'));
        let mut dirs = Vec::new();
        for seg in cfg.directory.split('/').chain(std::iter::once(cfg.profile.as_str())) {
            base.push_str(&encode_segment(seg));
            base.push('/');
            dirs.push(base.clone());
        }
        let file_url = format!("{base}policies-v1.json");
        Ok((dirs, file_url))
    }

    fn request(
        &self,
        method: &str,
        url: &str,
        body: Option<Vec<u8>>,
        extra_headers: &[(&str, &str)],
    ) -> Result<(u16, Vec<u8>, Option<String>), SyncErr> {
        let cfg = self.config.lock().unwrap().clone();
        let auth = base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", cfg.username, cfg.password));
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| SyncErr::Error(e.to_string()))?;
        let m = Method::from_bytes(method.as_bytes()).map_err(|e| SyncErr::Error(e.to_string()))?;
        let mut req = client
            .request(m, url)
            .header("Authorization", format!("Basic {auth}"))
            .header("User-Agent", "Flow-Traffic-Manager");
        for (k, v) in extra_headers {
            req = req.header(*k, *v);
        }
        if let Some(b) = body {
            req = req.body(b);
        }
        let mut resp = req.send().map_err(|e| {
            let msg = if e.is_timeout() {
                "连接 WebDAV 超时，请检查服务端口、防火墙和网络。"
            } else {
                "无法连接 WebDAV，请检查服务地址、证书、端口和网络。"
            };
            SyncErr::Error(msg.into())
        })?;
        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            return Err(SyncErr::Error("WebDAV 地址发生重定向，请填写最终服务地址后重试。".into()));
        }
        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let mut buf = Vec::new();
        let mut chunk = [0u8; 16384];
        loop {
            let n = resp
                .read(&mut chunk)
                .map_err(|_| SyncErr::Error("读取 WebDAV 响应失败。".into()))?;
            if n == 0 {
                break;
            }
            if buf.len() + n > LIMIT {
                return Err(SyncErr::Error("远程文件过大，已停止同步。".into()));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        if status == 401 || status == 403 {
            return Err(SyncErr::Error("WebDAV 认证失败或没有访问权限，请检查账号与应用密码。".into()));
        }
        Ok((status, buf, etag))
    }

    fn fetch_remote(&self) -> Result<(Option<Value>, Option<String>), SyncErr> {
        let (_, url) = self.urls()?;
        let (status, raw, etag) = self.request("GET", &url, None, &[])?;
        if status == 404 {
            return Ok((None, None));
        }
        if !(200..300).contains(&status) {
            return Err(SyncErr::Error(format!("读取远程配置失败（HTTP {status}）。")));
        }
        let snapshot: Value = serde_json::from_slice(&raw)
            .map_err(|_| SyncErr::Error("远程文件不是支持的 Flow 规则快照，已停止同步。".into()))?;
        let valid = snapshot.get("format").and_then(Value::as_str) == Some("flow-policies")
            && snapshot.get("version").and_then(Value::as_u64) == Some(1)
            && snapshot["policies"]["apps"].is_array()
            && snapshot["policies"]["domains"].is_array();
        if !valid {
            return Err(SyncErr::Error("远程文件不是支持的 Flow 规则快照，已停止同步。".into()));
        }
        Ok((Some(snapshot), etag))
    }

    fn summary(&self, watcher: &Arc<Mutex<Watcher>>, snapshot: Option<&Value>) -> Result<Value, SyncErr> {
        let Some(snap) = snapshot else {
            let w = watcher.lock().unwrap();
            return Ok(json!({
                "empty": true,
                "remote_hash": Value::Null,
                "local_hash": digest_json(&portable_policies(&w.policies)),
            }));
        };
        let policies = &snap["policies"];
        let (groups, targets, local_hash) = {
            let w = watcher.lock().unwrap();
            let cfg = read_yaml(&w.clash.join("clash-verge.yaml")).map_err(SyncErr::Error)?;
            let groups = yaml_groups(&cfg);
            let mut targets: HashSet<String> = groups.iter().cloned().collect();
            for p in proxy_names(&cfg) {
                targets.insert(p);
            }
            targets.insert("DIRECT".into());
            let lh = digest_json(&portable_policies(&w.policies));
            (groups, targets, lh)
        };
        let apps = policies["apps"].as_array().cloned().unwrap_or_default();
        let domains = policies["domains"].as_array().cloned().unwrap_or_default();
        let mut missing_set = HashSet::new();
        for r in apps.iter().chain(domains.iter()) {
            if let Some(t) = r.get("target").and_then(Value::as_str) {
                if !targets.contains(t) {
                    missing_set.insert(t.to_string());
                }
            }
        }
        let mut missing: Vec<String> = missing_set.into_iter().collect();
        missing.sort();
        let mut avail = groups;
        avail.sort();
        let rules: Vec<Value> = domains
            .iter()
            .chain(apps.iter())
            .take(20)
            .map(|r| json!({"type": r["type"], "value": r["value"], "target": r["target"]}))
            .collect();
        Ok(json!({
            "empty": false,
            "apps": apps.len(),
            "domains": domains.len(),
            "updated_at": snap.get("updated_at").cloned().unwrap_or(Value::Null),
            "remote_hash": digest_json(snap),
            "local_hash": local_hash,
            "missing_groups": missing,
            "available_groups": avail,
            "rules": rules,
        }))
    }

    fn upload(
        &self,
        watcher: &Arc<Mutex<Watcher>>,
        force: bool,
        expected: &Value,
    ) -> Result<Value, SyncErr> {
        let (snapshot, etag) = self.fetch_remote()?;
        let remote_hash = snapshot.as_ref().map(digest_json);
        let policies = {
            let w = watcher.lock().unwrap();
            portable_policies(&w.policies)
        };
        let local_hash = digest_json(&policies);
        if force && (expected.get("remote_hash").is_some() || expected.get("local_hash").is_some()) {
            let exp_remote = expected.get("remote_hash").and_then(Value::as_str).map(str::to_string);
            let exp_local = expected.get("local_hash").and_then(Value::as_str);
            if exp_remote != remote_hash || exp_local != Some(local_hash.as_str()) {
                return Err(SyncErr::Conflict("本机或远程规则已变化，请重新查看摘要后上传。".into()));
            }
        }
        if let Some(ref snap) = snapshot {
            if canonical_json(&snap["policies"]) == canonical_json(&policies) {
                *self.known_remote.lock().unwrap() = remote_hash;
                *self.uploaded.lock().unwrap() = Some(local_hash);
                return Ok(json!({"message": "本机与远程规则一致。"}));
            }
            if remote_hash != *self.known_remote.lock().unwrap() && !force {
                return Err(SyncErr::Conflict(
                    "远程已有不同规则，请先查看远程摘要，再下载或确认覆盖上传。".into(),
                ));
            }
            let etag_ref = etag.as_deref().unwrap_or("");
            if etag_ref.is_empty() || etag_ref.starts_with("W/") {
                return Err(SyncErr::Error(
                    "服务器未提供强 ETag，无法安全覆盖已有配置，请换用新的配置档。".into(),
                ));
            }
        }
        let (dirs, url) = self.urls()?;
        for d in dirs {
            let (status, _, _) = self.request("MKCOL", &d, None, &[])?;
            if !(200..300).contains(&status) && status != 405 {
                return Err(SyncErr::Error(format!("创建远程目录失败（HTTP {status}）。")));
            }
        }
        let payload = json!({
            "format": "flow-policies",
            "version": 1,
            "updated_at": now_secs(),
            "policies": policies,
        });
        let encoded = serde_json::to_vec(&payload).map_err(|e| SyncErr::Error(e.to_string()))?;
        if encoded.len() > LIMIT {
            return Err(SyncErr::Error("规则快照过大，已停止上传。".into()));
        }
        let mut headers: Vec<(&str, &str)> = vec![("Content-Type", "application/json")];
        if let Some(ref tag) = etag {
            if snapshot.is_some() {
                headers.push(("If-Match", tag.as_str()));
            }
        } else {
            headers.push(("If-None-Match", "*"));
        }
        let (status, _, _) = self.request("PUT", &url, Some(encoded), &headers)?;
        if status == 412 {
            return Err(SyncErr::Conflict("远程规则刚被另一台设备修改，请重新查看远程摘要。".into()));
        }
        if !(200..300).contains(&status) {
            return Err(SyncErr::Error(format!("上传失败（HTTP {status}）。")));
        }
        *self.known_remote.lock().unwrap() = Some(digest_json(&payload));
        *self.uploaded.lock().unwrap() = Some(local_hash);
        Ok(json!({"message": "规则已上传到 WebDAV。"}))
    }

    fn download(&self, watcher: &Arc<Mutex<Watcher>>, value: &Value) -> Result<Value, SyncErr> {
        let (Some(snapshot), _) = self.fetch_remote()? else {
            return Err(SyncErr::Error("远程尚无规则，请先在另一台设备上传。".into()));
        };
        let remote_hash = digest_json(&snapshot);
        if value.get("remote_hash").and_then(Value::as_str) != Some(remote_hash.as_str()) {
            return Err(SyncErr::Conflict("远程规则已变化，请重新查看摘要后下载。".into()));
        }
        let mut w = watcher.lock().unwrap();
        let current_local = digest_json(&portable_policies(&w.policies));
        if value.get("local_hash").and_then(Value::as_str) != Some(current_local.as_str()) {
            return Err(SyncErr::Conflict("本机规则已变化，请重新查看摘要后下载。".into()));
        }
        let cfg = read_yaml(&w.clash.join("clash-verge.yaml")).map_err(SyncErr::Error)?;
        let groups = yaml_groups(&cfg);
        let proxies = proxy_names(&cfg);
        let group_set: HashSet<&str> = groups.iter().map(String::as_str).collect();
        let mut local_targets: HashSet<&str> = HashSet::new();
        local_targets.insert("DIRECT");
        for g in &groups {
            local_targets.insert(g.as_str());
        }
        for p in &proxies {
            local_targets.insert(p.as_str());
        }

        let mut mapping: HashMap<String, String> = HashMap::new();
        if let Some(map_obj) = value.get("group_mapping").and_then(Value::as_object) {
            for (k, v) in map_obj {
                let Some(t) = v.as_str() else {
                    return Err(SyncErr::Error("请选择本机已有的代理组进行映射。".into()));
                };
                if !group_set.contains(t) {
                    return Err(SyncErr::Error("请选择本机已有的代理组进行映射。".into()));
                }
                mapping.insert(k.clone(), t.to_string());
            }
        }

        let mut incoming = snapshot["policies"].clone();
        for section in ["apps", "domains"] {
            if let Some(arr) = incoming.get_mut(section).and_then(Value::as_array_mut) {
                for rule in arr {
                    if let Some(target) = rule.get("target").and_then(Value::as_str).map(str::to_string) {
                        if !local_targets.contains(target.as_str()) {
                            let Some(mapped) = mapping.get(&target) else {
                                return Err(SyncErr::Error(format!(
                                    "本机缺少代理组或节点 {target}，请先选择对应的本机代理组。"
                                )));
                            };
                            rule["target"] = json!(mapped);
                        }
                    }
                }
            }
        }
        incoming["rustdesk_bypass"] = json!(w.policies.rustdesk_bypass);
        let validated = validate_policies(&incoming, &groups, &proxies, None).map_err(SyncErr::Error)?;

        let old = w.policies.clone();
        let backup = w.data.join("policies-before-sync.json");
        let _ = atomic_write(&backup, &serde_json::to_string_pretty(&old).unwrap_or_default());
        w.policies = validated.clone();
        let routes = w.scan();
        if let Err(_) = w.apply(&routes, false).and_then(|_| w.save_policies()) {
            w.policies = old;
            let r2 = w.scan();
            let _ = w.apply(&r2, false);
            return Err(SyncErr::Error("应用下载规则失败，已恢复原规则；请检查 Clash 状态。".into()));
        }
        *self.known_remote.lock().unwrap() = Some(remote_hash);
        *self.uploaded.lock().unwrap() = Some(digest_json(&portable_policies(&validated)));
        Ok(json!({
            "message": "远程规则已下载并应用；原规则已备份。",
            "policies": policies_to_json(&validated),
        }))
    }

    pub fn run(&self, watcher: &Arc<Mutex<Watcher>>, action: &str, value: &Value) -> Result<Value, SyncErr> {
        let Ok(_op) = self.operation.try_lock() else {
            return Err(SyncErr::Conflict("另一个同步操作正在进行，请稍后重试。".into()));
        };
        let res = match action {
            "save" => return self.save(value),
            "test" => {
                let _ = self.urls()?;
                let url = self.config.lock().unwrap().url.clone();
                let (status, _, _) = self.request("PROPFIND", &url, None, &[("Depth", "0")])?;
                if !(200..300).contains(&status) {
                    Err(SyncErr::Error(format!("WebDAV 请求失败（HTTP {status}）。")))
                } else {
                    Ok(json!({"message": "WebDAV 连接与认证成功。"}))
                }
            }
            "preview" => {
                let (snapshot, _) = self.fetch_remote()?;
                let summary = self.summary(watcher, snapshot.as_ref())?;
                return Ok(json!({"remote": summary}));
            }
            "upload" => self.upload(watcher, value.get("force").and_then(Value::as_bool) == Some(true), value),
            "download" => self.download(watcher, value),
            _ => Err(SyncErr::Error("未知同步操作。".into())),
        };
        match res {
            Ok(mut data) => {
                let msg = data["message"].as_str().unwrap_or("").to_string();
                *self.status.lock().unwrap() = SyncStatus {
                    message: msg,
                    last_sync: Some(now_secs()),
                    last_action: Some(action.to_string()),
                };
                if let (Some(dst), Some(pub_map)) = (data.as_object_mut(), self.public_json().as_object()) {
                    for (k, v) in pub_map {
                        dst.insert(k.clone(), v.clone());
                    }
                }
                Ok(data)
            }
            Err(err) => {
                self.status.lock().unwrap().message = err.message().to_string();
                Err(err)
            }
        }
    }

    pub fn try_auto_upload(&self, watcher: &Arc<Mutex<Watcher>>) {
        let cfg = self.config.lock().unwrap().clone();
        if !cfg.auto_upload || cfg.url.is_empty() {
            return;
        }
        let local_hash = {
            let w = watcher.lock().unwrap();
            digest_json(&portable_policies(&w.policies))
        };
        if self.uploaded.lock().unwrap().as_deref() == Some(local_hash.as_str()) {
            return;
        }
        let _ = self.run(watcher, "upload", &json!({}));
    }
}
