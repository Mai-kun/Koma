# Windows PowerShell 5.1. Exercise the binary shipped in the 0.1.4 portable ZIP.
# Supply -Candidate for the production-signed 0.1.5 directory. Never run setup.
param(
    [Parameter(Mandatory)][string]$Portable,
    [string]$Candidate
)
$ErrorActionPreference = 'Stop'
if ($PSVersionTable.PSEdition -ne 'Desktop') { throw 'Use Windows PowerShell (powershell.exe).' }
Add-Type -AssemblyName System.IO.Compression

# These identities are from the approved release at d7805b7cfe07101e044123b325fa447e768e0bd1.
$archive = [IO.File]::OpenRead((Resolve-Path -LiteralPath $Portable).Path)
try {
    if ((Get-FileHash -InputStream $archive -Algorithm SHA256).Hash -ne
        '0b56df62eb4a617414cd9c8afc54dfd95947284e66b9750404f250944a8ccc26') {
        throw 'Expected the original Koma 0.1.4 Windows x64 portable ZIP.'
    }
    $archive.Position = 0
    $zip = [IO.Compression.ZipArchive]::new($archive)
    try {
        $entry = $zip.GetEntry('Koma/KomaUpdate.exe')
        if (!$entry -or $entry.Length -ne 45056) { throw 'Unexpected helper entry.' }
        $reader = [IO.BinaryReader]::new($entry.Open())
        try { $bytes = $reader.ReadBytes($entry.Length) } finally { $reader.Dispose() }
    } finally { $zip.Dispose() }
} finally { $archive.Dispose() }
$stream = [IO.MemoryStream]::new($bytes)
try { $digest = (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash }
finally { $stream.Dispose() }
if ($digest -ne 'e1e1299102175a8fb81556e9f8c8dd127038593a231b761feb694316a9d875e5') {
    throw 'Wrong 0.1.4 helper digest.'
}
$helper = [Reflection.Assembly]::Load($bytes)
"Pinned 0.1.4 helper $digest"
$select = $helper.GetType('GitHub').GetMethod('Select')

function Test-KomaSelection($current, $versions, $expected) {
    $rows = foreach ($v in $versions) {
        @{
            tag_name = "v$v"
            prerelease = $v.Contains('-')
            draft = $false
            assets = @(
                @{ name = "Koma-$v-windows-x64-setup.exe"; size = 55000000; state = 'uploaded' }
                @{ name = 'update-manifest.json'; size = 320; state = 'uploaded' }
                @{ name = 'update-manifest.sig'; size = 384; state = 'uploaded' }
            )
        }
    }
    $json = ConvertTo-Json -InputObject @($rows) -Depth 4 -Compress
    $actual = $select.Invoke($null, @($json.PSObject.BaseObject, 'stable', $current))
    if ($actual -cne $expected) { throw "From $current expected '$expected', got '$actual'." }
    "PASS offline selection $current stable [$versions] -> '$actual'"
}

Test-KomaSelection '0.1.4' @('0.1.4', '0.1.1-rc.2') $null
Test-KomaSelection '0.1.4' @('0.1.6-rc.1', '0.1.4', '0.1.5') '0.1.5'
Test-KomaSelection '0.1.5' @('0.1.4') $null
Test-KomaSelection '0.1.5' @('0.1.5') $null
Test-KomaSelection '0.1.5' @('0.1.6', '0.1.5') '0.1.6'

if (!$Candidate) {
    'Selection only. Signed 0.1.5 verification not requested.'
    return
}
$root = (Resolve-Path -LiteralPath $Candidate).Path
$manifest = [IO.File]::ReadAllBytes("$root\update-manifest.json")
$signature = [IO.File]::ReadAllBytes("$root\update-manifest.sig")
$trust = $helper.GetType('Trust')
$verify = $trust.GetMethod('VerifyManifest')
$params = @($manifest, $signature, '0.1.4', 'stable', '0.1.5', $null)
$size = $verify.Invoke($null, $params)
$file = [IO.File]::OpenRead("$root\Koma-0.1.5-windows-x64-setup.exe")
try { $trust.GetMethod('VerifyFile').Invoke($null, @($file, $size, $params[5])) }
finally { $file.Dispose() }
"PASS 0.1.4 verified signed 0.1.5 stable manifest and x64 installer $size bytes $($params[5])"

# Alter only the in-memory signature. Require rejection by the shipped verifier.
$signature[0] = $signature[0] -bxor 1
try {
    $null = $verify.Invoke($null, $params)
    throw 'Accepted modified signature.'
} catch {
    if ($_.Exception.GetBaseException().Message -cne 'Invalid update signature.') { throw }
    'PASS 0.1.4 rejected modified signature'
}
