use crate::{
    arguments::{Connection, Mutation},
    client::{quote, Client},
    commands::{connect, dry, emit, request_id, require_yes, watch},
    terminal::progress,
    *,
};
use base64::Engine;
use serde_json::Map;
use sha2::{Digest, Sha256};
use std::{ffi::OsString, path::Path};
fn submitted_to_api(mut v: Value) -> Value {
    let v1 = v["apiVersion"] == multiplet_spec::fleet::V1;
    if let (true, Some(Value::Object(spec))) = (v1, v.get_mut("spec")) {
        // Populate the default lifetime mode on v1 fleet specs before submission.
        spec.entry("lifetime").or_insert_with(|| json!({"mode": multiplet_spec::v1::DEFAULT_LIFETIME_MODE}));
    }
    v
}
pub fn parse(p: &Path) -> Result<Value> {
    let path = config::resolve_path(p, false)?;
    let result = config::read_text(&path)
        .and_then(|t| Ok(multiplet_spec::yaml::load(&t)?))
        .map_err(|x| {
            Error::client(
                format!(
                    "cannot read {}: {}",
                    path.display(),
                    if x.class == "RecursionLimit" {
                        "nested too deeply"
                    } else {
                        &x.message
                    }
                ),
                2,
            )
        })?;
    if !result.is_object() {
        return Err(Error::client(
            "the fleet file must be a fleet manifest object",
            2,
        ));
    }
    Ok(result)
}
/// A local directory that seeds a volume, and the dataset version it is pushed as.
#[derive(serde::Serialize)]
pub struct Seed {
    #[serde(rename = "seed")]
    pub label: String,
    pub directory: String,
    pub dataset: String,
    #[serde(skip)]
    pub digest: String,
}
/// The fleet file with its scripts packed and its local seeds named as dataset versions,
/// its assets and its local seeds.
pub fn read(p: &Path) -> Result<(Value, Map<String, Value>, Vec<Seed>)> {
    let path = config::resolve_path(p, false)?;
    let mut doc = parse(&path)?;
    let base = path.parent().unwrap_or(Path::new("."));
    let bad = |x: Error| {
        Error::client(
            format!("cannot pack the fleet file's inputs: {}", x.message),
            2,
        )
    };
    let assets = multiplet_spec::inputs::pack(&mut doc, base).map_err(Error::from).map_err(bad)?;
    let found = multiplet_spec::inputs::local_seeds(&doc, base).map_err(Error::from).map_err(bad)?;
    let mut seeds = vec![];
    for found in found {
        let seed = seed(found.label, found.directory.to_string_lossy().into_owned(), false)?;
        doc["spec"][&found.block][&found.volume]["seed"] = json!({"dataset": seed.dataset});
        seeds.push(seed)
    }
    Ok((doc, assets, seeds))
}
fn seed(label: String, directory: String, log: bool) -> Result<Seed> {
    let digest = dataset::digest_of(Path::new(&directory), log)?;
    let name = dataset::local_name(&digest);
    Ok(Seed { label, directory, dataset: format!("{name}@{digest}"), digest })
}
fn build_seeds(values: Vec<OsString>) -> Result<(Vec<Seed>, Map<String, Value>)> {
    let volume_name = regex::Regex::new(&format!(r"\A(?:{})\z", multiplet_spec::datasets::VOLUME)).unwrap();
    let mut seeds = vec![];
    let mut body = Map::new();
    for val in values {
        let text = text::utf8(&val)?;
        let (volume, dir) = text
            .split_once('=')
            .filter(|(v, _)| volume_name.is_match(v))
            .unwrap_or(("shared", text));
        if body.contains_key(volume) {
            return Err(Error::client(
                format!("--seed names volume {volume} twice"),
                2,
            ));
        }
        let seed = seed(format!("--seed {volume}"), dir.to_owned(), true)?;
        body.insert(volume.to_owned(), json!({"dataset": seed.dataset}));
        seeds.push(seed)
    }
    Ok((seeds, body))
}
fn push_seeds(c: &Client, seeds: &[Seed]) -> Result<()> {
    for seed in seeds {
        progress(&format!("{}: pushing {} as dataset version {}", seed.label, seed.directory, seed.dataset),
        )?;
        let result = dataset::push(
            c,
            Path::new(&seed.directory),
            seed.dataset.split('@').next().unwrap(),
            None,
            8,
        )?;
        if result.version.digest != seed.digest {
            return Err(Error::client(
                format!("{} changed while it was pushed; run the command again", seed.directory),
                1,
            ));
        }
    }
    Ok(())
}
fn summarize(info: &mut Map<String, Value>, assets: &Map<String, Value>, seeds: &[Seed]) {
    let mut sorted: Vec<_> = assets.keys().collect();
    sorted.sort();
    info.insert("asset_sha256".into(), json!(sorted));
    info.insert("asset_count".into(), assets.len().into());
    info.insert("sends_bytes".into(), (!assets.is_empty()).into());
    info.insert("uploads_first".into(), json!(transfer::large(assets)));
    info.insert("local_seeds".into(), json!(seeds));
}
// A remote seed fetch continues after the control plane returns a progress
// response. Reuse the request while waiting for its dataset version, `wait` seconds
// between tries (the commands wait 15).
pub fn until_fetched(c: &Client, path: &str, body: &Value, wait: f64) -> Result<Value> {
    for n in 0..=40 {
        let result = c.send::<Value>("POST", path, Some(body), &[]);
        let retry = match &result {
            Err(x) => x.class == "ClientError" && x.message.contains("still fetching"),
            Ok(v) if v["valid"] == false => v["errors"].as_array().is_some_and(|errors| {
                !errors.is_empty() && errors.iter().all(|e| e.as_str().is_some_and(|t| t.contains("still fetching")))
            }),
            _ => false,
        };
        if !retry || n == 40 {
            return result;
        }
        progress(&format!("the control plane is fetching a git, url or fleet seed; asking again in {wait} s"),
        )?;
        sleep(wait)?
    }
    unreachable!()
}
pub(crate) fn build(
    connection: &Connection,
    mutation: Mutation,
    setup: &Path,
    seed: Vec<OsString>,
    base: String,
) -> Result<i32> {
    let p = Path::new(text::utf8(setup.as_os_str())?);
    let data = std::fs::read(p).map_err(|x| {
        Error::client(
            format!("cannot read build inputs: {}", Error::io(x, p).message),
            2,
        )
    })?;
    let digest = hex::encode(Sha256::digest(&data));
    let mut assets = Map::from_iter([(digest.clone(), Value::String(base64::engine::general_purpose::STANDARD.encode(data)))]);
    let rid = request_id(mutation.request_id)?;
    let mut body = json!({"request_id": rid, "base": base, "setup_sha256": digest});
    let (seeds, refs) = build_seeds(seed)?;
    if !refs.is_empty() {
        body["seeds"] = Value::Object(refs)
    }
    body["assets"] = Value::Null;
    let c = connect(connection)?;
    let path = c.build_route();
    let res = if mutation.dry_run {
        let mut preview = dry("POST", &c.path(path));
        preview.insert("setup_sha256".into(), digest.into());
        preview.insert("seeds".into(), body["seeds"].take());
        preview.insert("request_id".into(), rid.into());
        preview.insert("asset_count".into(), assets.len().into());
        Value::Object(preview)
    } else {
        require_yes(mutation.yes, "build")?;
        push_seeds(&c, &seeds)?;
        transfer::upload_assets(&c, &mut assets)?;
        body["assets"] = Value::Object(assets);
        c.send("POST", path, Some(&body), &[])?
    };
    emit(&res, &c.token)?;
    Ok(0)
}

struct CheckedFleet {
    name: Option<String>,
    doc: Value,
    assets: Map<String, Value>,
    seeds: Vec<Seed>,
    summary: Value,
    warn: Vec<String>,
}

fn checked(file: &Path) -> Result<CheckedFleet> {
    let file = text::utf8(file.as_os_str())?;
    let (mut doc, assets, seeds) = read(Path::new(file))?;
    let invalid = |errors: &[String]| -> Result<CheckedFleet> {
        emit(&json!({"valid": false, "checked": "local", "errors": errors}), "")?;
        Err(Error::client(format!("{file} is not a valid fleet file; nothing was sent"), 2))
    };
    let warn = match multiplet_spec::v1::lower(&doc).map_err(Error::from) {
        Ok((_, warnings)) => warnings,
        Err(error) if error.class == "SpecError" => return invalid(&[error.message]),
        Err(error) => return Err(error),
    };
    // Local normalization needs metadata.name. The node names submissions by fleet id.
    let mut meta = doc.get("metadata").and_then(Value::as_object).cloned().unwrap_or_default();
    meta.insert("name".into(), "00000000-0000-0000-0000-000000000000".into());
    let saved = doc.as_object_mut().ok_or_else(|| Error::new("InvalidType", "the fleet file must be an object"))?
        .insert("metadata".into(), Value::Object(meta));
    let mut errs = vec![];
    if let Err(x) = multiplet_spec::fleet::normalize(&doc, true).map_err(Error::from) {
        if x.class != "SpecError" {
            return Err(x);
        }
        errs.push(x.message)
    }
    let name = match saved {
        Some(Value::Object(mut meta)) => {
            let name = meta.shift_remove("name").and_then(|v| if let Value::String(s) = v { Some(s) } else { None });
            doc["metadata"] = Value::Object(meta);
            name
        }
        Some(other) => { doc["metadata"] = other; None }
        None => { if let Some(fields) = doc.as_object_mut() { fields.shift_remove("metadata"); } None }
    };
    let (limits, summary) = multiplet_spec::limits::check(&doc, &Value::Null, &Value::Null)?;
    // limits can repeat the same problem without normalize's VM name prefix.
    let normalized_count = errs.len();
    for t in limits {
        if !errs[..normalized_count]
            .iter()
            .any(|x| x == &t || x.ends_with(&format!(": {t}")))
        {
            errs.push(t)
        }
    }
    if !errs.is_empty() { return invalid(&errs); }
    Ok(CheckedFleet {
        name, doc,
        assets,
        seeds,
        summary,
        warn,
    })
}

// Validation checks the small inline inputs. Run uploads the large assets
// and local seeds before it submits the fleet.
pub(crate) fn validate(
    connection: &Connection,
    file: &Path,
    local: bool,
    dry_run: bool,
) -> Result<i32> {
    let CheckedFleet {
        doc,
        mut assets,
        seeds,
        summary,
        mut warn, ..
    } = checked(file)?;
    if local {
        let mut info = Map::from_iter([("valid".into(), true.into()), ("checked".into(), "local".into()),
            ("warnings".into(), json!(warn)), ("summary".into(), summary)]);
        summarize(&mut info, &assets, &seeds);
        emit(&info.into(), "")?;
        return Ok(0);
    }
    let c = connect(connection)?;
    let large = transfer::large(&assets);
    if !large.is_empty() {
        warn.push(format!("{} input(s) over {} bytes are uploaded by `run`, not sent with validate: their bytes were not checked",large.len(),transfer::INLINE_MAX));
        for d in large {
            assets.shift_remove(&d);
        }
    }
    if dry_run {
        let mut preview = dry("POST", &c.path("/validate"));
        summarize(&mut preview, &assets, &seeds);
        emit(&preview.into(), &c.token)?;
        return Ok(0);
    }
    let body = Value::Object(Map::from_iter([("spec".into(), submitted_to_api(doc)), ("assets".into(), Value::Object(assets))]));
    let mut result = until_fetched(&c, "/validate", &body, 15.)?;
    if result.is_object() && !seeds.is_empty() {
        let mut other = vec![];
        let mut labels = vec![];
        for err in result["errors"].as_array().into_iter().flatten() {
            let mine = seeds.iter().find(|seed| {
                err.as_str().is_some_and(|t| {
                    t.starts_with(&format!("{}: ", seed.label)) && t.contains(seed.dataset.split('@').next().unwrap())
                })
            });
            match mine {
                Some(seed) => labels.push(seed.label.clone()),
                None => other.push(err.clone()),
            }
        }
        if !labels.is_empty() {
            let valid = other.is_empty();
            result["errors"] = Value::Array(other);
            result["valid"] = Value::Bool(valid);
            for seed in &seeds {
                if labels.contains(&seed.label) {
                    warn.push(format!(
                        "{}: {} is pushed by `run` as dataset version {}",
                        seed.label, seed.directory, seed.dataset
                    ))
                }
            }
        }
    }
    if result.is_object() && !warn.is_empty() {
        let remote = result.get_mut("warnings").map(Value::take);
        let mut all: Vec<Value> = warn.iter().map(|w| Value::from(w.as_str())).collect();
        if let Some(Value::Array(remote)) = remote {
            for w in remote {
                if !w.as_str().is_some_and(|w| warn.iter().any(|x| x == w)) {
                    all.push(w)
                }
            }
        }
        result["warnings"] = Value::Array(all)
    }
    emit(&result, &c.token)?;
    Ok(i32::from(result["valid"] == false))
}

pub(crate) fn run(
    connection: &Connection,
    file: &Path,
    mutation: Mutation,
    name: Option<String>,
    priority: Option<i128>,
    follow: bool,
    interval: f64,
) -> Result<i32> {
    let CheckedFleet {
        name: file_name, mut doc,
        mut assets,
        seeds,
        warn,
        ..
    } = checked(file)?;
    for w in &warn {
        progress(&format!("warning: {w}"))?
    }
    if let Some(priority) = priority {
        let spec = doc
            .as_object_mut()
            .expect("a fleet file is an object")
            .entry("spec")
            .or_insert_with(|| json!({}));
        let kind = json::type_name(spec);
        spec.as_object_mut()
            .ok_or_else(|| Error::new("InvalidType", format!("'{kind}' object does not support item assignment")))?
            .insert("priority".into(), priority.into());
    }
    let name = name.filter(|name| !name.is_empty()).or(file_name);
    let name = name.as_deref().unwrap_or("").trim();
    if name.is_empty() {
        return Err(Error::client(
            "name the fleet: --name NAME, or metadata.name in the fleet file",
            2,
        ));
    }
    let c = connect(connection)?;
    let rid = request_id(mutation.request_id)?;
    if mutation.dry_run {
        let mut preview = dry("POST", &c.path("/fleets"));
        preview.insert("display_name".into(), name.into());
        preview.insert("request_id".into(), rid.into());
        summarize(&mut preview, &assets, &seeds);
        emit(&preview.into(), &c.token)?;
        return Ok(0);
    }
    require_yes(mutation.yes, "run")?;
    push_seeds(&c, &seeds)?;
    let uploaded = transfer::upload_assets(&c, &mut assets)?;
    let body = Value::Object(Map::from_iter([
        ("request_id".into(), rid.into()), ("display_name".into(), name.into()),
        ("spec".into(), submitted_to_api(doc)), ("assets".into(), Value::Object(assets)),
    ]));
    let mut created = until_fetched(&c, "/fleets", &body, 15.)?;
    if created.is_object() && !uploaded.is_empty() {
        created["uploaded"] = Value::Array(uploaded)
    }
    emit(&created, &c.token)?;
    if let Some(id) = created.get("fleet_id").and_then(Value::as_str).filter(|id| follow && !id.is_empty()) {
        return watch(&c, &format!("/fleets/{}", quote(id)), interval);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_manual_lifetime_to_api_when_fleet_file_omits_it() -> Result<()> {
        let mut doc = json!({"apiVersion": "fleet/v1", "spec": {"command": "work"}});
        assert_eq!(submitted_to_api(doc.clone())["spec"]["lifetime"]["mode"], "manual");
        assert!(doc["spec"].get("lifetime").is_none());

        let finite = json!({"seconds": 120, "warnings": [60]});
        doc["spec"]["lifetime"] = finite.clone();
        assert_eq!(submitted_to_api(doc)["spec"]["lifetime"], finite);
        Ok(())
    }
}

#[cfg(test)]
mod asset_order {
    use super::*;

    #[test]
    fn inline_assets_follow_manifest_order_and_summaries_sort_digests() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("fleet.json");
        for script in ["echo one", "echo two", "echo three"] { std::fs::write(temp.path().join(script), script).unwrap(); }
        let manifest = json!({"spec":{"images":{"one":{"setup":"echo three"},"two":{"setup":"echo two"},"three":{"setup":"echo one"}}}});
        std::fs::write(&path, manifest.to_string()).unwrap();
        let mut expected_doc = manifest;
        let expected = multiplet_spec::inputs::pack(&mut expected_doc, temp.path()).unwrap();
        let (_, assets, seeds) = read(&path).unwrap();
        let names: Vec<_> = expected.keys().collect();
        assert_eq!(names.len(), 3);
        assert_eq!(assets.keys().collect::<Vec<_>>(), names);
        let mut sorted = names.clone();
        sorted.sort();
        assert_ne!(names, sorted);
        let mut info = Map::new();
        summarize(&mut info, &assets, &seeds);
        assert_eq!(info["asset_sha256"], json!(sorted));
    }
}
