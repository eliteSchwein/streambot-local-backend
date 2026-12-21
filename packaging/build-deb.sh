#!/usr/bin/env bash
set -euo pipefail

PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$PROJECT_ROOT"

PACKAGE=streambot-backend
BINARY_NAME=streambot-local-backend
VERSION="${VERSION:-$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["package"]["version"])')}"
DISTRO="${DISTRO:-$(. /etc/os-release && printf '%s' "$VERSION_CODENAME")}"
ARCH="$(dpkg --print-architecture)"
OUT_DIR="${OUT_DIR:-$PROJECT_ROOT/dist-artifacts}"

cargo build --locked --release
BINARY="$(realpath "${CARGO_TARGET_DIR:-target}/release/$BINARY_NAME")"

PACKAGE_ROOT="$(mktemp -d)"
trap 'rm -rf "$PACKAGE_ROOT"' EXIT

mkdir -p "$PACKAGE_ROOT/DEBIAN" "$PACKAGE_ROOT/debian" "$PACKAGE_ROOT/usr/bin"
# dpkg-shlibdeps needs a source control file to resolve the binary's Debian dependencies.
cat > "$PACKAGE_ROOT/debian/control" <<EOF
Source: $PACKAGE
Section: net
Priority: optional
Maintainer: Thomas Ludwig

Package: $PACKAGE
Architecture: any
Description: Streambot local backend
EOF
SHLIBS="$(cd "$PACKAGE_ROOT" && dpkg-shlibdeps -O -e"$BINARY")"
rm "$PACKAGE_ROOT/debian/control"
rmdir "$PACKAGE_ROOT/debian"

cat > "$PACKAGE_ROOT/DEBIAN/control" <<EOF
Package: $PACKAGE
Version: $VERSION
Section: net
Priority: optional
Architecture: $ARCH
Maintainer: Thomas Ludwig
Depends: ${SHLIBS#shlibs:Depends=}, ca-certificates
Recommends: redis-server
Description: Streambot local backend
 Backend for the Streambot admin panel, touch interface and overlays.
EOF

LIB_DIR="$PACKAGE_ROOT/usr/lib/$PACKAGE"
install -Dm755 "$BINARY" "$LIB_DIR/bin/$BINARY_NAME"
ln -s "../lib/$PACKAGE/bin/$BINARY_NAME" "$PACKAGE_ROOT/usr/bin/$BINARY_NAME"
cp -R scripts meta "$LIB_DIR/"
install -Dm644 .env.example "$PACKAGE_ROOT/usr/share/doc/$PACKAGE/backend.env.example"
install -Dm644 LICENSE "$PACKAGE_ROOT/usr/share/doc/$PACKAGE/copyright"

ARTIFACT="$OUT_DIR/${PACKAGE}_${VERSION}.${DISTRO}_${ARCH}"
install -Dm755 "$BINARY" "$ARTIFACT"
dpkg-deb --root-owner-group --build "$PACKAGE_ROOT" "$ARTIFACT.deb"
