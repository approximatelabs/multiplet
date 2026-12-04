#!/bin/bash
# Build the golden agent root image (platform.json goldenImage): Ubuntu 24.04 with the
# agents' toolchain. Every fleet image is a reflink copy of it with that fleet's key.
#   sudo images/build-golden.sh OUT.ext4      (about 6 minutes; needs debootstrap and internet)
# Not byte-reproducible (apt packages and Python/Rust registries resolve live), but
# Node 24, bun, uv and rustup-init are pinned releases verified by SHA-256;
# /etc/agent/versions.txt in the image records them.
set -euo pipefail
OUT=${1:?usage: sudo images/build-golden.sh OUT.ext4}
HERE=$(cd "$(dirname "$0")" && pwd)
SRC=$HERE/guest
BOOT=$HERE/../node/platform/guest/agent-boot
IMG=$OUT.partial
MNT=$(mktemp -d /tmp/multiplet-golden-XXXXXX)
log() { printf '%s %s\n' "$(date +%H:%M:%S)" "$*"; }

umount_all() {
  if mountpoint -q "$MNT"; then
    umount "$MNT/dev/pts" 2>/dev/null || true
    umount "$MNT/dev" 2>/dev/null || true
    umount "$MNT/proc" 2>/dev/null || true
    umount "$MNT/sys" 2>/dev/null || true
    umount "$MNT" 2>/dev/null || true
  fi
  rmdir "$MNT" 2>/dev/null || true
}
trap umount_all EXIT

if [ "$(id -u)" -ne 0 ]; then
  echo "run with sudo" >&2
  exit 1
fi
command -v debootstrap >/dev/null || { echo "needs debootstrap: sudo apt-get install debootstrap" >&2; exit 1; }

mkdir -p "$(dirname "$OUT")"
rm -f "$IMG"
dd if=/dev/zero of="$IMG" bs=1M count=0 seek=16384 status=none
mkfs.ext4 -F -m 1 -L agent-base "$IMG" >/dev/null
tune2fs -i 0 -c 0 "$IMG" >/dev/null
mount -o loop "$IMG" "$MNT"

log "debootstrap noble"
debootstrap --variant=minbase noble "$MNT" http://archive.ubuntu.com/ubuntu

cat > "$MNT/etc/apt/sources.list" << 'EOF'
deb http://archive.ubuntu.com/ubuntu noble main universe
deb http://archive.ubuntu.com/ubuntu noble-updates main universe
deb http://archive.ubuntu.com/ubuntu noble-security main universe
EOF
printf 'agent-unset\n' > "$MNT/etc/hostname"
printf 'UTC\n' > "$MNT/etc/timezone"
cp /etc/resolv.conf "$MNT/etc/resolv.conf"
mount -t proc proc "$MNT/proc"
mount -t sysfs sys "$MNT/sys"
mount --bind /dev "$MNT/dev"
mount --bind /dev/pts "$MNT/dev/pts"

log "apt base"
chroot "$MNT" env DEBIAN_FRONTEND=noninteractive apt-get update
chroot "$MNT" env DEBIAN_FRONTEND=noninteractive apt-get install -y \
  systemd systemd-sysv udev dbus sudo openssh-server \
  curl ca-certificates wget gnupg openssl \
  git git-lfs \
  build-essential gcc g++ make cmake ninja-build pkg-config \
  clang lld \
  python3 python3-venv python3-dev python3-pip \
  jq ripgrep fd-find fzf \
  unzip zip xz-utils bzip2 zstd lz4 \
  sqlite3 libsqlite3-dev \
  libssl-dev libffi-dev zlib1g-dev libbz2-dev \
  protobuf-compiler \
  vim-tiny nano less file xxd \
  strace gdb \
  iproute2 iputils-ping \
  rsync tmux htop tree \
  postgresql-client redis-tools \
  socat netcat-openbsd \
  nfs-common \
  procps psmisc lsof \
  moreutils pv bc patch diffutils \
  shellcheck bat imagemagick \
  locales apt-utils
chroot "$MNT" env DEBIAN_FRONTEND=noninteractive apt-get install -y gh || log "gh package missing, continuing"

log "node bun uv"
chroot "$MNT" bash -lc '
set -euo pipefail
cd /tmp

NODE_VERSION=v24.23.0
NODE_SHA256=2fc22187ff0f84142061112bb34fa8e1f5161172f0735b8aa98ba45917fa2369
curl --proto "=https" --tlsv1.2 -fsSL -o node.tar.xz \
  "https://nodejs.org/dist/${NODE_VERSION}/node-${NODE_VERSION}-linux-x64.tar.xz"
echo "${NODE_SHA256}  node.tar.xz" | sha256sum -c -
tar -xJf node.tar.xz -C /usr/local --strip-components=1
rm -f node.tar.xz

BUN_VERSION=bun-v1.4.5
BUN_SHA256=94559b3b528995a49452f9f2404cec74f2efd7d06e0a000a8cd214b02c3666eb
curl --proto "=https" --tlsv1.2 -fsSL -o bun.zip \
  "https://github.com/oven-sh/bun/releases/download/${BUN_VERSION}/bun-linux-x64.zip"
echo "${BUN_SHA256}  bun.zip" | sha256sum -c -
unzip -q -o bun.zip -d /tmp/bun-unpack
install -m 755 /tmp/bun-unpack/bun-linux-x64/bun /usr/local/bin/bun
ln -sf /usr/local/bin/bun /usr/local/bin/bunx
rm -rf bun.zip /tmp/bun-unpack

UV_VERSION=0.13.12
UV_SHA256=0bc2e0afabc7791518b20545e54bc5dec8c401b4063ce4b5060133a73210f8ee
curl --proto "=https" --tlsv1.2 -fsSL -o uv.tar.gz \
  "https://github.com/astral-sh/uv/releases/download/${UV_VERSION}/uv-x86_64-unknown-linux-gnu.tar.gz"
echo "${UV_SHA256}  uv.tar.gz" | sha256sum -c -
tar -xzf uv.tar.gz -C /tmp
install -m 755 /tmp/uv-x86_64-unknown-linux-gnu/uv /usr/local/bin/uv
install -m 755 /tmp/uv-x86_64-unknown-linux-gnu/uvx /usr/local/bin/uvx
rm -rf uv.tar.gz /tmp/uv-x86_64-unknown-linux-gnu

ln -sf /usr/bin/fdfind /usr/local/bin/fd
ln -sf /usr/bin/batcat /usr/local/bin/bat
node -v
bun --version
uv --version
'

log "python venv"
chroot "$MNT" bash -lc '
set -euo pipefail
uv venv /opt/agent-py --python /usr/bin/python3
uv pip install --python /opt/agent-py/bin/python \
  requests httpx pydantic pyyaml rich typer pytest pytest-asyncio \
  beautifulsoup4 lxml pillow numpy ipython aiohttp tenacity orjson \
  python-dotenv jinja2 click fastapi uvicorn
uv pip freeze --python /opt/agent-py/bin/python > /etc/agent-py-freeze.txt
'

log "rust toolchain and vendored crates"
cp "$SRC/rust-prewarm-Cargo.toml" "$MNT/tmp/rust-prewarm-Cargo.toml"
chroot "$MNT" bash -lc '
set -euo pipefail
export RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
RUSTUP_VERSION=1.29.3
RUSTUP_SHA256=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
curl --proto "=https" --tlsv1.2 -fsSL -o /tmp/rustup-init \
  "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/x86_64-unknown-linux-gnu/rustup-init"
echo "$RUSTUP_SHA256  /tmp/rustup-init" | sha256sum -c -
chmod 755 /tmp/rustup-init
/tmp/rustup-init -y --default-toolchain stable --profile minimal --no-modify-path
rm -f /tmp/rustup-init
export PATH="/opt/cargo/bin:$PATH"
rustup component add rustfmt clippy
mkdir -p /opt/rust-prewarm/src /opt/rust-prewarm/.cargo
printf "fn main() {}\n" > /opt/rust-prewarm/src/main.rs
cp /tmp/rust-prewarm-Cargo.toml /opt/rust-prewarm/Cargo.toml
cd /opt/rust-prewarm
cargo vendor vendor
cat > .cargo/config.toml << "EOF"
[source.crates-io]
replace-with = "vendored"

[source.vendored]
directory = "vendor"
EOF
mkdir -p /etc/agent
printf "%s\n" tokio serde serde_json anyhow thiserror clap tracing tracing-subscriber \
  reqwest axum hyper bytes futures async-trait rayon regex tokio-util tower \
  > /etc/agent/rust-crates.txt
chmod -R a+rX /opt/cargo /opt/rustup /opt/rust-prewarm
'

log "user ssh and boot service"
install -d -m 0755 "$MNT/etc/agent" "$MNT/usr/local/sbin" "$MNT/etc/ssh/sshd_config.d" \
  "$MNT/etc/systemd/system/multi-user.target.wants" \
  "$MNT/etc/systemd/system/sockets.target.wants" \
  "$MNT/etc/systemd/system/getty.target.wants" \
  "$MNT/home/agent"
install -m 0755 "$BOOT" "$MNT/usr/local/sbin/agent-boot"
install -m 0644 "$SRC/agent-boot.service" "$MNT/etc/systemd/system/agent-boot.service"
install -m 0644 "$SRC/agent-hostkeys.service" "$MNT/etc/systemd/system/agent-hostkeys.service"
ln -sf /etc/systemd/system/agent-hostkeys.service \
  "$MNT/etc/systemd/system/sockets.target.wants/agent-hostkeys.service"
install -m 0644 "$SRC/sshd-agent.conf" "$MNT/etc/ssh/sshd_config.d/agent.conf"
install -m 0644 "$SRC/environment" "$MNT/etc/environment"
install -m 0644 "$SRC/motd" "$MNT/etc/motd"
ln -sf /etc/systemd/system/agent-boot.service \
  "$MNT/etc/systemd/system/multi-user.target.wants/agent-boot.service"
ln -sf /usr/lib/systemd/system/serial-getty@.service \
  "$MNT/etc/systemd/system/getty.target.wants/serial-getty@ttyS0.service"
ln -sf /dev/null "$MNT/etc/systemd/system/systemd-networkd-wait-online.service"

chroot "$MNT" bash -lc '
set -euo pipefail
id agent >/dev/null 2>&1 || useradd -m -u 2500 -s /bin/bash agent
usermod -aG sudo agent
printf "agent ALL=(ALL) NOPASSWD:ALL\n" > /etc/sudoers.d/agent
chmod 440 /etc/sudoers.d/agent
install -d -m 0700 -o agent -g agent /home/agent/.ssh
'
# No authorized key: each fleet's copy of the image gets that fleet's own key.
# useradd -m skips skel and leaves the directory root-owned when it already exists.
chown -R 2500:2500 "$MNT/home/agent"
chmod 755 "$MNT/home/agent"
chmod 700 "$MNT/home/agent/.ssh"
# Placeholder until agent-boot rewrites it with this machine's address.
cat > "$MNT/home/agent/WHAT-THIS-HOST-HAS.md" << 'EOF'
# What this host has

This file is replaced at boot with this machine's address and id.

- `/` is your private disk. Home is `/home/agent`. Nothing you write here is visible to other agents.
- `/shared` is mounted by every agent. Everyone can read, change, and delete files there.
EOF
chown 2500:2500 "$MNT/home/agent/WHAT-THIS-HOST-HAS.md"
# No .bashrc banner: it printed before every non-interactive command (broke wait_file). The intro prompt names the file.
rm -f "$MNT"/etc/ssh/ssh_host_*

log "versions"
chroot "$MNT" bash -lc '
set -euo pipefail
{
  echo "ubuntu $(. /etc/os-release; echo $VERSION)"
  echo "git $(git --version | awk "{print \$3}")"
  echo "node $(node -v)"
  echo "npm $(npm -v)"
  echo "bun $(bun --version)"
  echo "uv $(uv --version | awk "{print \$2}")"
  echo "rustc $(RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo /opt/cargo/bin/rustc --version | awk "{print \$2}")"
  echo "cargo $(RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo /opt/cargo/bin/cargo --version | awk "{print \$2}")"
  echo "gcc $(gcc -dumpversion)"
  echo "clang $(clang --version | sed -n "s/.*clang version \\([^ ]*\\).*/\\1/p" | head -1)"
} > /etc/agent/versions.txt
# One package name per line, skipping the tool header uv may print.
awk "NF && \$1 !~ /^-/ {print \$1}" /etc/agent-py-freeze.txt > /etc/agent/python-packages.txt || true
cat /etc/agent/versions.txt
'
chroot "$MNT" env DEBIAN_FRONTEND=noninteractive apt-get clean
rm -rf "$MNT/var/lib/apt/lists"/* "$MNT/tmp"/*
rm -f "$MNT/etc/resolv.conf"
printf '# no upstream DNS on the private bridge\n' > "$MNT/etc/resolv.conf"

sync
umount_all
[ ! -d "$MNT" ] || { echo "could not unmount $MNT" >&2; exit 1; }
trap - EXIT
mv -f "$IMG" "$OUT"
log "IMAGE_READY $OUT"
du -h "$OUT"
