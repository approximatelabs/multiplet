#!/usr/bin/env bash
# Install Multiplet on this machine: a node that serves its own API, ready for `multiplet run`.
#
#   git clone https://github.com/approximatelabs/multiplet.git && cd multiplet && ./install.sh
#
# Run it as your own user (it uses sudo for what needs root), from a clone of the repository,
# on Ubuntu 24.04 (x86-64) with KVM. It is safe to run again: every step checks what is already
# there, so a failed or interrupted install continues, and a later run after `git pull` upgrades.
#
# What it does, in order (docs/install.md says why, and how to do any step by hand):
#   1. checks the machine (KVM, cgroups, memory) and installs the packages a node needs;
#   2. makes the node's storage: XFS with reflinks and project quotas at ROOT (a sparse file
#      when ROOT is not already on such a filesystem);
#   3. creates the service user;
#   4. fetches Firecracker and the guest kernel, and builds the base VM image (the long step);
#   5. gets the Affordance agent runtime at the pinned commit and builds it;
#   6. writes ROOT/platform.json sized to this machine (left alone if it exists);
#   7. installs the node and starts its services;
#   8. opens admission; the node serves the API (`/cp/v1`) on its loopback port (8118);
#   9. puts `multiplet` on your PATH, logged in to it.
#
# Options:
#   --root DIR               the node's directory (default /data/multiplet)
#   --storage-gib N          size of the sparse XFS file, when one is made (default: 80% of the
#                            free space where ROOT lives, at most 2048)
#   --reserve-cpus N         CPUs kept for the host (default: a quarter of them, 2 to 16)
#   --reserve-memory-mib N   memory kept for the host (default: a quarter, 4 to 64 GiB)
#   --allow-endpoint X       a private address (CIDR or host name) fleets may name as a model
#                            endpoint, e.g. a model server on this network; repeatable
#   --affordance SOURCE      the Affordance repository: a local clone or a git URL
#                            (default: $AFFORDANCE_REPOSITORY, else its public URL)
#   --no-control-plane       install the node only (join it to a control plane elsewhere)
#   --yes                    do not ask before changing the machine
set -euo pipefail

ROOT=/data/multiplet; STORAGE_GIB=""; CONTROL_PLANE=1; YES=0; PLATFORM_ARGS=()
AFFORDANCE_SOURCE=${AFFORDANCE_REPOSITORY:-}
AFFORDANCE_URL=https://github.com/approximatelabs/affordance.git
SERVICE_USER=multiplet
# Verify rustup-init against the sha256 published for this version.
RUSTUP_VERSION=1.29.3
RUSTUP_SHA256=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55  # x86_64-unknown-linux-gnu/rustup-init
while [ $# -gt 0 ]; do
  case $1 in
    --root) ROOT=${2%/}; shift 2;;
    --storage-gib) STORAGE_GIB=$2; shift 2;;
    --reserve-cpus|--reserve-memory-mib) PLATFORM_ARGS+=("$1" "$2"); shift 2;;
    --allow-endpoint) PLATFORM_ARGS+=(--allow-endpoint "$2"); shift 2;;
    --affordance) AFFORDANCE_SOURCE=$2; shift 2;;
    --no-control-plane) CONTROL_PLANE=0; shift;;
    --yes) YES=1; shift;;
    -h|--help) sed -n '2,33p' "$0" | sed 's/^# \{0,1\}//'; exit 0;;
    *) echo "install: unknown option $1 (see --help)" >&2; exit 2;;
  esac
done

HERE=$(cd "$(dirname "$0")" && pwd)
SECONDS=0  # bash counts from here; the wall clock can jump when a fresh machine first syncs its time
step() { printf '\n==> %s\n' "$*"; }
note() { printf '    %s\n' "$*"; }
fail() { printf '\ninstall: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }
# fetch_pinned URL SHA256 FILE: download over HTTPS; keep FILE only if its sha256 is SHA256.
fetch_pinned() {
  curl --proto '=https' --tlsv1.2 -fsSL -o "$3" "$1" || return 1
  echo "$2  $3" | sha256sum -c --quiet - >/dev/null 2>&1 || { rm -f "$3"; echo "install: $1: sha256 mismatch" >&2; return 1; }
}

# ---- 0. what this is run on -----------------------------------------------------------------
[ "$(id -u)" -ne 0 ] || fail "run this as your own user, not root: it uses sudo where it needs to, and builds in your home"
git -C "$HERE" rev-parse --git-dir >/dev/null 2>&1 || fail "this is not a git clone: install from 'git clone', not a downloaded archive (a release is named by its commit)"
[ -z "$(git -C "$HERE" status --porcelain -- install.sh Cargo.toml Cargo.lock rust-toolchain.toml crates images node spec viewer)" ] || fail "this checkout has uncommitted changes; commit or discard them first"
[ "$(uname -m)" = x86_64 ] || fail "only x86-64 Linux is supported today (this is $(uname -m))"
. /etc/os-release 2>/dev/null || true
if [ "${ID:-}" != ubuntu ] || [ "${VERSION_ID:-}" != 24.04 ]; then
  note "warning: tested on Ubuntu 24.04; this is ${PRETTY_NAME:-unknown}. Package names may differ."
fi
[ -e /dev/kvm ] || fail "/dev/kvm is missing: enable virtualization in the firmware (VT-x/AMD-V), or nested virtualization if this is a VM"
CPUS=$(nproc); MEMORY_MIB=$(awk '/^MemTotal:/ {print int($2/1024)}' /proc/meminfo)
[ "$CPUS" -ge 4 ] && [ "$MEMORY_MIB" -ge 7168 ] || fail "a node needs at least 4 CPUs and 8 GiB of memory (this machine: $CPUS CPUs, $MEMORY_MIB MiB)"

step "Installing Multiplet $(git -C "$HERE" rev-parse --short HEAD) at $ROOT on $(hostname) ($CPUS CPUs, $((MEMORY_MIB / 1024)) GiB)"
note "This changes the machine: packages, a service user ($SERVICE_USER), systemd units, CPU weights for system.slice,"
note "and it masks the packaged nfs-ganesha service (each fleet runs its own). docs/install.md lists everything."
if [ "$YES" -ne 1 ]; then
  read -r -p "    Continue? [y/N] " answer
  case $answer in y|Y|yes) ;; *) exit 1;; esac
fi
sudo -v || fail "sudo is needed"
# The base image build outlasts sudo's timestamp; keep it fresh while this script runs.
( while kill -0 $$ 2>/dev/null; do sudo -n true 2>/dev/null || exit; sleep 50; done ) &
KEEPALIVE=$!
trap 'kill $KEEPALIVE 2>/dev/null || true' EXIT

# ---- 1. packages ------------------------------------------------------------------------------
PACKAGES="xfsprogs debootstrap nfs-ganesha nfs-ganesha-vfs nfs-common conntrack nftables iproute2 iptables jq rsync
numactl e2fsprogs openssh-client
uidmap git curl ca-certificates build-essential pkg-config libexpat1-dev libssl-dev"
MISSING=""
for p in $PACKAGES; do dpkg -s "$p" >/dev/null 2>&1 || MISSING="$MISSING $p"; done
if [ -n "$MISSING" ]; then
  step "Installing packages:$MISSING"
  sudo apt-get update -qq
  sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends $MISSING >/dev/null
else
  step "Packages: all present"
fi
# Minimal cloud kernels often omit tc/netfilter modules needed for per-VM networking.
NEED_EXTRA_MODULES=0
for mod in sch_ingress cls_matchall act_mirred veth tun; do
  if ! modprobe -n "$mod" >/dev/null 2>&1; then NEED_EXTRA_MODULES=1; break; fi
done
if [ "$NEED_EXTRA_MODULES" -eq 1 ]; then
  EXTRA_PKG="linux-modules-extra-$(uname -r)"
  if ! dpkg -s "$EXTRA_PKG" >/dev/null 2>&1 && apt-cache show "$EXTRA_PKG" >/dev/null 2>&1; then
    note "installing $EXTRA_PKG for VM networking kernel modules"
    sudo apt-get update -qq
    sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends "$EXTRA_PKG" >/dev/null
  fi
fi
# The packaged whole-host NFS server would take the port every fleet's own server needs.
if systemctl is-active --quiet nfs-ganesha.service || [ "$(systemctl is-enabled nfs-ganesha.service 2>/dev/null)" = enabled ]; then
  note "masking the packaged nfs-ganesha.service (each fleet runs its own NFS server)"
  sudo systemctl mask --now nfs-ganesha.service >/dev/null 2>&1
fi
if [ "$(systemctl is-enabled nfs-server.service 2>/dev/null)" = enabled ]; then
  fail "the kernel NFS server (nfs-server.service) is enabled and would take port 2049 from every fleet. If nothing here needs it: sudo systemctl disable --now nfs-server.service, then run this again"
fi

# ---- 2. storage -------------------------------------------------------------------------------
step "Storage at $ROOT"
xfs_ready() {
  mountpoint -q "$ROOT" || return 1
  [ "$(findmnt -no FSTYPE --target "$ROOT")" = xfs ] || return 1
  findmnt -no OPTIONS --target "$ROOT" | tr ',' '\n' | grep -qE '^(prjquota|pquota)$' || return 1
  sudo xfs_info "$ROOT" 2>/dev/null | grep -q 'reflink=1'
}
if xfs_ready; then
  note "XFS with reflinks and project quotas is mounted there"
elif [ -d "$ROOT" ] && [ "$(findmnt -no FSTYPE --target "$ROOT")" = xfs ] && sudo xfs_info "$ROOT" | grep -q 'reflink=1' \
     && findmnt -no OPTIONS --target "$ROOT" | tr ',' '\n' | grep -qE '^(prjquota|pquota)$'; then
  note "$ROOT is on an XFS filesystem with reflinks and project quotas"
else
  [ -z "$(ls -A "$ROOT" 2>/dev/null)" ] || fail "$ROOT exists, is not empty, and is not on XFS with reflinks and project quotas (mount option prjquota). Move it aside or mount such a filesystem there (docs/install.md, Storage)"
  IMAGE=$ROOT.xfs.img
  sudo mkdir -p "$(dirname "$ROOT")"
  if [ ! -f "$IMAGE" ]; then
    if [ -z "$STORAGE_GIB" ]; then
      FREE_GIB=$(df -BG --output=avail "$(dirname "$ROOT")" | tail -1 | tr -dc 0-9)
      STORAGE_GIB=$((FREE_GIB * 8 / 10)); [ "$STORAGE_GIB" -le 2048 ] || STORAGE_GIB=2048
    fi
    [ "$STORAGE_GIB" -ge 40 ] || fail "only ${STORAGE_GIB} GiB would be available for $ROOT; a node needs at least 40 GiB (the base image alone is 5). Free some space or pass --root on a larger disk"
    note "no XFS with project quotas there: making a ${STORAGE_GIB} GiB sparse XFS file, $IMAGE (it takes space only as it is written)"
    sudo truncate -s "${STORAGE_GIB}G" "$IMAGE"
    sudo mkfs.xfs -q -m reflink=1 "$IMAGE"
  fi
  UNIT=$(systemd-escape -p --suffix=mount "$ROOT")
  sudo tee "/etc/systemd/system/$UNIT" >/dev/null <<EOF
[Unit]
Description=Multiplet node storage (XFS with reflinks and project quotas)
[Mount]
What=$IMAGE
Where=$ROOT
Type=xfs
Options=loop,discard,prjquota
[Install]
WantedBy=local-fs.target
EOF
  sudo mkdir -p "$ROOT"
  sudo systemctl daemon-reload
  sudo systemctl enable --now "$UNIT" >/dev/null 2>&1
  xfs_ready || fail "could not mount $IMAGE at $ROOT (systemctl status $UNIT)"
  note "mounted at $ROOT, and at every boot ($UNIT)"
fi

# ---- 3. service user, tools -------------------------------------------------------------------
step "Service user"
if ! id "$SERVICE_USER" >/dev/null 2>&1; then
  sudo useradd --system --create-home --shell /usr/sbin/nologin "$SERVICE_USER"
  note "created the service user $SERVICE_USER"
fi
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

# ---- 4. VM assets -----------------------------------------------------------------------------
step "Firecracker, guest kernel and the base VM image"
if [ -x "$ROOT/platform/firecracker" ] && [ -x "$ROOT/platform/jailer" ] && [ -f "$ROOT/platform/vmlinux" ]; then
  note "Firecracker and the kernel are there"
else
  sudo "$HERE/images/fetch.sh" "$ROOT/platform"
fi
if [ -f "$ROOT/platform/golden.ext4" ]; then
  note "the base image is there ($ROOT/platform/golden.ext4)"
else
  note "building the base image (Ubuntu 24.04 with the agents' toolchain): 6 to 30 minutes, mostly downloads."
  GOLDEN_LOG=$(mktemp /tmp/multiplet-golden.XXXXXX.log)
  note "log: $GOLDEN_LOG"
  sudo "$HERE/images/build-golden.sh" "$ROOT/platform/golden.ext4" >"$GOLDEN_LOG" 2>&1 \
    || { tail -15 "$GOLDEN_LOG" >&2; fail "the base image did not build (full log: $GOLDEN_LOG); run this again to retry"; }
  note "built"
fi

# ---- 5. the Affordance runtime ----------------------------------------------------------------
step "Affordance agent runtime (pinned by node/runtime/affordance.lock.json)"
PIN=$(jq -r .commit "$HERE/node/runtime/affordance.lock.json")
if [ -z "$AFFORDANCE_SOURCE" ]; then
  AFFORDANCE_SOURCE=$AFFORDANCE_URL
fi
if [ -d "$AFFORDANCE_SOURCE" ]; then
  AFFORDANCE_DIR=$(cd "$AFFORDANCE_SOURCE" && pwd)
else
  AFFORDANCE_DIR=$HOME/.cache/multiplet/affordance
  if [ -d "$AFFORDANCE_DIR/.git" ]; then
    CURRENT_REMOTE=$(git -C "$AFFORDANCE_DIR" remote get-url origin 2>/dev/null || true)
    if [ "$CURRENT_REMOTE" != "$AFFORDANCE_SOURCE" ]; then
      note "Affordance cache remote changed ($CURRENT_REMOTE -> $AFFORDANCE_SOURCE); re-cloning"
      rm -rf -- "$AFFORDANCE_DIR"
    fi
  fi
  if [ ! -d "$AFFORDANCE_DIR/.git" ]; then
    note "cloning $AFFORDANCE_SOURCE"
    mkdir -p "$(dirname "$AFFORDANCE_DIR")"
    rm -rf -- "$AFFORDANCE_DIR"
    git clone -q "$AFFORDANCE_SOURCE" "$AFFORDANCE_DIR" || fail "could not clone Affordance from $AFFORDANCE_SOURCE (pass --affordance with a local clone or another URL)"
  fi
fi
if ! git -C "$AFFORDANCE_DIR" cat-file -e "$PIN^{commit}" 2>/dev/null; then
  git -C "$AFFORDANCE_DIR" fetch -q --all 2>/dev/null || true
  git -C "$AFFORDANCE_DIR" cat-file -e "$PIN^{commit}" 2>/dev/null \
    || fail "$AFFORDANCE_DIR does not have the pinned Affordance commit ${PIN:0:12} (update that clone, or pass --affordance)"
fi
export AFFORDANCE_REPOSITORY=$AFFORDANCE_DIR
note "source: $AFFORDANCE_DIR at ${PIN:0:12}"
RUST_CHANNEL=$(sed -n 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$HERE/rust-toolchain.toml" | head -1)
[ -n "$RUST_CHANNEL" ] || fail "could not read Rust toolchain channel from rust-toolchain.toml"
if ! have rustup; then
  note "installing rustup $RUSTUP_VERSION and Rust $RUST_CHANNEL for $USER"
  RUSTUP_TMP=$(mktemp -d)
  fetch_pinned "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/x86_64-unknown-linux-gnu/rustup-init" \
    "$RUSTUP_SHA256" "$RUSTUP_TMP/rustup-init" || fail "rustup-init $RUSTUP_VERSION did not download, or not with its published sha256"
  chmod 755 "$RUSTUP_TMP/rustup-init"
  "$RUSTUP_TMP/rustup-init" -y --default-toolchain "$RUST_CHANNEL" --profile minimal >/dev/null 2>&1
  rm -rf "$RUSTUP_TMP"
  export PATH="$HOME/.cargo/bin:$PATH"
fi
have rustup || fail "rustup did not install (https://rustup.rs)"
if ! rustup toolchain list 2>/dev/null | grep -q "^${RUST_CHANNEL}"; then
  note "installing pinned Rust toolchain $RUST_CHANNEL"
  rustup toolchain install "$RUST_CHANNEL" --profile minimal >/dev/null
fi
export RUSTUP_TOOLCHAIN=$RUST_CHANNEL
have cargo || fail "the Rust toolchain did not install (https://rustup.rs)"

# ---- 6. configuration -------------------------------------------------------------------------
build_release_tree() {
  local cache inputs prev
  cache=$(realpath -m -- "${CARGO_TARGET_DIR:-$HERE/node/.runtime}/multiplet-packaging")
  mkdir -p -- "$cache"
  (
    exec 9<"$cache"
    flock -x 9
    inputs=$(git -C "$HERE" rev-parse HEAD:Cargo.toml HEAD:Cargo.lock HEAD:rust-toolchain.toml HEAD:crates HEAD:viewer/static)
    prev=$(cat "$cache/.bootstrap-inputs" 2>/dev/null || true)
    rm -f -- "$cache/.bootstrap-inputs"
    if [ "$prev" != "$inputs" ] && [ -d "$cache/release" ]; then
      (cd "$HERE" && CARGO_TARGET_DIR="$cache" cargo clean --quiet --release --manifest-path crates/node/Cargo.toml --package multiplet-node 9<&-)
    fi
    (cd "$HERE" && CARGO_TARGET_DIR="$cache" cargo build --quiet --locked --release --manifest-path crates/node/Cargo.toml --bin release-tree 9<&-)
    printf '%s\n' "$inputs" > "$cache/.bootstrap-inputs.tmp"
    mv -f -- "$cache/.bootstrap-inputs.tmp" "$cache/.bootstrap-inputs"
  )
  printf '%s\n' "$cache/release/release-tree"
}
RELEASE_TREE=$(build_release_tree)

step "Configuration: $ROOT/platform.json"
sudo "$RELEASE_TREE" default-platform --root "$ROOT" --user "$SERVICE_USER" "${PLATFORM_ARGS[@]}" >/dev/null 2> >(sed 's/^/    /' >&2)
SERVICE_USER=$(sudo jq -r '.service.user // "multiplet"' "$ROOT/platform.json")
CONTROL_ROOT=$(sudo jq -r --arg d "$ROOT/control" '.controlRoot // $d' "$ROOT/platform.json")

# ---- 7. the node ------------------------------------------------------------------------------
# Two installers must not restore one another's hold or select different node
# and control-plane revisions. Platform writers lock the node root. The asset
# directory also exists on every install and stays in place through upgrades.
lock_installer() {
  exec 8<"$ROOT/platform"
  flock -x 8
}
lock_installer
# Only the installer shell holds this lock. A service must never inherit it.
{
step "Installing the node (checks, the runtime build, services)"
# The release gate runs the test suite for every commit; the installer does not run it again.
NODE_INSTALL_LOG=$(mktemp /tmp/multiplet-node-install.XXXXXX.log)
node_deploy() {
  if [ "$1" = --prepare ]; then
    "$RELEASE_TREE" prepare-upgrade "$ROOT" "$HERE/node" 2>"$NODE_INSTALL_LOG"
  else
    local live=()
    if [ "$1" = --live ]; then live=(--live); shift; fi
    [ "$#" = 2 ] && [ "$1" = --to ] || return 2
    sudo -n -- "$ROOT/releases/$2/bin/release-tree" switch-upgrade "$ROOT" "$2" "${live[@]}" \
      >"$NODE_INSTALL_LOG" 2>&1
  fi
}
node_failed() {
  grep -E '^(preflight|install|deploy|release-tree)[: ]|Error|error:|refused' "$NODE_INSTALL_LOG" | tail -20 >&2 || true
  fail "the node did not install (full log: $NODE_INSTALL_LOG). Fix what it names and run this again"
}
upgrade_node() (
  # Building and checking the candidate can take minutes on a clean build cache.
  local prepared target hold_outcome our_hold_token overview running began=$SECONDS switch_began
  local -a target_node
  prepared=$(node_deploy --prepare) || node_failed
  target=$(jq -er '.prepared | select(type == "string" and test("^[0-9a-f]{4,64}([.][0-9a-f]{64})?$"))' <<<"$prepared") \
    || fail "prepare did not return a release revision"
  note "prepared $target in $((SECONDS-began)) s"

  # Use the target release's binary so first cutover from pre-cutover releases
  # and EXIT-trap release after recovery always have `hold acquire` / `hold release-if`.
  target_node=(sudo -u "$SERVICE_USER" "$ROOT/releases/$target/bin/multiplet-node" --state "$CONTROL_ROOT")
  # The target refuses to open a node whose platform values its config store never
  # recorded. Import them first, as the database owner, the store winning (as a service
  # start would); the running release does not read the store.
  "${target_node[@]}" config import --if-needed >/dev/null \
    || fail "could not import the platform file into the node's config store"
  hold_outcome=$("${target_node[@]}" hold acquire) \
    || fail "could not acquire admission hold"
  if [ "$(jq -r '.acquired // false' <<<"$hold_outcome")" = true ]; then
    our_hold_token=$(jq -er '.token' <<<"$hold_outcome") \
      || fail "could not read hold token after holding admission"
    release_hold() { "${target_node[@]}" hold release-if "$our_hold_token" >/dev/null; }
    trap 'result=$?; release_hold || exit 1; exit "$result"' EXIT
  fi
  # A fleet may have arrived during prepare. Check again under the hold.
  overview=$("${target_node[@]}" overview) || fail "could not read the node state after holding admission"
  running=$(jq -r '[.fleets[]? | select(.phase == "running" or .phase == "starting" or .phase == "pausing" or .phase == "stopping") | .name] | join(" ")' <<<"$overview")
  switch_began=$SECONDS
  if [ -z "$running" ]; then
    node_deploy --to "$target" || node_failed
    note "switched in $((SECONDS-switch_began)) s (no fleet was running)"
  elif node_deploy --live --to "$target"; then
    note "switched live in $((SECONDS-switch_began)) s with fleets running: $running"
  elif grep -q -- '--live refused:' "$NODE_INSTALL_LOG"; then
    grep -- '--live refused:' "$NODE_INSTALL_LOG" | tail -1 >&2
    fail "this upgrade changes what running agents execute, and fleets are running: $running. Stop them (multiplet stop --yes FLEET) or let them end, run this again, then resume them (multiplet resume --yes FLEET)"
  else
    node_failed
  fi
)
if sudo test -f "$CONTROL_ROOT/control.sqlite" && { systemctl is-enabled --quiet multiplet-console || systemctl is-active --quiet multiplet-console; }; then
  upgrade_node
else
  # Build with the operator's toolchain. Only the selected release provisions the host.
  install_began=$SECONDS
  if ! "$RELEASE_TREE" install-new "$ROOT" "$HERE/node" >"$NODE_INSTALL_LOG" 2>&1; then
    node_failed
  fi
  note "installed node in $((SECONDS-install_began)) s"
  # Record the initial hold token created by this fresh install so section 8
  # only releases the hold this installer created (never a pre-existing operator hold).
  if [ "$CONTROL_PLANE" -eq 1 ] && ! sudo test -f "$CONTROL_ROOT/link.json" && ! sudo test -f "$ROOT/.pending-open"; then
    prior_token=$(sudo -u "$SERVICE_USER" "$ROOT/app/bin/multiplet-node" --state "$CONTROL_ROOT" hold status | jq -er '.token')
    printf '%s\n' "$prior_token" | sudo tee "$ROOT/.pending-open.tmp" >/dev/null
    sudo mv -T "$ROOT/.pending-open.tmp" "$ROOT/.pending-open"
  fi
fi
NODE=(sudo -u "$SERVICE_USER" "$ROOT/app/bin/multiplet-node" --state "$CONTROL_ROOT")
note "node services are running (systemctl status 'multiplet-*')"

# ---- 8. the API ----------------------------------------------------------------------------------
if [ "$CONTROL_PLANE" -eq 1 ]; then
  API_PORT=$(sudo jq -r '.service.port // 8118' "$ROOT/platform.json")
  API_URL=http://127.0.0.1:$API_PORT
  step "The API on $API_URL (served by the node)"
  # Only the hold this installer created on a fresh install is released.
  pending_open=$ROOT/.pending-open
  if sudo test -f "$pending_open"; then
    "${NODE[@]}" hold release-if "$(sudo cat "$pending_open")" >/dev/null
    sudo rm -- "$pending_open"
    note "admission is open"
  fi
  sh_quote() { printf "'%s'" "${1//\'/\'\\\'\'}"; }
  Q_CONTROL_ROOT=$(sh_quote "$CONTROL_ROOT")
  Q_NODE_BIN=$(sh_quote "$ROOT/app/bin/multiplet-node")
  Q_CLI_BIN=$(sh_quote "$ROOT/app/bin/multiplet")
  sudo tee /usr/local/bin/multiplet >/dev/null <<EOF
#!/bin/sh
# node and config are the node's own commands, on this node's state; the rest go to the CLI.
case "\${1-}" in
  node) shift; FLEET_STATE=$Q_CONTROL_ROOT exec $Q_NODE_BIN "\$@" ;;
  config) FLEET_STATE=$Q_CONTROL_ROOT exec $Q_NODE_BIN "\$@" ;;
esac
exec $Q_CLI_BIN "\$@"
EOF
  sudo chmod 755 /usr/local/bin/multiplet
  # The token goes on stdin: an argument is readable by every local user.
  sudo cat "$CONTROL_ROOT/admin.token" | /usr/local/bin/multiplet login "$API_URL" --no-verify >/dev/null
  for _ in $(seq 1 30); do
    /usr/local/bin/multiplet limits >/dev/null 2>&1 && break; sleep 2
  done
  /usr/local/bin/multiplet limits >/dev/null || fail "the node does not answer on $API_URL yet (journalctl -u multiplet-console); 'multiplet limits' works once it does"
else
  step "Node only (--no-control-plane)"
  note "join it to your control plane: sudo $ROOT/app/bin/multiplet-node --state $CONTROL_ROOT join https://CONTROL -   (then paste the token)"
fi

} 8<&-

# ---- done -------------------------------------------------------------------------------------
ELAPSED=$((SECONDS / 60))
step "Done in $ELAPSED min."
if [ "$CONTROL_PLANE" -eq 1 ]; then
cat <<EOF

  Multiplet is running on this machine. \`multiplet\` is on your PATH and logged in.

  Run a first fleet (two agents, each in its own VM) against any OpenAI-compatible model server:

    multiplet secret set my-key              # paste the server's API key (skip for a server without one)
    multiplet model set my-model --url https://HOST/v1 --model MODEL_ID --key my-key
    multiplet run $HERE/examples/first-fleet.yaml --yes --watch

  A model server on a private address (this machine or your network) must be allowed first:
  add it to "modelEndpoints": {"allow": ["10.0.0.5/32"]} in $ROOT/platform.json and
  \`sudo systemctl restart multiplet-host multiplet-console\` (or pass --allow-endpoint to this script).

  The dashboard:                   http://127.0.0.1:$API_PORT/dashboard/ (token: sudo cat $CONTROL_ROOT/admin.token)
  What the machine offers fleets:  multiplet capacity
  Configuration, explained:        $HERE/docs/configuration.md
  Day-to-day operation:            $HERE/node/docs/operations.md
EOF
fi
