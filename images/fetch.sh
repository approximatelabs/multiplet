#!/bin/bash
# Fetch the pinned Firecracker binary, its jailer and the guest kernel into DIR, checking their sha256.
#   images/fetch.sh DIR  ->  DIR/firecracker, DIR/jailer, DIR/vmlinux (platform.json firecracker, jailer, kernel)
# Firecracker and the jailer: the upstream release (every VM runs under the jailer). Kernel: Firecracker CI's x86_64 guest kernel build.
set -euo pipefail
FIRECRACKER_VERSION=v1.17.0
FIRECRACKER_URL=https://github.com/firecracker-microvm/firecracker/releases/download/$FIRECRACKER_VERSION/firecracker-$FIRECRACKER_VERSION-x86_64.tgz
FIRECRACKER_TGZ_SHA256=06094a1108ae9e82aa4c23a775aa92758f53f1175d422270d9d6162cb9ade558
FIRECRACKER_SHA256=99ad0f5cd0514a88aad0e9ae8cfdb3cc3b4ab9d190e1194602406c786b5de7a5
JAILER_SHA256=65ef226e96f0ceda55ba643f445801ef2cc0ea667ef67cad8ac4f406c9c8434f
KERNEL_URL=https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/20261008-40f3a4819490-0/x86_64/vmlinux-6.18.51
KERNEL_SHA256=946e164b5a50675341a5d0a6ac2b516711806267ed0c73e17c6289c97aad81ea

DIR=${1:?usage: images/fetch.sh DIR}
mkdir -p "$DIR"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

curl --proto '=https' --tlsv1.2 -fsSL -o "$work/fc.tgz" "$FIRECRACKER_URL"
echo "$FIRECRACKER_TGZ_SHA256  $work/fc.tgz" | sha256sum -c --quiet -
tar -xzf "$work/fc.tgz" -C "$work"
binary="$work/release-$FIRECRACKER_VERSION-x86_64/firecracker-$FIRECRACKER_VERSION-x86_64"
echo "$FIRECRACKER_SHA256  $binary" | sha256sum -c --quiet -
install -m 755 "$binary" "$DIR/firecracker"
jailer="$work/release-$FIRECRACKER_VERSION-x86_64/jailer-$FIRECRACKER_VERSION-x86_64"
echo "$JAILER_SHA256  $jailer" | sha256sum -c --quiet -
install -m 755 "$jailer" "$DIR/jailer"

curl --proto '=https' --tlsv1.2 -fsSL -o "$work/vmlinux" "$KERNEL_URL"
echo "$KERNEL_SHA256  $work/vmlinux" | sha256sum -c --quiet -
install -m 644 "$work/vmlinux" "$DIR/vmlinux"
echo "firecracker and jailer $FIRECRACKER_VERSION and kernel 6.18.51 in $DIR"
