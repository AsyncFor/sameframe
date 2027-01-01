#!/usr/bin/env bash
# Builds Mesa with the patches in mesa/ into /opt/sameframe-mesa. The distribution's
# Mesa stays untouched. Run as root:
#   wsl -u root --exec bash scripts/guest/build-mesa.sh
set -euo pipefail

if ((EUID != 0)); then
	exec sudo bash "$0" "$@"
fi

repo=$(cd "$(dirname "$0")/../.." && pwd)
user=${SUDO_USER:-$(id -nu 1000)}
tag=mesa-26.0.8

export DEBIAN_FRONTEND=noninteractive
sources=/etc/apt/sources.list.d/ubuntu.sources
if [[ -f $sources ]]; then
	sed -i 's/^Types: deb$/Types: deb deb-src/' "$sources"
fi
apt-get update
apt-get build-dep -y mesa
apt-get install -y git mesa-utils

runuser -l "$user" -c "bash -euo pipefail -s -- '$repo' '$tag'" <<'BUILD'
repo=$1
tag=$2
source=$HOME/.cache/sameframe/mesa
if [[ ! -d $source/.git ]]; then
	git clone --depth 1 --branch "$tag" https://gitlab.freedesktop.org/mesa/mesa.git "$source"
fi
cd "$source"
git reset -q --hard
git clean -qfd -e build
for patch in "$repo"/mesa/*.patch; do
	git apply "$patch"
done
# The protocol shared with the compositor; 0003 generates code from it.
cp "$repo/crates/compositor/protocols/sameframe-sync-v1.xml" src/loader/
options=(--prefix=/opt/sameframe-mesa --libdir=lib --buildtype=release
	-Dplatforms=wayland,x11 -Dgallium-drivers=d3d12,softpipe -Dvulkan-drivers=
	-Dglx=disabled -Degl=enabled -Dglvnd=enabled -Dgbm=enabled -Dgles1=disabled
	-Dgles2=enabled -Dllvm=disabled -Dgallium-d3d12-video=disabled)
if [[ -f build/build.ninja ]]; then
	meson setup --reconfigure build "${options[@]}"
else
	meson setup build "${options[@]}"
fi
ninja -C build
BUILD

home=$(getent passwd "$user" | cut -d: -f6)
ninja -C "$home/.cache/sameframe/mesa/build" install
echo "installed $tag into /opt/sameframe-mesa"
