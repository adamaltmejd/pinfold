#!/bin/sh
# Builds pinfold's arm64 Linux guest kernel (Image-$KERNEL for
# Virtualization.framework) into the directory $1. Runs natively on Linux
# aarch64. Pins are in ./pins and the kernel config is in ./config.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
. "$here/pins"
arch=$(uname -m)
if [ "$arch" != aarch64 ]; then
	echo "build.sh: no guest kernel for $arch" >&2
	exit 1
fi
image=arch/arm64/boot/Image name=Image-$KERNEL
# Fixed build metadata, so a rebuild can be compared with the pinned digest.
export KBUILD_BUILD_TIMESTAMP='1970-01-01 00:00:00 UTC'
export KBUILD_BUILD_USER=pinfold KBUILD_BUILD_HOST=pinfold
mkdir -p "$1"
out=$(cd "$1" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"

fetch() {
	curl -fsSL --proto '=https' --max-redirs 0 -o "$1" "$2"
}

# kernel.org signs the uncompressed tarball. gregkh.asc holds only the
# stable release key, 647F28654894E3BD457199BE38DBBDC86092693E.
url=https://cdn.kernel.org/pub/linux/kernel/v${KERNEL%%.*}.x/linux-$KERNEL
fetch linux.tar.xz "$url.tar.xz"
fetch linux.tar.sign "$url.tar.sign"
echo "$KERNEL_SHA256  linux.tar.xz" | sha256sum -c --quiet -
xz -d linux.tar.xz
gpg --dearmor <"$here/gregkh.asc" >"$work/gregkh.gpg"
GNUPGHOME=$work gpgv --keyring "$work/gregkh.gpg" linux.tar.sign linux.tar
tar -xf linux.tar
cd "linux-$KERNEL"

cp "$here/config" .config
make -s olddefconfig
# Spec: the config at /proc/config.gz, no vsock loopback (guarantee 1),
# virtio-fs for shares, balloon/PSI for memory, user namespaces disabled via sysctl,
# XFS for Disks.
grep -qx 'CONFIG_IKCONFIG_PROC=y' .config
grep -qx '# CONFIG_VSOCKETS_LOOPBACK is not set' .config
grep -qx 'CONFIG_VIRTIO_FS=y' .config
grep -qx 'CONFIG_VIRTIO_BALLOON=y' .config
grep -qx 'CONFIG_PSI=y' .config
grep -qx 'CONFIG_USER_NS=y' .config
grep -qx '# CONFIG_VIRTIO_NET is not set' .config
grep -qx 'CONFIG_XFS_FS=y' .config
grep -qx 'CONFIG_ZRAM=y' .config
grep -qx 'CONFIG_ZRAM_DEF_COMP_LZ4=y' .config
make -s -j"$(nproc)" "${image##*/}"

cp "$image" "$out/$name"
sha256sum "$out/$name"
