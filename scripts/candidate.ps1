# Run from the repository root in the matching staged Windows environment.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Revision,
    [Parameter(Mandatory)][string]$Prefix,
    [Parameter(Mandatory)][string]$Out,
    [string]$Trust = 'packaging/windows/update-public.xml'
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if ($Revision -cnotmatch '^[0-9a-f]{40}$' -or (git rev-parse HEAD) -cne $Revision) {throw 'Use exact checkout revision'}
git diff --exit-code HEAD -- src ui build.rs Cargo.toml Cargo.lock patches scripts packaging
$python = python -c "import sys;print(sys.executable)"
$version = & $python -B -c "import tomllib;print(tomllib.load(open('Cargo.toml','rb'))['package']['version'])"
if ($version -cnotmatch '\A([0-9]+\.[0-9]+\.[0-9]+)(?:[-+][A-Za-z0-9.+-]+)?\z') {throw 'Invalid Cargo version'}
# Match build.rs numeric fields. The complete SemVer, including the RC, is in ProductVersion.
$numeric = "$($Matches[1]).0"
$app = Get-Item -LiteralPath 'target/release/media-player.exe'
if ($app.VersionInfo.ProductVersion -cne $version) {throw "Rebuild Koma for $version before packaging"}
if (Test-Path -LiteralPath $Out) {throw 'Use a fresh output folder'}
$Out = (New-Item -ItemType Directory -Path $Out).FullName
$short = $Revision.Substring(0,7)
$csc = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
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
    if ($Program -eq $csc) {
        $exe = Get-Item -LiteralPath ((@($Arguments.Where({$_.StartsWith('/out:')})))[0].Substring(5))
        if ($exe.VersionInfo.ProductVersion -cne $version -or $exe.VersionInfo.FileVersion -cne $numeric) {
            throw "Incorrect candidate version in $($exe.Name)"
        }
    }
}
@"
[assembly: System.Reflection.AssemblyVersion("$numeric")]
[assembly: System.Reflection.AssemblyFileVersion("$numeric")]
[assembly: System.Reflection.AssemblyInformationalVersion("$version")]
"@ | Set-Content -LiteralPath "$Out/Version.cs" -Encoding ascii
$compiler = @('/nologo','/platform:x64','/optimize+','/win32icon:packaging/assets/Koma.ico',
              '/r:System.Web.Extensions.dll','/r:System.Windows.Forms.dll','packaging/windows/SemVer.cs',"$Out/Version.cs")
$updater = $compiler + @('packaging/windows/GitHub.cs','packaging/windows/Trust.cs')
Invoke-KomaBuild $csc ($updater + @('packaging/windows/UpdateTests.cs',"/out:$Out/UpdateTests.exe"))
& "$Out/UpdateTests.exe"
if ($LASTEXITCODE) {throw 'Update tests failed'}
$approved = (Get-FileHash -LiteralPath 'packaging/windows/update-public.xml').Hash
if (!$Trust -or (Get-FileHash -LiteralPath $Trust).Hash -cne $approved) {
    throw 'All candidate packages must embed the reviewed Koma verification key'
}

$bytes = [IO.File]::ReadAllBytes((Resolve-Path -LiteralPath $Trust).Path)
$key = [Text.Encoding]::UTF8.GetString($bytes)
if ([Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes)) -cne $approved) { throw "Trust input changed" }
if ($key -cnotmatch '^<RSAKeyValue><Modulus>[a-zA-Z0-9+/=]+</Modulus><Exponent>AQAB</Exponent></RSAKeyValue>\s*$') {throw 'Public RSA XML only'}
[IO.File]::WriteAllBytes("$Out/public.xml", $bytes)
$updater += "/resource:$Out/public.xml,trust"
$pin = @('--trust-sha256', [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes)).ToLowerInvariant())
Invoke-KomaBuild $csc ($updater + @('packaging/windows/Update.cs',"/out:$Out/KomaUpdate.exe"))
& $python -B scripts/runtime_pe.py target/release/media-player.exe $Prefix --output "$Out/pe.json"
& $python -B scripts/notices.py "$Out/notices" $Prefix "$Out/pe.json"
Invoke-KomaBuild $python (@('-B','scripts/portable.py',$Out,$Prefix,"$Out/pe.json","$Out/notices",$Revision,'--updater',"$Out/KomaUpdate.exe") + $pin)
if ((Get-Content -Raw -LiteralPath "$Out/pe.json" | ConvertFrom-Json).codec_profile -eq 'system') {
    [IO.Compression.ZipFile]::ExtractToDirectory("$Out/Koma-windows-x64-portable-$short.zip","$Out/inspection")
    & $python -B scripts/codec_audit.py "$Out/inspection/Koma" "$Out/pe.json" |
        Set-Content -LiteralPath "$Out/codec-audit.json" -Encoding utf8NoBOM
    if ($LASTEXITCODE -ne 0) { throw 'Codec registry verification failed' }
}
$wpf = Join-Path (Split-Path $csc) 'WPF'
$setup = $compiler + @('/target:winexe','/r:System.Drawing.dll','/r:System.IO.Compression.dll',
    '/r:Microsoft.CSharp.dll','/codepage:65001','/r:System.Xaml.dll',"/r:$wpf/WindowsBase.dll",
    "/r:$wpf/PresentationCore.dll","/r:$wpf/PresentationFramework.dll",'/win32manifest:packaging/windows/Setup.manifest',
    '/resource:packaging/windows/SetupStyles.xaml,styles','packaging/windows/Setup.cs','packaging/windows/Shell.cs',
    'packaging/windows/SetupWindow.cs','packaging/windows/SetupText.cs')
Invoke-KomaBuild $csc ($setup + @('/define:UNINSTALLER',"/out:$Out/Uninstall.exe"))
Invoke-KomaBuild $csc ($setup + @("/resource:$Out/Koma-windows-x64-portable-$short.zip,payload",
    "/resource:$Out/Uninstall.exe,uninstaller","/out:$Out/Koma-windows-x64-setup-$short.exe"))
Get-FileHash -LiteralPath "$Out/Koma-windows-x64-setup-$short.exe","$Out/Koma-windows-x64-portable-$short.zip"
