#!/bin/bash
# Package a release build into /out (called from the ci/*.Dockerfile builds).
#   ci/package.sh linux | deb | windows
set -euo pipefail
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
out=/out
mkdir -p "$out"

case ${1:?target} in
linux)
    # tarball
    name="fastdiff-$version-x86_64-linux"
    mkdir -p "/tmp/$name"
    cp target/release/fastdiff README.md LICENSE-* packaging/fastdiff.desktop packaging/fastdiff.png "/tmp/$name/"
    tar -C /tmp -czf "$out/$name.tar.gz" "$name"
    # AppImage
    app=/tmp/AppDir
    mkdir -p "$app/usr/bin" "$app/usr/share/applications" "$app/usr/share/icons/hicolor/256x256/apps"
    cp target/release/fastdiff "$app/usr/bin/"
    cp packaging/fastdiff.desktop "$app/usr/share/applications/"
    cp packaging/fastdiff.desktop packaging/fastdiff.png "$app/"
    cp packaging/fastdiff.png "$app/usr/share/icons/hicolor/256x256/apps/"
    ln -s usr/bin/fastdiff "$app/AppRun"
    ARCH=x86_64 appimagetool --no-appstream "$app" "$out/fastdiff-$version-x86_64.AppImage"
    ;;
deb)
    . /etc/os-release
    # e.g. 0.1.0-1~debian13, 0.1.0-1~ubuntu24.04: one package per distribution release
    rev="1~$ID${VERSION_ID:-}"
    strip target/release/fastdiff
    cargo deb -p fastdiff --no-build --deb-revision "$rev" -o "$out/"
    ;;
windows)
    name="fastdiff-$version-x86_64-windows"
    mkdir -p "/tmp/$name"
    cp target/x86_64-pc-windows-gnu/release/fastdiff.exe README.md LICENSE-* "/tmp/$name/"
    (cd /tmp && zip -qr "$out/$name.zip" "$name")
    ;;
*)
    echo "unknown target $1" >&2; exit 1 ;;
esac
(cd "$out" && for f in *; do sha256sum "$f" > "$f.sha256"; done)
ls -la "$out"
