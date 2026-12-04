//! Local inspection and materialization using the deployed run archive format.

use crate::{Error, Result};
use multiplet_spec::json::{self, display, key, truthy};
use serde_json::Value;
use clap::{Parser, Subcommand};
use multiplet_archive::{reader, restore, runpack, seal};
use multiplet_spec::datasets::{self, LocalBlobs};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use crate::terminal::line;
use std::path::{Path, PathBuf};

type Archive = reader::Archive<LocalBlobs>;

#[derive(Parser)]
#[command(name = "multiplet archive")]
struct Arguments {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Write a run folder as a version.
    Pack {
        project: PathBuf,
        out: PathBuf,
        #[arg(long)]
        previous: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        tokenizers: Vec<PathBuf>,
        #[arg(long)]
        no_vm_files: bool,
        #[arg(long)]
        no_disks: bool,
        #[arg(long)]
        node_root: Option<PathBuf>,
    },
    /// List a directory.
    Ls {
        archive: PathBuf,
        #[arg(default_value = "")]
        path: String,
        #[arg(long)]
        json: bool,
    },
    /// Show the tree of a directory.
    Tree {
        archive: PathBuf,
        #[arg(default_value = "")]
        path: String,
        #[arg(short = 'L', long, default_value_t = 2)]
        depth: usize,
    },
    /// Show logical and stored sizes.
    Du {
        archive: PathBuf,
        #[arg(default_value = "")]
        path: String,
        #[arg(long)]
        stored: bool,
    },
    /// Print a file.
    Cat { archive: PathBuf, path: String },
    /// Search text files using the index.
    Grep {
        archive: PathBuf,
        pattern: String,
        #[arg(long, default_value = "")]
        path: String,
        #[arg(short = 'i', long)]
        ignore_case: bool,
        #[arg(short = 'F', long)]
        fixed_strings: bool,
        #[arg(short = 'l', long)]
        files_with_matches: bool,
        #[arg(short, long)]
        count: bool,
        #[arg(long, default_value_t = 500)]
        max: usize,
        #[arg(long, default_value_t = 300)]
        width: usize,
    },
    /// List and search the saved call records.
    Calls {
        archive: PathBuf,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        grep: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        show: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 160)]
        width: usize,
    },
    /// Compare files or directories.
    Diff {
        archive: PathBuf,
        a: String,
        b: Option<String>,
        #[arg(long)]
        against: Option<PathBuf>,
    },
    /// Extract a file or directory.
    Pull {
        archive: PathBuf,
        path: String,
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
    /// Verify all stored blob hashes.
    Verify { archive: PathBuf },
}

fn field(entry: &Value, name: &str) -> Result<String> {
    Ok(display(key(entry, name)?))
}

fn count(entry: &Value, name: &str, default: u64) -> Result<u64> {
    match entry.get(name) {
        None => Ok(default),
        Some(Value::Bool(b)) => Ok(u64::from(*b)),
        Some(Value::Number(n)) if !n.as_str().contains(['.', 'e', 'E']) => Ok(n.as_u64().unwrap_or(default)),
        Some(other) => Err(Error::new("InvalidType", format!("expected integer, got {}", json::type_name(other)))),
    }
}

fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB"] {
        if value < 1024.0 || unit == "TiB" {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    unreachable!()
}

fn pretty(mut value: Value) -> Result<String> {
    value.sort_all_objects();
    serde_json::to_string_pretty(&value).map_err(|err| Error::new("InvalidValue", err.to_string()))
}

fn tree(archive: &Archive, path: &str, level: usize, depth: usize) -> Result<()> {
    for entry in archive.children(path)? {
        let name = field(&entry, "name")?;
        let size = size(count(&entry, "size", 0)?);
        let dir = field(&entry, "kind")? == "dir";
        let suffix = if dir {
            format!("/  ({size}, {} files)", count(&entry, "files", 0)?)
        } else {
            format!("  ({size})")
        };
        line(false, format!("{}{name}{suffix}", "  ".repeat(level)))?;
        if dir && level + 1 < depth {
            tree(archive, &field(&entry, "path")?, level + 1, depth)?;
        }
    }
    Ok(())
}

fn stored(archive: &Archive, path: &str) -> Result<u64> {
    let mut spans = BTreeSet::new();
    for entry in archive.reader.entries(path) {
        let entry = entry?;
        for extent in entry.get("data").and_then(serde_json::Value::as_array).into_iter().flatten() {
            let extent = datasets::Extent::parse(extent, archive.reader.blobs.len())?;
            spans.insert((extent.blob, extent.offset, extent.length));
        }
    }
    Ok(spans.into_iter().map(|(_, _, bytes)| bytes).sum())
}

fn narrow(text: &str, width: usize) -> String {
    text.chars().take(width).collect()
}

fn reply_line(record: &Value, width: usize) -> Result<String> {
    let fields = record.as_object().ok_or_else(|| Error::new("MissingAttribute", "expected an object"))?;
    let reply = fields.get("reply").unwrap_or(&Value::Null);
    let mut parts = Vec::new();
    if truthy(reply) {
        let fields = reply.as_object().ok_or_else(|| Error::new("MissingAttribute", "expected an object"))?;
        if let Some(text) = fields.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            parts.push(text.trim().replace('\n', " "));
        }
        for call in reply.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
            let arg = &call["arguments"];
            let arg = arg.get("command").unwrap_or(arg);
            let value = match arg.as_str() {
                Some(text) => text.to_owned(),
                None => json::write(arg, true, false, false),
            };
            parts.push(format!("{}({value})", field(call, "name")?));
        }
    }
    let error = &record["error"];
    if parts.is_empty() && truthy(error) {
        parts.push(json::write(error, true, false, false));
    }
    Ok(narrow(&parts.join(" | ").replace('\n', " "), width))
}

fn pull(archive: &Archive, path: &str, out: Option<PathBuf>) -> Result<()> {
    let entry = archive.require(path)?;
    let path = datasets::norm(path);
    let leaf = path
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("archive");
    let out = out.unwrap_or_else(|| PathBuf::from(leaf));
    let mut rename = BTreeMap::new();
    let (entries, root, strip) = if matches!(
        field(&entry, "kind")?.as_str(),
        "file" | "sparse" | "symlink"
    ) {
        let name = out
            .file_name()
            .ok_or_else(|| Error::new("InvalidValue", "the output must name a file"))?;
        rename.insert(path.clone(), name.to_string_lossy().into_owned());
        let parent = out
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        (
            archive.reader.entry(&path)?.into_iter().collect(),
            parent,
            path.rsplit_once('/').map_or("", |(dir, _)| dir),
        )
    } else {
        (archive.reader.entries(&path).collect::<multiplet_spec::Result<Vec<_>>>()?, out.as_path(), path.as_str())
    };
    std::fs::create_dir_all(root)?;
    let totals = restore::materialize(
        &restore::Direct,
        &archive.reader,
        root,
        &entries,
        &restore::Options {
            strip,
            rename: &rename,
            times: false,
            keep_reserved: true,
            ..Default::default()
        },
    )?;
    line(true, format!(
        "{} files -> {}",
        totals.files + totals.symlinks,
        out.display()
    ))
}

#[derive(serde::Deserialize, Eq, PartialEq)]
struct FileIdentity { kind: Option<String>, sha256: Option<String>, target: Option<String> }

fn file_map(archive: &Archive, prefix: &str) -> Result<BTreeMap<String, FileIdentity>> {
    use serde::Deserialize;
    let mut result = BTreeMap::new();
    let prefix = datasets::norm(prefix);
    for entry in archive.reader.entries(&prefix) {
        let entry = entry?;
        let name = crate::dataset::path_of(&entry)?;
        let path = name.strip_prefix(&prefix).unwrap_or(name).trim_start_matches('/').to_owned();
        let identity = FileIdentity::deserialize(entry).map_err(|e| Error::new("InvalidType", e.to_string()))?;
        result.insert(path, identity);
    }
    Ok(result)
}

fn diff(archive: &Archive, a: &str, other: &Archive, b: &str) -> Result<i32> {
    let left = archive.require(a)?;
    let right = other.require(b)?;
    let x = field(&left, "kind")?;
    let y = field(&right, "kind")?;
    if x == "dir" && y == "dir" {
        let left = file_map(archive, a)?;
        let right = file_map(other, b)?;
        let mut changed = false;
        for path in left.keys().chain(right.keys()).collect::<BTreeSet<_>>() {
            let sign = match (left.get(path), right.get(path)) {
                (Some(a), Some(b)) if a == b => continue,
                (None, Some(_)) => "+",
                (Some(_), None) => "-",
                _ => "~",
            };
            line(false, format!("{sign} {path}"))?;
            changed = true;
        }
        return Ok(i32::from(changed));
    }
    if x != "file" || y != "file" {
        line(false, format!("{a} is a {x}, {b} is a {y}"))?;
        return Ok(1);
    }
    if field(&left, "sha256")? == field(&right, "sha256")? {
        return Ok(0);
    }
    let left = archive.read(a)?;
    let right = other.read(b)?;
    let (Ok(left), Ok(right)) = (std::str::from_utf8(&left), std::str::from_utf8(&right)) else {
        line(false, format!("binary files {a} and {b} differ"))?;
        return Ok(1);
    };
    let left = left.lines().collect::<Vec<_>>();
    let right = right.lines().collect::<Vec<_>>();
    let head = left.iter().zip(&right).take_while(|(a, b)| a == b).count();
    let tail = left[head..]
        .iter()
        .rev()
        .zip(right[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    if head == left.len() && head == right.len() {
        return Ok(0);
    }
    let start = head.saturating_sub(3);
    let lx = left.len() - tail;
    let rx = right.len() - tail;
    let after = tail.min(3);
    let range = |n: usize| format!("{},{}", if n == 0 { start } else { start + 1 }, n);
    line(false, format!("--- {a}"))?;
    line(false, format!("+++ {b}"))?;
    line(false, format!(
        "@@ -{} +{} @@",
        range(lx + after - start),
        range(rx + after - start)
    ))?;
    for entry in &left[start..head] {
        line(false, format!(" {entry}"))?;
    }
    for entry in &left[head..lx] {
        line(false, format!("-{entry}"))?;
    }
    for entry in &right[head..rx] {
        line(false, format!("+{entry}"))?;
    }
    for entry in &left[lx..lx + after] {
        line(false, format!(" {entry}"))?;
    }
    Ok(1)
}

pub fn run(argv: &[String]) -> Result<i32> {
    let args = match Arguments::try_parse_from(
        std::iter::once("multiplet archive").chain(argv.iter().map(String::as_str)),
    ) {
        Ok(args) => args,
        Err(error) => {
            let code = error.exit_code();
            error.print()?;
            return Ok(code);
        }
    };
    match execute(args.action) {
        Ok(status) => Ok(status),
        Err(error) => {
            line(true, format!("multiplet archive: {error}"))?;
            Ok(1)
        }
    }
}

fn execute(action: Action) -> Result<i32> {
    match action {
        Action::Pack {
            project,
            out,
            previous,
            name,
            tokenizers,
            no_vm_files,
            no_disks,
            node_root,
        } => {
            let options = runpack::Options {
                disks: !no_disks,
                vm_files: !no_vm_files,
                name: name.as_deref(),
                previous: previous.as_deref(),
                node_root: node_root.as_deref(),
                ..Default::default()
            };
            let record = runpack::pack(
                &project,
                &out,
                &options,
                &|| {},
                |writer, root, agents, run, totals| {
                    multiplet_viewer::archive_analysis::analyze(
                        writer,
                        root,
                        agents,
                        run,
                        totals,
                        &tokenizers,
                    )
                },
            )?;
            let mut result = key(&record, "totals")?.clone();
            result["version"] = out.canonicalize()?.to_string_lossy().into();
            result["run"] = key(key(&record, "run")?, "id")?.clone();
            result["digest"] = key(&record, "digest")?.clone();
            result["new_blobs"] = key(&record, "new_blobs")?.as_array().map_or(0, Vec::len).into();
            result["seconds"] = key(key(&record, "packing")?, "seconds")?.clone();
            line(false, pretty(result)?)?;
        }
        Action::Ls {
            archive,
            path,
            json,
        } => {
            let entries = Archive::open_local(&archive)?.children(&path)?;
            if json {
                line(false, pretty(Value::Array(entries))?)?;
            } else {
                for entry in entries {
                    let kind = field(&entry, "kind")?;
                    let size = size(count(&entry, "size", 0)?);
                    let mut name = field(&entry, "name")?;
                    let files = if kind == "dir" {
                        name.push('/');
                        format!("{} files", count(&entry, "files", 0)?)
                    } else {
                        if let Some(target) = entry["target"].as_str() {
                            name.push_str(&format!(" -> {target}"));
                        }
                        String::new()
                    };
                    line(false, format!("{kind:8} {size:>10} {files:>14}  {name}"))?;
                }
            }
        }
        Action::Tree {
            archive,
            path,
            depth,
        } => tree(&Archive::open_local(&archive)?, &path, 0, depth)?,
        Action::Du {
            archive,
            path,
            stored: show_stored,
        } => {
            let archive = Archive::open_local(&archive)?;
            let mut entries = Vec::new();
            for entry in archive.children(&path)? {
                let disk = if show_stored {
                    Some(stored(&archive, &field(&entry, "path")?)?)
                } else {
                    None
                };
                let mut name = field(&entry, "name")?;
                if field(&entry, "kind")? == "dir" {
                    name.push('/');
                }
                entries.push((
                    count(&entry, "size", 0)?,
                    count(&entry, "files", 1)?,
                    disk,
                    name,
                ));
            }
            entries.sort_unstable_by(|a, b| b.cmp(a));
            for (logical, files, disk, name) in entries {
                let extra = disk
                    .map(|n| format!(" {:>10} stored", size(n)))
                    .unwrap_or_default();
                line(false, format!(
                    "{:>10} {files:>9} files{extra}  {name}",
                    size(logical)
                ))?;
            }
        }
        Action::Cat { archive, path } => {
            let archive = Archive::open_local(&archive)?;
            let entry = archive.require(&path)?;
            let kind = field(&entry, "kind")?;
            if kind == "sparse" {
                return Err(Error::new(
                    "DataError",
                    format!("{path} is a sparse file. Use pull to preserve holes."),
                ));
            }
            if kind != "file" {
                return Err(Error::new("DataError", format!("{path} is a {kind}")));
            }
            archive.reader.copy(&entry, &mut io::stdout().lock())?;
        }
        Action::Grep {
            archive,
            pattern,
            path,
            ignore_case,
            fixed_strings,
            files_with_matches,
            count,
            max,
            width,
        } => {
            let archive = Archive::open_local(&archive)?;
            let mut counts = BTreeMap::<String, usize>::new();
            let mut written = 0;
            for (path, n, text) in archive.grep(&pattern, &path, ignore_case, fixed_strings)? {
                *counts.entry(path.clone()).or_default() += 1;
                if count || files_with_matches {
                    continue;
                }
                let clipped = narrow(&text, width);
                let suffix = if clipped.len() < text.len() {
                    "…"
                } else {
                    ""
                };
                line(false, format!("{path}:{n}:{clipped}{suffix}"))?;
                written += 1;
                if max != 0 && written == max {
                    line(true, format!("Stopped after {max} lines. Use --max 0 for all."))?;
                    break;
                }
            }
            let empty = counts.is_empty();
            for (path, n) in counts {
                if files_with_matches {
                    line(false, path)?;
                } else if count {
                    line(false, format!("{path}:{n}"))?;
                }
            }
            return Ok(i32::from(empty));
        }
        Action::Calls {
            archive,
            agent,
            grep,
            limit,
            show,
            json,
            width,
        } => {
            let archive = Archive::open_local(&archive)?;
            if let Some(reference) = show {
                line(false, pretty(archive.call(&reference)?)?)?;
            } else {
                let lines = archive.calls(agent.as_deref(), grep.as_deref(), limit, |mut hit| -> Result<String> {
                    if json { return Ok(json::write(&hit.row, true, false, false)); }
                    let reply = reply_line(hit.load(&archive)?, width)?;
                    let tokens = &hit.row["output_tokens"];
                    let tokens = if truthy(tokens) { display(tokens) } else { "0".into() };
                    Ok(format!("{}#{:<5} {tokens:>6} out  {}", field(&hit.row, "agent")?,
                        field(&hit.row, "seq")?, reply))
                })?;
                for result in lines { line(false, result?)?; }
            }
        }
        Action::Diff {
            archive,
            a,
            b,
            against,
        } => {
            let archive = Archive::open_local(&archive)?;
            let other = against
                .as_ref()
                .map(|p| Archive::open_local(p))
                .transpose()?;
            return diff(
                &archive,
                &a,
                other.as_ref().unwrap_or(&archive),
                b.as_deref().unwrap_or(&a),
            );
        }
        Action::Pull { archive, path, out } => pull(&Archive::open_local(&archive)?, &path, out)?,
        Action::Verify { archive } => {
            seal::seal(&archive, None, seal::HASH_THREADS, None)?;
            line(true, "ok")?;
        }
    }
    Ok(0)
}
