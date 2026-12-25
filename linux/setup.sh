#!/bin/bash
# setup.sh: turns a fresh Ubuntu 24.04 box into a benchmark machine, as root. Only for a box of its own (a Modal VM):
# it adds a user with full sudo, and the harness it serves moves app data and stops processes.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
user=${ADEMARK_RUN_USER:-ademark}
[ "$EUID" -eq 0 ] || { echo "setup.sh: run as root" >&2; exit 1; }
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends xvfb openbox x11-utils xclip dbus-x11 libatomic1 tesseract-ocr zsh lsof iproute2 \
  iptables dnsutils sudo git curl ca-certificates unzip xz-utils procps python3 fonts-dejavu-core fonts-liberation \
  libgtk-3-0t64 libnss3 libasound2t64 libgbm1 libsecret-1-0 libxss1 libnotify4 >/dev/null
id "$user" >/dev/null 2>&1 || useradd -m -s /bin/zsh "$user"
echo "$user ALL=(ALL) NOPASSWD: ALL" > /etc/sudoers.d/ademark; chmod 440 /etc/sudoers.d/ademark
home=$(getent passwd "$user" | cut -d: -f6)
# Electron keeps its data in ~/.config; the profiles name the Mac's folder.
install -d -o "$user" -g "$user" "$home/.config" "$home/Library" "$home/.local" "$home/.local/bin"
ln -sfn ../.config "$home/Library/Application Support"
chown -h "$user:$user" "$home/Library/Application Support"
# The login PATH every app and terminal gets. The harness resolves the agents through it.
echo "export PATH=\$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin" > /etc/zsh/zprofile
install -d /usr/local/libexec /Applications
install -m 755 "$here/ademark-machine" /usr/local/libexec/ademark-machine
ln -sf /usr/bin/Xvfb /usr/local/bin/WindowServer
install -d -m 700 -o "$user" -g "$user" "/run/user/$(id -u "$user")"
# Electron's sandbox needs user namespaces; the setuid helper covers kernels that refuse them.
echo "ready: $user, $home"
