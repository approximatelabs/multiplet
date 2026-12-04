//! Single native tool for building, staging, publishing, activating, installing services, and GCing immutable node releases.
mod collect;
mod config;
mod deploy_check;
mod inventory;
mod preflight;
mod publish;
mod run;
mod stage;
mod swap;
mod units;
mod upgrade;
#[cfg(test)]
#[path = "../../../tests/support/executables.rs"]
mod executables;

use config::{PlatformConfig, ReleaseName, Result};
use publish::MARKER;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io::{self, ErrorKind},
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::ExitCode,
};
use tempfile::NamedTempFile;

#[derive(Debug, Clone, Serialize)]
pub struct ActivateReceipt {
    pub previous: Option<String>,
    pub current: String,
    pub binary_changed: bool,
}

#[derive(Debug, Clone, Serialize)]
struct StatusReport {
    layout: &'static str,
    current: Option<String>,
    commit: Option<String>,
    releases: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct BuildCommit {
    multiplet_commit: Option<String>,
}

pub fn directories(base: &Path) -> io::Result<BTreeMap<String, PathBuf>> {
    let entries = match base.read_dir() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        result => result?,
    };
    let mut out = BTreeMap::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            out.insert(
                entry
                    .file_name()
                    .into_string()
                    .map_err(|_| io::Error::other("non-UTF8 release name"))?,
                entry.path(),
            );
        }
    }
    Ok(out)
}

fn commit_of(tree: &Path) -> Option<String> {
    fs::read(tree.join("build.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<BuildCommit>(&b).ok())
        .and_then(|c| c.multiplet_commit)
        .filter(|s| !s.is_empty())
}

pub fn current(app: &Path) -> Option<String> {
    let link = app.read_link().ok()?;
    if link.parent()?.file_name()? != "releases" {
        return None;
    }
    link.file_name()?.to_str().map(String::from)
}

fn copy_for_rename(from: &Path, to: &Path, mode: u32) -> Result<NamedTempFile> {
    let mut tmp = NamedTempFile::new_in(to.parent().ok_or("missing parent directory")?)?;
    io::copy(&mut File::open(from)?, &mut tmp)?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

pub fn same_file_contents(a: &Path, b: &Path) -> Result<bool> {
    if !a.try_exists()? || !b.try_exists()? || a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    fn digest(p: &Path) -> io::Result<[u8; 32]> {
        let mut hash = Sha256::new();
        io::copy(&mut File::open(p)?, &mut hash)?;
        Ok(hash.finalize().into())
    }
    Ok(digest(a)? == digest(b)?)
}

pub fn activate(
    root: &Path,
    name: &ReleaseName,
    binary: Option<&Path>,
) -> Result<ActivateReceipt> {
    let releases = root.join("releases");
    let target = releases.join(name.as_str());
    if !target.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err(format!("no release {name} under {}", releases.display()).into());
    }
    if !target.join(MARKER).is_file() {
        return Err(format!("release {name} is incomplete (no {MARKER}); prepare it again").into());
    }
    let app = root.join("app");
    if app.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err(
            "unversioned app/ directory is no longer supported; only versioned releases are supported"
                .into(),
        );
    }
    let previous = current(&app);
    let mut changed = false;
    if let Some(binary) = binary {
        let shipped = target.join("harness/agents");
        let mut record = binary.as_os_str().to_owned();
        record.push(".build.json");
        let record = Path::new(&record);
        changed = shipped.is_file() && !same_file_contents(&shipped, binary)?;
        if changed {
            let tmp = copy_for_rename(&shipped, binary, 0o755)?;
            let side = shipped.with_extension("build.json");
            if side.is_file() {
                copy_for_rename(&side, record, 0o644)?.persist(record)?;
            }
            tmp.persist(binary)?;
        }
    }
    let link_target = Path::new("releases").join(name.as_str());
    let scratch = tempfile::tempdir_in(&releases)?;
    let staged = scratch.path().join("app");
    symlink(&link_target, &staged)?;
    fs::rename(&staged, &app)?;
    Ok(ActivateReceipt {
        previous,
        current: name.as_str().to_owned(),
        binary_changed: changed,
    })
}

fn names(root: &Path) -> Result<Vec<String>> {
    Ok(directories(&root.join("releases"))?
        .into_keys()
        .filter(|n| !n.starts_with('.'))
        .collect())
}

fn run() -> Result<Option<Value>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some((command, rest)) = args.split_first() else {
        return Err("usage: release-tree COMMAND [ARGUMENTS]".into());
    };
    match command.as_str() {
        "default-platform" => return Ok(Some(config::default_platform_cmd(rest)?)),
        "install-services" => {
            let exe = env::current_exe()?;
            let app = exe
                .parent()
                .and_then(Path::parent)
                .ok_or("cannot determine release directory from release-tree executable")?;
            if let Some(opts) = units::InstallServicesOpts::parse(rest)? {
                units::install_services(app, opts, Path::new(units::NEEDRESTART_POLICY))?;
            }
            return Ok(None);
        }
        // Build and stage the release of the checkout NODE belongs to (its HEAD, which must
        // be clean) into the empty directory DEST, on a build machine: the tree a node's
        // `prepare-staged` seals. Prints the commit and the tree's artifact digest.
        "stage" => {
            let [node, dest] = rest else {
                return Err("usage: release-tree stage NODE_DIR DEST".into());
            };
            let (node, dest) = (Path::new(node), Path::new(dest));
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(node)
                .args(["rev-parse", "--verify", "HEAD^{commit}"])
                .output()?;
            if !out.status.success() {
                return Err("stage needs a Git checkout of its release".into());
            }
            let commit = ReleaseName::parse(std::str::from_utf8(&out.stdout)?.trim())?;
            fs::create_dir_all(dest)?;
            stage::stage_full_release(node, commit.as_str(), dest)?;
            return Ok(Some(json!({
                "staged": dest,
                "commit": commit.as_str(),
                "artifact": publish::artifact(dest)?,
            })));
        }
        _ => (),
    }

    let [root_arg, tail @ ..] = rest else {
        return Err(format!("usage: release-tree {command} ROOT [ARGUMENTS]").into());
    };
    let root = Path::new(root_arg);
    let app = root.join("app");

    match (command.as_str(), tail) {
        ("install-new", [node]) => {
            return Ok(Some(serde_json::to_value(upgrade::install_new(
                root,
                Path::new(node),
            )?)?));
        }
        ("prepare-upgrade", [node]) => {
            return Ok(Some(serde_json::to_value(upgrade::prepare_upgrade(
                root,
                Path::new(node),
            )?)?));
        }
        ("prepare-staged", [tree]) => {
            return Ok(Some(serde_json::to_value(upgrade::prepare_staged(
                root,
                Path::new(tree),
            )?)?));
        }
        // The node upgrade contract (RELEASE.md): progress on stderr, the summary on stdout, its exit code.
        ("switch-upgrade", [name, flags @ ..]) if flags.is_empty() || flags == ["--live"] => {
            let name = ReleaseName::parse(name)?;
            let run = run::Run::start("start");
            let from = current(&app);
            let control = PlatformConfig::load(&root.join("platform.json")).ok().map(|(c, _, _)| c.control_root);
            let (exit, error) = match upgrade::switch_upgrade(root, &name, !flags.is_empty(), &run) {
                Ok(_) => (run::DONE, None),
                Err(e) => (*run.exit.lock().unwrap(), Some(e.to_string())),
            };
            if let Some(e) = &error {
                eprintln!("release-tree: {e}");
            }
            std::process::exit(run.finish("switch-upgrade", from.as_deref(), name.as_str(), root, control.as_deref(), exit, error).into());
        }
        // Release = swap binaries (swap.rs): NAME is the current release (or --from) with the
        // programs in BIN_DIR that differ replaced; everything else hard-linked.
        ("derive", [name, programs, flags @ ..]) => {
            let (mut from, mut record) = (None, Value::Null);
            let mut it = flags.iter();
            while let Some(flag) = it.next() {
                match flag.as_str() {
                    "--from" => from = Some(it.next().ok_or("--from needs a release")?.as_str()),
                    "--record" => record = serde_json::from_str(it.next().ok_or("--record needs JSON")?)?,
                    _ => return Err(format!("unknown derive option {flag}").into()),
                }
            }
            let name = ReleaseName::parse(name)?;
            return Ok(Some(swap::derive(root, &name, Path::new(programs), from, record)?));
        }
        // Point app at a sealed release and restart only the services whose programs differ
        // (swap.rs). Progress on stderr, the summary on stdout, exit codes as switch-upgrade's.
        ("swap", [name]) => {
            let name = ReleaseName::parse(name)?;
            let run = run::Run::start("start");
            let from = current(&app);
            let control = PlatformConfig::load(&root.join("platform.json")).ok().map(|(c, _, _)| c.control_root);
            let (exit, error) = match swap::swap(root, &name, &run) {
                Ok(detail) => {
                    *run.detail.lock().unwrap() = Some(detail);
                    (run::DONE, None)
                }
                Err(e) => (*run.exit.lock().unwrap(), Some(e.to_string())),
            };
            if let Some(e) = &error {
                eprintln!("release-tree: {e}");
            }
            std::process::exit(run.finish("swap", from.as_deref(), name.as_str(), root, control.as_deref(), exit, error).into());
        }
        ("prepare-switch", [name]) => {
            let name = ReleaseName::parse(name)?;
            let run = run::Run::start("start");
            let from = current(&app);
            let control = PlatformConfig::load(&root.join("platform.json")).ok().map(|(c, _, _)| c.control_root);
            let (exit, error) = match upgrade::prepare_switch(root, &name, &run) {
                Ok(report) => {
                    *run.usage.lock().unwrap() = Some(report);
                    (run::DONE, None)
                }
                Err(e) => (run::UNCHANGED, Some(e.to_string())),
            };
            if let Some(e) = &error {
                eprintln!("release-tree: {e}");
            }
            std::process::exit(run.finish("prepare-switch", from.as_deref(), name.as_str(), root, control.as_deref(), exit, error).into());
        }
        ("finish-first-install", [name]) => {
            let name = ReleaseName::parse(name)?;
            return Ok(Some(serde_json::to_value(upgrade::finish_first_install(
                root, &name,
            )?)?));
        }
        ("publish", [partial, commit, expected]) => {
            let commit = ReleaseName::parse(commit)?;
            return Ok(Some(serde_json::to_value(publish::publish(
                root,
                Path::new(partial),
                &commit,
                expected,
            )?)?));
        }
        ("units-match", [name]) => {
            let name = ReleaseName::parse(name)?;
            return Ok(Some(json!({"matches": upgrade::units_match(root, &name)?})));
        }
        ("check-host", []) => {
            return Ok(Some(serde_json::to_value(preflight::check(root)?)?));
        }
        ("check-deploy", [control, flags @ ..]) => {
            let mode = match flags {
                [] => deploy_check::Mode::Drained,
                [f] if f == "--live" => deploy_check::Mode::Live,
                [f] if f == "--first-install" => deploy_check::Mode::FirstInstall,
                _ => {
                    return Err(
                        "check-deploy expects CONTROL [--live | --first-install]".into()
                    )
                }
            };
            return Ok(Some(serde_json::to_value(deploy_check::check(
                &app,
                Path::new(control),
                mode,
            )?)?));
        }
        ("status", []) => {
            let report = StatusReport {
                layout: if app.is_symlink() {
                    "versioned"
                } else {
                    "none"
                },
                current: current(&app),
                commit: commit_of(&app),
                releases: names(root)?,
            };
            return Ok(Some(serde_json::to_value(report)?));
        }
        ("gc", _) if !root.join("releases").try_exists()? => {
            return Ok(Some(json!({"removed": [], "kept": {}})));
        }
        _ => (),
    }

    let guard = File::open(root.join("releases"))?;
    guard.lock()?;
    let mut binary = None;
    let mut control = None;
    let mut protect = None;
    let mut keep_override = None;
    let mut dry = false;
    let mut positional = Vec::new();
    let mut it = tail.iter().map(String::as_str);
    while let Some(arg) = it.next() {
        match (command.as_str(), arg) {
            ("activate", "--binary") => {
                binary = Some(Path::new(it.next().ok_or("missing binary path")?))
            }
            ("gc", "--control") => {
                control = Some(Path::new(it.next().ok_or("missing control path")?))
            }
            ("gc", "--protect") => protect = Some(it.next().ok_or("missing protected name")?),
            ("gc", "--keep") => {
                keep_override = Some(it.next().ok_or("missing keep count")?.parse()?)
            }
            ("gc", "--dry-run") => dry = true,
            (_, s) if !s.starts_with("--") => positional.push(s),
            _ => return Err(format!("unknown {command} option {arg}").into()),
        }
    }
    match (command.as_str(), positional.as_slice()) {
        ("activate", [name]) => {
            let name = ReleaseName::parse(name)?;
            Ok(Some(serde_json::to_value(activate(root, &name, binary)?)?))
        }
        ("gc", []) => {
            let tunables = PlatformConfig::load_tunables_from_root(root);
            Ok(Some(serde_json::to_value(collect::collect(
                root,
                control,
                protect,
                keep_override,
                &tunables,
                dry,
            )?)?))
        }
        _ => Err(format!("invalid release-tree {command} arguments").into()),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(Some(value)) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("release-tree: {e}");
            ExitCode::FAILURE
        }
    }
}
