#!/usr/bin/env bash
#
# Build a Debian (.deb) package for safari-browser.
#
# Usage:  packaging/build-deb.sh
# Output: dist/safari-browser_<version>_<arch>.deb
#
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
cd "$ROOT"

PKG="safari-browser"
BIN="target/release/$PKG"
VERSION="$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"([^"]+)".*/\1/')"
ARCH="$(dpkg --print-architecture)"
MAINTAINER="Safari para Linux <builder@localhost>"

echo ">> safari-browser $VERSION ($ARCH)"

# 1. Release binary --------------------------------------------------------
echo ">> Building release binary..."
cargo build --release
test -x "$BIN" || { echo "!! binary not found: $BIN"; exit 1; }

# 2. Staging tree ----------------------------------------------------------
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

install -Dm0755 "$BIN"             "$STAGE/usr/bin/$PKG"
install -Dm0644 "$HERE/$PKG.desktop" "$STAGE/usr/share/applications/$PKG.desktop"

# Icon: a 512px PNG master, plus the standard theme sizes generated from it.
ICON_SRC="$HERE/$PKG.png"
if command -v magick >/dev/null 2>&1; then CONV="magick"
elif command -v convert >/dev/null 2>&1; then CONV="convert"
else CONV=""; fi
for S in 16 24 32 48 64 128 256; do
    DESTP="$STAGE/usr/share/icons/hicolor/${S}x${S}/apps/$PKG.png"
    mkdir -p "$(dirname "$DESTP")"
    if [ -n "$CONV" ]; then
        "$CONV" "$ICON_SRC" -resize "${S}x${S}" "$DESTP"
    fi
done
install -Dm0644 "$ICON_SRC" "$STAGE/usr/share/icons/hicolor/512x512/apps/$PKG.png"
find "$STAGE/usr/share/icons" -type f -name '*.png' -exec chmod 0644 {} +

# 3. Dependencies ----------------------------------------------------------
# Prefer dpkg-shlibdeps (exact, versioned, correct names incl. t64); fall back
# to resolving each linked library to its providing package; else a safe list.
echo ">> Resolving runtime dependencies..."
DEPS=""
if command -v dpkg-shlibdeps >/dev/null 2>&1; then
  W="$(mktemp -d)"
  mkdir -p "$W/debian"
  printf 'Source: %s\nPackage: %s\nArchitecture: any\n' "$PKG" "$PKG" > "$W/debian/control"
  cp "$BIN" "$W/$PKG"
  DEPS="$(cd "$W" && dpkg-shlibdeps -O "$PKG" 2>/dev/null | sed -E 's/^shlibs:Depends=//' || true)"
  rm -rf "$W"
fi
if [ -z "$DEPS" ]; then
  echo ">> dpkg-shlibdeps unavailable; resolving via ldd + dpkg -S..."
  DEPS="$(ldd "$BIN" | awk '{print $3}' | grep '^/' | sort -u | while read -r lib; do
            dpkg -S "$(readlink -f "$lib")" 2>/dev/null | cut -d: -f1
          done | sort -u | paste -sd ', ' || true)"
fi
if [ -z "$DEPS" ]; then
  DEPS="libc6, libgtk-3-0, libwebkit2gtk-4.1-0, libglib2.0-0"
fi
echo "   Depends: $DEPS"

# 4. Control files ---------------------------------------------------------
INSTALLED_KB="$(du -ks "$STAGE/usr" | cut -f1)"
mkdir -p "$STAGE/DEBIAN"
cat > "$STAGE/DEBIAN/control" <<EOF
Package: $PKG
Version: $VERSION
Section: web
Priority: optional
Architecture: $ARCH
Depends: $DEPS
Maintainer: $MAINTAINER
Installed-Size: $INSTALLED_KB
Description: Navegador web ligero tipo Safari para Linux
 Un navegador inspirado en Safari, construido con Rust, GTK3 y WebKit2GTK.
 Incluye navegacion por pestanas, navegacion privada, perfiles, grupos de
 pestanas, proteccion contra rastreadores (ITP, cookies de terceros,
 limpieza de URLs, HTTPS automatico) y una pagina de inicio personalizable.
EOF

# Refresh the desktop/icon caches after install and removal.
cat > "$STAGE/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "configure" ]; then
    update-desktop-database -q /usr/share/applications 2>/dev/null || true
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor 2>/dev/null || true
fi
exit 0
EOF

cat > "$STAGE/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "remove" ] || [ "$1" = "purge" ]; then
    update-desktop-database -q /usr/share/applications 2>/dev/null || true
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor 2>/dev/null || true
fi
exit 0
EOF

chmod 0755 "$STAGE/DEBIAN/postinst" "$STAGE/DEBIAN/postrm"

# 5. Build the package -----------------------------------------------------
mkdir -p "$ROOT/dist"
OUT="$ROOT/dist/${PKG}_${VERSION}_${ARCH}.deb"
echo ">> Building $OUT ..."
dpkg-deb --root-owner-group --build "$STAGE" "$OUT" >/dev/null

echo ">> Done:"
ls -lh "$OUT"
