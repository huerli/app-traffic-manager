//! Embedded loopback-only HTTP server for Flow Traffic Manager dashboard and APIs.

use crate::{
    background_service::BackgroundService,
    bypass::{atomic_write, clash_api, proxy_names, read_yaml, yaml_groups, yaml_str, Watcher},
    icons::application_icons,
    policies::{matches_connection, policies_to_json, validate_policies},
    runtime_paths::{platform_name, VERSION},
    webdav_sync::WebDavSync,
};
use rand::RngCore;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};
use tiny_http::{Header, Method, Request, Response, Server};
use toolbox_updater::{InstallOutcome, UpdaterConfig};

pub const INDEX_HTML: &str = include_str!("../../ui/index.html");

pub const UPDATER_CONFIG: UpdaterConfig = UpdaterConfig {
    slug: "app-traffic-manager",
    asset_prefix: "app-traffic-manager",
    release_api: "https://64.81.112.231:9443/app-traffic-manager/latest.json",
    release_root: "https://64.81.112.231:9443/app-traffic-manager/releases",
    repo_releases_url: "https://64.81.112.231:9443/app-traffic-manager/releases",
    windows_ext: "msi",
    linux_ext: "deb",
    macos_ext: "dmg",
};

fn ensure_token(data_dir: &Path) -> Result<String, String> {
    let token_path = data_dir.join("web-token");
    if token_path.exists() {
        let existing = fs::read_to_string(&token_path)
            .map_err(|e| format!("读取 web-token 失败：{e}"))?
            .trim()
            .to_string();
        if !existing.is_empty() {
            return Ok(existing);
        }
    }
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    atomic_write(&token_path, &token)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600));
    }
    Ok(token)
}

fn header_value<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn reply_bytes(
    req: Request,
    status: u16,
    body: Vec<u8>,
    content_type: &str,
    cookie_token: Option<&str>,
) {
    let mut resp = Response::from_data(body).with_status_code(status);
    let headers = [
        ("Content-Type", content_type),
        ("Cache-Control", "no-store"),
        ("X-Content-Type-Options", "nosniff"),
        ("X-Frame-Options", "DENY"),
        (
            "Content-Security-Policy",
            "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
        ),
    ];
    for (k, v) in headers {
        if let Ok(h) = Header::from_bytes(k.as_bytes(), v.as_bytes()) {
            resp.add_header(h);
        }
    }
    if let Some(tok) = cookie_token {
        let cookie_val = format!("rd_session={tok}; HttpOnly; SameSite=Strict; Path=/");
        if let Ok(h) = Header::from_bytes("Set-Cookie".as_bytes(), cookie_val.as_bytes()) {
            resp.add_header(h);
        }
    }
    let _ = req.respond(resp);
}

fn reply_json(req: Request, status: u16, value: &Value) {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    reply_bytes(req, status, bytes, "application/json; charset=utf-8", None);
}

fn encode_url_segment(s: &str) -> String {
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

fn aggregate_connections(connections: &[Value]) -> Vec<Value> {
    #[derive(Default)]
    struct Traffic<'a> {
        connections: u64,
        direct_connections: u64,
        proxy_connections: u64,
        upload: u64,
        download: u64,
        chains: Vec<&'a str>,
        seen_chains: HashSet<&'a str>,
        destinations: Vec<&'a str>,
    }

    let mut grouped = BTreeMap::<(&str, &str), Traffic>::new();
    for item in connections {
        let Some(meta) = item.get("metadata") else {
            continue;
        };
        let process = meta["process"].as_str().unwrap_or("");
        let path = meta["processPath"].as_str().unwrap_or("");
        let traffic = grouped.entry((process, path)).or_default();
        traffic.connections += 1;
        traffic.upload += item["upload"].as_u64().unwrap_or(0);
        traffic.download += item["download"].as_u64().unwrap_or(0);
        if let Some(chains) = item["chains"].as_array() {
            match chains.first().and_then(Value::as_str) {
                Some("DIRECT" | "COMPATIBLE") => traffic.direct_connections += 1,
                Some(_) => traffic.proxy_connections += 1,
                None => {}
            }
            for chain in chains.iter().filter_map(Value::as_str) {
                if traffic.seen_chains.insert(chain) {
                    traffic.chains.push(chain);
                }
            }
        }
        if traffic.destinations.len() < 4 {
            let destination = meta["host"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| meta["destinationIP"].as_str().filter(|s| !s.is_empty()));
            if let Some(host) = destination {
                if !traffic.destinations.contains(&host) {
                    traffic.destinations.push(host);
                }
            }
        }
    }

    let mut apps: Vec<_> = grouped.into_iter().collect();
    apps.sort_by_key(|(_, traffic)| std::cmp::Reverse(traffic.connections));
    apps.into_iter()
        .map(|((process, path), traffic)| {
            json!({
                "process": process,
                "path": path,
                "connections": traffic.connections,
                "direct_connections": traffic.direct_connections,
                "proxy_connections": traffic.proxy_connections,
                "upload": traffic.upload,
                "download": traffic.download,
                "chains": traffic.chains,
                "destinations": traffic.destinations,
            })
        })
        .collect()
}

pub fn build_snapshot(w: &Watcher) -> Result<Value, String> {
    let config = read_yaml(&w.clash.join("clash-verge.yaml"))?;
    let groups = yaml_groups(&config);
    let proxies = proxy_names(&config);
    let mut targets: HashSet<&str> = HashSet::new();
    targets.insert("DIRECT");
    for g in &groups {
        targets.insert(g.as_str());
    }
    for p in &proxies {
        targets.insert(p.as_str());
    }
    let mut stale_set = HashSet::new();
    for r in w.policies.apps.iter().chain(w.policies.domains.iter()) {
        if !targets.contains(r.target.as_str()) {
            stale_set.insert(r.target.clone());
        }
    }
    let mut stale: Vec<String> = stale_set.into_iter().collect();
    stale.sort();

    let mut error = w.last_error.clone();
    let mut mode = yaml_str(&config, "mode").unwrap_or("rule").to_string();
    let snapshot = clash_api(
        &config,
        &w.clash,
        "GET",
        "/connections",
        None,
        w.settings.controller.as_deref(),
    )
    .and_then(|response| {
        let live = clash_api(
            &config,
            &w.clash,
            "GET",
            "/configs",
            None,
            w.settings.controller.as_deref(),
        )?;
        if let Some(live_mode) = live.as_ref().and_then(|v| v["mode"].as_str()) {
            mode = live_mode.to_string();
        }
        let connections = response
            .as_ref()
            .and_then(|value| value["connections"].as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();
        Ok((connections.len(), aggregate_connections(connections)))
    });
    let connected = snapshot.is_ok();
    let (total_connections, apps) = match snapshot {
        Ok(snapshot) => snapshot,
        Err(err) => {
            error = Some(err);
            (0, Vec::new())
        }
    };

    let icons = application_icons(&apps, &w.policies);
    let peers: Vec<Value> = w
        .state
        .peers
        .iter()
        .map(|(ip, seen)| json!({"ip": ip, "last_seen": seen}))
        .collect();

    Ok(json!({
        "connected": connected,
        "mode": mode,
        "error": error,
        "groups": groups,
        "proxies": proxies,
        "stale_targets": stale,
        "icons": icons,
        "policies": policies_to_json(&w.policies),
        "apps": apps,
        "peers": peers,
        "servers": w.server_cache,
        "routes": w.state.managed_routes,
        "tun_update_pending": w.state.tun_update_pending,
        "tun_verge_restart_required": w.state.tun_verge_restart_required,
        "domain_routes": w.state.domain_routes.as_ref().unwrap_or(&Default::default()),
        "fake_ip_whitelist": config.get("dns").and_then(|v| v.as_mapping())
            .is_some_and(|dns| yaml_str(dns, "enhanced-mode") == Some("fake-ip")
                && yaml_str(dns, "fake-ip-filter-mode") == Some("whitelist")),
        "total_connections": total_connections,
        "platform": platform_name(),
        "version": VERSION,
        "process_mode": yaml_str(&config, "find-process-mode").unwrap_or("strict"),
    }))
}

pub struct DashboardHandle {
    pub stop: Arc<AtomicBool>,
    server: Arc<Server>,
}

impl DashboardHandle {
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.server.unblock();
    }
}

pub fn start_dashboard(
    watcher: Arc<Mutex<Watcher>>,
    data_dir: PathBuf,
    port: u16,
    on_install_outcome: Option<Arc<dyn Fn(InstallOutcome) + Send + Sync>>,
) -> Result<DashboardHandle, String> {
    if port < 1024 {
        return Err("web_port 必须在 1024 到 65535 之间。".into());
    }
    let token = ensure_token(&data_dir)?;
    let addr = format!("127.0.0.1:{port}");
    let server = Arc::new(
        Server::http(&addr).map_err(|e| format!("无法监听本机地址 {addr}：{e}"))?,
    );
    let stop = Arc::new(AtomicBool::new(false));
    let service = Arc::new(BackgroundService::new(&data_dir));
    let sync = Arc::new(WebDavSync::new(&data_dir));
    let update_progress: Arc<Mutex<Value>> = Arc::new(Mutex::new(json!({ "phase": "idle", "percent": 0 })));
    let update_cancel = Arc::new(AtomicBool::new(false));

    // WebDAV auto-upload background thread
    {
        let sync_clone = sync.clone();
        let watcher_clone = watcher.clone();
        let stop_clone = stop.clone();
        thread::spawn(move || {
            while !stop_clone.load(Ordering::SeqCst) {
                for _ in 0..20 {
                    if stop_clone.load(Ordering::SeqCst) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(500));
                }
                sync_clone.try_auto_upload(&watcher_clone);
            }
        });
    }

    let allowed_hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    let server_loop = server.clone();
    let stop_loop = stop.clone();
    let data_dir_loop = data_dir.clone();

    thread::spawn(move || {
        while !stop_loop.load(Ordering::SeqCst) {
            let Ok(req) = server_loop.recv() else {
                break;
            };
            if stop_loop.load(Ordering::SeqCst) {
                break;
            }
            let watcher = watcher.clone();
            let service = service.clone();
            let sync = sync.clone();
            let data_dir = data_dir_loop.clone();
            let token = token.clone();
            let allowed_hosts = allowed_hosts.clone();
            let update_progress = update_progress.clone();
            let update_cancel = update_cancel.clone();
            let on_outcome = on_install_outcome.clone();

            thread::spawn(move || {
                handle_request(
                    req,
                    &watcher,
                    &service,
                    &sync,
                    &data_dir,
                    &token,
                    &allowed_hosts,
                    &update_progress,
                    &update_cancel,
                    on_outcome.as_deref(),
                );
            });
        }
    });

    Ok(DashboardHandle {
        stop,
        server,
    })
}

#[allow(clippy::too_many_arguments)]
fn handle_request(
    mut req: Request,
    watcher: &Arc<Mutex<Watcher>>,
    service: &Arc<BackgroundService>,
    sync: &Arc<WebDavSync>,
    data_dir: &Path,
    token: &str,
    allowed_hosts: &[String; 2],
    update_progress: &Arc<Mutex<Value>>,
    update_cancel: &Arc<AtomicBool>,
    on_outcome: Option<&(dyn Fn(InstallOutcome) + Send + Sync)>,
) {
    let host = header_value(&req, "Host").unwrap_or("").to_string();
    if !allowed_hosts.iter().any(|h| h == &host) {
        reply_json(req, 403, &json!({"error": "仅允许本机访问"}));
        return;
    }
    if header_value(&req, "Sec-Fetch-Site") == Some("cross-site") {
        reply_json(req, 403, &json!({"error": "不接受跨站请求"}));
        return;
    }

    let raw_url = req.url().to_string();
    let path = raw_url.split('?').next().unwrap_or(&raw_url);
    let is_post = *req.method() == Method::Post;

    if path.starts_with("/api/") {
        let cookie_hdr = header_value(&req, "Cookie").unwrap_or("");
        let session = cookie_hdr
            .split(';')
            .filter_map(|p| p.trim().split_once('='))
            .find(|(k, _)| *k == "rd_session")
            .map(|(_, v)| v)
            .unwrap_or("");
        if !constant_time_eq(session, token) {
            reply_json(req, 401, &json!({"error": "请先打开管理页面"}));
            return;
        }
    }

    if is_post {
        let origin = header_value(&req, "Origin").unwrap_or("");
        let expected_origin = format!("http://{host}");
        let xrw = header_value(&req, "X-Requested-With").unwrap_or("");
        if origin != expected_origin || xrw != "RustDeskTrafficManager" {
            reply_json(req, 403, &json!({"error": "请求来源无效，请刷新本机页面"}));
            return;
        }
    }

    match (req.method(), path) {
        (&Method::Get, "/" | "/index.html") => {
            reply_bytes(
                req,
                200,
                INDEX_HTML.as_bytes().to_vec(),
                "text/html; charset=utf-8",
                Some(token),
            );
        }
        (&Method::Get, "/toolbox-updater-dialog.css") => {
            reply_bytes(
                req,
                200,
                toolbox_updater::UPDATER_DIALOG_CSS.as_bytes().to_vec(),
                "text/css; charset=utf-8",
                None,
            );
        }
        (&Method::Get, "/toolbox-updater-dialog.js") => {
            reply_bytes(
                req,
                200,
                toolbox_updater::UPDATER_DIALOG_JS.as_bytes().to_vec(),
                "application/javascript; charset=utf-8",
                None,
            );
        }
        (&Method::Get, "/health") => {
            reply_json(
                req,
                200,
                &json!({"application": "flow-traffic-manager", "version": VERSION}),
            );
        }
        (&Method::Get, "/api/service") => {
            reply_json(req, 200, &service.public_json());
        }
        (&Method::Get, "/api/network") => match crate::network::report(data_dir) {
            Ok(report) => reply_json(req, 200, &report),
            Err(error) => reply_json(req, 500, &json!({"error": error})),
        },
        (&Method::Get, "/api/preferences") => {
            let p = data_dir.join("desktop.json");
            let close_action = fs::read_to_string(&p)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v["close_action"].as_str().map(str::to_string))
                .filter(|v| v == "minimize" || v == "exit")
                .unwrap_or_else(|| "exit".into());
            reply_json(req, 200, &json!({"close_action": close_action}));
        }
        (&Method::Get, "/api/sync") => {
            reply_json(req, 200, &sync.public_json());
        }
        (&Method::Get, "/api/state") => {
            let snapshot = build_snapshot(&watcher.lock().unwrap());
            match snapshot {
                Ok(data) => reply_json(req, 200, &data),
                Err(_) => reply_json(req, 503, &json!({"error": "读取 Clash 状态失败，请检查后台日志"})),
            }
        }
        (&Method::Get, "/api/update/check") => {
            update_cancel.store(false, Ordering::Relaxed);
            match toolbox_updater::check_update(&UPDATER_CONFIG, VERSION, &|| {
                if update_cancel.load(Ordering::Relaxed) {
                    Err("已取消下载。".into())
                } else {
                    Ok(())
                }
            }) {
                Ok(data) => reply_json(req, 200, &data),
                Err(err) => reply_json(req, 502, &json!({"error": err})),
            }
        }
        (&Method::Get, "/api/update/progress") => {
            let prog = update_progress.lock().unwrap().clone();
            reply_json(req, 200, &prog);
        }
        (&Method::Get, "/favicon.ico") => {
            reply_bytes(req, 204, Vec::new(), "image/x-icon", None);
        }
        (&Method::Post, _) => {
            let ct = header_value(&req, "Content-Type")
                .unwrap_or("")
                .split(';')
                .next()
                .unwrap_or("")
                .trim();
            if ct != "application/json" {
                reply_json(req, 400, &json!({"error": "请求格式不正确或内容过大"}));
                return;
            }
            let mut body_str = String::new();
            if req.as_reader().read_to_string(&mut body_str).is_err()
                || body_str.is_empty()
                || body_str.len() > 65536
            {
                reply_json(req, 400, &json!({"error": "请求格式不正确或内容过大"}));
                return;
            }
            let Ok(data) = serde_json::from_str::<Value>(&body_str) else {
                reply_json(req, 400, &json!({"error": "请求格式必须为对象"}));
                return;
            };
            if !data.is_object() {
                reply_json(req, 400, &json!({"error": "请求格式必须为对象"}));
                return;
            }

            match path {
                "/api/network/preset" | "/api/network/apply" | "/api/network/prefer-exit" => {
                    let result = match path {
                        "/api/network/preset" => crate::network::save(data_dir, &data),
                        "/api/network/prefer-exit" => crate::network::prefer_exit(&data),
                        _ => crate::network::apply(data_dir, &data),
                    };
                    match result {
                        Ok(()) => reply_json(req, 200, &json!({"ok": true})),
                        Err(error) => reply_json(req, 400, &json!({"error": error})),
                    }
                }
                "/api/service" => {
                    let Some(enabled) = data.get("enabled").and_then(Value::as_bool) else {
                        reply_json(req, 400, &json!({"error": "后台常驻开关格式不正确。"}));
                        return;
                    };
                    match service.configure(enabled) {
                        Ok(v) => reply_json(req, 200, &v),
                        Err(e) => reply_json(req, 400, &json!({"error": e})),
                    }
                }
                "/api/preferences" => {
                    let action = data.get("close_action").and_then(Value::as_str).unwrap_or("");
                    if action != "minimize" && action != "exit" {
                        reply_json(req, 400, &json!({"error": "请选择有效的关闭行为"}));
                        return;
                    }
                    let text = serde_json::to_string_pretty(&json!({"close_action": action}))
                        .unwrap_or_default();
                    match atomic_write(&data_dir.join("desktop.json"), &text) {
                        Ok(()) => reply_json(req, 200, &json!({"close_action": action})),
                        Err(e) => reply_json(req, 503, &json!({"error": e})),
                    }
                }
                "/api/sync" => {
                    let action = data.get("action").and_then(Value::as_str).unwrap_or("");
                    match sync.run(watcher, action, &data) {
                        Ok(v) => reply_json(req, 200, &v),
                        Err(err) if err.is_conflict() => {
                            reply_json(req, 409, &json!({"error": err.message(), "conflict": true}))
                        }
                        Err(err) => reply_json(req, 400, &json!({"error": err.message()})),
                    }
                }
                "/api/update/cancel" => {
                    update_cancel.store(true, Ordering::Relaxed);
                    reply_json(req, 200, &json!({"ok": true}));
                }
                "/api/update/download" => {
                    let Some(ver) = data.get("version").and_then(Value::as_str) else {
                        reply_json(req, 400, &json!({"error": "下载更新必须指定版本号"}));
                        return;
                    };
                    let update_root = data_dir.join("updates");
                    let prog_ref = update_progress.clone();
                    update_cancel.store(false, Ordering::Relaxed);
                    if let Ok(mut g) = prog_ref.lock() {
                        *g = json!({ "phase": "metadata", "percent": 0 });
                    }
                    match toolbox_updater::download_update(
                        &UPDATER_CONFIG,
                        &update_root,
                        ver,
                        &|| {
                            if update_cancel.load(Ordering::Relaxed) {
                                Err("已取消下载。".into())
                            } else {
                                Ok(())
                            }
                        },
                        &|p| {
                            if let Ok(mut g) = prog_ref.lock() {
                                *g = p;
                            }
                        },
                    ) {
                        Ok(res) => reply_json(req, 200, &res),
                        Err(e) => reply_json(req, 502, &json!({"error": e})),
                    }
                }
                "/api/update/install" => {
                    let Some(ver) = data.get("version").and_then(Value::as_str) else {
                        reply_json(req, 400, &json!({"error": "安装更新必须指定版本号"}));
                        return;
                    };
                    let Some(installer_path) = data.get("installer_path").and_then(Value::as_str) else {
                        reply_json(req, 400, &json!({"error": "安装更新必须指定安装包路径"}));
                        return;
                    };
                    let update_root = data_dir.join("updates");
                    let verified = match toolbox_updater::verify_downloaded(
                        &UPDATER_CONFIG,
                        &update_root,
                        ver,
                        &PathBuf::from(installer_path),
                        &|| Ok(()),
                    ) {
                        Ok(v) => v,
                        Err(e) => {
                            reply_json(req, 400, &json!({"error": e}));
                            return;
                        }
                    };
                    let Some(verified_path) = verified["installer_path"].as_str() else {
                        reply_json(req, 400, &json!({"error": "更新安装包路径无效"}));
                        return;
                    };
                    crate::background_service::stop_other_background_services();
                    match toolbox_updater::launch_installer(
                        &UPDATER_CONFIG,
                        &PathBuf::from(verified_path),
                    ) {
                        Ok(outcome) => {
                            reply_json(req, 200, &json!({"ok": true}));
                            if let Some(cb) = on_outcome {
                                cb(outcome);
                            }
                        }
                        Err(e) => reply_json(req, 400, &json!({"error": e})),
                    }
                }
                "/api/policies" => {
                    let mut w = watcher.lock().unwrap();
                    let cfg = match read_yaml(&w.clash.join("clash-verge.yaml")) {
                        Ok(c) => c,
                        Err(e) => {
                            reply_json(req, 503, &json!({"error": e}));
                            return;
                        }
                    };
                    let groups = yaml_groups(&cfg);
                    let proxies = proxy_names(&cfg);
                    let mut incoming = data.clone();
                    if incoming.get("domains").is_none() {
                        incoming["domains"] = json!(w.policies.domains);
                    }
                    let validated = match validate_policies(&incoming, &groups, &proxies, Some(&w.policies)) {
                        Ok(p) => p,
                        Err(e) => {
                            reply_json(req, 400, &json!({"error": e}));
                            return;
                        }
                    };
                    let old = w.policies.clone();
                    w.policies = validated.clone();
                    let routes = w.scan();
                    if let Err(error) = w.apply(&routes, false).and_then(|_| w.save_policies()) {
                        crate::log_event(&w.data, &format!("Policy apply failed: {error}"));
                        w.policies = old;
                        let r2 = w.scan();
                        if let Err(error) = w.apply(&r2, false) {
                            crate::log_event(&w.data, &format!("Policy rollback failed: {error}"));
                        }
                        reply_json(
                            req,
                            503,
                            &json!({"error": "应用配置失败，已尝试恢复原配置。请检查 Clash 是否运行及后台日志。"}),
                        );
                        return;
                    }
                    w.last_error = None;

                    let mut closed = 0u64;
                    let mut close_warning: Option<String> = None;
                    if w.state.tun_verge_restart_required {
                        close_warning = Some(
                            "已清理 Clash Verge 冲突的 TUN 排除配置，请重启 Clash Verge 一次后生效。".into(),
                        );
                    } else if w.state.tun_update_pending {
                        close_warning = Some(
                            "变更已保存，等待 Clash Verge 下次加载配置后生效。".into(),
                        );
                    } else if let Some(disc) = data.get("disconnect").and_then(Value::as_object) {
                        let dtype = disc.get("type").and_then(Value::as_str).unwrap_or("");
                        let dval = disc.get("value").and_then(Value::as_str).unwrap_or("");
                        if (dtype == "PROCESS-NAME" || dtype == "PROCESS-PATH") && !dval.is_empty() {
                            match clash_api(
                                &cfg,
                                &w.clash,
                                "GET",
                                "/connections",
                                None,
                                w.settings.controller.as_deref(),
                            ) {
                                Ok(Some(res)) => {
                                    if let Some(arr) = res["connections"].as_array() {
                                        for conn in arr {
                                            if matches_connection(dtype, dval, &conn["metadata"]) {
                                                if let Some(id) = conn["id"].as_str() {
                                                    let ep = format!(
                                                        "/connections/{}",
                                                        encode_url_segment(id)
                                                    );
                                                    if clash_api(
                                                        &cfg,
                                                        &w.clash,
                                                        "DELETE",
                                                        &ep,
                                                        None,
                                                        w.settings.controller.as_deref(),
                                                    )
                                                    .is_ok()
                                                    {
                                                        closed += 1;
                                                    } else {
                                                        close_warning = Some(
                                                            "规则已保存，但部分已有连接未能断开。请手动重连应用。"
                                                                .into(),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                _ => {
                                    close_warning = Some(
                                        "规则已保存，但部分已有连接未能断开。请手动重连应用。".into(),
                                    );
                                }
                            }
                        }
                    }

                    reply_json(
                        req,
                        200,
                        &json!({
                            "ok": true,
                            "policies": policies_to_json(&validated),
                            "closed": closed,
                            "warning": close_warning,
                        }),
                    );
                }
                _ => reply_json(req, 404, &json!({"error": "接口不存在"})),
            }
        }
        _ => reply_json(req, 404, &json!({"error": "页面不存在"})),
    }
}
