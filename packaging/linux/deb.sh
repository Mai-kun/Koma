#!/bin/sh
# Ubuntu 24.04 amd64 internal candidate. No maintainer scripts or system writes.
set -eu
test "$#" -eq 4 || { echo "usage: deb.sh DESTDIR BIN FULLREV ABSOLUTE.deb" >&2; exit 2; }
test "$(dpkg --print-architecture)" = amd64
case "$3" in *[!0-9a-f]*) exit 2;; esac
test "${#3}" -eq 40
case "$4" in /*.deb) ;; *) exit 2;; esac
version=$(sed -En 's/^version = "([0-9]+\.[0-9]+\.[0-9]+)(-rc\.[0-9]+)?"[[:space:]]*$/\1\2/p' Cargo.toml | head -1 | sed 's/-rc/~rc/')
test -n "$version" || { echo "Expected stable or RC Cargo package version" >&2; exit 1; }
sh packaging/linux/install.sh "$1" "$2"
work=$(mktemp -d -- "$(dirname "$4")/.koma-deb-XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/debian" "$1/DEBIAN"
printf 'Source: koma\n\nPackage: koma\nArchitecture: amd64\n' > "$work/debian/control"
deps=$(cd "$work" && dpkg-shlibdeps -O -e"$1/usr/bin/koma")
case "$deps" in shlibs:Depends=?*) ;; *) exit 1;; esac
cat > "$1/DEBIAN/control" <<EOF
Package: koma
Version: $version+git$3
Architecture: amd64
Section: video
Priority: optional
Maintainer: Koma internal builds <internal@example.invalid>
Depends: ${deps#shlibs:Depends=}, libgl1, libegl1, libxkbcommon0, libxkbcommon-x11-0, libx11-6, libx11-xcb1, libxcursor1, libxrandr2, libxi6, libwayland-client0, hicolor-icon-theme
Recommends: libasound2-plugins, zenity | kdialog | libgtk-3-0t64, xdg-utils
Suggests: wl-clipboard, xclip, ffmpeg
Description: Koma local media player and editor (internal test candidate)
EOF
dpkg-deb --root-owner-group -Zxz -z2 --build "$1" "$work/koma.deb"
ln -T -- "$work/koma.deb" "$4"
