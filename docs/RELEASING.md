# Release controls

Regular public releases use MAJOR.MINOR.PATCH. PATCH covers fixes and compatible improvements, MINOR covers substantial functional development and MAJOR marks major product or compatibility milestones. Reserve prerelease suffixes for explicitly authorized exceptional tests.

Use the stable workflow input and a regular GitHub release for numeric versions. This channel name says nothing about completion of performance or reliability qualification. Preserve all earlier assets. Before promoting 0.1.1 run packaging/windows/tests/numeric-compat.ps1 in Windows PowerShell with the original RC1 and RC2 portable ZIP paths and -Candidate pointing to the signed draft directory. Both installed helpers must accept the numeric release on both legacy channels. Each future promotion requires independent artifact review and approval and the same authenticated upgrade path.

For 0.1.3 require [desktop verification](TESTING.md#desktop-verification) and the [installer visual and signed compatibility checks](TESTING.md#installer-presentation) on top of the protected-tag process. Review the actual hosted windows and installer, and verify a genuine 0.1.2 to 0.1.3 automatic upgrade after publication.

The owner approved Mai-kun/Koma as the public repository and the same Windows system codec scope for 0.1.1 through 0.1.5. The owner authorized a one-time migration of dev to sanitized history. It is complete. Never transfer historical cache objects or private build material. Start from a fresh clone and push only explicit reviewed refs. Repository visibility does not clear binary distribution. Resolve [licensing](LICENSE_REVIEW.md), corresponding source, installer authenticity, prerequisites and clean-client verification. The local packages carry internal-only labeling. Reassess the exact payload and authorization before any distribution.

## Standing authorization

Once the owner approves a numeric release task, the release lead may perform routine reviewed fast-forward pushes to dev, run hosted verification and rehearsal, create and push a new protected tag after [all pre-tag checks](#before-creating-a-protected-tag) pass, obtain and verify GitHub Artifact Attestations, sign the production manifest with the approved identity, publish the approved version and verify anonymous downloads and automatic upgrades. These steps require no repeated owner confirmation.

Keep the approved version, revision constraints and distribution scope. Repeat verification on any changed commit. Require fresh independent review of every build, both protected deployments and the exact reviewed checksum digest for each run. Retire the temporary approval values after use. Preserve previous releases, signed metadata, corresponding source and tag targets.

Obtain separate owner approval for destructive operations, changes to repository security policies (including tag protection and deployment rules), replacement of signing keys, purchases or changes to the approved distribution scope.

## Local verification

For 0.1.5 use the stable channel. Run packaging/windows/tests/patch-compat.ps1 with the published 0.1.4 portable ZIP. Before publication repeat with -Candidate pointing to the signed draft. Require the previous helper to verify the exact installer and reject a modified signature. Keep the existing [offline laboratory protocol](TESTING.md#desktop-patch-014) separate from the public upgrade.

Use fresh isolated Windows guests for explicit restart and ordinary exit. Exercise both Default Apps buttons and confirm the visible Settings destination. Preserve a partial extension selection. Confirm the new extensions stay unselected. After publication let the original 0.1.4 client discover and download 0.1.5 directly from the public endpoint. Match the attested installer, check unsaved-work protection, select Update and Restart, and verify one relaunched installed process with the new identity. Require zero relaunches for ordinary exit. Check history, presets, preferences, shortcuts and registration ownership across the upgrade.

Use [BUILDING.md](../BUILDING.md) and [DISTRIBUTION.md](DISTRIBUTION.md). Only the package version in Cargo.toml determines the client version. Do not promote two different builds under one SemVer. Use a strictly increasing version for each upgrade, a prerelease suffix for preview and the corresponding v-prefixed tag. Build metadata does not change precedence.

Run scripts/release_manifest.py with the candidate directory, a fresh output directory, full revision, channel and matching tag argument. This is a packaging step subject to local admission. It creates versioned copies of setup, portable ZIP, corresponding-source ZIP, notices, notes, checksums and update-manifest.json. The script does not sign. Verify the installer payload independently against the portable manifest. A correct digest alone cannot authorize an installation.

## Before creating a protected tag

1. Commit the complete production tree including the Cargo version and lockfile. Record the full commit SHA. Check that the checkout and index are clean and that the version, release and tag are unused.
2. Verify that exact commit with the Windows system codec profile. Finish formatting, locked check, tests, strict Clippy, release build, Python and updater tests, package and corresponding-source assembly, installer and relevant media regressions. Review the dependency scope and approval for distribution.
3. Push the reviewed commit to protected dev. Complete the read-only rehearsal below and check the run's head SHA, verification and assembly results. Record its URL and the local results. Pending, skipped, failed or cancelled required checks block tagging. Attestation and draft jobs are intentionally skipped in a rehearsal.
4. Recheck the local commit, remote dev, verified SHA and Cargo version immediately before tagging. If the commit changed, repeat verification for the new commit. Confirm tag protection and both environment policies. Create the tag directly at the verified SHA and push only that new tag. Confirm its live target and protections before dispatching the tag build.

If a protected tag already exists, stop and inspect the release and artifact history. Never reuse a published version. Correcting even an unpublished tag requires separate owner authorization for the exact old and new SHAs. The one-time v0.1.1 exception grants no future permission.

## Read-only rehearsal

On protected public dev, dispatch release.yml with the matching channel and authorize_draft disabled. It checks the public pin, builds the Windows system profile, tests, constructs both packages, collects the corresponding-source ZIP and verifies six release checksums locally on the runner. It cannot upload release artifacts, sign, attest or publish. Only hash-verified upstream source archives may enter the input cache. Inspect actual job and skipped-step status, including candidate assembly. Never infer a successful tag workflow from this rehearsal.

## Manual GitHub workflow

The verification workflow runs headless checks. The manual draft workflow uses the protected tag for the approved version in Mai-kun/Koma for promotions and protected dev for rehearsals. There is no tag creation, automatic publication, private signing key or personal access token in the workflow. Hosted jobs have separate resource controls. Windows uses a pinned Rust version, hashed development archives and a fresh prefix. Ubuntu uses release-specific distribution packages. Record upstream package changes and runner image versions. Pinning inputs does not establish byte-identical rebuilds.

1. Protect release tags and the workflow branch. Require independent reviewers and restrict deployment tags in both koma-provenance and koma-draft. The repository must be public and eligible for GitHub Artifact Attestations before an authorized draft. Pin the reviewed public RSA XML as KOMA_UPDATE_PUBLIC_XML and its exact UTF-8 SHA-256 as KOMA_PUBLIC_SHA256. Never put private signing material in a checkout, variable, runner or client.
2. Select stable for regular releases. Use preview only for an authorized test tag. A dry run uploads no release artifacts. Before an authorized draft, set KOMA_CLEARED_REVISION to the independently cleared full commit and require a protected tag. Actions artifact access on a public repository is a distribution boundary. Never enable this for an internal-only package. For an authorized draft, inspect that exact run’s artifacts while the write job waits for review. Check revision, dependency hashes, portable and installer contents, setup and recovery tests, public-key fingerprint and notices. Do not reuse approvals across rebuilds.
3. Bind the independent review to the full SHA-256 of SHA256SUMS.txt using the koma-provenance environment secret KOMA_APPROVED_SUMS_SHA256. Approve only that protected deployment. An isolated GitHub-hosted job uses actions/attest to attest the reviewed setup. Require independent [installer verification](#installer-provenance) before approving the offline signing request.
4. In the approved Windows signing account outside CI, sign the exact update-manifest.json bytes using RSA PKCS#1 v1.5 with SHA-256. Set the environment secrets KOMA_MANIFEST_SIGNATURE to the detached signature in base64 and KOMA_APPROVED_SUMS_SHA256 to the reviewed SHA-256 of SHA256SUMS.txt before approving that job. Both values are bound to these inputs. The draft job checks them again, adds update-manifest.sig and its digest, and uses the job token to create a draft only. It never runs project binaries. Remove or replace approvals for the next run.
5. Recheck the draft download independently before publication. The write job requires a matching attestation before draft creation. Recheck the anonymous download immediately after publication and before client acceptance. Evaluate [immutable releases](https://docs.github.com/en/code-security/concepts/supply-chain-security/immutable-releases) as an additional protection.

Every release must provide the versioned x64 installer and portable ZIP, checksums, notices, release notes, update-manifest.json and its raw update-manifest.sig. Keep source and other required redistribution material equally accessible. A release without authenticated update metadata is ineligible, even if a manual install works. The workflow must exist on the default branch. Verify the environment actually enforces approval, authorized tags and separate deployment review before enabling writes. If unavailable, keep writes disabled and resolve review controls before proceeding. Recheck the live tag target and every asset before publication. Test published RC1 on an independent Windows client before publishing RC2, then require [the installed production gate](TESTING.md#windows-release-gates).

## Current signing identity

The owner approved a Windows current-user signing-only RSA-3072 CNG key. Its private component stays non-exportable under the authorized account. The application contains only the public verification material, embedded in KomaUpdate.exe. The exact canonical XML in packaging/windows/update-public.xml has SHA-256 `b080cbbe003ad7d727f38107575a57f94b804f5730ef66a32966b8fec965d02d`. Independently compare this fingerprint with the owner-controlled enrollment record. A process running as the same user may still be able to request signatures. Keep untrusted programs off this account during review. Never copy key material to a runner. Do not generate a key per release.

Use PowerShell 7.4 or newer. The operator verifies the exact signed inputs and uses an independently reviewed checkout of the signing script. A SelfTest generates a disposable in-memory key. The following operator commands illustrate the boundary. Provision is a one-time ceremony already completed. Do not repeat it.

```powershell
./scripts/sign_update.ps1 -Action SelfTest
# Only after independent binary clearance, exact digest approval and signing authorization.
./scripts/sign_update.ps1 -Action Sign -KeyName Koma-Update-Production-01 -ApproveProduction -Directory $absoluteDraft -Version $version -Revision $commit -PublicSha256 $enrolledPin -ReviewedSha256 $approvedListDigest
./scripts/sign_update.ps1 -Action Verify -PublicXml $trustedAbsoluteXml -Directory $absoluteDraft -Version $version -Revision $commit -PublicSha256 $enrolledPin
```

Sign authenticates the exact nine-field UTF-8 manifest with LF termination, checked against the installer, its architecture and reviewed artifact list. Verify again from an independent location using the original trusted public key. The first installer requires independent GitHub build provenance verification under the policy below.

For planned rotation ship a bridge signed under the old identity with a reviewed replacement verifier and fingerprint, then switch signers. Clients skipping the bridge require an independently authenticated new installer. Loss of this non-exportable key may also require fresh manual bootstrap. For compromise halt publication, revoke affected access, warn users and distribute a new trusted baseline independently. A replacement signed only with the compromised key cannot restore trust. A valid attestation cannot replace the signed update manifest.

## Installer provenance

Use [GitHub Artifact Attestations](https://docs.github.com/en/actions/how-tos/secure-your-work/use-artifact-attestations/use-artifact-attestations) for initial installer authentication. Only Mai-kun/Koma, .github/workflows/release.yml on a GitHub-hosted runner and the exact approved tag and commit qualify. The separate attestation job alone may request an OIDC token and write attestations. Never run candidate code there. Review that workflow's source at the full commit before allowing a deployment. Require the same approved checksums in both protected environments. Confirm approvals apply only to this run and retire them afterward.

An independent reviewer on a separate machine obtains the version, full commit and installer SHA-256 from the approved review record. Do not populate them from the downloaded release itself. Use a reviewed copy of scripts/verify_installer.ps1 with a trusted [GitHub CLI](https://cli.github.com/manual/gh_attestation_verify) supporting source and signer digest checks.

```powershell
./scripts/verify_installer.ps1 -Installer $download -Version $version -Revision $commit -ApprovedSha256 $installerHash
```

Record the successful verification, artifact digest, run and attestation links. Repeat for the exact downloaded draft asset and anonymous release asset, with no change of bytes between checks. If any check fails or the expected release cannot be verified, stop distribution. The release manager verifies the installer on behalf of ordinary recipients. They can compare the official release name and hash against the approved record and inspect the repository's attestation page. A filename or checksum alone does not authenticate a local copy. Verification of a particular download requires checking that copy. No release verifier, GitHub credentials or CLI is installed on user machines.

The 0.1.1 installers have no Authenticode signature. SmartScreen may warn and [Smart App Control](https://support.microsoft.com/en-us/windows/what-is-smart-app-control-285ea03d-fa88-4d56-882e-6698afdb7003) can block unsigned software. Stop on a warning or block. Never override Windows security. Record restrictions on the tested Windows configurations. Commercial signing is not a first-preview requirement.

### Future free signing

[SignPath Foundation terms](https://signpath.org/terms) require a maintained, documented, already released OSS project and impose restrictions on licensing, build provenance and signing upstream components. Before any future application review the software bill of materials, third-party DLL treatment, project ownership and required signing controls with the Foundation. No acceptance, free certificate or signing permission is assumed. Do not submit applications, transfer packages or buy services without separate authorization. Future code signing must occur before packaging hashes, provenance and manifest signing.


## Controlled native release

Review [Windows codec scope](WINDOWS_CODECS.md) against the actual enabled-feature lists, PE audit and corresponding source before setting KOMA_CLEARED_REVISION. The current reference profile includes independent AVC, HEVC and AAC implementations. A narrower approval cannot cover this profile. Clear only a protected version tag build of the precise reviewed commit. Production signing remains outside Actions.

The six reviewed files are setup, portable ZIP, source ZIP, THIRD-PARTY-NOTICES.txt, NOTES.md and update-manifest.json. The source ZIP must have the same commit, source tar comment, target, PE closure, notices and SBOM. Its internal manifest hashes every native and Rust archive. Supply it with equivalent access alongside the binaries, including any subsequently distributed rebuilds. Keep the final checksums and detached signature too. Initial installer verification still requires the separate GitHub attestation.

The promotion profile is system. Keep KOMA_CLEARED_REVISION unset for rehearsals. Verify codec-audit.json against the DLLs extracted from the candidate and inspect both avcodec registries. Verify that Cargo resolved no symphonia-codec-aac and that the source kit reproduces the adapter additions and contains the corresponding license texts. Qualify an installation with the intended Windows prerequisites before enabling distribution. Do not sign a diagnostic manifest or publish a local rebuild in place of the attested artifact.
