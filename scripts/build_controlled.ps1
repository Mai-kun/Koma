#Requires -Version 7.4
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Prefix,
    [string]$ClangHeaders,
    [ValidateSet('development','system')][string]$ProfileName = 'development',
    [switch]$ImportsOnly
)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$mgr = Join-Path $env:LOCALAPPDATA 'BuildMgr/buildmgr.exe'
function Invoke-NativeStage([string]$Program, [string[]]$Arguments) {
    if (Test-Path -LiteralPath $mgr) {
        & $mgr run --agent codex $Program @Arguments
    } elseif ($env:GITHUB_ACTIONS -eq 'true') {
        & $Program @Arguments
    } else {
        throw 'Local native builds require BuildMgr'
    }
    if ($LASTEXITCODE) {throw "Native stage failed: $Program"}
}
$Prefix = [IO.Path]::GetFullPath($Prefix, $PWD.Path)
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'MSVC x64 tools missing' }
$vc = Get-ChildItem "$vs/VC/Tools/MSVC" -Directory | Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
$libExe = Join-Path $vc.FullName 'bin/Hostx64/x64/lib.exe'
if (!$ImportsOnly) {
    if (Test-Path -LiteralPath $Prefix) { throw 'Use an empty new prefix for controlled compilation' }
    if (!$ClangHeaders -or $Prefix -match '\s') {throw 'Specify LLVM 18 headers and a prefix without spaces for GNU make'}
    $python = python -c "import sys;print(sys.executable)"
    $bash = Join-Path $env:ProgramFiles 'Git/bin/bash.exe'
    & $python -B scripts/controlled_native.py $Prefix --clang-headers $ClangHeaders --profile $ProfileName
    foreach ($mode in 'playback','tools') {
        Invoke-NativeStage $bash @('--noprofile','--norc','scripts/controlled_ffmpeg.sh',$Prefix.Replace('\','/'),$mode,$ProfileName)
    }
    Invoke-NativeStage $python @('-B','scripts/controlled_placebo.py',$Prefix)
    & $python -B scripts/controlled_native.py $Prefix --finish --profile $ProfileName
}
foreach ($name in 'placebo','ass','avcodec','avformat','avutil','swresample','swscale') {
    $subdir = if ($name -in 'placebo','ass') {'ucrt64'} else {'ffmpeg'}
    $base = "$Prefix\$subdir\lib\$name"
    Invoke-NativeStage $libExe @('/nologo','/machine:x64',"/def:$base.def","/out:$base.lib")
}
