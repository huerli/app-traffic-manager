#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod background_service;
mod bypass;
mod domain_routes;
mod icons;
mod network;
mod policies;
mod runtime_paths;
mod server;
mod webdav_sync;

use background_service::{parent_alive, BackgroundService};
use bypass::{default_data, doctor_report, initialize_data_dir, load_web_port, Watcher};
use server::{start_dashboard, DashboardHandle};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Manager,
};
use toolbox_updater::InstallOutcome;

struct DashboardUrl(Mutex<Option<tauri::Url>>);
struct EmbeddedState {
    handle: Mutex<Option<DashboardHandle>>,
    watcher_stop: Arc<AtomicBool>,
    watcher_lock: Mutex<Option<File>>,
}

fn log_event(data: &Path, msg: &str) {
    let _ = fs::create_dir_all(data);
    if let Ok(mut log) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(data.join("tauri.log"))
    {
        let time = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, false);
        let _ = writeln!(log, "{time} {msg}");
    }
}

fn tray_on_close(data: &Path) -> bool {
    fs::read_to_string(data.join("desktop.json"))
        .ok()
        .and_then(|contents| serde_json::from_str::<serde_json::Value>(&contents).ok())
        .and_then(|value| value["close_action"].as_str().map(str::to_owned))
        .as_deref()
        == Some("minimize")
}

fn backend_ready(url: &str) -> bool {
    let Ok(client) = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
    else {
        return false;
    };
    let health = format!("{url}health");
    client
        .get(health)
        .send()
        .ok()
        .filter(|r| r.status().is_success())
        .and_then(|r| r.json::<serde_json::Value>().ok())
        .and_then(|v| v["application"].as_str().map(|s| s == "flow-traffic-manager"))
        == Some(true)
}

fn start_in_process_backend(
    data: &Path,
    on_install: Option<Arc<dyn Fn(InstallOutcome) + Send + Sync>>,
) -> Result<(String, Option<DashboardHandle>, Arc<AtomicBool>, Option<File>), String> {
    initialize_data_dir(data, None)?;
    let port = load_web_port(data)?;
    let url = format!("http://127.0.0.1:{port}/");
    let stop = Arc::new(AtomicBool::new(false));
    if backend_ready(&url) {
        return Ok((url, None, stop, None));
    }

    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data.join("watcher.lock"))
        .map_err(|e| format!("无法打开 watcher.lock：{e}"))?;
    if let Err(std::fs::TryLockError::WouldBlock) = lock_file.try_lock() {
        for _ in 0..15 {
            if backend_ready(&url) {
                return Ok((url, None, stop, None));
            }
            thread::sleep(Duration::from_millis(300));
        }
        return Err("后台服务已运行但尚未就绪。请更新安装并重启 Flow 后重试。".into());
    }

    let watcher = Arc::new(Mutex::new(Watcher::open(data)?));
    let handle = start_dashboard(watcher.clone(), data.to_path_buf(), port, on_install)?;

    let stop_watch = stop.clone();
    let data_log = data.to_path_buf();
    thread::spawn(move || {
        while !stop_watch.load(Ordering::SeqCst) {
            let interval = {
                let mut w = watcher.lock().unwrap();
                let routes = w.scan();
                match w.apply(&routes, false) {
                    Ok(()) => w.last_error = None,
                    Err(e) => {
                        log_event(&data_log, &format!("Watcher apply failed: {e}"));
                        w.last_error = Some(e);
                    }
                }
                w.settings.interval_seconds.max(3)
            };
            for _ in 0..(interval * 2) {
                if stop_watch.load(Ordering::SeqCst) {
                    return;
                }
                thread::sleep(Duration::from_millis(500));
            }
        }
    });

    Ok((url, Some(handle), stop, Some(lock_file)))
}

fn configure_service(url: &tauri::Url, enabled: bool) -> Result<(), String> {
    use reqwest::header::{COOKIE, ORIGIN, SET_COOKIE};
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(40))
        .build()
        .map_err(|e| e.to_string())?;
    let page = client
        .get(url.clone())
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?;
    let cookie = page
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .find(|value| value.starts_with("rd_session="))
        .ok_or("无法连接 Flow 后台服务")?;
    let endpoint = url.join("/api/service").map_err(|e| e.to_string())?;
    let response = client
        .post(endpoint)
        .header(COOKIE, cookie)
        .header(ORIGIN, url.origin().ascii_serialization())
        .header("X-Requested-With", "RustDeskTrafficManager")
        .json(&serde_json::json!({ "enabled": enabled }))
        .send()
        .map_err(|e| e.to_string())?;
    let status = response.status();
    let data: serde_json::Value = response.json().map_err(|e| e.to_string())?;
    if status.is_success() && data["enabled"].as_bool() == Some(enabled) {
        Ok(())
    } else {
        Err(data["error"]
            .as_str()
            .unwrap_or("更新后台服务失败")
            .to_owned())
    }
}

fn tray_set_service(app: &tauri::AppHandle, enabled: bool) {
    let handle = app.clone();
    thread::spawn(move || {
        let url = handle.state::<DashboardUrl>().0.lock().unwrap().clone();
        let result = url
            .ok_or("后台服务尚未就绪，请稍后重试".to_owned())
            .and_then(|url| configure_service(&url, enabled));
        if let Some(window) = handle.get_webview_window("main") {
            let (message, failed) = match result {
                Ok(()) => (
                    if enabled {
                        "已开启后台规则服务"
                    } else {
                        "已关闭后台规则服务"
                    }
                    .to_owned(),
                    false,
                ),
                Err(error) => (error, true),
            };
            if failed {
                show_main_window(&handle);
            }
            let message = serde_json::to_string(&message).unwrap();
            let _ = window.eval(format!(
                "if (typeof loadService === 'function') {{ loadService(); toast({message}, {failed}); }} else {{ window.alert({message}); }}"
            ));
        }
    });
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn run_headless_service(data: &Path, parent_pid: u32) -> Result<(), String> {
    let manager = BackgroundService::new(data);
    if parent_pid == 0 && !manager.enabled() && !manager.has_sessions() {
        return Ok(());
    }
    let install_exit = Arc::new(AtomicBool::new(false));
    let data_for_install = data.to_path_buf();
    let install_exit_cb = install_exit.clone();
    let on_install: Arc<dyn Fn(InstallOutcome) + Send + Sync> = Arc::new(move |outcome| {
        let signal_name = match outcome {
            InstallOutcome::RestartApp => "update-restart",
            InstallOutcome::ExitApp => "update-exit",
        };
        let _ = fs::File::create(data_for_install.join(signal_name));
        thread::sleep(Duration::from_millis(250));
        install_exit_cb.store(true, Ordering::SeqCst);
    });
    let (_url, handle_opt, stop, _lock) = start_in_process_backend(data, Some(on_install))?;
    let Some(handle) = handle_opt else {
        return Ok(());
    };
    let mut idle_ticks: u8 = 0;
    loop {
        thread::sleep(Duration::from_millis(200));
        if install_exit.load(Ordering::SeqCst) {
            stop.store(true, Ordering::SeqCst);
            handle.shutdown();
            background_service::stop_self_service_manager();
            return Ok(());
        }
        idle_ticks = idle_ticks.wrapping_add(1);
        if idle_ticks >= 5 {
            idle_ticks = 0;
            if !manager.enabled() && !parent_alive(parent_pid) && !manager.has_sessions() {
                stop.store(true, Ordering::SeqCst);
                handle.shutdown();
                return Ok(());
            }
        }
    }
}

fn parse_cli_args() -> (Option<String>, PathBuf, Option<PathBuf>, u32) {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut mode: Option<String> = None;
    let mut data_dir = default_data();
    let mut clash_dir: Option<PathBuf> = None;
    let mut parent_pid: u32 = 0;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--service" => mode = Some("service".into()),
            "--once" => mode = Some("once".into()),
            "--uninstall" => mode = Some("uninstall".into()),
            "--doctor" => mode = Some("doctor".into()),
            "--network-check" => mode = Some("network-check".into()),
            "--init" => mode = Some("init".into()),
            "--data-dir" if i + 1 < args.len() => {
                i += 1;
                data_dir = PathBuf::from(&args[i]);
            }
            "--clash-dir" if i + 1 < args.len() => {
                i += 1;
                clash_dir = Some(PathBuf::from(&args[i]));
            }
            "--parent-pid" if i + 1 < args.len() => {
                i += 1;
                parent_pid = args[i].parse().unwrap_or(0);
            }
            _ => {}
        }
        i += 1;
    }
    (mode, data_dir, clash_dir, parent_pid)
}

fn main() {
    let (mode, data, clash_dir, parent_pid) = parse_cli_args();

    if let Some(m) = mode {
        let res = match m.as_str() {
            "service" => run_headless_service(&data, parent_pid),
            "init" => initialize_data_dir(&data, clash_dir.as_deref()),
            "once" => initialize_data_dir(&data, clash_dir.as_deref())
                .and_then(|_| Watcher::open(&data))
                .and_then(|mut w| {
                    let routes = w.scan();
                    w.apply_once(&routes)
                }),
            "uninstall" => Watcher::open(&data).and_then(|mut w| w.apply(&[], true)),
            "doctor" => doctor_report(&data).map(|rep| {
                println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default());
                if rep["api_connected"].as_bool() != Some(true) {
                    std::process::exit(1);
                }
            }),
            "network-check" => network::report(&data).and_then(|report| {
                serde_json::to_string_pretty(&report)
                    .map(|report| println!("{report}"))
                    .map_err(|error| error.to_string())
            }),
            _ => Ok(()),
        };
        if let Err(err) = res {
            log_event(&data, &err);
            eprintln!("{err}");
            std::process::exit(1);
        }
        return;
    }

    if let Err(error) = run_desktop(&data) {
        log_event(&data, &error.to_string());
    }
}

fn run_desktop(data: &Path) -> Result<(), Box<dyn std::error::Error>> {
    toolbox_updater::configure_webkit_for_nvidia();
    fs::create_dir_all(data)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data.join("window.lock"))?;
    let activate = data.join("show-window");
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            fs::File::create(activate)?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    }

    let sessions = data.join("desktop-sessions");
    let _ = fs::create_dir_all(&sessions);
    let session_file = sessions.join(format!("{}.session", std::process::id()));
    let _ = fs::File::create(&session_file);

    let data_for_close = data.to_path_buf();
    let data_for_setup = data.to_path_buf();
    let data_for_exit = data.to_path_buf();
    let update_exit_signal = data.join("update-exit");
    let update_restart_signal = data.join("update-restart");
    let _ = fs::remove_file(&update_exit_signal);
    let _ = fs::remove_file(&update_restart_signal);
    let skip_service_on_exit = Arc::new(AtomicBool::new(false));
    let skip_service_for_signals = skip_service_on_exit.clone();
    let skip_service_for_install = skip_service_on_exit.clone();

    toolbox_updater::ensure_linux_desktop_icon(
        "flow-traffic-manager",
        "Flow · 应用流量管理",
        include_bytes!("../icons/flow.png"),
    );

    let app = tauri::Builder::default()
        .manage(DashboardUrl(Mutex::new(None)))
        .manage(EmbeddedState {
            handle: Mutex::new(None),
            watcher_stop: Arc::new(AtomicBool::new(false)),
            watcher_lock: Mutex::new(None),
        })
        .on_window_event(move |window, event| {
            if window.label() == "main" && tray_on_close(&data_for_close) {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    if window.hide().is_ok() {
                        api.prevent_close();
                    }
                }
            }
        })
        .setup(move |app| {
            let show = MenuItem::with_id(app, "show", "显示 Flow", true, None::<&str>)?;
            let enable = MenuItem::with_id(app, "enable-service", "开启后台规则服务", true, None::<&str>)?;
            let disable = MenuItem::with_id(app, "disable-service", "关闭后台规则服务", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出 Flow", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &enable, &disable, &quit])?;
            let mut tray = TrayIconBuilder::with_id("flow-tray")
                .tooltip("Flow · 应用流量管理")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => show_main_window(app),
                    "enable-service" => tray_set_service(app, true),
                    "disable-service" => tray_set_service(app, false),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.set_icon(icon.clone());
                }
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;

            let window_handle = app.handle().clone();
            thread::spawn(move || loop {
                if fs::remove_file(&activate).is_ok() {
                    show_main_window(&window_handle);
                }
                if fs::remove_file(&update_exit_signal).is_ok() {
                    skip_service_for_signals.store(true, Ordering::SeqCst);
                    window_handle.exit(0);
                    break;
                }
                if fs::remove_file(&update_restart_signal).is_ok() {
                    skip_service_for_signals.store(true, Ordering::SeqCst);
                    window_handle.request_restart();
                    break;
                }
                thread::sleep(Duration::from_millis(250));
            });

            let handle = app.handle().clone();
            thread::spawn(move || {
                let app_for_install = handle.clone();
                let on_install: Arc<dyn Fn(InstallOutcome) + Send + Sync> =
                    Arc::new(move |outcome| {
                        skip_service_for_install.store(true, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(200));
                        match outcome {
                            InstallOutcome::RestartApp => app_for_install.request_restart(),
                            InstallOutcome::ExitApp => app_for_install.exit(0),
                        }
                    });
                match start_in_process_backend(&data_for_setup, Some(on_install)) {
                    Ok((url_str, dash_handle, stop, wlock)) => {
                        if let Ok(parsed) = url_str.parse::<tauri::Url>() {
                            if let Some(win) = handle.get_webview_window("main") {
                                let _ = win.navigate(parsed.clone());
                            }
                            *handle.state::<DashboardUrl>().0.lock().unwrap() = Some(parsed);
                        }
                        let st = handle.state::<EmbeddedState>();
                        *st.handle.lock().unwrap() = dash_handle;
                        *st.watcher_lock.lock().unwrap() = wlock;
                        let _ = stop;
                    }
                    Err(error) => {
                        log_event(&data_for_setup, &error);
                        if let Some(window) = handle.get_webview_window("main") {
                            let message =
                                serde_json::to_string(&format!("Flow 启动失败\n\n{error}")).unwrap();
                            let _ = window.eval(format!("document.body.textContent={message}"));
                        }
                    }
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())?;

    app.run(move |handle, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            let _ = fs::remove_file(&session_file);
            let st = handle.state::<EmbeddedState>();
            st.watcher_stop.store(true, Ordering::SeqCst);
            if let Some(dash) = st.handle.lock().unwrap().take() {
                dash.shutdown();
            }
            let _ = st.watcher_lock.lock().unwrap().take();
            if !skip_service_on_exit.load(Ordering::SeqCst) {
                let manager = BackgroundService::new(&data_for_exit);
                if manager.enabled() {
                    if let Ok(cmd) = background_service::service_command(&data_for_exit) {
                        if let Some((exe, args)) = cmd.split_first() {
                            let mut c = std::process::Command::new(exe);
                            c.args(args)
                                .stdin(std::process::Stdio::null())
                                .stdout(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null());
                            #[cfg(windows)]
                            {
                                use std::os::windows::process::CommandExt;
                                c.creation_flags(0x08000000 | 0x00000008);
                            }
                            let _ = c.spawn();
                        }
                    }
                }
            }
        }
    });
    Ok(())
}
