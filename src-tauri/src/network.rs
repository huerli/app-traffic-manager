use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, net::Ipv4Addr, path::Path, sync::Mutex};

struct Preset {
    name: &'static str,
    gateway: &'static str,
    destinations: &'static [&'static str],
    linux_interface: Option<&'static str>,
}

const METRIC: u32 = 3;
static ROUTE_WRITE: Mutex<()> = Mutex::new(());
const PRESETS: &[Preset] = &[
    Preset {
        name: "成都局",
        gateway: "192.168.11.1",
        destinations: &[
            "10.192.15.0/24",
            "10.192.81.0/24",
            "10.197.224.0/24",
            "10.195.5.0/24",
        ],
        linux_interface: None,
    },
    Preset {
        name: "太原局",
        gateway: "192.168.12.1",
        destinations: &["10.72.11.0/24"],
        linux_interface: None,
    },
    Preset {
        name: "太原轨道车",
        gateway: "192.168.16.1",
        destinations: &["10.72.146.0/24"],
        linux_interface: None,
    },
    Preset {
        name: "南宁局",
        gateway: "192.168.13.1",
        destinations: &["10.70.0.0/24"],
        linux_interface: Some("enp4s0"),
    },
    Preset {
        name: "兰州",
        gateway: "192.168.15.1",
        destinations: &["192.168.10.0/24"],
        linux_interface: None,
    },
];

#[derive(Deserialize, PartialEq, Serialize)]
struct RouteConfig {
    gateway: Ipv4Addr,
    metric: u32,
    destinations: Vec<String>,
    #[serde(default)]
    linux_interface: Option<String>,
}

fn settings(data: &Path) -> Result<BTreeMap<usize, RouteConfig>, String> {
    match fs::read_to_string(data.join("route-presets.json")) {
        Ok(raw) => serde_json::from_str(&raw).map_err(|error| format!("路由预设读取失败：{error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(format!("路由预设读取失败：{error}")),
    }
}

fn preset_id(body: &Value) -> Result<usize, String> {
    body["id"]
        .as_u64()
        .and_then(|id| usize::try_from(id).ok())
        .filter(|&id| id < PRESETS.len())
        .ok_or_else(|| "未找到路局预设。".into())
}

fn route_parts(destination: &str) -> Option<(Ipv4Addr, Ipv4Addr)> {
    let (ip, prefix) = destination.split_once('/')?;
    let ip: Ipv4Addr = ip.parse().ok()?;
    let prefix: u32 = prefix.parse().ok()?;
    if !(1..=32).contains(&prefix) || ip.is_unspecified() || ip.is_multicast() {
        return None;
    }
    let mask = u32::MAX << (32 - prefix);
    (u32::from(ip) & mask == u32::from(ip)).then(|| (ip, Ipv4Addr::from(mask)))
}

fn validate(config: &RouteConfig) -> Result<(), String> {
    if config.gateway.is_unspecified()
        || config.gateway.is_broadcast()
        || config.gateway.is_multicast()
        || config.gateway.is_loopback()
    {
        return Err("请输入有效的 IPv4 网关。".into());
    }
    if config.metric > u16::MAX.into()
        || config.destinations.is_empty()
        || config.destinations.len() > 32
    {
        return Err("跃点须为 0–65535，每个预设须设置 1–32 个网段。".into());
    }
    let mut seen = std::collections::HashSet::new();
    for destination in &config.destinations {
        if route_parts(destination).is_none() || !seen.insert(destination) {
            return Err(format!(
                "网段无效或重复：{destination}。请填写规范 IPv4 CIDR。"
            ));
        }
        let (ip, prefix) = destination.split_once('/').unwrap();
        if format!(
            "{}/{}",
            ip.parse::<Ipv4Addr>().unwrap(),
            prefix.parse::<u32>().unwrap()
        ) != *destination
        {
            return Err(format!("请使用规范的 IPv4 CIDR：{destination}"));
        }
    }
    if config.linux_interface.as_ref().is_some_and(|name| {
        name.is_empty()
            || name.len() > 15
            || !name.as_bytes()[0].is_ascii_alphanumeric()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    }) {
        return Err("Linux 网卡名称无效。".into());
    }
    Ok(())
}

fn config_for(id: usize, saved: &BTreeMap<usize, RouteConfig>) -> RouteConfig {
    let preset = &PRESETS[id];
    let default = || RouteConfig {
        gateway: preset.gateway.parse().expect("valid preset gateway"),
        metric: METRIC,
        destinations: preset
            .destinations
            .iter()
            .map(|&item| item.to_owned())
            .collect(),
        linux_interface: preset.linux_interface.map(str::to_owned),
    };
    saved
        .get(&id)
        .filter(|config| validate(config).is_ok())
        .map(|config| RouteConfig {
            gateway: config.gateway,
            metric: config.metric,
            destinations: config.destinations.clone(),
            linux_interface: config.linux_interface.clone(),
        })
        .unwrap_or_else(default)
}

pub fn save(data: &Path, body: &Value) -> Result<(), String> {
    let _guard = ROUTE_WRITE
        .try_lock()
        .map_err(|_| "正在处理路由设置，请稍后再试。")?;
    let id = preset_id(body)?;
    let config: RouteConfig = serde_json::from_value(body["config"].clone())
        .map_err(|error| format!("路由配置无效：{error}"))?;
    validate(&config)?;
    let mut saved = settings(data)?;
    saved.insert(id, config);
    let raw = serde_json::to_string_pretty(&saved).map_err(|error| error.to_string())?;
    crate::bypass::atomic_write(&data.join("route-presets.json"), &raw)
}

pub fn apply(data: &Path, body: &Value) -> Result<(), String> {
    let _guard = ROUTE_WRITE
        .try_lock()
        .map_err(|_| "正在处理路由设置，请稍后再试。")?;
    let id = preset_id(body)?;
    let config = config_for(id, &settings(data)?);
    let expected: RouteConfig =
        serde_json::from_value(body["config"].clone()).map_err(|_| "请重新检查路由后再设置。")?;
    if config != expected {
        return Err("路由预设已更改，请重新检查后再设置。".into());
    }
    validate(&config)?;
    apply_windows(&config, body["vpdn_only"].as_bool().unwrap_or(false))
}

pub fn prefer_exit(_body: &Value) -> Result<(), String> {
    #[cfg(not(windows))]
    return Err("设置默认出口当前仅支持 Windows。".into());

    #[cfg(windows)]
    {
        let _guard = ROUTE_WRITE
            .try_lock()
            .map_err(|_| "正在处理路由设置，请稍后再试。")?;
        let family = _body["family"]
            .as_str()
            .filter(|family| matches!(*family, "IPv4" | "IPv6"))
            .ok_or("地址族无效。")?;
        let index = _body["interface_index"]
            .as_u64()
            .and_then(|index| u32::try_from(index).ok())
            .filter(|index| *index != 0)
            .ok_or("网卡编号无效。")?;
        let name = _body["interface_name"]
            .as_str()
            .filter(|name| !name.trim().is_empty() && name.len() <= 1024)
            .ok_or("网卡名称无效。")?;
        let request = json!({"family": family, "interface_index": index, "interface_name": name});
        match run_windows_route_script(&request, include_str!("prefer-exit.ps1"))? {
            Some(0) => Ok(()),
            Some(2) => Err("该网卡已断开或默认路由已变更，请重新检查网络出口。".into()),
            Some(4) => Err("未能设为首选，已恢复本次更改的网卡跃点。".into()),
            Some(5) => Err("未能设为首选，部分跃点未能恢复，请重新检查网络出口。".into()),
            Some(1223) => Err("已取消管理员授权。".into()),
            _ => Err("无法完成默认出口设置。".into()),
        }
    }
}

#[cfg(not(windows))]
fn apply_windows(_config: &RouteConfig, _vpdn_only: bool) -> Result<(), String> {
    Err("一键设置当前仅支持 Windows。".into())
}

#[cfg(windows)]
fn apply_windows(config: &RouteConfig, vpdn_only: bool) -> Result<(), String> {
    let request = json!({"config": config, "vpdn_only": vpdn_only});
    let script = concat!(
        "$config = $request.config\n$vpdnOnly = $request.vpdn_only\n",
        include_str!("apply-routes.ps1"),
    );
    match run_windows_route_script(&request, script)? {
        Some(0) => Ok(()),
        Some(2) => Err("网关不在已连接网卡的直连网段内。".into()),
        Some(3) => Err("已有目标网段的冲突路由，或只存在于一个路由表中。请先核对系统路由。".into()),
        Some(4) => Err("写入网络设置失败，已回滚本次改动。".into()),
        Some(5) => Err("写入网络设置失败，部分改动未能回滚。请重新检查网络出口。".into()),
        Some(6) => Err("无法设为 VPDN 专网出口。请确认网关使用 RNDIS 网卡、另一张网卡有 IPv4 默认路由，且 VPDN 网卡没有手动设置的默认路由。".into()),
        Some(1223) => Err("已取消管理员授权。".into()),
        _ => Err("无法完成管理员路由设置。".into()),
    }
}

#[cfg(windows)]
fn run_windows_route_script(input: &Value, script: &str) -> Result<Option<i32>, String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::{os::windows::process::CommandExt, process::Command};

    let input = STANDARD.encode(serde_json::to_vec(input).map_err(|error| error.to_string())?);
    let script = format!(
        "$request = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{input}')) | ConvertFrom-Json\n{script}",
    );
    let encoded = STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    let launch = format!(
        "try {{ $p = Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') -ArgumentList '-NoProfile','-NonInteractive','-EncodedCommand','{encoded}' -Verb RunAs -WindowStyle Hidden -Wait -PassThru -ErrorAction Stop; exit $p.ExitCode }} catch {{ if ($_.Exception.InnerException.NativeErrorCode -eq 1223 -or $_.Exception.NativeErrorCode -eq 1223) {{ exit 1223 }}; exit 7 }}"
    );
    let result = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &launch])
        .creation_flags(0x0800_0000)
        .status()
        .map_err(|error| format!("无法启动路由设置：{error}"))?;
    Ok(result.code())
}

pub fn report(data: &Path) -> Result<Value, String> {
    let saved = settings(data)?;
    let configs: Vec<_> = (0..PRESETS.len())
        .map(|id| config_for(id, &saved))
        .collect();
    let destinations: Vec<_> = configs
        .iter()
        .flat_map(|config| config.destinations.iter().map(String::as_str))
        .collect();
    let inspected = toolbox_network::inspect_routes(&destinations);
    let presets: Vec<_> = PRESETS.iter().zip(&configs).enumerate().map(|(id, (preset, config))| {
        let gateway = config.gateway.to_string();
        let gateway_interfaces = inspected.as_ref().ok().map(|report| {
            report.interfaces_on_ipv4_subnet(config.gateway)
                .map(|interface| json!({"index": interface.index, "name": interface.name}))
                .collect::<Vec<_>>()
        });
        let routes: Vec<_> = config.destinations.iter().map(|destination| {
            let (network, mask) = route_parts(destination).expect("validated route");
            let dev = config.linux_interface.as_ref().map_or(String::new(), |name| format!(" dev {name}"));
            let (active, persistent, conflict) = inspected.as_ref().ok().map_or((None, None, None), |report| {
                let matches = |route: &toolbox_network::DefaultRoute| {
                    route.destination == *destination && route.gateway == gateway && route.route_metric == config.metric
                };
                let conflicts = |route: &toolbox_network::DefaultRoute| route.destination == *destination && !matches(route);
                (
                    Some(report.matching_active_routes.iter().any(matches)),
                    Some(report.matching_persistent_routes.iter().any(matches)),
                    Some(report.matching_active_routes.iter().chain(&report.matching_persistent_routes).any(conflicts)),
                )
            });
            json!({
                "destination": destination,
                "windows_command": format!("route -p add {network} mask {mask} {gateway} metric {}", config.metric),
                "linux_command": format!("sudo ip route add {destination} via {gateway}{dev}"),
                "active": active, "persistent": persistent, "conflict": conflict
            })
        }).collect();
        json!({"id": id,"name": preset.name,"gateway": config.gateway,"metric": config.metric,
            "gateway_interfaces": gateway_interfaces,
            "linux_interface": config.linux_interface,"routes": routes})
    }).collect();
    let mut result = match inspected {
        Ok(report) => json!(report),
        Err(error) => json!({
            "interfaces": [], "active_routes": [], "persistent_routes": [], "exit_plans": [],
            "inspection_error": error
        }),
    };
    result["presets"] = json!(presets);
    result["can_apply"] = json!(cfg!(windows) && result["inspection_error"].is_null());
    Ok(result)
}
