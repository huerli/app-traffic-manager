$ErrorActionPreference = 'Stop'
$family = [string]$request.family
$index = [uint32]$request.interface_index
$prefix = if ($family -eq 'IPv4') { '0.0.0.0/0' } else { '::/0' }

function Get-DefaultExits {
    $usable = @{}
    foreach ($address in Get-NetIPAddress -AddressFamily $family -PolicyStore ActiveStore) {
        if ($address.AddressState -ne 'Preferred' -or $address.SkipAsSource) { continue }
        $ip = [Net.IPAddress]::Parse(([string]$address.IPAddress).Split('%')[0])
        if ([Net.IPAddress]::IsLoopback($ip) -or $ip.Equals([Net.IPAddress]::Any) -or
            $ip.Equals([Net.IPAddress]::IPv6Any) -or $ip.IsIPv6LinkLocal -or
            ($family -eq 'IPv4' -and $ip.ToString().StartsWith('169.254.'))) { continue }
        $usable[[uint32]$address.InterfaceIndex] = $true
    }

    $bestRoutes = @{}
    $routes = Get-NetRoute -AddressFamily $family -PolicyStore ActiveStore |
        Where-Object DestinationPrefix -EQ $prefix | Sort-Object RouteMetric
    foreach ($route in $routes) {
        $key = [uint32]$route.InterfaceIndex
        if (!$bestRoutes.ContainsKey($key)) { $bestRoutes[$key] = [long]$route.RouteMetric }
    }

    foreach ($interface in Get-NetIPInterface -AddressFamily $family -PolicyStore ActiveStore) {
        $key = [uint32]$interface.InterfaceIndex
        if ($interface.ConnectionState -ne 'Connected' -or !$usable.ContainsKey($key) -or
            !$bestRoutes.ContainsKey($key)) { continue }
        [pscustomobject]@{
            Index = $key
            Name = [string]$interface.InterfaceAlias
            RouteMetric = $bestRoutes[$key]
            EffectiveMetric = $bestRoutes[$key] + [long]$interface.InterfaceMetric
            Interface = $interface
        }
    }
}

function Restore-Metric($saved, $activeOnly) {
    $options = @{InterfaceIndex = $saved.InterfaceIndex; AddressFamily = $family}
    if ($activeOnly) { $options.PolicyStore = 'ActiveStore' }
    if ($saved.AutomaticMetric -eq 'Disabled') {
        Set-NetIPInterface @options -AutomaticMetric Disabled -InterfaceMetric $saved.InterfaceMetric
    } else {
        Set-NetIPInterface @options -AutomaticMetric Enabled
    }
}

$attempted = @()
try {
    $exits = @(Get-DefaultExits)
    $chosen = $exits | Where-Object { $_.Index -eq $index -and $_.Name -ceq $request.interface_name }
    if (!$chosen) { exit 2 }
    $competitors = @($exits | Where-Object {
        $_.Index -ne $index -and $_.EffectiveMetric -le $chosen.EffectiveMetric
    } | Sort-Object EffectiveMetric)
    if (!$competitors) { exit 0 }

    $changes = @{}
    $preferredMetric = $competitors[0].EffectiveMetric - $chosen.RouteMetric - 1
    if ($preferredMetric -ge 1) {
        $changes[$index] = $preferredMetric
    } else {
        foreach ($exit in $competitors) {
            $changes[$exit.Index] = $chosen.EffectiveMetric - $exit.RouteMetric + 1
        }
    }
    $pending = @(foreach ($exit in $exits) {
        if (!$changes.ContainsKey($exit.Index)) { continue }
        $saved = Get-NetIPInterface -InterfaceIndex $exit.Index -AddressFamily $family -PolicyStore PersistentStore
        if (!$saved -or $saved.InterfaceAlias -cne $exit.Name -or
            $changes[$exit.Index] -gt [uint32]::MaxValue) { throw 'Cannot save interface metric' }
        @{ Active = $exit.Interface; Saved = $saved; Metric = [uint32]$changes[$exit.Index] }
    })
    foreach ($change in $pending) {
        $attempted += $change
        Set-NetIPInterface -InterfaceIndex $change.Active.InterfaceIndex -AddressFamily $family -InterfaceMetric $change.Metric
        $saved = Get-NetIPInterface -InterfaceIndex $change.Active.InterfaceIndex -AddressFamily $family -PolicyStore PersistentStore
        if ($saved.AutomaticMetric -ne 'Disabled' -or $saved.InterfaceMetric -ne $change.Metric) {
            throw 'Persistent interface metric did not change'
        }
    }
    $updated = @(Get-DefaultExits)
    $selected = $updated | Where-Object { $_.Index -eq $index -and $_.Name -ceq $request.interface_name }
    if (!$selected -or ($updated | Where-Object { $_.Index -ne $index -and $_.EffectiveMetric -le $selected.EffectiveMetric })) {
        throw 'Preferred interface did not become the first default exit'
    }
} catch {
    $rollbackFailed = $false
    for ($i = $attempted.Count - 1; $i -ge 0; $i--) {
        $change = $attempted[$i]
        try { Restore-Metric $change.Saved $false } catch { $rollbackFailed = $true }
        try { Restore-Metric $change.Active $true } catch { $rollbackFailed = $true }
    }
    if ($rollbackFailed) { exit 5 }
    exit 4
}
exit 0
