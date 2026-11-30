#!/bin/sh
# Builds pinfold's guest kernel for the build host's architecture into the
# directory $1: vmlinux-$KERNEL for Firecracker on x86_64, Image-$KERNEL for
# Virtualization.framework on aarch64. Pins are in ./pins, Firecracker's
# version in vmm.toml. GUEST_FIRECRACKER and GUEST_CONFIG_SHA256 build for a
# Firecracker version vmm.toml does not pin yet, so its release exists
# before the nightly repin moves to it.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
. "$here/pins"
FIRECRACKER=v$(sed -n 's/^version = "\([^+"]*\)+[^"]*"$/\1/p' "$here/../crates/pinfold/vmm.toml")
FIRECRACKER=${GUEST_FIRECRACKER:-$FIRECRACKER}
arch=$(uname -m)
case $arch in
x86_64)
	CONFIG_SHA256=$X86_64_CONFIG_SHA256
	image=vmlinux name=vmlinux-$KERNEL edits=
	;;
aarch64)
	CONFIG_SHA256=$AARCH64_CONFIG_SHA256
	# Spec: virtio-fs for shares.
	image=arch/arm64/boot/Image name=Image-$KERNEL edits='-e VIRTIO_FS'
	;;
*)
	echo "build.sh: no guest kernel for $arch" >&2
	exit 1
	;;
esac
CONFIG_SHA256=${GUEST_CONFIG_SHA256:-$CONFIG_SHA256}
# Fixed build metadata, so a rebuild can be compared with the pinned digest.
export KBUILD_BUILD_TIMESTAMP='1970-01-01 00:00:00 UTC'
export KBUILD_BUILD_USER=pinfold KBUILD_BUILD_HOST=pinfold
mkdir -p "$1"
out=$(cd "$1" && pwd)
series=${KERNEL%.*}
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

fetch .config "https://raw.githubusercontent.com/firecracker-microvm/firecracker/$FIRECRACKER/resources/guest_configs/microvm-kernel-ci-$arch-$series.config"
echo "$CONFIG_SHA256  .config" | sha256sum -c --quiet -
# Spec: the config at /proc/config.gz, no vsock loopback (guarantee 1).
./scripts/config -e IKCONFIG -e IKCONFIG_PROC -d VSOCKETS_LOOPBACK $edits
make -s olddefconfig
grep -qx 'CONFIG_IKCONFIG_PROC=y' .config
grep -qx '# CONFIG_VSOCKETS_LOOPBACK is not set' .config
[ -z "$edits" ] || grep -qx 'CONFIG_VIRTIO_FS=y' .config
make -s -j"$(nproc)" "${image##*/}"

cp "$image" "$out/$name"
sha256sum "$out/$name"
