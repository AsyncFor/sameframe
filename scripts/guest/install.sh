#!/usr/bin/env bash
# Builds the compositor as the normal user, then installs it, the launchers and
# the sameframefd module system wide. Run as root, after build-kmod.sh:
#   wsl -u root --exec bash scripts/guest/install.sh
set -euo pipefail

if ((EUID != 0)); then
	exec sudo bash "$0" "$@"
fi

repo=$(cd "$(dirname "$0")/../.." && pwd)
user=${SUDO_USER:-$(id -nu 1000)}
home=$(getent passwd "$user" | cut -d: -f6)
release=$(uname -r)
module=$home/.cache/sameframe/kmod/module/sameframefd.ko

if [[ ! -e $module ]]; then
	echo "$module is missing: run scripts/guest/build-kmod.sh first" >&2
	exit 1
fi

runuser -l "$user" -c "cd '$repo' && CARGO_TARGET_DIR=\$HOME/.cache/sameframe/target cargo build --release -p sameframe-compositor"

install -D -m 755 "$home/.cache/sameframe/target/release/sameframe-compositor" /opt/sameframe/bin/sameframe-compositor
install -D -m 644 "$repo/scripts/guest/mesa-env" /opt/sameframe/bin/mesa-env
install -D -m 755 "$repo/scripts/guest/compositor-launch" /opt/sameframe/bin/compositor-launch
install -D -m 755 "$repo/scripts/guest/sameframe-run" /usr/local/bin/sameframe-run

# Not /lib/modules: that is an overlay that loses writes on WSL.
installed=/usr/local/lib/sameframefd/$release/sameframefd.ko
changed=0
cmp -s "$module" "$installed" || changed=1
install -D -m 644 "$module" "$installed"
install -D -m 644 "$repo/scripts/guest/sameframefd.service" /etc/systemd/system/sameframefd.service
systemctl daemon-reload
systemctl enable sameframefd.service
# Replace a loaded module so an update takes effect now.
if ((changed)) && [[ -d /sys/module/sameframefd ]] && ! rmmod sameframefd; then
	echo "sameframefd is in use: the new build loads after wsl --shutdown" >&2
fi
systemctl restart sameframefd.service
echo "installed"
