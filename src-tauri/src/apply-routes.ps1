$ErrorActionPreference = 'Stop'
try {
    $gatewayRoute = Find-NetRoute -RemoteIPAddress $config.gateway |
        Where-Object { $_.CimClass.CimClassName -eq 'MSFT_NetRoute' } |
        Select-Object -First 1
    if (!$gatewayRoute -or $gatewayRoute.NextHop -ne '0.0.0.0' -or
        $gatewayRoute.DestinationPrefix -eq '0.0.0.0/0') {
        exit 2
    }
    $ifIndex = $gatewayRoute.InterfaceIndex
} catch {
    exit 2
}

$stores = 'ActiveStore', 'PersistentStore'
$pending = @()
$added = @()
$changedInterfaces = @()
$removedDefaults = @()
$defaultPrefixes = '0.0.0.0/0', '::/0'
try {
    $tables = @{}
    foreach ($store in $stores) {
        $tables[$store] = @(Get-NetRoute -AddressFamily IPv4 -PolicyStore $store)
    }
    foreach ($destination in $config.destinations) {
        $count = 0
        foreach ($store in $stores) {
            $matches = @($tables[$store] | Where-Object DestinationPrefix -EQ $destination)
            if ($matches.Count -gt 0) {
                if ($matches.Count -ne 1 -or $matches[0].NextHop -ne $config.gateway -or
                    $matches[0].InterfaceIndex -ne $ifIndex -or $matches[0].RouteMetric -ne $config.metric) {
                    exit 3
                }
                $count++
            }
        }
        if ($count -eq 1) { exit 3 }
        if ($count -eq 0) { $pending += $destination }
    }
    if ($vpdnOnly) {
        $adapter = Get-NetAdapter -InterfaceIndex $ifIndex
        $otherDefaults = Get-NetRoute -DestinationPrefix '0.0.0.0/0' -PolicyStore ActiveStore |
            Where-Object InterfaceIndex -NE $ifIndex
        $manualDefaults = Get-NetRoute -PolicyStore PersistentStore |
            Where-Object { $_.InterfaceIndex -eq $ifIndex -and $_.DestinationPrefix -in $defaultPrefixes }
        if ($adapter.Status -ne 'Up' -or
            $adapter.InterfaceDescription -notlike 'Remote NDIS based Internet Sharing Device*' -or
            !$otherDefaults -or $manualDefaults) { exit 6 }
        foreach ($store in 'PersistentStore', 'ActiveStore') {
            $interfaces = Get-NetIPInterface -InterfaceIndex $ifIndex -PolicyStore $store
            foreach ($interface in $interfaces) {
                if ($interface.IgnoreDefaultRoutes -eq 'Enabled') { continue }
                Set-NetIPInterface -InterfaceIndex $ifIndex -AddressFamily $interface.AddressFamily -PolicyStore $store -IgnoreDefaultRoutes Enabled
                $changedInterfaces += @{ Family = $interface.AddressFamily; Store = $store }
            }
        }
        $defaults = Get-NetRoute -InterfaceIndex $ifIndex -PolicyStore ActiveStore |
            Where-Object { $_.DestinationPrefix -in $defaultPrefixes }
        foreach ($route in $defaults) {
            $route | Remove-NetRoute -Confirm:$false
            $removedDefaults += $route
        }
    }
    foreach ($destination in $pending) {
        $added += $destination
        & "$env:SystemRoot\System32\netsh.exe" interface ipv4 add route "prefix=$destination" "interface=$ifIndex" "nexthop=$($config.gateway)" "metric=$($config.metric)" store=persistent | Out-Null
        if ($LASTEXITCODE -ne 0) { throw 'Failed to add persistent route' }
    }
} catch {
    $rollbackFailed = $false
    foreach ($destination in $added) {
        foreach ($store in $stores) {
            try {
                Get-NetRoute -AddressFamily IPv4 -PolicyStore $store |
                    Where-Object { $_.DestinationPrefix -eq $destination -and $_.NextHop -eq $config.gateway -and
                        $_.InterfaceIndex -eq $ifIndex -and $_.RouteMetric -eq $config.metric } |
                    Remove-NetRoute -Confirm:$false
            } catch { $rollbackFailed = $true }
        }
    }
    foreach ($change in $changedInterfaces) {
        try {
            Set-NetIPInterface -InterfaceIndex $ifIndex -AddressFamily $change.Family -PolicyStore $change.Store -IgnoreDefaultRoutes Disabled
        } catch { $rollbackFailed = $true }
    }
    foreach ($route in $removedDefaults) {
        try {
            if (!(Get-NetRoute -DestinationPrefix $route.DestinationPrefix -InterfaceIndex $ifIndex -NextHop $route.NextHop -PolicyStore ActiveStore -ErrorAction SilentlyContinue)) {
                New-NetRoute -DestinationPrefix $route.DestinationPrefix -InterfaceIndex $ifIndex -NextHop $route.NextHop -RouteMetric $route.RouteMetric -PolicyStore ActiveStore | Out-Null
            }
        } catch { $rollbackFailed = $true }
    }
    if ($rollbackFailed) { exit 5 }
    exit 4
}
exit 0
