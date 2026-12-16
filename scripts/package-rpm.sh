#!/bin/sh
# Construye un .rpm Fedora en dist/. Necesita rpm-build (sudo dnf install
# rpm-build). El paquete es binario simple; no instala PipeWire/portal. En
# Wayland el portal pide el permiso de captura al usuario.
set -eu
cd "$(dirname "$0")/.."

if ! command -v rpmbuild >/dev/null 2>&1; then
	echo "Falta rpmbuild. En Fedora: sudo dnf install rpm-build" >&2
	exit 1
fi

cargo build --release
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
ARCH=$(uname -m)
TOP=dist/rpm
SPEC=$TOP/SPECS/midulive.spec
DESKTOP=$TOP/SOURCES/midulive.desktop

mkdir -p "$TOP/BUILD" "$TOP/BUILDROOT" "$TOP/RPMS" "$TOP/SOURCES" "$TOP/SPECS" "$TOP/SRPMS" dist

cat > "$DESKTOP" <<'EOF'
[Desktop Entry]
Type=Application
Name=Midulive
Comment=Live streaming studio
Exec=midulive
Icon=midulive
Terminal=false
Categories=AudioVideo;Video;
StartupNotify=true
EOF

cat > "$SPEC" <<EOF
Name: midulive
Version: $VERSION
Release: 1%{?dist}
Summary: Live streaming studio
License: GPL-3.0-only
URL: https://github.com/midudev/midulive
Source0: midulive.desktop
Requires: hicolor-icon-theme
Recommends: xdg-desktop-portal
Recommends: pipewire
Recommends: wireplumber
Recommends: ffmpeg

%global debug_package %{nil}
%global __os_install_post %{nil}

%description
Midulive composes scenes, streams to RTMP destinations and records locally.
Linux Wayland capture uses xdg-desktop-portal/PipeWire; X11 uses direct capture.

%install
install -Dm755 %{midulive_root}/target/release/midulive %{buildroot}%{_bindir}/midulive
install -Dm644 %{SOURCE0} %{buildroot}%{_datadir}/applications/midulive.desktop
install -Dm644 %{midulive_root}/docs/icon.png %{buildroot}%{_datadir}/icons/hicolor/256x256/apps/midulive.png
for file in LICENSE NOTICE.md TRADEMARKS.md THIRD_PARTY_LICENSES.md; do
	install -Dm644 "%{midulive_root}/\$file" "%{buildroot}%{_datadir}/licenses/midulive/\$file"
done

%files
%{_bindir}/midulive
%{_datadir}/applications/midulive.desktop
%{_datadir}/icons/hicolor/256x256/apps/midulive.png
%{_datadir}/licenses/midulive/LICENSE
%{_datadir}/licenses/midulive/NOTICE.md
%{_datadir}/licenses/midulive/TRADEMARKS.md
%{_datadir}/licenses/midulive/THIRD_PARTY_LICENSES.md
EOF

rpmbuild -bb \
	--define "_topdir $PWD/$TOP" \
	--define "midulive_root $PWD" \
	--target "$ARCH" \
	"$SPEC"

RPM=$(find "$TOP/RPMS" -name 'midulive-*.rpm' | head -1)
OUT=dist/Midulive-$VERSION-linux-$ARCH.rpm
cp "$RPM" "$OUT"
(cd dist && sha256sum "$(basename "$OUT")" > "$(basename "$OUT").sha256")
echo "Listo: $OUT"
echo "Instalar: sudo dnf install ./$OUT"
