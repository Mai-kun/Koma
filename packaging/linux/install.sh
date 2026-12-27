#!/bin/sh
# Run from the root of the source tree. Stage only into a new directory.
set -eu
test "$#" -eq 2 || { echo "usage: install.sh DESTDIR BIN" >&2; exit 2; }
case "$1" in /*) ;; *) echo "Use an absolute staging path" >&2; exit 2;; esac
test -x "$2"
mkdir -- "$1"
usr=$1/usr
id=org.koma.Koma
install -Dm755 -- "$2" "$usr/bin/koma"
install -Dm644 packaging/linux/$id.desktop "$usr/share/applications/$id.desktop"
install -Dm644 packaging/assets/Koma.svg "$usr/share/icons/hicolor/scalable/apps/$id.svg"
install -Dm644 LICENSE "$usr/share/licenses/koma/LICENSE"
install -Dm644 patches/winit/LICENSE "$usr/share/licenses/koma/winit-LICENSE"
install -Dm644 README.md "$usr/share/doc/koma/README.md"
install -m644 docs/CONFIGURATION.md docs/VIDEO_EXPORT.md docs/LICENSE_REVIEW.md "$usr/share/doc/koma/"
