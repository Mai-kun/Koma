# Run from the repository root in the matching staged Windows environment.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Revision,
    [Parameter(Mandatory)][string]$Prefix,
    [Parameter(Mandatory)][string]$Out,
    [string]$Trust
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if ($Revision -cnotmatch '^[0-9a-f]{40}$' -or (git rev-parse HEAD) -cne $Revision) {throw 'Use exact checkout revision'}
git diff --exit-code HEAD -- src ui build.rs Cargo.toml Cargo.lock patches scripts packaging
if (Test-Path -LiteralPath $Out) {throw 'Use a fresh output folder'}
$Out = (New-Item -ItemType Directory -Path $Out).FullName
$short = $Revision.Substring(0,7)
$csc = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
$python = python -c "import sys;print(sys.executable)"
$mgr = Join-Path $env:LOCALAPPDATA 'BuildMgr/buildmgr.exe'
function Invoke-KomaBuild([string]$Program, [string[]]$Arguments) {
    # Framework csc requires output and target switches before source files.
    if ($Program -eq $csc) {
        $Arguments = @($Arguments.Where({!$_.EndsWith('.cs')})) + @($Arguments.Where({$_.EndsWith('.cs')}))
        $Arguments = foreach ($arg in $Arguments) {
            if ($arg.StartsWith('/')) { '/' + $arg.Substring(1).Replace('/', '\') }
            else { $arg.Replace('/', '\') }
        }
    }
    if (Test-Path -LiteralPath $mgr) {
        & $mgr run --agent codex $Program @Arguments
    } else {
        & $Program @Arguments
    }
    if ($LASTEXITCODE) {throw "Build failed $Program"}
}
$compiler = @('/nologo','/platform:x64','/optimize+','/win32icon:packaging/assets/Koma.ico',
              '/r:System.Web.Extensions.dll','/r:System.Windows.Forms.dll','packaging/windows/SemVer.cs')
$updater = $compiler + @('packaging/windows/GitHub.cs','packaging/windows/Trust.cs')
Invoke-KomaBuild $csc ($updater + @('packaging/windows/UpdateTests.cs',"/out:$Out/UpdateTests.exe"))
& "$Out/UpdateTests.exe"
if ($LASTEXITCODE) {throw 'Update tests failed'}
if ($Trust) {
    $key = [Text.Encoding]::UTF8.GetString([IO.File]::ReadAllBytes((Resolve-Path -LiteralPath $Trust).Path))
    if ($key -cnotmatch '^<RSAKeyValue><Modulus>[a-zA-Z0-9+/=]+</Modulus><Exponent>AQAB</Exponent></RSAKeyValue>\s*$') {throw 'Public RSA XML only'}
    $updater += "/resource:$Trust,trust"
}
Invoke-KomaBuild $csc ($updater + @('packaging/windows/Update.cs',"/out:$Out/KomaUpdate.exe"))
& $python -B scripts/runtime_pe.py target/release/media-player.exe $Prefix --output "$Out/pe.json"
& $python -B scripts/notices.py "$Out/notices" $Prefix "$Out/pe.json"
Invoke-KomaBuild $python @('-B','scripts/portable.py',$Out,$Prefix,"$Out/pe.json","$Out/notices",$Revision,'--updater',"$Out/KomaUpdate.exe")
$setup = $compiler + @('/target:winexe','/r:System.Drawing.dll','/r:System.IO.Compression.dll',
    '/r:Microsoft.CSharp.dll','packaging/windows/Setup.cs','packaging/windows/Shell.cs')
Invoke-KomaBuild $csc ($setup + "/out:$Out/Uninstall.exe")
Invoke-KomaBuild $csc ($setup + @("/resource:$Out/Koma-windows-x64-portable-$short.zip,payload",
    "/resource:$Out/Uninstall.exe,uninstaller","/out:$Out/Koma-windows-x64-setup-$short.exe"))
Get-FileHash -LiteralPath "$Out/Koma-windows-x64-setup-$short.exe","$Out/Koma-windows-x64-portable-$short.zip"
