#!/usr/bin/env bash
# Installs sameframe into this distribution: the compositor, the benchmark, the
# patched Mesa, the launchers and the sameframefd kernel module.
# `sameframe install` runs it; by hand:
#   wsl -u root --exec bash scripts/guest/install.sh
#
# With prebuilt/ beside scripts/ (a release), nothing is compiled unless the WSL
# kernel differs from the prebuilt module's.
set -euo pipefail

if ((EUID != 0)); then
	exec sudo bash "$0" "$@"
fi

root=$(cd "$(dirname "$0")/../.." && pwd)
here=$root/scripts/guest
prebuilt=$root/prebuilt
release=$(uname -r)
export DEBIAN_FRONTEND=noninteractive

# Builds run as the normal user, so that the caches stay theirs.
as_user() {
	local user=${SUDO_USER:-$(id -nu 1000)}
	runuser -l "$user" -c "$1"
}
user_home() {
	getent passwd "${SUDO_USER:-$(id -nu 1000)}" | cut -d: -f6
}

module=$prebuilt/modules/$release/sameframefd.ko
if [[ ! -e $module ]]; then
	echo "building the kernel module for $release (the first time takes 20 minutes or more)"
	bash "$here/build-kmod.sh" --packages
	as_user "bash '$here/build-kmod.sh'"
	module=$(user_home)/.cache/sameframe/kmod/module/sameframefd.ko
fi

if [[ -d $prebuilt ]]; then
	compositor=$prebuilt/sameframe-compositor
	bench=$prebuilt/sameframe-bench
	apt-get update
	apt-get install -y libdrm2 libegl1 libexpat1 libgbm1 libgles2 libsensors5 libstdc++6 \
		libwayland-client0 libwayland-egl1 libwayland-server0 libx11-xcb1 libxcb-dri3-0 \
		libxcb-present0 libxcb-randr0 libxcb-shm0 libxcb-sync1 libxcb-xfixes0 libxkbcommon0 \
		libxshmfence1 libzstd1 xkb-data
	rm -rf /opt/sameframe-mesa
	tar -xzf "$prebuilt/sameframe-mesa.tar.gz" -C /opt --no-same-owner
else
	stamp=$(cat "$root"/mesa/*.patch "$root"/crates/compositor/protocols/*.xml "$here/build-mesa.sh" | sha256sum)
	if [[ $(cat /opt/sameframe-mesa/.stamp 2>/dev/null) != "$stamp" ]]; then
		bash "$here/build-mesa.sh"
		echo "$stamp" >/opt/sameframe-mesa/.stamp
	fi
	if ! as_user 'command -v cargo' >/dev/null; then
		echo "Rust is missing in this distribution: install it from https://rustup.rs" >&2
		exit 1
	fi
	as_user "cd '$root' && CARGO_TARGET_DIR=\$HOME/.cache/sameframe/target cargo build --release -p sameframe-compositor -p sameframe-bench"
	compositor=$(user_home)/.cache/sameframe/target/release/sameframe-compositor
	bench=${compositor%/*}/sameframe-bench
fi

install -D -m 755 "$compositor" /opt/sameframe/bin/sameframe-compositor
install -D -m 755 "$bench" /opt/sameframe/bin/sameframe-bench
install -D -m 644 "$here/mesa-env" /opt/sameframe/bin/mesa-env
install -D -m 755 "$here/compositor-launch" /opt/sameframe/bin/compositor-launch
install -D -m 755 "$here/sameframe-run" /usr/local/bin/sameframe-run

# Not /lib/modules: that is an overlay that loses writes on WSL.
installed=/usr/local/lib/sameframefd/$release/sameframefd.ko
changed=0
cmp -s "$module" "$installed" || changed=1
install -D -m 644 "$module" "$installed"
install -D -m 644 "$here/sameframefd.service" /etc/systemd/system/sameframefd.service
systemctl daemon-reload
systemctl enable sameframefd.service
# Replace a loaded module so an update takes effect now.
if ((changed)) && [[ -d /sys/module/sameframefd ]] && ! rmmod sameframefd; then
	echo "sameframefd is in use: the new build loads after wsl --shutdown" >&2
fi
systemctl restart sameframefd.service
echo "installed"
