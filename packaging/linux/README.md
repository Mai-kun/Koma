# Linux x86_64 internal candidates

These are local evaluation builds. Koma uses GPL-3.0-only. Redistribution review remains open. See the [license review](../../docs/LICENSE_REVIEW.md). No public metadata feed, AppImage or universal Linux ABI is supplied. The recipes use system libraries, including the graphics stack. Rebuild on the intended distribution. Use a current Rust compiler and the [native prerequisites](../../BUILDING.md). Install a suitable GPU driver, fonts and an ALSA endpoint. Optional CLI export requires compatible FFmpeg tools. The desktop entry accepts one local file and registers a subset of the router's MIME types without assigning defaults.

Run from the root of a clean checkout in a disposable Linux build environment. The commands below are native Linux examples. On the managed Windows workstation the lead wraps local WSL builds and package creation separately in BuildMgr with bounded Linux workers. Run Git and prebuilt smoke checks directly.

## Arch

Prepare a fresh working directory on a native Linux filesystem. The source tar has no prefix. Set the recipe version and hash from the same commit, then use an unprivileged builder with dependencies preinstalled.

```sh
set -eu
out=$(mktemp -d)
rev=$(git rev-parse HEAD)
version=$(git show HEAD:Cargo.toml | sed -En 's/^version = "([0-9]+\.[0-9]+\.[0-9]+)(-rc\.[0-9]+)?"$/\1\2/p' | head -1 | sed 's/-rc\./rc/')
test -n "$version"
git archive --format=tar --output="$out/koma-$rev.tar" "$rev"
digest=$(sha256sum "$out/koma-$rev.tar" | cut -d' ' -f1)
git show "$rev:packaging/linux/PKGBUILD" | sed "s/@VERSION@/$version/g;s/@REV@/$rev/g;s/@SHA256@/$digest/g" > "$out/PKGBUILD"
(cd "$out" && makepkg --cleanbuild)
```

Inspect the archive with `pacman -Qip` and `pacman -Qlp` before local installation with `pacman -U`. Remove with `pacman -R koma`. Revision hashes distinguish local builds and do not provide chronological upgrade ordering.

## Ubuntu 24.04 amd64

Use the native development packages plus dpkg-dev. Build and inspect on the target distribution so dpkg-shlibdeps can map linked libraries to installed packages. Keep the staging and output paths fresh. The archive is published by hard link on a filesystem that supports it.

```sh
set -eu
out=$(mktemp -d)
rev=$(git rev-parse HEAD)
cargo build --locked --release
sh packaging/linux/deb.sh "$out/root" target/release/media-player "$rev" "$out/koma-$rev.deb"
dpkg-deb --info "$out/koma-$rev.deb"
dpkg-deb --contents "$out/koma-$rev.deb"
dpkg-deb --extract "$out/koma-$rev.deb" "$out/extracted"
```

Use `apt install ./koma-REV.deb` in a disposable test system and `apt remove koma` to remove it. Check the installed desktop entry and icon, launch a synthetic local file, test clipboard and dialogs in an isolated session, and verify settings survive removal. User profiles remain outside the package. An extracted file tree alone cannot establish installation or desktop acceptance.

## Staging smoke check

For either system, pass an absolute fresh path and the prebuilt binary to `sh packaging/linux/install.sh DESTDIR BIN`. Check the installed ELF with `readelf -d DESTDIR/usr/bin/koma` and run `desktop-file-validate DESTDIR/usr/share/applications/org.koma.Koma.desktop` where available. For runtime checks export an absolute disposable `KOMA_HOME` and launch `DESTDIR/usr/bin/koma` with an absolute disposable fixture path, outside any development prefix.
