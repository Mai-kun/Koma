#Requires -Version 7.4
# Independent release review. Use a trusted checkout and GitHub CLI, never run the input.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Installer,
    [Parameter(Mandatory)][string]$Version,
    [Parameter(Mandatory)][string]$Revision,
    [Parameter(Mandatory)][string]$ApprovedSha256
)
$ErrorActionPreference = 'Stop'
if ($Version -cnotmatch '\A[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?\z' -or
    $Revision -cnotmatch '\A[0-9a-f]{40}\z' -or $ApprovedSha256 -notmatch '\A[0-9a-f]{64}\z') {
    throw 'Require the reviewed version, commit and installer SHA-256'
}
if ($env:GH_HOST -and $env:GH_HOST -ine 'github.com') { throw 'Expected github.com' }
$file = Get-Item -LiteralPath $Installer -Force
if ($file.Name -cne "Koma-$Version-windows-x64-setup.exe" -or $file.PSIsContainer -or
    ($file.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw 'Unexpected installer' }
$inputFile = [IO.File]::OpenRead($file.FullName)
try {
    $hash = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($inputFile))
    if ($hash -ne $ApprovedSha256) { throw 'Installer digest mismatch' }
    $cli = Get-Command gh -CommandType Application -ErrorAction Stop | Select-Object -First 1
    & $cli.Source attestation verify $file.FullName --repo Mai-kun/Koma --deny-self-hosted-runners `
        --signer-workflow Mai-kun/Koma/.github/workflows/release.yml --signer-digest $Revision `
        --source-ref "refs/tags/v$Version" --source-digest $Revision --predicate-type https://slsa.dev/provenance/v1
    if ($LASTEXITCODE -ne 0) { throw 'Installer provenance failed' }
    "Verified Koma $Version $Revision SHA-256 $hash"
} finally {
    $inputFile.Dispose()
}
