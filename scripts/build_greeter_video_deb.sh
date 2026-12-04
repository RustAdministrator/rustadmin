#!/usr/bin/env bash
set -euo pipefail
umask 022

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
dist_dir="${RUSTADMIN_LINUX_DIST_DIR:-$repo_root/dist/linux}"
shell_version="$(dpkg-query -W -f='${Version}' gnome-shell)"
shell_library="$(dpkg-query -L gnome-shell | sed -n '/\/libshell-[0-9]*\.so$/p')"
version="$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "${repo_root}/Cargo.toml" | head -n 1)"
revision="$(tr -d '[:space:]' < "${repo_root}/rustadmin_revision.txt")"
if [[ -z "$version" || -z "$revision" ]]; then
    echo "Missing RustAdmin version or revision" >&2
    exit 1
fi
app_version="${version}.${revision}"
arch="$(dpkg --print-architecture)"
pkg="$(mktemp -d)"
trap 'rm -rf -- "$pkg"' EXIT
chmod 0755 "$pkg"
runtime="/usr/lib/rustadmin-greeter-video"
root_runtime="${pkg}${runtime}"
unit_dropin="${pkg}/usr/lib/systemd/user/org.gnome.Shell@gdm.service.d"

install -d "$root_runtime" "$unit_dropin" "${pkg}/DEBIAN" "$dist_dir"
install -m644 "${repo_root}/res/gnome-greeter/capture.js" "${repo_root}/res/gnome-greeter/input.js" "$root_runtime/"
gresource extract "$shell_library" /org/gnome/shell/ui/main.js > "$root_runtime/main.js"
python3 - "$root_runtime/main.js" <<'PY'
from pathlib import Path
import sys

path = Path(sys.argv[1])
source = path.read_text()
anchor = "        LoginManager.registerDisplayWithGDM();\n"
if source.count(anchor) != 1:
    raise SystemExit("Unsupported GNOME Shell greeter startup layout")
hook = """\
        if (sessionMode.isGreeter && !global.backend.is_headless()) {
            import('file:///usr/lib/rustadmin-greeter-video/capture.js')
                .then(module => {
                    rustadminGreeterVideo = module.start(layoutManager, sessionMode, screenShield, inputMethod);
                })
                .catch(error => logError(error, 'RustAdmin greeter startup'));
        }
"""
declarations = "let _remoteAccessInhibited = false;\n"
if source.count(declarations) != 1:
    raise SystemExit("Unsupported GNOME Shell remote access layout")
path.write_text(source.replace(anchor, anchor + hook).replace(
    declarations, declarations + "let rustadminGreeterVideo;\n"))
PY

cat > "${root_runtime}/launch" <<EOF
#!/bin/sh
if [ "\$(dpkg-query -W -f='\${Version}' gnome-shell)" = '$shell_version' ]; then
    export G_RESOURCE_OVERLAYS=/org/gnome/shell/ui/main.js=$runtime/main.js
fi
exec /usr/bin/gnome-shell --mode=gdm
EOF
chmod 0755 "${root_runtime}/launch"
cat > "${unit_dropin}/50-rustadmin-video.conf" <<EOF
[Service]
ExecStart=
ExecStart=$runtime/launch
EOF
cat > "${pkg}/DEBIAN/control" <<EOF
Package: rustadmin-greeter-video
Version: $app_version
Architecture: $arch
Maintainer: RustAdministrator
Depends: gnome-shell, rustadmin (>= $app_version)
Description: Experimental RustAdmin remote access for the physical GNOME greeter
 Installs an opt-in GNOME Shell greeter companion for RustAdmin.
EOF

dpkg-deb --build --root-owner-group "$pkg" "$dist_dir/rustadmin-greeter-video_${app_version}_${arch}.deb"
