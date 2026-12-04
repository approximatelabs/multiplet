//! Stage native release assets, compile packaged Rust binaries, and build the pinned Affordance runtime.
use super::{
    config::{write_atomic, Result},
    inventory::{PACKAGED_BINARIES, UNIT_POLICY_INPUTS},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;

const VIEWER_ASSETS: &str = "viewer/static";

#[derive(Debug, Clone, Deserialize)]
struct AffordanceLock {
    commit: String,
    tree: String,
    harness_contract: u64,
    #[serde(default)]
    features: Vec<String>,
    #[serde(default)]
    runtime_break: u64,
}

#[derive(Debug, Clone, Serialize)]
struct VendorProvenance {
    schema: u32,
    upstream_commit: String,
    upstream_tree: String,
    harness_contract: u64,
    upstream_files: BTreeMap<String, String>,
    files: BTreeMap<String, String>,
    runtime_features: Vec<String>,
    source: &'static str,
    source_tree_sha256: String,
}

#[derive(Debug, Clone, Serialize)]
struct HarnessBuildSidecar {
    schema: u32,
    binary_sha256: String,
    vendor: VendorProvenance,
}

#[derive(Debug, Clone, Serialize)]
struct RuntimeArtifact {
    binary_sha256: String,
    build_record_verified: bool,
    matches_current_source: bool,
    build: HarnessBuildSidecar,
}

#[derive(Debug, Clone, Serialize)]
struct ReleaseBuildRecord {
    created_at: f64,
    multiplet_commit: String,
    upstream_affordance_commit: String,
    runtime_binary_sha256: String,
    source_tree_sha256: String,
    files: BTreeMap<String, String>,
    runtime_vendor: VendorProvenance,
    runtime_artifact: RuntimeArtifact,
}

#[derive(Debug, Clone, Serialize)]
pub struct StageProgramsReceipt {
    pub programs: usize,
}

pub(super) fn sha256_file(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn tree_digest(files: &BTreeMap<String, String>) -> Result<String> {
    let encoded = serde_json::to_vec(files)?;
    Ok(format!("{:x}", Sha256::digest(&encoded)))
}

fn collect_digests(root: &Path, dir: &Path, files: &mut BTreeMap<String, String>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_digests(root, &path, files)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)?
                .to_str()
                .ok_or_else(|| format!("non-UTF8 path {}", path.display()))?;
            files.insert(rel.to_owned(), sha256_file(&path)?);
        }
    }
    Ok(())
}

fn checked(cmd: &mut Command) -> Result<()> {
    let status = cmd.status()?;
    if !status.success() {
        return Err(format!("{cmd:?} exited with {status}").into());
    }
    Ok(())
}

fn git_output(repo: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(repo).args(args).output()?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn extract_git_tree(repo: &Path, spec: &str, dest: &Path, paths: &[&str]) -> Result<()> {
    fs::create_dir_all(dest)?;
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo)
        .args(["-c", "tar.umask=0022", "archive", "--format=tar", spec]);
    if !paths.is_empty() {
        cmd.arg("--").args(paths);
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(format!(
            "git archive {spec} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    let mut archive = tar::Archive::new(out.stdout.as_slice());
    archive.unpack(dest)?;
    Ok(())
}

/// Extract the runtime assets required by an installed release from Git.
pub fn stage_assets(repo: &Path, commit: &str, dest: &Path) -> Result<()> {
    let commit = git_output(repo, &["rev-parse", "--verify", "--end-of-options", &format!("{commit}^{{commit}}")])?;
    if fs::read_dir(dest)?.next().is_some() {
        return Err("staging directory must be empty".into());
    }
    extract_git_tree(
        repo,
        &format!("{commit}:node"),
        dest,
        &[
            "apps/affordance",
            "platform/guest",
            "runtime/affordance.lock.json",
            "ops/layout.json",
            "ops/needrestart.conf",
        ],
    )?;
    extract_git_tree(repo, &format!("{commit}:{VIEWER_ASSETS}"), &dest.join(VIEWER_ASSETS), &[])?;
    extract_git_tree(repo, &format!("{commit}:images"), &dest.join("images"), &[])?;
    for notice in ["LICENSE", "THIRD_PARTY_NOTICES.md"] {
        let spec = format!("{commit}:{notice}");
        if git_output(repo, &["cat-file", "-e", &spec]).is_ok() {
            extract_git_tree(repo, &commit, dest, &[notice])?;
        }
    }
    write_atomic(
        &dest.join("multiplet"),
        b"#!/bin/sh\nexec \"$(dirname -- \"$0\")/bin/multiplet-node\" \"$@\"\n",
        0o755,
    )?;
    Ok(())
}

fn pinned_rust_channel(repo: &Path) -> Option<String> {
    let text = fs::read_to_string(repo.join("rust-toolchain.toml")).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("channel") {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('=') {
                let val = rest.trim().trim_matches('"');
                if !val.is_empty() {
                    return Some(val.to_owned());
                }
            }
        }
    }
    None
}

fn check_clean_build_sources(repo: &Path, commit: &str) -> Result<()> {
    let status = git_output(
        repo,
        &[
            "status",
            "--porcelain",
            "--",
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "crates",
            VIEWER_ASSETS,
        ],
    )?;
    if !status.is_empty() {
        return Err("native build sources have uncommitted changes".into());
    }
    let diff = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "diff",
            "--quiet",
            commit,
            "--",
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "crates",
            VIEWER_ASSETS,
        ])
        .status()?;
    if !diff.success() {
        return Err("native build sources differ from the requested release".into());
    }
    Ok(())
}

/// Compile every crate binary in `PACKAGED_BINARIES` into `dest/bin/` and write `bin/native.sha256`.
pub fn stage_programs(crates: &Path, dest: &Path, cache: &Path) -> Result<StageProgramsReceipt> {
    stage_programs_with(crates, dest, cache, Path::new("cargo"))
}

/// One Cargo invocation for every packaged crate (they are one workspace): the dependencies
/// build once and in parallel. Some binary names repeat across crates (`launcher`,
/// `vm_exec`), so each program is taken from the artifact Cargo reports for its own crate,
/// never from the shared `release/` directory. The manifest is written only after the build
/// succeeded and every program was found.
fn stage_programs_with(
    crates: &Path,
    dest: &Path,
    cache: &Path,
    cargo_bin: &Path,
) -> Result<StageProgramsReceipt> {
    let bin = dest.join("bin");
    fs::create_dir_all(&bin)?;
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;
    let mut cargo = Command::new(cargo_bin);
    cargo
        .current_dir(crates)
        .env("CARGO_TARGET_DIR", cache)
        .args(["build", "--locked", "--release", "--message-format=json-render-diagnostics", "--bins"])
        .stdout(Stdio::piped());
    for group in PACKAGED_BINARIES {
        cargo.args(["-p", group.package]);
    }
    let out = cargo.output()?;
    if !out.status.success() {
        return Err(format!("building the packaged programs failed ({})", out.status).into());
    }
    // (crate directory, binary) -> the executable Cargo built.
    let mut built = BTreeMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if msg["reason"] != "compiler-artifact" {
            continue;
        }
        let (Some(manifest), Some(name), Some(exe)) =
            (msg["manifest_path"].as_str(), msg["target"]["name"].as_str(), msg["executable"].as_str())
        else {
            continue;
        };
        let dir = Path::new(manifest).parent().and_then(Path::file_name).and_then(|d| d.to_str());
        if let Some(dir) = dir {
            built.insert((dir.to_owned(), name.to_owned()), PathBuf::from(exe));
        }
    }
    let mut manifest = NamedTempFile::new_in(&bin)?;
    let mut count = 0;
    for group in PACKAGED_BINARIES {
        for &name in group.binaries {
            let exe = built
                .get(&(group.crate_dir.to_owned(), name.to_owned()))
                .ok_or_else(|| format!("cargo reported no {name} for {}", group.crate_dir))?;
            let program = bin.join(name);
            fs::copy(exe, &program)?;
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
            writeln!(manifest, "{}  bin/{name}", sha256_file(&program)?)?;
            count += 1;
        }
    }
    manifest
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    manifest.as_file().sync_all()?;
    manifest.persist(bin.join("native.sha256"))?;
    Ok(StageProgramsReceipt { programs: count })
}

fn write_unit_policy_hash(repo: &Path, commit: &str, dest: &Path) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo)
        .args(["ls-tree", commit, "--"])
        .args(UNIT_POLICY_INPUTS);
    let out = cmd.output()?;
    if !out.status.success() {
        return Err("computing unit policy hash failed".into());
    }
    let digest = format!("{:x}\n", Sha256::digest(&out.stdout));
    write_atomic(&dest.join("ops/unit-policy.sha256"), digest.as_bytes(), 0o644)
}

/// Compose `*_script.tsx` from shell tool scripts in `runtime/views/multiplet/`.
fn compose_scripts(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let p = entry?.path();
        if p.is_dir() {
            compose_scripts(&p)?;
        } else if p.extension().is_some_and(|s| s == "sh") {
            let text = fs::read_to_string(&p)?
                .replace("\r\n", "\n")
                .replace('\r', "\n");
            let script = serde_json::to_string(&text)?;
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("invalid tool name")?;
            let stem = p
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or("invalid tool stem")?;
            let output = format!(
                "// Generated from {name}; edit the shell script.\nexport const script = {script};\n"
            );
            fs::write(p.with_file_name(format!("{stem}_script.tsx")), output)?;
        }
    }
    Ok(())
}

/// Build the pinned Affordance harness binary, compose views, and write `build.json`.
#[cfg(test)]
pub fn stage_runtime(
    tree: &Path,
    commit: &str,
    affordance_repo: &Path,
    cache_base: &Path,
) -> Result<String> {
    stage_runtime_with_toolchain(tree, commit, affordance_repo, cache_base, None)
}

fn stage_runtime_with_toolchain(
    tree: &Path,
    commit: &str,
    affordance_repo: &Path,
    cache_base: &Path,
    rust_toolchain: Option<&str>,
) -> Result<String> {
    let runtime = tree.join("runtime");
    let lock: AffordanceLock =
        serde_json::from_slice(&fs::read(runtime.join("affordance.lock.json"))?)?;
    if !matches!(lock.tree.len(), 40 | 64)
        || !lock.tree.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("invalid locked Affordance tree hash".into());
    }
    let actual_tree = git_output(
        affordance_repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{}^{{tree}}", lock.commit),
        ],
    )?;
    if actual_tree != lock.tree {
        return Err("Affordance dependency tree differs from the lock".into());
    }

    let source_stage = tempfile::Builder::new()
        .prefix(".affordance-")
        .tempdir_in(&runtime)?;
    let source = source_stage.path().join("source");
    fs::create_dir(&source)?;
    let archive_file = source_stage.path().join("upstream.tar");
    checked(
        Command::new("git")
            .arg("-C")
            .arg(affordance_repo)
            .args(["-c", "tar.umask=0022", "archive", &lock.commit])
            .stdout(Stdio::from(File::create(&archive_file)?)),
    )?;

    let mut links = Vec::new();
    let mut dirs = Vec::new();
    for entry in tar::Archive::new(File::open(&archive_file)?).entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        if kind.is_symlink() {
            let link = entry.link_name()?.ok_or("missing Git symlink target")?;
            if link.is_absolute() {
                return Err("absolute symlink in dependency archive".into());
            }
            links.push(source.join(entry.path()?));
        } else if kind.is_dir() {
            dirs.push((source.join(entry.path()?), entry.header().mtime()?));
        } else if !kind.is_file() {
            return Err("unexpected entry in dependency archive".into());
        }
        if !entry.unpack_in(&source)? {
            return Err("path outside dependency archive".into());
        }
    }
    for link in links {
        if !driver::system::resolve(&link)?.starts_with(&source) {
            return Err("symlink outside dependency archive".into());
        }
    }
    for (path, secs) in dirs {
        let mtime = UNIX_EPOCH
            .checked_add(Duration::from_secs(secs))
            .ok_or("directory timestamp out of range")?;
        File::open(path)?.set_modified(mtime)?;
    }

    // Verify Affordance contract version matches the lock.
    let host_rs = fs::read_to_string(source.join("src/runtime/host.rs"))?;
    let contract: u64 = regex::Regex::new(r"CONTRACT_VERSION: u32 = (\d+)")
        .expect("static regex")
        .captures(&host_rs)
        .ok_or("missing Affordance CONTRACT_VERSION")?[1]
        .parse()?;
    if contract != lock.harness_contract {
        return Err("Affordance contract disagrees with dependency lock".into());
    }

    // Compose runtime/views = upstream views + product views + generated script modules.
    let views = runtime.join("views");
    checked(
        Command::new("cp")
            .args(["-aL", "--"])
            .arg(source.join("views"))
            .arg(&views),
    )?;
    let apps = views.join("multiplet");
    if apps.symlink_metadata().is_ok() {
        return Err("upstream dependency already contains the product views".into());
    }
    checked(
        Command::new("cp")
            .args(["-aL", "--"])
            .arg(tree.join("apps/affordance/views/multiplet"))
            .arg(&apps),
    )?;
    compose_scripts(&apps)?;

    let mut upstream_files = BTreeMap::new();
    collect_digests(&source, &source, &mut upstream_files)?;
    let vendor_tree_sha = tree_digest(&upstream_files)?;

    // Build Affordance binary with shared locked cache keyed by tree hash.
    let bin_name = if lock.features.iter().any(|f| f == "run_command") {
        "affordance"
    } else {
        "agents"
    };
    let target = std::path::absolute(cache_base.join(&lock.tree))?;
    fs::create_dir_all(&target)?;
    let target_guard = File::open(&target)?;
    target_guard.lock()?;
    let mut cargo_cmd = Command::new("cargo");
    cargo_cmd
        .args(["build", "--locked", "--release", "--bin", bin_name])
        .current_dir(&source)
        .env("CARGO_TARGET_DIR", &target);
    if let Some(ch) = rust_toolchain {
        cargo_cmd.env("RUSTUP_TOOLCHAIN", ch);
    }
    checked(&mut cargo_cmd)?;

    let built_bin = target.join("release").join(bin_name);
    let harness_dir = tree.join("harness");
    fs::create_dir_all(&harness_dir)?;
    let staged_bin = harness_dir.join("agents");
    fs::copy(&built_bin, &staged_bin)?;
    fs::set_permissions(&staged_bin, fs::Permissions::from_mode(0o755))?;
    let binary_sha = sha256_file(&staged_bin)?;

    let vendor = VendorProvenance {
        schema: 1,
        upstream_commit: lock.commit.clone(),
        upstream_tree: lock.tree.clone(),
        harness_contract: lock.harness_contract,
        upstream_files: upstream_files.clone(),
        files: upstream_files,
        runtime_features: lock.features,
        source: "unmodified upstream Affordance",
        source_tree_sha256: vendor_tree_sha,
    };
    let sidecar = HarnessBuildSidecar {
        schema: 1,
        binary_sha256: binary_sha.clone(),
        vendor: vendor.clone(),
    };
    let mut sidecar_bytes = serde_json::to_vec_pretty(&sidecar)?;
    sidecar_bytes.push(b'\n');
    write_atomic(&harness_dir.join("agents.build.json"), &sidecar_bytes, 0o644)?;
    write_atomic(&built_bin.with_extension("build.json"), &sidecar_bytes, 0o644)?;
    drop(target_guard);
    // Keep upstream bundled tokenizer asset and license/notice files if present.
    let bundled_tok = source.join("assets/gpt2-tokenizer.json");
    if bundled_tok.is_file() {
        let tok_dest = runtime.join("affordance/assets/gpt2-tokenizer.json");
        fs::create_dir_all(tok_dest.parent().unwrap())?;
        fs::copy(&bundled_tok, &tok_dest)?;
    }
    for notice in ["LICENSE", "THIRD_PARTY_NOTICES.md"] {
        let src_notice = source.join(notice);
        if src_notice.is_file() {
            let dest_notice = runtime.join("affordance").join(notice);
            fs::create_dir_all(dest_notice.parent().unwrap())?;
            fs::copy(&src_notice, &dest_notice)?;
        }
    }
    drop(source_stage);

    // Verify native.sha256 and attest every packaged file in build.json.
    checked(
        Command::new("sha256sum")
            .current_dir(tree)
            .args(["--status", "-c", "bin/native.sha256"]),
    )?;
    let mut product_files = BTreeMap::new();
    for dir in ["images", "ops", "platform", "apps", "runtime/views", "viewer"] {
        collect_digests(tree, &tree.join(dir), &mut product_files)?;
    }
    for file in [
        "multiplet",
        "bin/native.sha256",
        "runtime/affordance.lock.json",
    ] {
        product_files.insert(file.to_owned(), sha256_file(&tree.join(file))?);
    }
    let record = ReleaseBuildRecord {
        created_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64(),
        multiplet_commit: commit.to_owned(),
        upstream_affordance_commit: lock.commit,
        runtime_binary_sha256: binary_sha.clone(),
        source_tree_sha256: tree_digest(&product_files)?,
        files: product_files,
        runtime_vendor: vendor,
        runtime_artifact: RuntimeArtifact {
            binary_sha256: binary_sha.clone(),
            build_record_verified: true,
            matches_current_source: true,
            build: sidecar,
        },
    };
    let mut record_bytes = serde_json::to_vec_pretty(&record)?;
    record_bytes.push(b'\n');
    write_atomic(&tree.join("build.json"), &record_bytes, 0o644)?;
    let _ = lock.runtime_break; // validated by deserialization
    Ok(binary_sha)
}

/// Full release staging: assets + compiled binaries + unit policy hash + Affordance runtime.
pub fn stage_full_release(node: &Path, commit: &str, dest: &Path) -> Result<()> {
    let repo = PathBuf::from(git_output(node, &["rev-parse", "--show-toplevel"])?);
    check_clean_build_sources(&repo, commit)?;
    stage_assets(&repo, commit, dest)?;

    let cache_base = env::var_os("CARGO_TARGET_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| node.join(".runtime"));
    let cache = std::path::absolute(cache_base.join("multiplet-packaging"))?;
    fs::create_dir_all(&cache)?;
    let guard = File::open(&cache)?;
    guard.lock()?;

    // Clean workspace crates if the git tree or checkout path changed (avoids stale mtimes: a
    // tree unpacked from an archive carries the commit's time, which can be older than the
    // last build). A checkout that only `git checkout` updates gives every changed file a
    // fresh time, so Cargo's own fingerprints are right; MULTIPLET_STAGE_GIT_CHECKOUT=1 says
    // the sources are such a checkout and skips the clean (and the full rebuild it causes).
    let workspace_trees = git_output(
        &repo,
        &[
            "rev-parse",
            &format!("{commit}:Cargo.toml"),
            &format!("{commit}:Cargo.lock"),
            &format!("{commit}:rust-toolchain.toml"),
            &format!("{commit}:crates"),
            &format!("{commit}:{VIEWER_ASSETS}"),
        ],
    )?;
    let inputs = format!("{:x}\n", Sha256::digest(format!("{workspace_trees}\n{}", repo.display())));
    let inputs_file = cache.join(".multiplet-inputs");
    let prev = fs::read_to_string(&inputs_file).unwrap_or_default();
    let _ = fs::remove_file(&inputs_file);
    let trusted = env::var_os("MULTIPLET_STAGE_GIT_CHECKOUT").is_some_and(|v| v == "1");
    if prev != inputs && !trusted {
        for group in PACKAGED_BINARIES {
            if !cache.join("release").is_dir() {
                break;
            }
            let manifest = repo.join("crates").join(group.crate_dir).join("Cargo.toml");
            let _ = Command::new("cargo")
                .args(["clean", "--quiet", "--release", "--manifest-path"])
                .arg(&manifest)
                .args(["--package", group.package])
                .env("CARGO_TARGET_DIR", &cache)
                .status();
        }
    }

    stage_programs(&repo.join("crates"), dest, &cache)?;
    write_unit_policy_hash(&repo, commit, dest)?;
    check_clean_build_sources(&repo, commit)?;
    write_atomic(&inputs_file, inputs.as_bytes(), 0o644)?;
    drop(guard);

    let affordance_repo = env::var_os("AFFORDANCE_REPOSITORY")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let home = PathBuf::from(env::var_os("HOME")?);
            let dev = home.join("affordance");
            if dev.join(".git").exists() {
                return Some(dev);
            }
            let cached = home.join(".cache/multiplet/affordance");
            if cached.join(".git").exists() {
                return Some(cached);
            }
            Some(dev)
        })
        .ok_or("missing AFFORDANCE_REPOSITORY")?;
    let affordance_cache = env::var_os("CARGO_TARGET_DIR")
        .filter(|s| !s.is_empty())
        .map(|p| node.join("runtime/affordance").join(p))
        .unwrap_or_else(|| node.join(".runtime/affordance-target"));
    let rust_channel = pinned_rust_channel(&repo);
    stage_runtime_with_toolchain(dest, commit, &affordance_repo, &affordance_cache, rust_channel.as_deref())?;
    normalize_modes(dest)
}

/// Give every directory of a staged tree 0755, every executable file 0755 and every other
/// file 0644, whatever the umask it was staged under (the node's services run as another
/// user and must read it). Symlinks are left alone.
fn normalize_modes(dir: &Path) -> Result<()> {
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            normalize_modes(&entry.path())?;
        } else if kind.is_file() {
            let exec = entry.metadata()?.mode() & 0o111 != 0;
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(if exec { 0o755 } else { 0o644 }))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_runtime_composes_scripts_attests_build_and_strips_upstream_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let upstream = tmp.path().join("upstream");
        let tree = tmp.path().join("release");
        let cache = tmp.path().join("cache");
        for dir in ["src/runtime", "views/lib", "assets"] {
            fs::create_dir_all(upstream.join(dir)).unwrap();
        }
        fs::write(
            upstream.join("src/runtime/host.rs"),
            "pub const CONTRACT_VERSION: u32 = 3;\n",
        )
        .unwrap();
        fs::write(upstream.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(
            upstream.join("Cargo.toml"),
            "[package]\nname = 'agents'\nversion = '0.0.1'\nedition = '2021'\n",
        )
        .unwrap();
        fs::write(
            upstream.join("Cargo.lock"),
            "version = 3\n[[package]]\nname = 'agents'\nversion = '0.0.1'\n",
        )
        .unwrap();
        fs::write(upstream.join("views/lib/tool.tsx"), "export const x = 1;\n").unwrap();
        fs::write(upstream.join("assets/gpt2-tokenizer.json"), "{}\n").unwrap();
        git_output(&upstream, &["init", "--quiet"]).unwrap();
        git_output(&upstream, &["add", "."]).unwrap();
        git_output(
            &upstream,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@localhost",
                "commit",
                "--quiet",
                "-m",
                "fixture",
            ],
        )
        .unwrap();
        let commit = git_output(&upstream, &["rev-parse", "HEAD"]).unwrap();
        let tree_hash = git_output(&upstream, &["rev-parse", "HEAD^{tree}"]).unwrap();

        for dir in [
            "images",
            "ops",
            "platform",
            "apps/affordance/views/multiplet",
            "runtime",
            "viewer",
            "bin",
        ] {
            fs::create_dir_all(tree.join(dir)).unwrap();
        }
        fs::write(
            tree.join("apps/affordance/views/multiplet/tool.sh"),
            "echo hello\r\n",
        )
        .unwrap();
        fs::write(
            tree.join("runtime/affordance.lock.json"),
            serde_json::json!({"commit": commit, "tree": tree_hash, "harness_contract": 3})
                .to_string(),
        )
        .unwrap();
        fs::write(tree.join("multiplet"), "#!/bin/sh\n").unwrap();
        fs::write(tree.join("bin/node"), b"elf").unwrap();
        let sum = sha256_file(&tree.join("bin/node")).unwrap();
        fs::write(tree.join("bin/native.sha256"), format!("{sum}  bin/node\n")).unwrap();

        let sha = stage_runtime(&tree, "abc123", &upstream, &cache).unwrap();
        assert_eq!(sha.len(), 64);
        assert!(tree.join("harness/agents").is_file());
        assert!(tree.join("harness/agents.build.json").is_file());
        assert!(tree.join("build.json").is_file());
        assert!(tree.join("runtime/affordance/assets/gpt2-tokenizer.json").is_file());
        assert!(!tree.join("runtime/affordance/src").exists());
        let generated =
            fs::read_to_string(tree.join("runtime/views/multiplet/tool_script.tsx")).unwrap();
        assert!(generated.contains(r#"export const script = "echo hello\n";"#));
    }

    #[test]
    fn stage_assets_reads_the_requested_git_object_without_shipping_python_or_wrappers() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("product checkout");
        for (file, content) in [
            ("node/apps/affordance/asset", "committed"),
            ("node/platform/guest/agent-boot", "#!/bin/sh"),
            ("node/runtime/affordance.lock.json", "{}"),
            ("node/ops/layout.json", "{}"),
            ("node/ops/needrestart.conf", ""),
            ("node/src/legacy.py", "legacy"),
            ("viewer/static/index.html", "viewer"),
            ("images/fetch.sh", "#!/bin/sh"),
        ] {
            let path = repo.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        git_output(&repo, &["init", "-q"]).unwrap();
        git_output(&repo, &["add", "."]).unwrap();
        let commit = || {
            git_output(
                &repo,
                &[
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.org",
                    "commit",
                    "-qm",
                    "fixture",
                ],
            )
            .unwrap()
        };
        commit();
        let original = git_output(&repo, &["rev-parse", "HEAD"]).unwrap();
        fs::write(repo.join("node/apps/affordance/asset"), "later revision").unwrap();
        git_output(&repo, &["add", "node/apps/affordance/asset"]).unwrap();
        commit();
        fs::write(repo.join("node/src/local-only"), "personal").unwrap();
        let dest = temp.path().join("release with spaces");
        fs::create_dir(&dest).unwrap();

        assert!(stage_assets(&repo, "missing-commit", &dest).is_err());
        assert!(fs::read_dir(&dest).unwrap().next().is_none());
        stage_assets(&repo, &original, &dest).unwrap();
        assert!(!dest.join("src").exists());
        assert!(dest.join("images/fetch.sh").is_file());
        assert!(dest.join("viewer/static/index.html").is_file());
        assert!(dest.join("multiplet").is_file());
        assert!(stage_assets(&repo, "HEAD", &dest).is_err());
        assert_eq!(
            fs::read_to_string(dest.join("apps/affordance/asset")).unwrap(),
            "committed"
        );
    }

    #[test]
    fn stage_publishes_the_program_manifest_only_after_every_cargo_build_succeeds() {
        let temp = tempfile::tempdir().unwrap();
        let crates = temp.path().join("crates");
        let cache = temp.path().join("cache");
        let dest = temp.path().join("stage");
        let tools = temp.path().join("tools");
        for group in PACKAGED_BINARIES {
            fs::create_dir_all(crates.join(group.crate_dir)).unwrap();
        }
        fs::create_dir_all(cache.join("release")).unwrap();
        fs::create_dir(&tools).unwrap();
        let fail_marker = tools.join("fail-package");
        let cargo = tools.join("cargo");
        // Each packaged crate's binaries as Cargo reports them, plus a same-named `vm_exec` of
        // another crate that must not be taken for nodecore's.
        let mut artifacts = String::from("emit other vm_exec\n");
        for group in PACKAGED_BINARIES {
            for &name in group.binaries {
                artifacts.push_str(&format!("emit {} {name}\n", group.crate_dir));
            }
        }
        crate::executables::write_executable(
            &cargo,
            &format!(
                r#"#!/bin/sh
set -eu
test "$1 $2 $3 $4 $5" = "build --locked --release --message-format=json-render-diagnostics --bins"
shift 5
fail_pkg=$(cat "{}" 2>/dev/null || true)
while test "$#" -gt 0; do
    test "$1" = -p
    test "$fail_pkg" != "$2" || exit 1
    shift 2
done
mkdir -p "$CARGO_TARGET_DIR/release/deps"
emit() {{
    exe="$CARGO_TARGET_DIR/release/deps/$1-$2"
    echo "$1/$2" > "$exe"
    chmod 755 "$exe"
    printf '{{"reason":"compiler-artifact","manifest_path":"%s/%s/Cargo.toml","target":{{"name":"%s","kind":["bin"]}},"executable":"%s"}}\n' "$PWD" "$1" "$2" "$exe"
}}
{artifacts}"#,
                fail_marker.display()
            ),
        );

        fs::write(&fail_marker, "multiplet-network").unwrap();
        assert!(stage_programs_with(&crates, &dest, &cache, &cargo).is_err());
        assert!(!dest.join("bin/native.sha256").exists());

        fs::remove_file(&fail_marker).unwrap();
        let receipt = stage_programs_with(&crates, &dest, &cache, &cargo).unwrap();

        assert_eq!(receipt.programs, 15);
        let manifest = dest.join("bin/native.sha256");
        let sums = fs::read_to_string(&manifest).unwrap();
        assert_eq!(sums.lines().count(), 15);
        assert!(sums.lines().any(|line| line.ends_with("  bin/resource-io")));
        assert!(sums.lines().any(|line| line.ends_with("  bin/multiplet")));
        assert_eq!(
            fs::metadata(&manifest).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert!(Command::new("sha256sum")
            .args(["--status", "-c", "bin/native.sha256"])
            .current_dir(&dest)
            .status()
            .unwrap()
            .success());
        assert_eq!(
            fs::read_to_string(dest.join("bin/multiplet-host")).unwrap(),
            "node/multiplet-host\n"
        );
        assert_eq!(fs::read_to_string(dest.join("bin/vm_exec")).unwrap(), "nodecore/vm_exec\n");
    }

    /// A tree staged under umask 077 (the rehearsal's) is readable by the node's services:
    /// directories and programs 0755, data 0644, symlinks untouched.
    #[test]
    fn a_tree_staged_under_umask_077_gets_explicit_modes() {
        let temp = tempfile::tempdir().unwrap();
        let dest = temp.path().join("stage");
        // Made by a child under umask 077 (the umask is per process; the tests share one).
        assert!(Command::new("sh").current_dir(temp.path()).arg("-c").arg(
            "umask 077 && mkdir -p stage/bin stage/runtime/views/multiplet && printf elf > stage/bin/multiplet-node \
             && chmod u+x stage/bin/multiplet-node && printf x > stage/runtime/views/multiplet/tool_script.tsx \
             && ln -s /nonexistent stage/runtime/tokenizers").status().unwrap().success());
        assert_eq!(fs::metadata(dest.join("bin")).unwrap().mode() & 0o777, 0o700);
        normalize_modes(&dest).unwrap();
        let mode = |p: &str| fs::metadata(dest.join(p)).unwrap().mode() & 0o777;
        assert_eq!((mode(""), mode("bin"), mode("runtime/views/multiplet")), (0o755, 0o755, 0o755));
        assert_eq!((mode("bin/multiplet-node"), mode("runtime/views/multiplet/tool_script.tsx")), (0o755, 0o644));
        assert!(fs::symlink_metadata(dest.join("runtime/tokenizers")).unwrap().is_symlink());
    }
}
