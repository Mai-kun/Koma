# Windows PowerShell 5.1. Use the original published x64 portable ZIPs as inputs.
# Optional -Candidate verifies the signed 0.1.1 release files without launching them.
# This exercises the old binaries offline, independently of the current helper source.
param(
    [Parameter(Mandatory)][string]$Rc1,
    [Parameter(Mandatory)][string]$Rc2,
    [string]$Candidate
)
$ErrorActionPreference = 'Stop'
if ($PSVersionTable.PSEdition -ne 'Desktop') { throw 'Use Windows PowerShell (powershell.exe).' }
Add-Type -AssemblyName System.IO.Compression.FileSystem

function Read-KomaHelper($path, $digest) {
    $zip = [IO.Compression.ZipFile]::OpenRead((Resolve-Path -LiteralPath $path).Path)
    try {
        $entry = $zip.GetEntry('Koma/KomaUpdate.exe')
        if (!$entry -or $entry.Length -ne 44032) { throw 'Unexpected helper entry' }
        $reader = [IO.BinaryReader]::new($entry.Open())
        try { $bytes = $reader.ReadBytes($entry.Length) } finally { $reader.Dispose() }
    } finally { $zip.Dispose() }
    $sha = [Security.Cryptography.SHA256]::Create()
    try { $hash = [BitConverter]::ToString($sha.ComputeHash($bytes)).Replace('-', '') }
    finally { $sha.Dispose() }
    if ($hash -ne $digest) { throw 'Wrong RC helper digest' }
    # Load only the exact pinned bytes. LoadFrom may reuse the first assembly by name.
    [Reflection.Assembly]::Load($bytes)
}

function New-KomaRelease($version) {
    @{
        tag_name = "v$version"
        prerelease = $version.Contains('-')
        draft = $false
        assets = @(
            @{ name = "Koma-$version-windows-x64-setup.exe"; size = 55000000; state = 'uploaded' }
            @{ name = 'update-manifest.json'; size = 320; state = 'uploaded' }
            @{ name = 'update-manifest.sig'; size = 384; state = 'uploaded' }
        )
    }
}

function Test-KomaSelection($method, $current, $channel, $versions, $expected) {
    $rows = @($versions | ForEach-Object { New-KomaRelease $_ })
    $json = ConvertTo-Json -InputObject $rows -Depth 4 -Compress
    $actual = $method.Invoke($null, @($json.PSObject.BaseObject, $channel, $current))
    if ($actual -cne $expected) { throw "From $current ($channel) expected '$expected', got '$actual'" }
    "PASS selection $current $channel [$versions] -> '$actual'"
}

$helpers = [ordered]@{
    '0.1.1-rc.1' = Read-KomaHelper $Rc1 'f59287c65dd12b4997e451040fdbf812c7c5a4e6befbe1a52c6cff775785543e'
    '0.1.1-rc.2' = Read-KomaHelper $Rc2 '1598a806271fa552009772c2bf7e7a64608f6a8c52a1105c592873cfce89d2cd'
}
foreach ($current in $helpers.Keys) {
    $helper = $helpers[$current]
    "Pinned $current helper $($helper.ManifestModule.ModuleVersionId)"
    $select = $helper.GetType('GitHub').GetMethod('Select')
    $prior = @('0.1.1-rc.2', '0.1.1-rc.1')
    Test-KomaSelection $select '0.1.1-rc.1' preview $prior '0.1.1-rc.2'
    Test-KomaSelection $select '0.1.1-rc.1' stable $prior $null
    foreach ($channel in 'preview', 'stable') {
        Test-KomaSelection $select $current $channel (@('0.1.1') + $prior) '0.1.1'
        Test-KomaSelection $select '0.1.1' $channel ($prior + '0.1.1') $null
        Test-KomaSelection $select '0.1.1' $channel @('0.1.2','0.1.1') '0.1.2'
        Test-KomaSelection $select '0.1.2' $channel @('0.1.1') $null
        if (!$Candidate) { continue }
        $root = (Resolve-Path -LiteralPath $Candidate).Path
        $manifest = [IO.File]::ReadAllBytes("$root\update-manifest.json")
        $signature = [IO.File]::ReadAllBytes("$root\update-manifest.sig")
        $trust = $helper.GetType('Trust')
        $params = @($manifest, $signature, $current, $channel, '0.1.1', $null)
        $size = $trust.GetMethod('VerifyManifest').Invoke($null, $params)
        $file = [IO.File]::OpenRead("$root\Koma-0.1.1-windows-x64-setup.exe")
        try { $trust.GetMethod('VerifyFile').Invoke($null, @($file, $size, $params[5])) }
        finally { $file.Dispose() }
        "PASS $current $channel verified signed manifest and x64 installer $size bytes $($params[5])"
    }
}
