#!/usr/bin/env bash
# Builds sameframefd.ko against a WSL kernel. Idempotent; builds under
# ~/.cache/sameframe/kmod, never on the Windows drive.
#
# Targets the running kernel and its configuration. Outside WSL (CI), set
# KERNEL_RELEASE and KERNEL_CONFIG, a path inside the kernel tree such as
# Microsoft/config-wsl.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
work=${XDG_CACHE_HOME:-$HOME/.cache}/sameframe/kmod
release=${KERNEL_RELEASE:-$(uname -r)}
tag=linux-msft-wsl-${release%%-*}

packages=(build-essential flex bison bc libssl-dev libelf-dev dwarves cpio kmod python3 zstd xz-utils curl)
missing=()
for package in "${packages[@]}"; do
	dpkg-query -W -f='${Status}' "$package" 2>/dev/null | grep -q 'ok installed' || missing+=("$package")
done
if ((${#missing[@]})); then
	sudo=
	((EUID == 0)) || sudo=sudo
	$sudo apt-get update
	$sudo apt-get install -y "${missing[@]}"
fi
[[ ${1:-} != --packages ]] || exit 0
mkdir -p "$work"
cd "$work"

# The distribution's gcc yields symbol CRCs the WSL kernel rejects.
kgcc=$work/gcc-13.2.0
if [[ ! -e $kgcc/.complete ]]; then
	rm -rf "$kgcc"
	mkdir -p "$kgcc"
	curl -fL https://mirrors.edge.kernel.org/pub/tools/crosstool/files/bin/x86_64/13.2.0/x86_64-gcc-13.2.0-nolibc-x86_64-linux.tar.xz |
		tar -xJ --strip-components=2 -C "$kgcc"
	ln -sf x86_64-linux-gcc "$kgcc/bin/gcc"
	touch "$kgcc/.complete"
fi

tree=$work/$tag
if [[ ! -e $tree/.extracted ]]; then
	rm -rf "$tree"
	mkdir -p "$tree"
	curl -fL "https://github.com/microsoft/WSL2-Linux-Kernel/archive/refs/tags/$tag.tar.gz" |
		tar -xz --strip-components=1 -C "$tree"
	touch "$tree/.extracted"
fi

mk=(ARCH=x86_64 "CROSS_COMPILE=$kgcc/bin/x86_64-linux-" "CC=$kgcc/bin/gcc" LOCALVERSION=)
if [[ ! -e $tree/.prepared-$release ]]; then
	if [[ -n ${KERNEL_CONFIG:-} ]]; then
		cp "$tree/$KERNEL_CONFIG" "$tree/.config"
	else
		zcat /proc/config.gz >"$tree/.config"
	fi
	make -C "$tree" "${mk[@]}" olddefconfig
	make -C "$tree" "${mk[@]}" -j"$(nproc)" modules_prepare
	built=$(cat "$tree/include/config/kernel.release")
	if [[ $built != "$release" ]]; then
		echo "built kernel release $built does not match $release" >&2
		exit 1
	fi
	touch "$tree/.prepared-$release"
fi

# The module needs the CRCs of the kernel symbols it imports. For known kernels
# they are in kmod/symvers; for others the whole kernel is built to get them.
symvers=$repo/kmod/symvers/$release.symvers
if [[ -e $symvers ]]; then
	cp "$symvers" "$tree/Module.symvers"
else
	[[ -e $tree/vmlinux.symvers ]] || make -C "$tree" "${mk[@]}" -j"$(nproc)" vmlinux
	cp "$tree/vmlinux.symvers" "$tree/Module.symvers"
fi

rm -rf "$work/module"
cp -r "$repo/kmod/sameframefd" "$work/module"
make -C "$tree" M="$work/module" "${mk[@]}" modules
"$kgcc/bin/x86_64-linux-objcopy" --remove-section=.BTF --remove-section=.BTF.base "$work/module/sameframefd.ko"
echo "built $work/module/sameframefd.ko"
