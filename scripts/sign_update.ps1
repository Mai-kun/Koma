#Requires -Version 7.4
using namespace System.IO
using namespace System.Security.Cryptography
using namespace System.Reflection.PortableExecutable

# Offline operator tool. Only SelfTest uses an ephemeral key. No network or execution of candidate code.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('SelfTest','Provision','Public','Sign','Verify')][string]$Action,
    [ValidatePattern('\A[A-Za-z0-9_-]{1,64}\z')][string]$KeyName,
    [string]$PublicXml, [string]$Directory, [string]$Version, [string]$Revision,
    [string]$PublicSha256, [string]$ReviewedSha256, [switch]$ApproveProduction
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$utf8 = [Text.UTF8Encoding]::new($false,$true)
$provider = [CngProvider]::MicrosoftSoftwareKeyStorageProvider
$padding = [RSASignaturePadding]::Pkcs1
$algorithm = [HashAlgorithmName]::SHA256

function Get-KomaDigest([byte[]]$Data) {
    [Convert]::ToHexString([SHA256]::HashData($Data)).ToLowerInvariant()
}

function Save-KomaFile([string]$Path, [byte[]]$Data) {
    $stream = [File]::Open($Path, [FileMode]::CreateNew, [FileAccess]::Write, [FileShare]::None)
    try { $stream.Write($Data); $stream.Flush($true) } finally { $stream.Dispose() }
}

function Read-KomaFile([string]$Path, [int]$Limit) {
    $stream = [File]::OpenRead($Path)
    try {
        if ($stream.Length -lt 1 -or $stream.Length -gt $Limit) { throw 'Unexpected metadata length' }
        $data = [byte[]]::new($stream.Length)
        $stream.ReadExactly($data)
        return ,$data
    } finally { $stream.Dispose() }
}

function New-KomaKeyParameters {
    $parameters = [CngKeyCreationParameters]::new()
    $parameters.Provider = $provider
    $parameters.KeyCreationOptions = [CngKeyCreationOptions]::None
    $parameters.ExportPolicy = [CngExportPolicies]::None
    $parameters.KeyUsage = [CngKeyUsages]::Signing
    $parameters.Parameters.Add([CngProperty]::new('Length',[BitConverter]::GetBytes(3072),[CngPropertyOptions]::None))
    $parameters
}

function Assert-KomaKey([CngKey]$Key, [bool]$Ephemeral) {
    if ($Key.IsEphemeral -ne $Ephemeral -or $Key.IsMachineKey -or $Key.KeySize -ne 3072 -or
        $Key.Algorithm -ne [CngAlgorithm]::Rsa -or $Key.ExportPolicy -ne [CngExportPolicies]::None -or
        $Key.KeyUsage -ne [CngKeyUsages]::Signing) { throw 'Unexpected signing key policy' }
}

function Import-KomaPublic([RSA]$Verifier, [byte[]]$Xml, [string]$Pin) {
    if ((Get-KomaDigest $Xml) -ne $Pin) { throw 'Unexpected public key fingerprint' }
    $text = $utf8.GetString($Xml)
    if ($text -cnotmatch '\A<RSAKeyValue><Modulus>[a-zA-Z0-9+/=]+</Modulus><Exponent>AQAB</Exponent></RSAKeyValue>\z') {
        throw 'Expected canonical public RSA XML'
    }
    $Verifier.FromXmlString($text)
    if ($Verifier.KeySize -ne 3072) { throw 'Expected RSA-3072' }
}

# Require the exact wire bytes emitted by release_manifest.py, including its final LF.
function Get-KomaManifest([string]$ProductVersion, [string]$Commit, [long]$Length, [string]$Digest) {
    if ($ProductVersion.Length -gt 100 -or
        $ProductVersion -cnotmatch '\A(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-rc\.[1-9][0-9]*)?\z' -or
        $Commit -cnotmatch '\A[0-9a-f]{40}\z' -or $Digest -cnotmatch '\A[0-9a-f]{64}\z' -or
        $Length -lt 256 -or $Length -gt 512MB) { throw 'Unsupported release identity or size' }
    $fields = [ordered]@{
        arch = 'x64'
        channel = if ($ProductVersion.Contains('-')) { 'preview' } else { 'stable' }
        installer = "Koma-$ProductVersion-windows-x64-setup.exe"
        minimumBuild = 19041
        repository = 'Mai-kun/Koma'
        revision = $Commit
        sha256 = $Digest
        size = $Length
        version = $ProductVersion
    }
    $lf = [char]10
    (ConvertTo-Json $fields).ReplaceLineEndings($lf) + $lf
}

function Assert-KomaApproval([byte[]]$List, [string]$Review, [hashtable]$Hashes) {
    if ((Get-KomaDigest $List) -ne $Review) { throw 'Review digest mismatch' }
    $expected = foreach ($name in $Hashes.Keys) { "$($Hashes[$name])  $name" }
    $lines = $utf8.GetString($List).Split([char]10)
    if ($lines.Count -ne ($expected.Count + 1) -or $lines[-1] -cne '') { throw 'Invalid checksum list' }
    foreach ($line in $expected) {
        if ($lines -cnotcontains $line) { throw 'Reviewed file changed' }
    }
}

function Test-KomaSigner {
    $ephemeral = [CngKey]::Create([CngAlgorithm]::Rsa,[System.Management.Automation.Language.NullString]::Value,(New-KomaKeyParameters))
    $signer = $null
    $verifier = [RSA]::Create()
    try {
        Assert-KomaKey $ephemeral $true
        $signer = [RSACng]::new($ephemeral)
        $xml = $utf8.GetBytes($signer.ToXmlString($false))
        Import-KomaPublic $verifier $xml (Get-KomaDigest $xml)
        $text = Get-KomaManifest '0.0.0-rc.1' ('0'*40) 256 ('0'*64)
        $bytes = $utf8.GetBytes($text)
        $sig = $signer.SignData($bytes,$algorithm,$padding)
        if (!$verifier.VerifyData($bytes,$sig,$algorithm,$padding) -or
            $verifier.VerifyData($utf8.GetBytes($text.TrimEnd()),$sig,$algorithm,$padding)) { throw 'Signature check failed' }
        $hashes = @{a='0'*64; b='1'*64}
        $list = $utf8.GetBytes("$($hashes.a)  a" + [char]10 + "$($hashes.b)  b" + [char]10)
        $review = Get-KomaDigest $list
        Assert-KomaApproval $list $review $hashes
        $hashes.a = 'f'*64
        try { Assert-KomaApproval $list $review $hashes; throw 'Changed file accepted' }
        catch { if ($_.Exception.Message -ne 'Reviewed file changed') { throw } }
        'PASS ephemeral CNG policy, RSA public pin, exact-byte signature, altered bytes and reviewed checksum list'
    } finally {
        if ($signer) { $signer.Dispose() }
        $verifier.Dispose()
        $ephemeral.Dispose()
    }
}

if (!$IsWindows) { throw 'Use an isolated Windows signing account' }
if ($Action -eq 'SelfTest') { Test-KomaSigner; return }
if ($Action -in 'Provision','Sign' -and (!$ApproveProduction -or $env:CI -or $env:GITHUB_ACTIONS)) {
    throw 'Production signing requires explicit offline approval outside CI'
}
if ($Action -ne 'Verify' -and !$KeyName) { throw 'Specify a dedicated signing key name' }
if ($Action -ne 'Sign' -and ![Path]::IsPathFullyQualified($PublicXml)) { throw 'Specify an absolute public XML path' }
if ($Action -in 'Provision','Public') {
    if ([Path]::Exists($PublicXml)) { throw 'Use a fresh public output path' }
    $key = if ($Action -eq 'Provision') {
        [CngKey]::Create([CngAlgorithm]::Rsa,$KeyName,(New-KomaKeyParameters))
    } else { [CngKey]::Open($KeyName,$provider) }
    try {
        Assert-KomaKey $key $false
        $rsa = [RSACng]::new($key)
        try { $xml = $utf8.GetBytes($rsa.ToXmlString($false)) } finally { $rsa.Dispose() }
        Save-KomaFile $PublicXml $xml
        "Public SHA-256 $(Get-KomaDigest $xml)"
    } finally { $key.Dispose() }
    return
}

if (![Path]::IsPathFullyQualified($Directory) -or $PublicSha256 -notmatch '\A[0-9a-f]{64}\z') {
    throw 'Specify an absolute input directory and independent public key fingerprint'
}
# Validate operator-supplied identity before constructing any paths.
$null = Get-KomaManifest $Version $Revision 256 ('0'*64)
$stem = "Koma-$Version-windows-x64"
$setup = "$stem-setup.exe"
$signature = Join-Path $Directory 'update-manifest.sig'
$manifest = Read-KomaFile (Join-Path $Directory 'update-manifest.json') 16384
$installer = [File]::OpenRead((Join-Path $Directory $setup))
try {
    if ($installer.Length -gt 512MB) { throw 'Installer too large' }
    $digest = [Convert]::ToHexString([SHA256]::HashData($installer)).ToLowerInvariant()
    $expected = Get-KomaManifest $Version $Revision $installer.Length $digest
    if (!$expected.Equals($utf8.GetString($manifest),[StringComparison]::Ordinal)) { throw 'Manifest mismatch' }
    $verifier = [RSA]::Create()
    try {
        if ($Action -eq 'Verify') {
            Import-KomaPublic $verifier (Read-KomaFile $PublicXml 2048) $PublicSha256
            $sig = Read-KomaFile $signature 1024
        } else {
            if ([Path]::Exists($signature)) { throw 'Signature already exists' }
            $notes = Read-KomaFile (Join-Path $Directory 'NOTES.md') 65536
            if ($utf8.GetString($notes).Split([char]10) -cnotcontains "Update public XML SHA-256 $($PublicSha256.ToLowerInvariant()).") {
                throw 'Candidate key fingerprint mismatch'
            }
            $hashes = @{ $setup=$digest; 'update-manifest.json'=(Get-KomaDigest $manifest); 'NOTES.md'=(Get-KomaDigest $notes) }
            foreach ($name in "$stem-portable.zip","$stem-source.zip",'THIRD-PARTY-NOTICES.txt') {
                $hashes[$name] = (Get-FileHash -LiteralPath (Join-Path $Directory $name) -Algorithm SHA256).Hash.ToLowerInvariant()
            }
            Assert-KomaApproval (Read-KomaFile (Join-Path $Directory 'SHA256SUMS.txt') 4096) $ReviewedSha256 $hashes
            $installer.Position = 0
            $reader = [PEReader]::new($installer,[PEStreamOptions]::LeaveOpen)
            try {
                $headers = $reader.PEHeaders
                if ($headers.CoffHeader.Machine -ne [Machine]::Amd64 -or $headers.PEHeader.Magic -ne [PEMagic]::PE32Plus -or
                    $headers.IsDll -or !$headers.IsExe) { throw 'Expected Windows x64 setup' }
            } finally { $reader.Dispose() }
            $key = [CngKey]::Open($KeyName,$provider)
            try {
                Assert-KomaKey $key $false
                $rsa = [RSACng]::new($key)
                try {
                    Import-KomaPublic $verifier ($utf8.GetBytes($rsa.ToXmlString($false))) $PublicSha256
                    $sig = $rsa.SignData($manifest,$algorithm,$padding)
                } finally { $rsa.Dispose() }
            } finally { $key.Dispose() }
        }
        if (!$verifier.VerifyData($manifest,$sig,$algorithm,$padding)) { throw 'Invalid update signature' }
        if ($Action -eq 'Sign') { Save-KomaFile $signature $sig }
        "Verified $setup SHA-256 $digest"
    } finally { $verifier.Dispose() }
} finally { $installer.Dispose() }
