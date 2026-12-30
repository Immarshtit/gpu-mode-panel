<#
.SYNOPSIS
  Minimal sample of the gpu-mode-panel action script interface.

.DESCRIPTION
  gpu-mode-panel.exe never starts or stops processes itself. Every button runs
  <root>\scripts\gui-action.ps1 with the arguments below. Copy this file to
  scripts\gui-action.ps1 and adapt it to your machine.

    -Action status
        Print ONE JSON object on stdout:
          {"svc":{"<service id>":{"up":true|false|null,"ms":<int>}, ...},
           "cli":true|false|null, "elevated":true|false|null}
        "up": null (or a missing id) means "unknown", never "stopped".

    -Action start|stop -Target <service id> -OperationId <id> -ConfigStamp <stamp>
    -Action mode       -Target <mode id>    -OperationId <id> -ConfigStamp <stamp>
        Do the work, append progress lines to <root>\logs\gui-action.log (UTF-8;
        the window tails this file), and exit 0 only when the result is confirmed.
        Useful line shapes the window understands:
          --- start <service id> ---      (per-service timer in a mode switch)
          --- stop <service id> ---
          [완료] ... / [실패] ... / [경고] ...
        Refuse to act when -ConfigStamp differs from the file on disk
        ("<length>-<LastWriteTimeUtc in 100 ns units since 1970-01-01>").

  This sample only manages services of kind "direct" (it runs the launcher and
  stops the process listening on the service port). Services of kind "berth" /
  "berthd" belong to an optional GPU lease daemon and are reported, not managed.

  Safety: never stop python/node/powershell by NAME - other tools use them too.
  Both owned and port stops require a matching listener command line.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('status', 'start', 'stop', 'mode')]
    [string]$Action,
    [string]$Target = '',
    [string]$OperationId = '',
    [string]$ConfigStamp = '',
    [string]$Root = '',
    [string]$Config = ''
)

$ErrorActionPreference = 'Stop'

if (-not $Root) {
    if ($env:GPU_MODE_PANEL_ROOT) { $Root = $env:GPU_MODE_PANEL_ROOT } else { $Root = Split-Path -Parent $PSScriptRoot }
}
if (-not $Config) {
    if ($env:GPU_MODE_PANEL_CONFIG) { $Config = $env:GPU_MODE_PANEL_CONFIG } else { $Config = Join-Path $Root 'config\stack.json' }
}
$LogDir = Join-Path $Root 'logs'
$LogFile = Join-Path $LogDir 'gui-action.log'

function Write-Log([string]$Line) {
    if (-not (Test-Path -LiteralPath $LogDir)) { New-Item -ItemType Directory -Path $LogDir -Force | Out-Null }
    [System.IO.File]::AppendAllText($LogFile, $Line + "`r`n", (New-Object System.Text.UTF8Encoding($false)))
}

function Get-Stamp([string]$Path) {
    $item = Get-Item -LiteralPath $Path
    $ticks = $item.LastWriteTimeUtc.Ticks - 621355968000000000
    return '{0}-{1}' -f $item.Length, $ticks
}

function Test-Port([int]$Port) {
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $task = $client.ConnectAsync('127.0.0.1', $Port)
        $ok = $task.Wait(350) -and $client.Connected
        return @{ up = [bool]$ok; ms = [int]$sw.ElapsedMilliseconds }
    } catch {
        return @{ up = $false; ms = -1 }
    } finally {
        $client.Dispose()
    }
}

function Get-PortOwner([int]$Port) {
    try {
        $c = Get-NetTCPConnection -State Listen -LocalPort $Port -ErrorAction Stop | Select-Object -First 1
        if ($c) { return [int]$c.OwningProcess }
    } catch { }
    return $null
}

if (-not (Test-Path -LiteralPath $Config)) {
    if ($Action -eq 'status') { '{"svc":{},"cli":null,"elevated":null}'; exit 1 }
    Write-Log "  [실패] config not found: $Config"
    exit 2
}
$stack = Get-Content -LiteralPath $Config -Raw -Encoding UTF8 | ConvertFrom-Json
$services = @($stack.services)

function Get-Service-ById([string]$Id) { $services | Where-Object { $_.id -eq $Id } | Select-Object -First 1 }

function Test-ModeServices($Ids) {
    # Check the entire request before stopping anything. The daemon is a prerequisite.
    foreach ($id in $Ids) {
        $requested = Get-Service-ById $id
        if ($requested.kind -eq 'direct') { continue }
        if ($requested.kind -eq 'berthd' -and (Test-Path -LiteralPath (Join-Path $env:LOCALAPPDATA 'berth\berth.sock'))) { continue }
        Write-Log "  [실패] $id is missing or unsupported by this sample (kind '$($requested.kind)')"
        return $false
    }
    return $true
}

function Start-One($svc) {
    Write-Log "--- start $($svc.id) ---"
    if ($svc.kind -ne 'direct') { Write-Log "  [경고] $($svc.id): kind '$($svc.kind)' is not managed by this sample"; return $false }
    if ((Test-Port $svc.port).up) { Write-Log "  [완료] $($svc.name) already running"; return $true }
    $launcher = if ([System.IO.Path]::IsPathRooted($svc.launcher)) { $svc.launcher } else { Join-Path $Root $svc.launcher }
    if (-not (Test-Path -LiteralPath $launcher)) { Write-Log "  [실패] launcher not found: $launcher"; return $false }
    $argList = @()
    if ($svc.args) { $argList = @($svc.args) }
    if ($launcher -like '*.ps1') {
        $argList = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', ('"{0}"' -f $launcher)) + $argList
        Start-Process -FilePath 'powershell.exe' -ArgumentList $argList -WindowStyle Hidden -WorkingDirectory $Root | Out-Null
    } elseif ($argList.Count -gt 0) {
        Start-Process -FilePath $launcher -ArgumentList $argList -WindowStyle Hidden -WorkingDirectory $Root | Out-Null
    } else {
        Start-Process -FilePath $launcher -WindowStyle Hidden -WorkingDirectory $Root | Out-Null
    }
    $wait = 60
    if ($svc.wait_secs) { $wait = [int]$svc.wait_secs }
    $deadline = (Get-Date).AddSeconds($wait)
    while ((Get-Date) -lt $deadline) {
        if ((Test-Port $svc.port).up) { Write-Log "  [완료] $($svc.name) 켜짐 (port $($svc.port))"; return $true }
        Start-Sleep -Milliseconds 500
    }
    Write-Log "  [실패] $($svc.name) did not answer on port $($svc.port) within $wait s"
    return $false
}

function Test-ServiceOwner($svc, [int]$ProcessId) {
    if ($ProcessId -le 0 -or $svc.stop -notin @('owned', 'port') -or
        $svc.signature -isnot [string] -or [string]::IsNullOrWhiteSpace($svc.signature)) {
        return $false
    }
    try {
        $process = Get-CimInstance -ClassName Win32_Process -Filter "ProcessId = $ProcessId" -ErrorAction Stop
        return (-not [string]::IsNullOrWhiteSpace($process.CommandLine) -and
            [regex]::IsMatch($process.CommandLine, $svc.signature, 'IgnoreCase', [TimeSpan]::FromSeconds(1)))
    } catch {
        return $false
    }
}

function Stop-One($svc) {
    Write-Log "--- stop $($svc.id) ---"
    if ($svc.kind -ne 'direct') { Write-Log "  [경고] $($svc.id): kind '$($svc.kind)' is not managed by this sample"; return $false }
    $procId = Get-PortOwner $svc.port
    if (-not $procId -and -not (Test-Port $svc.port).up) {
        Write-Log "  [완료] $($svc.name) already stopped"
        return $true
    }
    if (-not (Test-ServiceOwner $svc $procId) -or (Get-PortOwner $svc.port) -ne $procId) {
        Write-Log "  [실패] $($svc.id): cannot verify listener ownership on port $($svc.port); refusing to stop"
        return $false
    }
    & taskkill.exe /PID $procId /T /F | Out-Null
    for ($i = 0; $i -lt 20; $i++) {
        if (-not (Test-Port $svc.port).up) { Write-Log "  [완료] $($svc.name) 꺼짐"; return $true }
        Start-Sleep -Milliseconds 500
    }
    Write-Log "  [실패] $($svc.name) still listening on $($svc.port)"
    return $false
}

if ($Action -eq 'status') {
    $svc = [ordered]@{}
    foreach ($s in $services) {
        if ($s.kind -eq 'berthd') {
            $sock = Join-Path $env:LOCALAPPDATA 'berth\berth.sock'
            $svc[$s.id] = @{ up = [bool](Test-Path -LiteralPath $sock); ms = 0 }
        } else {
            $svc[$s.id] = Test-Port ([int]$s.port)
        }
    }
    $principal = New-Object System.Security.Principal.WindowsPrincipal([System.Security.Principal.WindowsIdentity]::GetCurrent())
    $elevated = $principal.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)
    [ordered]@{ svc = $svc; cli = $null; elevated = $elevated } | ConvertTo-Json -Depth 4 -Compress
    exit 0
}

# start / stop / mode: refuse when the file changed after the window loaded it.
if ($ConfigStamp -and ($ConfigStamp -ne (Get-Stamp $Config))) {
    Write-Log "  [실패] config changed after the window loaded it - reopen the window"
    exit 3
}
Write-Log "operation $OperationId : $Action $Target"

switch ($Action) {
    'start' {
        $s = Get-Service-ById $Target
        if (-not $s) { Write-Log "  [실패] unknown service '$Target'"; exit 2 }
        if (Start-One $s) { exit 0 } else { exit 1 }
    }
    'stop' {
        $s = Get-Service-ById $Target
        if (-not $s) { Write-Log "  [실패] unknown service '$Target'"; exit 2 }
        if (Stop-One $s) { exit 0 } else { exit 1 }
    }
    'mode' {
        $mode = @($stack.modes) | Where-Object { $_.id -eq $Target } | Select-Object -First 1
        if (-not $mode) { Write-Log "  [실패] unknown mode '$Target'"; exit 2 }
        Write-Log "=== $($mode.label) ==="
        $want = @($mode.services)
        if (-not (Test-ModeServices $want)) { exit 1 }
        $ok = $true
        # Stop first (reverse file order), then start in file order.
        $ordered = $services.Clone()
        [array]::Reverse($ordered)
        foreach ($s in $ordered) {
            if ($s.kind -eq 'direct' -and $want -notcontains $s.id -and (Test-Port $s.port).up) {
                if (-not (Stop-One $s)) { exit 1 }
            }
        }
        foreach ($s in $services) {
            if ($s.kind -eq 'direct' -and $want -contains $s.id) {
                if (-not (Start-One $s)) { $ok = $false }
            }
        }
        if ($ok) { Write-Log "=== $($mode.label) 준비 완료 ==="; exit 0 }
        Write-Log "  [실패] $($mode.label) incomplete"
        exit 1
    }
}
