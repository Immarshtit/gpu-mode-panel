# Run with powershell.exe -NoProfile -File scripts\sample-action.tests.ps1
$ErrorActionPreference = 'Stop'
# Load only the functions under test, without running the action dispatcher.
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    (Join-Path $PSScriptRoot 'sample-action.ps1'), [ref]$null, [ref]$errors)
if ($errors) { throw $errors[0] }
foreach ($fn in $ast.FindAll({
    param($node)
    $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
        $node.Name -in 'Get-Service-ById', 'Test-ModeServices', 'Test-ServiceOwner', 'Start-One', 'Stop-One'
}, $false)) {
    . ([scriptblock]::Create($fn.Extent.Text))
}

function Write-Log($Line) {}
function Get-PortOwner($Port) { return 1234 }
function Get-CimInstance($ClassName, $Filter, $ErrorAction) {
    if ($ClassName -ne 'Win32_Process' -or $Filter -ne 'ProcessId = 1234') { throw 'unexpected query' }
    return @{ CommandLine = $script:commandLine }
}
function taskkill.exe { $script:kills++ }
function Test-Port($Port) { return @{ up = ($script:kills -gt 0 -or $script:launched) } }
function Test-Path($LiteralPath) { return $true }
function Start-Process($FilePath, $ArgumentList, $WindowStyle, $WorkingDirectory) {
    if ($ArgumentList[4] -ne '"C:\Sample Folder\start.ps1"') { throw 'missing quotes' }
    $script:launched = $true
}

$kills = 0
$launched = $false
$svc = @{ id = 'sample'; kind = 'direct'; port = 12345; launcher = 'C:\Sample Folder\start.ps1' }
foreach ($policy in 'owned', 'port') {
    $svc.stop = $policy
    $svc.signature = 'worker\.exe\s+--serve'
    $commandLine = 'worker.exe --serve'
    if (-not (Test-ServiceOwner $svc 1234)) { throw "expected verified owner for $policy" }
    foreach ($commandLine in 'other.exe', '', $null) {
        if (Stop-One $svc) { throw "accepted unverified listener for $policy" }
    }
    $commandLine = 'worker.exe --serve'
    foreach ($pattern in '', '[', $null) {
        $svc.signature = $pattern
        if (Stop-One $svc) { throw "accepted invalid signature for $policy" }
    }
}
if ($kills) { throw 'attempted unverified kill' }
$svc.kind = 'berth'
if ((Start-One $svc) -or (Stop-One $svc)) { throw 'accepted unmanaged service' }
$svc.kind = 'direct'
if (-not (Start-One $svc) -or -not $launched) { throw 'launcher failed' }
$services = @($svc, @{ id = 'managed'; kind = 'berth' }, @{ id = 'daemon'; kind = 'berthd' })
if (-not (Test-ModeServices @('daemon', 'sample'))) { throw 'rejected supported mode' }
if (Test-ModeServices @('daemon', 'sample', 'managed')) { throw 'accepted mixed mode' }
if (Test-ModeServices @('unknown')) { throw 'accepted missing service' }
'Sample action checks passed'
