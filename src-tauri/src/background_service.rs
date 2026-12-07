//! Per-user background rules service registration (no administrator privileges required).

use crate::{bypass::atomic_write, runtime_paths::platform_name};
use serde_json::{json, Value};
use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::Mutex,
};
#[cfg(unix)]
use std::process::Command;

#[cfg(target_os = "linux")]
const UNIT: &str = "rustdesk-clash-bypass.service";
#[cfg(target_os = "macos")]
const LABEL: &str = "local.flow.traffic-manager";

/// Stop any other running Flow background service instances before installing an update.
/// Never terminates the current process so an active `/api/update/install` handler can finish
/// responding before exiting cleanly.
pub fn stop_other_background_services() {
    let my_pid = std::process::id();

    #[cfg(target_os = "linux")]
    {
        let main_pid = Command::new("systemctl")
            .args(["--user", "show", "-p", "MainPID", "--value", UNIT])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        if main_pid != my_pid {
            let _ = Command::new("systemctl")
                .args(["--user", "stop", UNIT])
                .status();
        }

        let mut targets = Vec::new();
        if let Ok(entries) = fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                if pid == my_pid {
                    continue;
                }
                let Ok(raw) = fs::read(entry.path().join("cmdline")) else {
                    continue;
                };
                let args: Vec<&str> = raw
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .filter_map(|s| std::str::from_utf8(s).ok())
                    .collect();
                let Some(arg0) = args.first() else {
                    continue;
                };
                let exe_name = Path::new(arg0)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                let is_service = (exe_name == "flow-traffic-manager"
                    && args.iter().skip(1).any(|a| *a == "--service"))
                    || exe_name == "flow-backend";
                if is_service {
                    targets.push(pid);
                }
            }
        }
        if !targets.is_empty() {
            extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            for &pid in &targets {
                unsafe {
                    kill(pid as i32, 15);
                }
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if !targets.iter().any(|&pid| parent_alive(pid)) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            for &pid in &targets {
                if parent_alive(pid) {
                    unsafe {
                        kill(pid as i32, 9);
                    }
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let uid = unsafe {
            extern "C" {
                fn getuid() -> u32;
            }
            getuid()
        };
        let pids: Vec<u32> = Command::new("pgrep")
            .args(["-f", "flow-traffic-manager.*--service"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|text| {
                text.lines()
                    .filter_map(|line| line.trim().parse::<u32>().ok())
                    .collect()
            })
            .unwrap_or_default();
        let self_is_service = pids.contains(&my_pid);
        if !self_is_service {
            let target = format!("gui/{uid}/{LABEL}");
            let _ = Command::new("launchctl").args(["bootout", &target]).status();
        }
        let others: Vec<u32> = pids.into_iter().filter(|&pid| pid != my_pid).collect();
        if !others.is_empty() {
            extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            for &pid in &others {
                unsafe {
                    kill(pid as i32, 15);
                }
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if !others.iter().any(|&pid| parent_alive(pid)) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            for &pid in &others {
                if parent_alive(pid) {
                    unsafe {
                        kill(pid as i32, 9);
                    }
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Command;
        let script = format!(
            "Get-CimInstance Win32_Process -Filter \"Name='flow-traffic-manager.exe' OR Name='flow-backend.exe'\" | \
             Where-Object {{ $_.ProcessId -ne {my_pid} -and ($_.Name -eq 'flow-backend.exe' -or $_.CommandLine -like '*--service*') }} | \
             ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }}"
        );
        let _ = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &script,
            ])
            .creation_flags(0x08000000)
            .status();
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

/// Prevent the platform service manager from immediately respawning the current
/// headless `--service` process when it exits for an update installation.
pub fn stop_self_service_manager() {
    #[cfg(target_os = "macos")]
    {
        let uid = unsafe {
            extern "C" {
                fn getuid() -> u32;
            }
            getuid()
        };
        let target = format!("gui/{uid}/{LABEL}");
        let _ = Command::new("/bin/sh")
            .args([
                "-c",
                &format!("sleep 0.3; /bin/launchctl bootout '{target}' >/dev/null 2>&1 || true"),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

pub fn service_command(data: &Path) -> Result<Vec<String>, String> {
    let exe = env::current_exe().map_err(|e| format!("无法获取当前程序路径：{e}"))?;
    let resolved_data = fs::canonicalize(data).unwrap_or_else(|_| data.to_path_buf());
    Ok(vec![
        exe.to_string_lossy().into_owned(),
        "--service".into(),
        "--data-dir".into(),
        resolved_data.to_string_lossy().into_owned(),
    ])
}

pub fn parent_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
            fn WaitForSingleObject(handle: *mut std::ffi::c_void, ms: u32) -> u32;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        unsafe {
            let handle = OpenProcess(0x0010_0000, 0, pid);
            if handle.is_null() {
                return false;
            }
            let wait = WaitForSingleObject(handle, 0);
            CloseHandle(handle);
            wait == 258
        }
    }
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        unsafe {
            if kill(pid as i32, 0) == 0 {
                true
            } else {
                std::io::Error::last_os_error().raw_os_error() == Some(1) // EPERM
            }
        }
    }
}

pub struct BackgroundService {
    data: PathBuf,
    state_path: PathBuf,
    operation: Mutex<()>,
}

impl BackgroundService {
    pub fn new(data: &Path) -> Self {
        Self {
            data: data.to_path_buf(),
            state_path: data.join("background-service.json"),
            operation: Mutex::new(()),
        }
    }

    pub fn registration_path(&self) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            let xdg = env::var("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|_| crate::runtime_paths::home_dir().join(".config"));
            xdg.join("systemd/user").join(UNIT)
        }
        #[cfg(target_os = "macos")]
        {
            crate::runtime_paths::home_dir()
                .join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist"))
        }
        #[cfg(target_os = "windows")]
        {
            let mut startup = env::var("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| crate::runtime_paths::home_dir().join("AppData/Roaming"))
                .join("Microsoft/Windows/Start Menu/Programs/Startup");
            let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
            if let Ok(key) = hkcu.open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders") {
                if let Ok(raw) = key.get_value::<String, _>("Startup") {
                    let expanded = raw.replace(
                        "%USERPROFILE%",
                        &crate::runtime_paths::home_dir().to_string_lossy(),
                    );
                    if !expanded.is_empty() {
                        startup = PathBuf::from(expanded);
                    }
                }
            }
            startup.join("RustDeskClashBypass.vbs")
        }
    }

    pub fn enabled(&self) -> bool {
        if self.state_path.exists() {
            return fs::read_to_string(&self.state_path)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v["enabled"].as_bool())
                == Some(true);
        }
        let path = self.registration_path();
        #[cfg(target_os = "linux")]
        {
            path.parent()
                .map(|p| p.join("default.target.wants").join(UNIT).exists())
                .unwrap_or(false)
        }
        #[cfg(not(target_os = "linux"))]
        {
            path.exists()
        }
    }

    pub fn has_sessions(&self) -> bool {
        let folder = self.data.join("desktop-sessions");
        let Ok(entries) = fs::read_dir(&folder) else {
            return false;
        };
        let mut alive = false;
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("session") {
                continue;
            }
            let pid_opt = p
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<u32>().ok());
            if let Some(pid) = pid_opt {
                if parent_alive(pid) {
                    alive = true;
                    continue;
                }
            }
            let _ = fs::remove_file(&p);
        }
        alive
    }

    pub fn public_json(&self) -> Value {
        let enabled = self.enabled();
        let system = platform_name();
        let mechanism = match system {
            "Linux" => "systemd 用户服务",
            "macOS" => "LaunchAgent",
            _ => "用户登录启动项",
        };
        let message = if enabled {
            "后台常驻已启用，关闭 App 后继续维护规则，并在登录后自动启动。"
        } else {
            "随 App 运行；关闭 App 后停止规则维护。已应用的 Clash 规则仍保留。"
        };
        json!({
            "enabled": enabled,
            "platform": system,
            "mechanism": mechanism,
            "message": message,
        })
    }

    pub fn configure(&self, enabled: bool) -> Result<Value, String> {
        let Ok(_op) = self.operation.try_lock() else {
            return Err("后台服务设置正在更新，请稍后重试。".into());
        };
        let path = self.registration_path();
        let previous = fs::read(&path).ok();
        let command = service_command(&self.data)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建启动项目录失败：{e}"))?;
        }

        let res: Result<(), String> = (|| {
            #[cfg(target_os = "linux")]
            {
                if enabled {
                    let quoted: Vec<String> = command
                        .iter()
                        .map(|v| {
                            format!(
                                "\"{}\"",
                                v.replace('\\', "\\\\")
                                    .replace('"', "\\\"")
                                    .replace('%', "%%")
                                    .replace('$', "$$")
                            )
                        })
                        .collect();
                    let content = format!(
                        "[Unit]\nDescription=Flow background rules service\nAfter=default.target\n\n\
                         [Service]\nType=simple\nExecStart={}\nRestart=on-failure\nRestartSec=5\nUMask=0077\n\n\
                         [Install]\nWantedBy=default.target\n",
                        quoted.join(" ")
                    );
                    atomic_write(&path, &content)?;
                    let _ = Command::new("systemctl").args(["--user", "daemon-reload"]).status();
                    let st = Command::new("systemctl")
                        .args(["--user", "enable", UNIT])
                        .status()
                        .map_err(|_| "无法访问当前用户的服务管理器。".to_string())?;
                    if !st.success() {
                        return Err("后台服务注册失败，请检查 systemd 用户服务权限。".into());
                    }
                } else {
                    let _ = Command::new("systemctl").args(["--user", "disable", UNIT]).status();
                    let _ = fs::remove_file(&path);
                }
            }
            #[cfg(target_os = "macos")]
            {
                let uid = unsafe {
                    extern "C" { fn getuid() -> u32; }
                    getuid()
                };
                let target = format!("gui/{uid}/{LABEL}");
                if enabled {
                    let args_xml: String = command
                        .iter()
                        .map(|a| format!("    <string>{}</string>\n", a.replace('&', "&amp;").replace('<', "&lt;")))
                        .collect();
                    let plist = format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
                         <plist version=\"1.0\"><dict>\n\
                           <key>Label</key><string>{LABEL}</string>\n\
                           <key>ProgramArguments</key><array>\n{args_xml}  </array>\n\
                           <key>RunAtLoad</key><true/>\n\
                           <key>KeepAlive</key><true/>\n\
                           <key>ThrottleInterval</key><integer>5</integer>\n\
                         </dict></plist>\n"
                    );
                    atomic_write(&path, &plist)?;
                    let st = Command::new("launchctl")
                        .args(["enable", &target])
                        .status()
                        .map_err(|_| "无法访问 launchctl。".to_string())?;
                    if !st.success() {
                        return Err("后台服务注册失败。".into());
                    }
                } else {
                    let _ = Command::new("launchctl").args(["disable", &target]).status();
                    let _ = fs::remove_file(&path);
                }
            }
            #[cfg(target_os = "windows")]
            {
                if enabled {
                    let cmdline: String = command
                        .iter()
                        .map(|a| {
                            if a.contains(' ') || a.contains('"') {
                                format!("\"{}\"", a.replace('"', "\"\""))
                            } else {
                                a.clone()
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    let escaped = cmdline.replace('"', "\"\"");
                    let vbs = format!("CreateObject(\"WScript.Shell\").Run \"{escaped}\", 0, False\r\n");
                    let utf16: Vec<u8> = std::iter::once(0xFEFFu16)
                        .chain(vbs.encode_utf16())
                        .flat_map(u16::to_le_bytes)
                        .collect();
                    fs::write(&path, utf16).map_err(|e| format!("写入启动项失败：{e}"))?;
                } else {
                    let _ = fs::remove_file(&path);
                }
            }
            atomic_write(&self.state_path, &json!({"enabled": enabled}).to_string())?;
            Ok(())
        })();

        if let Err(err) = res {
            match previous {
                Some(bytes) => {
                    let _ = fs::write(&path, bytes);
                }
                None => {
                    let _ = fs::remove_file(&path);
                }
            }
            return Err(err);
        }
        Ok(self.public_json())
    }
}
