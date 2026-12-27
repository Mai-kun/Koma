# Release controls

Public release is blocked. The owner has authorized local candidates only. Resolve [licensing](LICENSE_REVIEW.md), signing, repository access, compatibility, clean-machine acceptance and installer recovery first. No remote change follows from a local build. The internal candidate messages and public-distribution flag must be reviewed before shipping.

## Local verification

Use [BUILDING.md](../BUILDING.md) and [DISTRIBUTION.md](DISTRIBUTION.md). Only the package version in Cargo.toml determines the client version. Do not promote two different builds under one SemVer. Use a strictly increasing version for each upgrade, a prerelease suffix for preview and the corresponding v-prefixed tag. Build metadata does not change precedence.

Run scripts/release_manifest.py with the candidate directory, a fresh output directory, full revision, channel and matching tag argument. This is a packaging step subject to local admission. It creates versioned copies of setup and portable ZIP, notices, notes, checksums and update-manifest.json. The script does not sign. Verify the installer payload independently against the portable manifest. A correct digest alone cannot authorize an installation.

## Manual GitHub workflow

The verification workflow runs headless checks. The draft workflow is manual, on an existing owner-approved version tag in Mai-kun/Koma. No tag creation, automatic publication, signing service or stored personal access token is involved. Hosted jobs have separate resource controls. Windows uses a pinned Rust version, hashed development archives and a fresh prefix. Ubuntu uses release-specific distribution packages. Record upstream package changes and runner image versions. Pinning inputs does not establish byte-identical rebuilds.

1. Protect release tags and the workflow branch. Require independent reviewers and restrict deployment tags in the koma-draft environment. Pin the reviewed public RSA XML as KOMA_UPDATE_PUBLIC_XML and its exact UTF-8 SHA-256 as KOMA_PUBLIC_SHA256. Never put private signing material in a checkout, variable, runner or client.
2. Select stable or preview. Without draft authorization the read-only build prepares inputs only. For an authorized draft, inspect that exact run’s artifacts while the write job waits for review. Check revision, dependency hashes, portable and installer contents, setup and recovery tests, public-key fingerprint and notices. Do not reuse approvals across rebuilds.
3. On a separately controlled offline signer, sign the exact update-manifest.json bytes using RSA PKCS#1 v1.5 with SHA-256. Set the environment secrets KOMA_MANIFEST_SIGNATURE to the detached signature in base64 and KOMA_APPROVED_SUMS_SHA256 to the reviewed SHA-256 of SHA256SUMS.txt before approving that job. Both values are bound to these inputs. The draft job checks them again, adds update-manifest.sig and its digest, and uses the job token to create a draft only. It never runs project binaries. Remove or replace approvals for the next run.
4. Verify the downloadable assets and the installed update path independently before any separate owner decision to publish. Check [immutable releases](https://docs.github.com/en/code-security/concepts/supply-chain-security/immutable-releases) and artifact attestation availability for the repository’s plan. Neither feature is assumed enabled or used as a substitute for client verification.

Keep the private key offline with restricted operators, audited backups and a documented loss procedure. Rotate by delivering a reviewed bridge release under the old key that embeds the new public key, and ensure clients receive it before switching signers. Clients that skip the bridge require an independently verified manual installer. For suspected compromise stop releases, revoke access, notify users and bootstrap a fresh client through a separately authenticated channel. Do not trust a replacement key delivered solely by the compromised channel.
