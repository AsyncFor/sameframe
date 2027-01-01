#!/usr/bin/env bash
# Builds the compositor as the normal user, then installs it, the launchers and
# the wslgfd module system wide. Run as root, after build-kmod.sh:
#   wsl -u root --exec bash scripts/guest/install.sh
set -euo pipefail

if ((EUID != 0)); then
	exec sudo bash "$0" "$@"
fi

repo=$(cd "$(dirname "$0")/../.." && pwd)
user=${SUDO_USER:-$(id -nu 1000)}
home=$(getent passwd "$user" | cut -d: -f6)
release=$(uname -r)
module=$home/.cache/wslg-rs/kmod/module/wslgfd.ko

if [[ ! -e $module ]]; then
	echo "$module is missing: run scripts/guest/build-kmod.sh first" >&2
	exit 1
fi

runuser -l "$user" -c "cd '$repo' && CARGO_TARGET_DIR=\$HOME/.cache/wslg-rs/target cargo build --release -p wslg-compositor"

install -D -m 755 "$home/.cache/wslg-rs/target/release/wslg-compositor" /opt/wslg-rs/bin/wslg-compositor
install -D -m 644 "$repo/scripts/guest/mesa-env" /opt/wslg-rs/bin/mesa-env
install -D -m 755 "$repo/scripts/guest/compositor-launch" /opt/wslg-rs/bin/compositor-launch
install -D -m 755 "$repo/scripts/guest/wslg-run" /usr/local/bin/wslg-run

# Not /lib/modules: that is an overlay that loses writes on WSL.
installed=/usr/local/lib/wslgfd/$release/wslgfd.ko
changed=0
cmp -s "$module" "$installed" || changed=1
install -D -m 644 "$module" "$installed"
install -D -m 644 "$repo/scripts/guest/wslgfd.service" /etc/systemd/system/wslgfd.service
systemctl daemon-reload
systemctl enable wslgfd.service
# Replace a loaded module so an update takes effect now.
if ((changed)) && [[ -d /sys/module/wslgfd ]] && ! rmmod wslgfd; then
	echo "wslgfd is in use: the new build loads after wsl --shutdown" >&2
fi
systemctl restart wslgfd.service
echo "installed"
