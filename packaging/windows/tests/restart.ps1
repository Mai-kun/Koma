#requires -Version 7.4
# Local lab only. Pass a helper built with UPDATE_TEST, Offline.cs and the
# TestSigner key corresponding to Feed. Neither installed package is modified.
param(
    [Parameter(Mandatory)][string]$PreviousSetup,
    [Parameter(Mandatory)][string]$Helper,
    [Parameter(Mandatory)][string]$Feed,
    [Parameter(Mandatory)][string]$Out
)
$ErrorActionPreference = 'Stop'
$Helper = (Resolve-Path -LiteralPath $Helper).Path
$image = [Convert]::ToHexString([IO.File]::ReadAllBytes($Helper))
foreach ($marker in 'KOMA_TEST_INSTALL','KOMA_TEST_FEED') {
    if (!$image.Contains([Convert]::ToHexString([Text.Encoding]::Unicode.GetBytes($marker)))) {
        throw 'Requires UPDATE_TEST with the offline transport.'
    }
}
$PreviousSetup = (Resolve-Path -LiteralPath $PreviousSetup).Path
$Feed = (Resolve-Path -LiteralPath $Feed).Path
$version = (Get-Content -Raw -LiteralPath "$Feed/update-manifest.json" | ConvertFrom-Json).version
if (Test-Path -LiteralPath $Out) { throw 'Use a fresh output directory.' }
$Out = (New-Item -ItemType Directory -Path $Out).FullName

function Start-LabProcess($file, $arguments, [switch]$capture) {
    $start = [Diagnostics.ProcessStartInfo]::new($file)
    foreach ($arg in $arguments) { $start.ArgumentList.Add($arg) }
    $start.UseShellExecute = $false
    $start.RedirectStandardOutput = $capture.IsPresent
    $start.CreateNoWindow = $capture.IsPresent
    $start.WorkingDirectory = $Out
    foreach ($key in @($start.Environment.Keys)) {
        if ($key -match '^(KOMA_|GH_|GITHUB_|RUST_|CARGO_)') { $null = $start.Environment.Remove($key) }
    }
    $start.Environment['KOMA_HOME'] = $homeDir
    $start.Environment['KOMA_NO_CLIPBOARD'] = '1'
    $start.Environment['KOMA_TEST_INSTALL'] = $root
    $start.Environment['KOMA_TEST_FEED'] = $Feed
    $start.Environment['PATH'] = "$env:SystemRoot\System32;$env:SystemRoot"
    [Diagnostics.Process]::Start($start)
}

function Invoke-LabHelper($op, $tail, $expected = 0) {
    $proc = Start-LabProcess $Helper (@($op, $old, 'stable', $version) + $tail) -capture
    if (!$proc.WaitForExit(60000) -or $proc.ExitCode -ne $expected) { throw "$op failed ($($proc.ExitCode))" }
    # Setup may inherit the stdout pipe and waits for our test window to close.
    if (!$expected -and $op -in 'install','restart') { return $proc.StandardOutput.ReadLine() }
    $proc.StandardOutput.ReadToEnd().Trim()
}

function Wait-LabWindow($proc) {
    for ($i = 0; $i -lt 200; $i++) {
        $proc.Refresh()
        if ($proc.HasExited) { throw 'Premature exit' }
        if ($proc.MainWindowHandle) { return }
        Start-Sleep -Milliseconds 100
    }
    throw 'Window not found'
}

function Close-LabWindow($proc) {
    $null = $proc.Handle
    if ($proc.Path -ne $exe -or !$proc.CloseMainWindow() -or !$proc.WaitForExit(30000) -or $proc.ExitCode) {
        throw 'Normal close failed'
    }
}

foreach ($op in 'restart','install') {
    $root = (New-Item -ItemType Directory -Path "$Out/тест $op").FullName
    $homeDir = (New-Item -ItemType Directory -Path "$Out/home $op").FullName
    '{"version":1,"update_policy":0,"volume":0.44}' | Set-Content -LiteralPath "$homeDir/preferences.json"
    $initial = Start-LabProcess $PreviousSetup @('--silent','--test-root',$root)
    if (!$initial.WaitForExit(120000) -or $initial.ExitCode) { throw 'Initial installation failed' }
    $exe = "$root\Koma\Koma.exe"
    $old = (Get-Item -LiteralPath $exe).VersionInfo.ProductVersion
    $download = Invoke-LabHelper download @()
    if ($download -notmatch '(?m)^verifying\r?\nready ([a-f0-9]{32}) (\S+) (\S+)$') { throw 'Missing verified ticket' }
    $cached = "$homeDir/Updates/$($Matches[1])/setup.exe"
    $ticket = @($Matches[1],$Matches[2],$Matches[3])
    $owner = Start-LabProcess $exe @()
    $ticket += $owner.Id
    try {
        Wait-LabWindow $owner
        if ($op -eq 'restart') {
            # A different owner must be refused while our window is running.
            if ((Invoke-LabHelper verify ($ticket[0..2] + $PID) 1) -ne 'error Close other Koma windows first.') {
                throw 'Preflight missed running instance'
            }
            if ((Invoke-LabHelper verify $ticket) -ne 'verified') { throw 'Preflight failed' }
            $stream = [IO.File]::OpenWrite($cached)
            try { $stream.SetLength($stream.Length - 1) } finally { $stream.Dispose() }
            foreach ($action in 'verify','restart') {
                if ((Invoke-LabHelper $action $ticket 1) -ne 'error Incomplete installer.') { throw 'Accepted tamper' }
            }
            Copy-Item -LiteralPath "$Feed/Koma-$version-windows-x64-setup.exe" -Destination $cached -Force
            if ((Invoke-LabHelper verify $ticket) -ne 'verified') { throw 'Restored preflight failed' }
            'PASS instance conflict, verified preflight, tamper after preflight, repeat verification'
        }
        if ((Invoke-LabHelper $op $ticket) -notmatch '^setup (\d+)$') { throw 'Expected offline helper' }
        $setup = Get-Process -Id $Matches[1]
        $null = $setup.Handle
        if ($setup.WaitForExit(500)) { throw 'Installer did not wait for app' }
    } finally { Close-LabWindow $owner }
    if (!$setup.WaitForExit(120000) -or $setup.ExitCode) { throw 'Replacement failed' }
    if ((Get-Item -LiteralPath $exe).VersionInfo.ProductVersion -ne $version -or
        (Get-Item -LiteralPath "$root/Koma.previous/Koma.exe").VersionInfo.ProductVersion -ne $old) {
        throw 'Installed or predecessor version mismatch'
    }
    Start-Sleep -Seconds 3
    $launched = @(Get-Process -Name Koma -ErrorAction SilentlyContinue | Where-Object Path -eq $exe)
    try {
        if ($launched.Count -ne [int]($op -eq 'restart')) { throw 'Unexpected launch count' }
        foreach ($app in $launched) { Wait-LabWindow $app }
    } finally { foreach ($app in $launched) { Close-LabWindow $app } }
    $prefs = Get-Content -Raw -LiteralPath "$homeDir/preferences.json" | ConvertFrom-Json
    if ($prefs.update_policy -ne 0 -or $prefs.volume -ne 0.44) { throw 'Preferences changed' }
    "PASS lab $op $old -> $version, predecessor and preferences retained, live relaunch count $($launched.Count)"
}
