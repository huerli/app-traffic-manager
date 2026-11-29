//! Application icon resolution (bounded Windows PowerShell EXE extraction & Linux desktop icon cache).

use crate::policies::Policies;
use base64::Engine;
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

struct IconCache {
    fetched_at: Instant,
    key: Vec<(String, String)>,
    icons: HashMap<String, String>,
}

static WIN_CACHE: OnceLock<Mutex<Option<IconCache>>> = OnceLock::new();

#[cfg(windows)]
fn extract_windows_icons(requests: &[(String, String)]) -> HashMap<String, String> {
    use std::io::Write;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    if requests.is_empty() {
        return HashMap::new();
    }
    let script = r#"
$ErrorActionPreference = 'Stop'
[Console]::InputEncoding = New-Object System.Text.UTF8Encoding($false)
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)
Add-Type -AssemblyName System.Drawing
$items = [Console]::In.ReadToEnd() | ConvertFrom-Json
$result = @{}
foreach ($item in $items) {
    $icon = $null; $bitmap = $null; $stream = $null
    try {
        $path = [string]$item.path
        $name = [string]$item.name
        if (!$path) {
            $processName = [IO.Path]::GetFileNameWithoutExtension($name)
            $path = Get-Process -Name $processName -ErrorAction SilentlyContinue |
                Where-Object { $_.Path } | Select-Object -First 1 -ExpandProperty Path
        }
        if (!$path -or $path -notmatch '^[A-Za-z]:[\\/]' -or [IO.Path]::GetExtension($path) -ine '.exe' -or !(Test-Path -LiteralPath $path -PathType Leaf)) { continue }
        $icon = [Drawing.Icon]::ExtractAssociatedIcon($path)
        if (!$icon) { continue }
        $bitmap = $icon.ToBitmap()
        $stream = New-Object IO.MemoryStream
        $bitmap.Save($stream, [Drawing.Imaging.ImageFormat]::Png)
        $url = 'data:image/png;base64,' + [Convert]::ToBase64String($stream.ToArray())
        if ($item.path) { $result[([string]$item.path).Replace('/', '\').ToLowerInvariant()] = $url }
        if ($name -and !$result.ContainsKey($name.ToLowerInvariant())) { $result[$name.ToLowerInvariant()] = $url }
    } catch {} finally {
        if ($stream) { $stream.Dispose() }
        if ($bitmap) { $bitmap.Dispose() }
        if ($icon) { $icon.Dispose() }
    }
}
ConvertTo-Json -InputObject $result -Compress
"#;
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    let shell = std::env::var("SystemRoot")
        .unwrap_or_else(|_| r"C:\Windows".into())
        + r"\System32\WindowsPowerShell\v1.0\powershell.exe";
    let payload: Vec<Value> = requests
        .iter()
        .map(|(n, p)| json!({"name": n, "path": p}))
        .collect();
    let Ok(mut child) = Command::new(shell)
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(0x08000000)
        .spawn()
    else {
        return HashMap::new();
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(serde_json::to_string(&payload).unwrap_or_default().as_bytes());
    }
    let Ok(output) = child.wait_with_output() else {
        return HashMap::new();
    };
    if !output.status.success() {
        return HashMap::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let cleaned = text.trim_start_matches('\u{feff}');
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(cleaned) else {
        return HashMap::new();
    };
    map.into_iter()
        .filter_map(|(k, v)| {
            let s = v.as_str()?;
            if s.starts_with("data:image/png;base64,") && s.len() <= 1024 * 1024 {
                Some((k, s.to_string()))
            } else {
                None
            }
        })
        .collect()
}

pub fn application_icons(apps: &[Value], policies: &Policies) -> HashMap<String, String> {
    #[cfg(windows)]
    {
        let mut set: BTreeSet<(String, String)> = BTreeSet::new();
        for app in apps {
            let p = app["process"].as_str().unwrap_or("").to_string();
            let path = app["path"].as_str().unwrap_or("").to_string();
            if !p.is_empty() || !path.is_empty() {
                set.insert((p, path));
            }
        }
        for rule in &policies.apps {
            let path = if rule.rule_type == "PROCESS-PATH" {
                rule.value.clone()
            } else {
                String::new()
            };
            let name = Path::new(&rule.value)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&rule.value)
                .to_string();
            if !name.is_empty() || !path.is_empty() {
                set.insert((name, path));
            }
        }
        let key: Vec<(String, String)> = set.into_iter().take(256).collect();
        let cache = WIN_CACHE.get_or_init(|| Mutex::new(None));
        if let Ok(guard) = cache.lock() {
            if let Some(ref c) = *guard {
                if c.fetched_at.elapsed() < Duration::from_secs(60) && c.key == key {
                    return c.icons.clone();
                }
            }
        }
        let icons = extract_windows_icons(&key);
        if let Ok(mut guard) = cache.lock() {
            *guard = Some(IconCache {
                fetched_at: Instant::now(),
                key,
                icons: icons.clone(),
            });
        }
        icons
    }
    #[cfg(not(windows))]
    {
        let _ = (apps, policies);
        HashMap::new()
    }
}
