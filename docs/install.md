# Installing Multiplet

One command installs Multiplet on this machine and leaves `multiplet run`
working:

```bash
git clone https://github.com/approximatelabs/multiplet.git
cd multiplet
./install.sh
```

Run it as your own user. It asks once before changing the machine (`--yes` skips the question),
uses `sudo` for what needs root, and can be run again at any time: each step checks what is
already there, so an interrupted install continues and a run after `git pull` upgrades.

## What you need

| | |
|---|---|
| Operating system | Ubuntu 24.04, x86-64. Other Linux distributions may work; package names differ. macOS is not supported yet. |
| Virtualization | KVM (`/dev/kvm`). On a cloud VM this means nested virtualization. |
| CPU and memory | At least 4 CPUs and 8 GiB. Each agent VM guarantees 512 MiB or more, so memory decides how many agents fit: about 70 on a 48 GiB machine. |
| Disk | 50 GiB free on the host partition (the default sparse XFS image uses 80% of free space and requires at least 40 GiB), or 40 GiB on an existing XFS partition mounted with `prjquota`; the base VM image is 5 GiB and every fleet keeps its files, VM disks and model calls. |
| A model | Any OpenAI-compatible server: a hosted API with a key, or vLLM, SGLang or Ollama on your network. Multiplet does not include a model. |
| Network | Outbound HTTPS and HTTP during the install (packages, Ubuntu `debootstrap`/apt mirrors, Firecracker, the base image). |
| Time | 15 to 45 minutes, mostly the base image's package downloads. |

No GPU is needed unless you serve the model on this machine yourself.

## What the installer does

1. **Checks the machine** (KVM, CPUs, memory, a git clone without local changes) and installs
   packages: XFS tools, `debootstrap`, NFS-Ganesha, `conntrack`, `nftables`, `iptables`, `jq`,
   `rsync`, `uidmap`, a C toolchain and the native build libraries.
2. **Makes the node's storage** at `/data/multiplet` (`--root DIR` to change it). VM disks are
   copy-on-write clones and every fleet has a disk quota, which needs XFS with reflinks, mounted
   with project quotas. If that directory is not already on such a filesystem, the installer
   creates a sparse XFS file beside it (`/data/multiplet.xfs.img`, sized to 80% of the free
   space; it takes space only as data is written) and a systemd mount unit. To use a real disk
   instead, format it (`mkfs.xfs -m reflink=1`), mount it at the root with the `prjquota`
   option, and run the installer.
3. **Creates the service user** `multiplet`. Per-fleet egress uses the native proxy and
   its own `multiplet-proxy` account.
4. **Fetches Firecracker, its jailer and a guest kernel** (pinned versions, checksummed) and
   **builds the base VM image**: Ubuntu 24.04 with the tools agents use. This is the long step.
5. **Builds the Affordance agent runtime** at the commit `node/runtime/affordance.lock.json`
   pins, from a clone of its repository (`--affordance PATH_OR_URL` or `$AFFORDANCE_REPOSITORY`;
   default its public URL). It installs the Rust toolchain for your user if there is none, with
   the `rustup-init` of the pinned version, checked against its published sha256.
6. **Writes `/data/multiplet/platform.json`** sized to the machine: a quarter of the CPUs and
   memory are kept for the host, the rest is what fleets may reserve. An existing file is left
   as it is. [configuration.md](configuration.md) explains every choice in it.
7. **Installs the node** from a checksummed Rust release and starts three systemd services
   (`multiplet-host`, `multiplet-memreclaim`, `multiplet-console`).
   Each release contains the native binaries, the pinned Affordance harness and apps,
   guest boot scripts, image tools, configuration and viewer assets. The installer builds and
   verifies the release before it switches services to it.
8. **Opens admission.** The node serves the API the `multiplet` command talks to on
   `127.0.0.1:8118` itself (node/api/SPEC.md "Public API"); a node of an earlier release that
   was joined to a separate local control plane leaves it. `--no-control-plane` skips this,
   for a node that joins a control plane on another machine
   (`sudo /data/multiplet/app/bin/multiplet-node --state /data/multiplet/control join https://CONTROL -`,
   with the join token on standard input, so it is not in the process list).
9. **Puts `multiplet` on your `PATH`**, logged in to the node with its admin token.

## What it changes on the machine

Everything Multiplet owns is under the root directory (`/data/multiplet`). Outside it:

- packages installed with `apt`;
- the unprivileged egress account `multiplet-proxy`;
- `/usr/local/bin/multiplet`;
- the user `multiplet`;
- systemd units: `multiplet-host`, `multiplet-console` (the node, which also serves the API on
  127.0.0.1:8118), `multiplet-memreclaim`, `multiplet.slice`, a mount unit for the fleets'
  workspaces, and the storage mount unit if a sparse file was made;
- `system.slice` gets CPU weight 1000, so the machine's own services outweigh agent VMs 10 to 1;
- the packaged `nfs-ganesha.service` is masked: each fleet runs its own NFS server;
- `needrestart` is told to defer restarts of Multiplet's services;
- for your user: Rust in your home directory, and `~/.config/multiplet` (the login).

## After it finishes

```bash
multiplet secret set my-key          # paste your model server's API key
multiplet model set my-model --url https://HOST/v1 --model MODEL_ID --key my-key
multiplet run examples/first-fleet.yaml --yes --watch
```

- A server without a key: leave out `secret set` and `--key`.
- A server on a private address (this machine, your LAN, a VPN) must be allowed by the node
  first: pass `--allow-endpoint 10.0.0.5/32` to the installer, or add it to
  `"modelEndpoints": {"allow": [...]}` in `platform.json` and restart `multiplet-host` and
  `multiplet-console`. A node refuses private addresses unless its operator lists them, because
  the node itself connects to the URL a fleet file names.
- `multiplet capacity` shows what the machine offers fleets; `multiplet limits` shows the
  limits a fleet file must fit.
- The dashboard is at `http://127.0.0.1:8118/dashboard/` (sign in with the admin token, or open
  `/dashboard/#token=TOKEN`; the fragment never leaves the browser): every
  fleet, paste-and-launch, each fleet's runs and actions. The API the CLI uses is the node's own,
  at `http://127.0.0.1:8118` with the same token
  (`sudo cat /data/multiplet/control/admin.token`).
- Node commands (`hold`, `overview`, `incidents`, `capacity`): `sudo multiplet node --state
  /data/multiplet/control COMMAND`.

## When something fails

The installer stops at the first step that fails, says what failed and where the log is, and
can be run again after you fix it.

| Message | What to do |
|---|---|
| `/dev/kvm is missing` | Enable virtualization in the firmware, or nested virtualization for a VM. |
| `the kernel NFS server (nfs-server.service) is enabled` | Each fleet's NFS server needs port 2049. If nothing on the machine needs the kernel server, `sudo systemctl disable --now nfs-server.service`. |
| `... is not on XFS with reflinks and project quotas` | The root directory exists with files in it on another filesystem. Move it aside, or mount XFS there with `prjquota`. |
| `the base image did not build` | Usually a network failure during package downloads (`/tmp/multiplet-golden.*.log`; the installer prints the exact path). Run the installer again. |
| `does not have the pinned Affordance commit` | Update your Affordance clone (`git fetch`), or pass `--affordance` with its URL. |
| `the node did not install` | `/tmp/multiplet-node-install.*.log` (exact path printed by the installer) has the checker's lines; each names its fix. |
| A fleet stays `queued` or `starting` | `multiplet status FLEET` gives the reason. `model endpoint ...: ... is not a public address` means the allow list above. |

## Upgrading and removing

- **Upgrade:** `git pull`, then `./install.sh` again. New fleets wait while the node switches.
  Running fleets stay up when the upgrade changes nothing their agents run. When it does, the
  installer leaves the installed release selected and names the fleets: stop them (`multiplet stop --yes FLEET`),
  run it again, then resume them (`multiplet resume --yes FLEET`).
- **Rollback:** select a prepared previous Rust release by its exact directory name.
  The [node operations guide](../node/docs/operations.md#deploying-changes) gives the
  switch command and admission requirements.
- **Remove:** stop and disable the `multiplet-*` units and delete them from
  `/etc/systemd/system` with `multiplet.slice` and the drop-ins
  `/etc/systemd/system/{system,user}.slice.d/50-multiplet.conf` and
  `/etc/needrestart/conf.d/99-multiplet-critical-services.conf`; `systemctl daemon-reload`;
  unmount and delete the root directory (and `/data/multiplet.xfs.img` and its mount unit if
  the installer made them); remove `/usr/local/bin/multiplet` and the users `multiplet` and `multiplet-proxy`.

## Doing it by hand

Each step of `install.sh` is a few commands and can be run separately; the script is the
reference. [node/docs/operations.md](../node/docs/operations.md) covers the node in depth:
requirements, every `platform.json` key, services, deploying changes, disk quotas, networking
and recovery.
