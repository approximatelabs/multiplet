use super::*;

/// Whether a spec revision is allowed to change L1 requested run state (`Running`/`Stopped`).
/// Only explicit creation/apply paths use `ApplyRequested`; non-lifecycle mutations
/// (`mutate`, `replace_failed_agents`) use `PreserveRequested` so they never synthesize
/// `Intent::Resumed` or `Intent::Stopped` over a concurrent stop/resume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RevisionIntentMode {
    PreserveRequested,
    ApplyRequested,
}

impl<E: RevisionEffects> Controller<E>
{
    // BUILD lifecycle: a running fleet enters "building" first
    // and only reaches "queued" once its images are built or reused from the
    // store. The explicit path is submitted -> building -> queued -> running.
    // The initial phase is the one decision point outside the
    // transition table (creation has no predecessor phase).
    pub(super) fn write_revision(
        &self,
        db: &Database,
        name: &str,
        doc: &Value,
        at: f64,
        old: Option<&Fleet>,
        mode: RevisionIntentMode,
    ) -> Result<()> {
        let Revision { spec } = from_value(doc)?;
        let text = kernel::json::canonical_text(doc)?;
        // The document is stored once, as the generation's revision; the fleets row names it
        // (`spec` empty: `fleet_documents`). The revision goes first: the row's console
        // summary is made from it when the row is written.
        let revise = |generation: i64| {
            ::store::revisions::insert(db, name, generation, &text, at)
        };
        let generation = if let Some(old) = old {
            let g = old.generation + 1;
            revise(g)?;
            ::store::fleets::revise(db, name, g, at)?;
            g
        } else {
            // Creation and forget both hold the controller writer lock.
            nodecore::deletion_fence::writer(&self.root().join("projects").join(name), || Ok::<_, Error>(()))?;
            let uid = nodecore::assets::uuid4_hex()?;
            let offered = self.effects.advertised()?.execution_authority.unwrap_or_default();
            if offered["version"] == 1 && !spec.agents.is_empty() && offered["runtime_control"] != true {
                return Err(unsupported("managed execution requires host permission enforcement and stock runtime control; the selected node integration does not support this boundary"));
            }
            revise(1)?;
            ::store::fleets::create(db, name, &uid, 1, &format!("projects/{name}"), at)?;
            1
        };
        for (kind, records) in [("agents", &spec.agents), ("vms", &spec.vms)] {
            let wanted: std::collections::BTreeSet<&str> = records.iter().map(|r| r.id.as_str()).collect();
            ::store::identities::follow(db, name, kind, &wanted.into_iter().collect::<Vec<_>>())?;
        }
        ::store::events::append(db, Some(name), "spec.changed", &serde_json::json!({"generation": generation}), at)?;
        self.record(
            db,
            name,
            &self.revision_intents(db, name, &spec, generation, old.is_none(), mode)?,
        )?;
        self.accept_request(db, name, None)
    }
    // YAML is an immutable launch input, never a source of ongoing membership. A launch
    // stored before spec.coordination moved compares in the new shape; specs predating
    // runtime selection implicitly meant installed. Canonicalize only the comparison; never
    // rewrite their history.
    pub fn cmd_submit(&self, request: Submit) -> Result<FleetView> {
        if request.authority_version.as_ref().and_then(serde_json::Number::as_u64) != Some(1) {
            return Err(unsupported("unsupported execution authority version"));
        }
        let manifest = request.manifest.as_ref().ok_or_else(|| Error::other("MissingKey", "'manifest'"))?;
        let doc = crate::manifest::normalize(manifest, true)?;
        let document: Document = from_value(&doc)?;
        let name = document.metadata.name.as_str();
        let original: Option<String> =
            self.connect(|db| Ok(::store::revisions::document(db, name, 1)?))?;
        if let Some(original) = original {
            if multiplet_spec::upgrade::upgrade(decode_json(&original)?) == doc {
                return Ok(self.view(&name)?);
            }
            return Err(conflict("fleet already exists with a different launch config; use explicit lifecycle or resize commands"));
        }
        self.preflight(&doc)?;
        self.effects.check_ports(&doc["spec"]["vms"].to_string(), &self.platform()?.to_string())?;
        self.effects.digests()?;
        self.check_inputs(&document.spec, &request.assets)?;
        self.commit_revision(name, || {
            self.connect(|db| {
                let current: Option<i64> = ::store::fleets::identity(db, name)?.map(|fleet| fleet.generation);
                if current.is_some() {
                    return Err(conflict("fleet changed during preflight; retry against its current generation"));
                }
                self.write_revision(db, name, &doc, self.now(), None, RevisionIntentMode::ApplyRequested)?;
                // The funding and the placement come with a new fleet only.
                if let Some(seconds) = &request.funded_seconds {
                    let ceiling = seconds.number().and_then(serde_json::Number::as_f64)
                        .filter(|_| document.spec.lifetime.mode == LifetimeMode::Manual)
                        .ok_or_else(|| Error::control("initial funding requires a new manual fleet and positive seconds"))?;
                    self.record(db, name, &[Intent::Funded { ceiling_s: Some(ceiling) }])?;
                    self.accept_request(db, name, None)?;
                }
                // A control plane's placement holds the fleet, never started, until that control
                // plane confirms this epoch (placement fencing).
                if let Some(epoch) = &request.placement {
                    let epoch = epoch.number().filter(|n| n.as_f64().is_some())
                        .ok_or_else(|| Error::control("placement requires a new fleet and a positive integer epoch"))?;
                    ::store::kept::set(db, Kept::Placement(name), epoch)?;
                    self.constrain(db, name, &PLACEMENT.intent(), false)?;
                }
                // A running fleet's image builds are queued with it; a tag neither
                // built nor pending raises here and rolls the whole submission back.
                if document.spec.state == Some(RunState::Running) {
                    let images = &doc["spec"]["images"];
                    self.effects.enqueue_fleet(db, name, crate::fleet::image_specs(images)?, &self.effects.seeds_of(&doc["spec"])?)?;
                }
                Ok(())
            })
        })
    }
    /// The stored fleet `name`'s next revision: its document with `change` made to its body.
    /// The commands change only its priority and its lifetime's seconds this way; normalized
    /// without bounds (one added since it was stored never blocks it), committed only over
    /// the generation `change` was made to.
    pub fn mutate(&self, name: &str, change: impl FnOnce(&mut Value) -> Result<()>) -> Result<FleetView> {
        let read = self.fleet(name)?;
        let read_requested = read.requested();
        let mut doc = read.spec;
        change(&mut doc["spec"])?;
        let doc = crate::manifest::normalize(&doc, false)?;
        self.account(&self.fleet(name)?, self.now())?;
        let old = self.fleet(name)?;
        let old_requested = old.requested();
        let document: Document = from_value(&doc)?;
        self.preflight(&doc)?;
        self.effects.digests()?;
        if read.generation != old.generation {
            return Err(conflict(format!("expectedGeneration must equal {}", old.generation)));
        }
        if read_requested != old_requested {
            return Err(conflict("fleet state changed during preflight; retry against its current state"));
        }
        if old.spec == doc {
            return Ok(self.view(name)?);
        }
        let life = &document.spec.lifetime;
        if document.spec.state == Some(RunState::Running)
            && life.mode != LifetimeMode::Manual
            && life.seconds.is_some_and(|seconds| seconds <= old.active_seconds)
        {
            return Err(conflict("extend the duration before resuming an exhausted fleet"));
        }
        self.check_inputs(&document.spec, &Value::Null)?;
        self.commit_revision(name, || {
            self.connect(|db| {
                let current = ::store::fleets::identity(db, name)?;
                if current.as_ref().is_none_or(|fleet| fleet.uid != old.uid || fleet.generation != old.generation) {
                    return Err(conflict("fleet changed during preflight; retry against its current generation"));
                }
                let head = nodecore::intents::head(db, name)?;
                if head.requested != old_requested {
                    return Err(conflict("fleet state changed during preflight; retry against its current state"));
                }
                self.write_revision(db, name, &doc, self.now(), Some(&old), RevisionIntentMode::PreserveRequested)
            })
        })
    }
    /// What every revision of a fleet document must meet: the capabilities and disk limits
    /// the node offers.
    pub(super) fn preflight(&self, doc: &Value) -> Result<()> {
        self.validate_capabilities(doc)?;
        self.effects.check_disk_limits(&doc["spec"].to_string(), &self.platform()?.to_string())?;
        Ok(())
    }
    /// The assets a document names are stored (`assets` first: the ones submitted with it)
    /// and its dataset seeds are resolved versions.
    pub(super) fn check_inputs(&self, spec: &Body, assets: &Value) -> Result<()> {
        nodecore::assets::decode_assets(assets)?.store(self.root())?;
        for reference in spec.images.values().filter_map(|i| i.setup.as_ref()).chain(spec.vms.iter().filter_map(|v| v.startup.as_ref())) {
            nodecore::assets::asset_path(self.root(), &reference.asset)?;
        }
        for (name, volume) in &spec.volumes {
            if multiplet_spec::seeds::is_source(&volume.seed) {
                return Err(Error::control(format!("volumes.{name}.seed: a fleet seed is registered as a dataset version by the control plane when the fleet is created; a node runs only the resolved {{dataset, digest}}")));
            }
            if volume.seed.as_object().is_some_and(|seed| !seed.is_empty() && !seed.contains_key("digest")) {
                return Err(Error::control(format!("volumes.{name}.seed: a dataset seed must name its version's digest (the control plane resolves name@ref when the fleet is created)")));
            }
        }
        Ok(())
    }
    /// Commit a revision under the writer lock (already held inside a held mutation).
    pub(super) fn commit_revision(&self, name: &str, commit: impl FnOnce() -> Result<()>) -> Result<FleetView> {
        if self.store.holds_writer() {
            commit()?
        } else {
            self.mutation(commit).map_err(|e| e.error)?
        }
        Ok(self.view(name)?)
    }
    pub(super) fn cmd_project(&self, request: FleetRequest) -> Result<nodecore::project::Projection> {
        let fleet = self.fleet(request.fleet()?)?;
        self.project_one(fleet.name.as_str())
    }
}
/// A `submit`: a new fleet's launch document, the assets it names, and what it may start
/// with: its funding (a manual fleet's ceiling) and a control plane's placement epoch.
#[derive(serde::Deserialize)]
pub struct Submit {
    #[serde(default)]
    pub(super) manifest: Option<Value>,
    #[serde(default)]
    pub(super) assets: Value,
    #[serde(default)]
    pub(super) funded_seconds: Option<InitialGrant>,
    #[serde(default)]
    pub(super) placement: Option<InitialGrant>,
    #[serde(default = "authority_v1", deserialize_with = "or_none")]
    pub(super) authority_version: Option<serde_json::Number>,
}
impl Submit {
    /// A placed or locally created fleet whose HTTP launch parameters have been checked.
    pub fn new(manifest: Value, funding: Option<serde_json::Number>, placement: Option<serde_json::Number>) -> Self {
        Self { manifest: Some(manifest), assets: Value::Null, funded_seconds: funding.map(InitialGrant::Number),
               placement: placement.map(InitialGrant::Number), authority_version: authority_v1() }
    }
}
pub(super) fn authority_v1() -> Option<serde_json::Number> {
    Some(1.into())
}
/// Funding and placement are checked only when a submission creates the fleet.
#[derive(serde::Deserialize)]
#[serde(untagged)]
pub(super) enum InitialGrant { Number(serde_json::Number), Invalid(serde::de::IgnoredAny) }
impl InitialGrant {
    pub(super) fn number(&self) -> Option<&serde_json::Number> {
        match self { Self::Number(n) if positive_integer_text(n) => Some(n), _ => None }
    }
}
pub(super) fn positive_integer_text(n: &serde_json::Number) -> bool {
    n.as_str().bytes().all(|b| b.is_ascii_digit()) && n.as_str().bytes().any(|b| b != b'0')
}
/// What a revision records of its (normalized) document: the requested state, the lifetime
/// and the identities of its agents and VMs.
#[derive(serde::Deserialize)]
pub(super) struct Revision {
    pub(super) spec: RevisionBody,
}
#[derive(serde::Deserialize)]
pub(super) struct RevisionBody {
    pub(super) state: Requested,
    #[serde(default)]
    pub(super) lifetime: Option<Lifetime>,
    pub(super) agents: Vec<crate::fleet::Member>,
    pub(super) vms: Vec<crate::fleet::Member>,
}
/// What a revision reads of a (normalized) fleet document.
#[derive(serde::Deserialize)]
pub(super) struct Document {
    pub(super) metadata: Metadata,
    pub(super) spec: Body,
}
#[derive(serde::Deserialize)]
pub(super) struct Metadata {
    pub(super) name: String,
}
#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub(super) struct Body {
    pub(super) state: Option<RunState>,
    pub(super) lifetime: crate::fleet::Lifetime,
    pub(super) images: indexmap::IndexMap<String, Inputs>,
    pub(super) vms: Vec<Inputs>,
    pub(super) volumes: indexmap::IndexMap<String, Volume>,
}
/// An image's setup or a VM's startup script: an asset.
#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub(super) struct Inputs {
    pub(super) setup: Option<Asset>,
    pub(super) startup: Option<Asset>,
}
#[derive(serde::Deserialize)]
pub(super) struct Asset {
    #[serde(default)]
    pub(super) asset: String,
}
#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub(super) struct Volume {
    pub(super) seed: Value,
    #[serde(rename = "readOnly")]
    pub(super) read_only: bool,
    pub(super) scope: Option<String>,
}
pub(super) fn unsupported(text: impl Into<String>) -> Error {
    Error::class("Unsupported", ErrorKind::Control, text)
}

impl<E> Controller<E> {
    // The dataset versions that fleets on this node reference and that are not
    // stopped, and those the queued builds seed from: the cache never evicts them.
    // A stopped fleet's versions may go; its
    // resume pulls them again. A fleet's reference is the digest each volume's seed
    // recorded when it was created; a read-only volume is served from the cache at
    // every start, so it stays as long as the fleet is not stopped.
    pub fn dataset_pins(&self) -> Result<std::collections::BTreeSet<String>> {
        /// A seeded volume of a build (`builds.seed`: `{volume: {digest, mount}}`).
        #[derive(serde::Deserialize)]
        struct Seed { digest: Option<String> }
        let (digests, seeds) = self.connect(|db| {
            let digests = ::store::fleets::seed_digests(db)?;
            use ::store::builds::BuildPhase::{Building, Queued};
            let seeds: Vec<String> = ::store::builds::in_phases(db, &[Queued, Building])?.into_iter().filter_map(|build| build.seed).collect();
            Ok((digests, seeds))
        })?;
        let mut pins: std::collections::BTreeSet<String> = digests.into_iter().flatten().filter(|d| !d.is_empty()).collect();
        for seed in seeds.iter().filter(|s| !s.is_empty()) {
            let seed: std::collections::BTreeMap<String, Seed> = serde_json::from_str(seed).map_err(kernel::Error::from)?;
            pins.extend(seed.into_values().filter_map(|seed| seed.digest));
        }
        Ok(pins)
    }
    /// `dataset_pins` over this node's store, for a pull that makes room later from its own
    /// thread.
    pub fn pins(&self) -> std::sync::Arc<nodecore::datasets::Pins> {
        let store = self.store.clone();
        std::sync::Arc::new(move || {
            let pins = Controller::new(store.clone(), ()).dataset_pins().map_err(kernel::Error::from)?;
            Ok(pins.into_iter().collect())
        })
    }
    // ``[(label, digest)]``: the dataset versions copied into the fleet (each
    // writable volume's), which its disk quota counts in full.
    pub fn copied_seeds(&self, fleet: &Fleet) -> Result<Vec<(String, String)>> {
        let mut seeds = vec![];
        for (name, volume) in volumes(fleet)? {
            if let Some(seed) = volume.seed()?.filter(|_| !volume.read_only) {
                seeds.push((format!("storage.{name}.seed"), seed.digest));
            }
        }
        Ok(seeds)
    }
    // Before any copy: the versions copied into the fleet (``seeds``: ``[(label,
    // digest)]``, in the cache) fit its disk quota, which counts a reflink copy in
    // full (multiplet_spec.limits: the same check and formula as the control plane's,
    // with this node's own settings).
    pub fn check_seed_quota(&self, fleet: &Fleet, seeds: &[(String, String)]) -> Result<()> {
        use nodecore::datasets::DatasetStatus::*;
        let mut copies = vec![];
        for (label, digest) in seeds {
            let (bytes, files) = match nodecore::datasets::status(self.root(), digest)? {
                Some(Ready(version)) => (version.bytes, version.files),
                Some(Pulling(pull) | Failed(pull)) => (pull.bytes.unwrap_or(0), 0),
                None => (0, 0),
            };
            copies.push((label.clone(), bytes, files));
        }
        let settings = disk_quota_settings();
        let published: serde_json::Map<String, Value> =
            multiplet_spec::limits::disk_published().into_iter().map(|(key, field)| (field.to_owned(), settings[key].clone())).collect();
        let errors = multiplet_spec::limits::seed_quota_errors(fleet.body(), &published.into(), &copies);
        if !errors.is_empty() {
            self.fail_build(fleet, &errors.join("; "))?
        }
        Ok(())
    }
    // The build step failed for good, as an image build that failed for good does:
    // the fleet stops, build_failed (a resume runs the step again).
    pub fn fail_build(&self, fleet: &Fleet, failure: &str) -> Result<()> {
        let name = &fleet.name;
        let mut gate = BUILD_FAILED.intent();
        gate.reason = Some(nodecore::failures::FAILURES.reason(failure));
        self.stop_failed(name, "build_failed", &gate)?;
        Err(Error::control(failure))
    }
    // The dataset versions a fleet that is to run waits for and this node needs
    // the control plane to send (again, with fresh URLs): ``datasets.wanted``.
    pub fn datasets_wanted(&self, fleet: &FleetView) -> Result<Vec<String>> {
        if Fleet::desired_in(fleet)? == RunState::Stopped || fleet.stored.as_ref().is_some_and(|s| s.prepared != 0) {
            return Ok(vec![]);
        }
        let digests: Vec<String> = nodecore::datasets::digests_of(&fleet.spec)?.into_iter().collect();
        Ok(nodecore::datasets::wanted(self.root(), &digests, kernel::clock::wall_time())?)
    }
}

impl<E: Exports> Controller<E> {
    // The version's record and directory are here and
    // its directory can be read.
    pub(super) fn dataset_ready(&self, digest: &str) -> Result<bool> {
        let base = self.root().join("datasets");
        let path = base.join(digest);
        Ok(base.join(format!("{digest}.json")).is_file()
            && path.is_dir()
            && !self.effects.export_unavailable(&path)?)
    }
}
/// A fleet's volumes by name, as its preparation reads them.
pub(super) fn volumes(fleet: &Fleet) -> Result<std::collections::BTreeMap<String, Volume>> {
    Ok(from_value::<Option<_>>(&fleet.body()["volumes"])?.unwrap_or_default())
}
impl Volume {
    pub(super) fn seed(&self) -> Result<Option<Seed>> {
        from_value(&self.seed)
    }
}
/// A volume's dataset version.
#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct Seed {
    pub(super) dataset: String,
    pub(super) digest: String,
}
/// What `volumes.prepared` says of a volume made: empty, or a copy of its version.
#[derive(serde::Serialize)]
#[serde(untagged)]
pub(super) enum Prepared {
    Empty { files: u64, bytes: u64 },
    Copied {
        #[serde(flatten)]
        seed: Seed,
        #[serde(flatten)]
        copy: nodecore::datasets::SeedCopy,
    },
}
/// The dataset versions a fleet's volumes copy or serve, from this node's cache; only the
/// cache's export images are the host service's.
impl<E: HostImages + Exports> Controller<E> {
    // Pending until every dataset version ``seeds`` names (``[(what, dataset,
    // digest)]``) is in this node's cache; a failed pull is a ControlError naming
    // ``label`` (the fleet's volume, or the build's). Each version is resumed or
    // waited for, never resolved again.
    pub fn wait_for_versions(&self, seeds: &[(String, String, String)], label: &str) -> Result<()> {
        use nodecore::datasets::DatasetStatus::*;
        let mut waiting = vec![];
        for (what, dataset, digest) in seeds {
            let name = format!("dataset {dataset} ({})", digest.get(..12).unwrap_or(digest));
            match nodecore::datasets::ensure(self.root(), digest, self.pins(), Some(self.effects.dataset_images()))? {
                Some(Failed(pull)) => {
                    let error = pull.error.as_deref().unwrap_or("None");
                    return Err(Error::control(format!("{what}: {name} could not be pulled: {error}")));
                }
                Some(Ready(_)) => (),
                Some(Pulling(pull)) => waiting.push(match pull.bytes.filter(|&bytes| bytes != 0) {
                    Some(bytes) => format!("{name}: {} of {bytes} bytes", pull.fetched.unwrap_or(0)),
                    None => name,
                }),
                None => waiting.push(format!("{name} (the control plane has not asked this node to pull it)")),
            }
        }
        if waiting.is_empty() {
            Ok(())
        } else {
            Err(pending(format!("{label} waiting on {}", waiting.join("; "))))
        }
    }
    // The fleet's volumes (spec.volumes; node/api/SPEC.md "Volumes"), before its
    // first start: wait (Pending) until every dataset version they name is in this
    // node's cache; then each writable one gets its own directory ``volumes/<name>``,
    // a reflink copy of its version or empty. A private one (scope vm) gets the copy
    // there too, and the driver gives each VM its own copy of it under
    // ``volumes/<name>/vms/<vm>``, so its version must not have a top-level ``vms``.
    // A read-only one is served from the cache itself (the driver exports
    // ``datasets/<digest>`` read-only), so nothing is copied for it. The copies must
    // fit the fleet's disk quota (checked once every version is here). Event
    // ``volumes.prepared``.
    //
    // Evicted meanwhile (it cannot be while this fleet pins it): the fleet
    // waits and says so (datasets_wanted); the control plane asks again.
    //
    // The copy itself failed (ENOSPC, a short disk): the fleet's failure.
    pub fn prepare_volumes(&self, fleet: &Fleet, work: &std::path::Path) -> Result<()> {
        let volumes = volumes(fleet)?;
        let root = driver::system::lexical(&work.join("volumes"));
        let mut seeds = vec![];
        let mut copies = vec![];
        for (name, volume) in &volumes {
            let made = root.join(&name).exists();
            let seed = volume.seed()?;
            if let Some(seed) = seed.as_ref().filter(|_| volume.read_only || !made) {
                seeds.push((format!("volumes.{name}"), seed.dataset.clone(), seed.digest.clone()));
            }
            if !volume.read_only && !made {
                copies.push((name, volume, seed));
            }
        }
        if let Err(e) = self.wait_for_versions(&seeds, "the fleet's volumes are") {
            if e.is_pending() {
                // Keep the first wait even after the version becomes ready: without it a
                // long dataset wait and a late first build visit look the same.
                let mut digests = vec![];
                for (_, _, digest) in &seeds {
                    if !self.dataset_ready(digest)? {
                        digests.push(digest);
                    }
                }
                self.connect(|db| Ok(::store::events::append_first(db, &fleet.name, "volumes.waiting", &serde_json::json!({"digests": digests}), self.now()).map(drop)?))?;
            }
            return Err(e);
        }
        if copies.is_empty() {
            return Ok(());
        }
        for (name, volume, seed) in &copies {
            if let Some(seed) = seed.as_ref().filter(|seed| !seed.digest.is_empty() && volume.scope.as_deref() == Some("vm")) {
                if self.root().join("datasets").join(&seed.digest).join("vms").exists() {
                    let label = format!("dataset {} ({})", seed.dataset, seed.digest.get(..12).unwrap_or(&seed.digest));
                    return self.fail_build(fleet, &format!("volumes.{name}.seed: {label} has a top-level vms entry, which scope vm reserves for each VM's directory"));
                }
            }
        }
        self.check_seed_quota(fleet, &self.copied_seeds(fleet)?)?;
        crate::fileio::make_directory(&root, false, true)?;
        let mut made = std::collections::BTreeMap::new();
        for (name, _, seed) in copies {
            let path = root.join(&name);
            let Some(seed) = seed else {
                crate::fileio::make_directory(&path, false, false)?;
                made.insert(name, Prepared::Empty { files: 0, bytes: 0 });
                continue;
            };
            let label = format!("dataset {} ({})", seed.dataset, seed.digest.get(..12).unwrap_or(&seed.digest));
            match nodecore::datasets::seed(self.root(), &seed.digest, &path).map_err(Error::from) {
                Ok(copy) => made.insert(name, Prepared::Copied { seed, copy }),
                Err(e) if e.class == "NotCached" => {
                    return Err(pending(format!("waiting on {label}: {}", e.text)).from_cause(e))
                }
                Err(e) if e.class == "DatasetError" => {
                    return self.fail_build(fleet, &format!("volumes.{name}.seed: {label} could not be copied into volume {name}: {}", e.text))
                }
                Err(e) => return Err(e),
            };
        }
        self.event(&fleet.name, "volumes.prepared", &serde_json::json!({"volumes": made}))
    }
}
impl<E: BuildEffects + Exports> Controller<E>
{
    // Fleet BUILD phase: WAIT until every image the fleet needs
    // is a built content tag in the store, then reflink those tags into the fleet
    // workspace. The fat-VM build itself lives in the standalone build queue
    // (ImageBuilds.tick), shared across fleets by content tag -- so a repeat
    // launch or a prebuilt ``image:`` reference is instant, and a fresh base+setup
    // waits on ONE queued build. The driver build op here only reflinks
    // (``build=[]``) and injects THIS fleet's key into its own per-fleet copy.
    // Existing ``images: {name: {base, setup}}`` specs are unchanged.
    //
    // Ensure a build exists for each needed tag (idempotent safety net for a
    // stopped/prepare path). Pass the volumes' seeds so the derived tags match
    // submit-time and the build row carries the seeds its build VM mounts.
    //
    // Another fleet's attempt (maybe another org's): its class only.
    //
    // Failed for good: the fleet stops, build_failed (resume rebuilds it).
    //
    // Wait on the build queue; _step_build catches Pending and stays building.
    //
    // Every tag is built -> reflink into this fleet's workspace (no rebuild) and
    // inject this fleet's key into its own per-fleet copy (#7, immutable bytes).
    //
    // Whether this fleet's own attempt built it, never who else did.
    // The fleet's build step: one worker at a time per fleet (its prepare lock),
    // as a writer of the fleet (deletion fence); the fleet read again under the lock,
    // and prepared only if it still is the revision asked for and is not prepared yet.
    pub fn build_images(&self, fleet: &Fleet) -> Result<()> {
        let work = self.work(fleet);
        nodecore::deletion_fence::writer(&work, || {
            crate::fileio::make_directory(&work, true, true)?;
            crate::fileio::with_prepare_lock(&work, || {
                let current = self.fleet(&fleet.name)?;
                if current.generation != fleet.generation {
                    return Err(Error::class("Pending", ErrorKind::Control, "fleet changed during preparation".to_string()));
                }
                if !current.prepared {
                    self.prepare_images(&current, &work)?;
                }
                Ok(())
            })
        })
    }
    // ``_prepare_images``: the fleet's volumes, then its images reflinked from the store.
    pub fn prepare_images(&self, fleet: &Fleet, work: &std::path::Path) -> Result<()> {
        let work = work.to_path_buf();
        let spec = fleet.body();
        if spec["volumes"].as_object().is_some_and(|v| !v.is_empty()) {
            self.prepare_volumes(fleet, &work)?
        }
        let images = &spec["images"];
        let store = nodecore::imagestore::ImageStore::new(self.root())?;
        let tags = self.write_lock(|| {
            self.connect(|db| {
                self.effects.enqueue_fleet(
                    db,
                    &fleet.name,
                    crate::fleet::image_specs(images)?,
                    &self.effects.seeds_of(spec)?,
                )
            })
        })?;
        let mut ready = Vec::new();
        let mut waiting = std::collections::BTreeSet::new();
        for (image, tag) in &tags {
            let tag = tag.as_str();
            if store.has(tag)? {
                ready.push((image, tag));
                continue;
            }
            let failed = self.connect(|db| {
                let build = ::store::builds::get(db, tag)?.filter(|build| build.phase == ::store::builds::BuildPhase::Failed);
                Ok(build.map(|build| (build.error, build.attempts, build.updated, build.submitted_by)))
            })?;
            if let Some((error, attempts, updated, submitted_by)) = failed {
                let own = submitted_by.as_deref() == Some(fleet.name.as_str());
                let reason = error.as_deref().map(|error| self.effects.shared_reason(error, own));
                let failure = format!("image {image} build failed: {}", reason.as_deref().unwrap_or("None"));
                if let Some(due) = self.effects.redrive_at(error.as_deref(), attempts, updated) {
                    let remaining = 0.0f64.max(due - self.now());
                    if nodecore::buildqueue::waiting_for_placement(error.as_deref()) {
                        return Err(Error::unavailable(format!(
                            "capacity: waiting for image build placement; checking again in {remaining:.0} s"
                        )));
                    }
                    let attempt = attempts + 2;
                    return Err(Error::unavailable(format!(
                        "{failure}; retrying (attempt {attempt} in {remaining:.0} s)"
                    )));
                }
                return self.fail_build(fleet, &failure);
            }
            waiting.insert(tag);
        }
        if !waiting.is_empty() {
            return Err(pending(format!(
                "waiting on build queue for {}",
                to_value(&waiting)?.str()
            )));
        }
        for &(name, tag) in &ready {
            nodecore::storage::atomic_json(
                &work.join("images").join(name).join("image.json"),
                &serde_json::json!({"tag": tag, "reused": true}),
            )?;
        }
        self.effect(
            fleet,
            "build",
            &self.effects.reflink_payload(&tags)?,
            &format!("build:{}:{}", fleet.uid, fleet.generation),
        )?;
        for &(name, tag) in &ready {
            store.touch(tag, Some(self.now()));
            let fleet_name = &fleet.name;
            let cached = store.get(tag)?.and_then(|record| record.built_by).as_deref() != Some(fleet.name.as_str());
            self.event(
                fleet_name,
                "image.reused",
                &serde_json::json!({"image": name, "tag": tag, "cached": cached}),
            )?;
        }
        // Prepared only for the revision it prepared, and the built stage with it in the
        // same transaction.
        self.write_lock(|| {
            self.connect(|db| {
                let changed = usize::from(::store::fleets::prepared(db, &fleet.name, fleet.generation)?);
                if changed == 0 {
                    return Err(Error::class("Pending", ErrorKind::Control, "fleet changed during preparation".to_string()));
                }
                self.stage_in(db, fleet, "built", None, None)
            })
        })?;
        Ok(())
    }
    // BUILD stage: wait for images before admission.
    //
    // Runs independently of capacity and queue holds -- building is the image
    // lifecycle, not fleet placement -- so a fleet advances building -> queued as
    // soon as the standalone build queue (ImageBuilds.tick) has produced every
    // tag it references/derives. Content-addressing makes a repeat launch of the
    // same base+setup, or a prebuilt ``image:`` reference, reuse the stored image
    // with no rebuild.
    // The fat build VM is still working: the fleet stays building; its finished job
    // wakes it (`wake`), and the full pass looks again.
    // ``_advance_build``: prepare the fleet, then move it on from building, in one
    // transaction guarded by its generation, with its built event and stage. False
    // while its preparation is pending.
    pub fn advance_build(&self, fleet: &Fleet) -> Result<bool> {
        let name = &fleet.name;
        match self.build_images(fleet) {
            Err(e) if e.is_pending() => return Ok(false),
            Err(e) if e.is_control() || e.is_os() => {
                self.fault(name, &e)?;
                return Ok(true);
            }
            r => r?,
        }
        self.write_lock(|| self.connect(|db| {
            // Its images prepared, the fleet is queued; only that legal move is recorded.
            if ::store::fleets::clear_note_if_queued(db, name, fleet.generation)? {
                ::store::events::append(db, Some(name), "fleet.built", &serde_json::json!({"generation": fleet.generation}), self.now())?;
                // Also adopts a preparation from an older node.
                self.stage_in(db, fleet, "built", None, None)?;
            }
            Ok(())
        }))?;
        Ok(true)
    }
    pub(super) fn cmd_prepare(&self, request: FleetRequest) -> Result<Value> {
        let name = request.fleet()?;
        let fleet = self.fleet(name)?;
        let preparation = if fleet.prepared {
            None
        } else {
            match self.build_images(&fleet) {
                Err(e) if e.class == "Pending" => Some("pending"),
                result => { result?; None }
            }
        };
        let mut answer = to_value(&self.view(name)?)?;
        if let Some(preparation) = preparation { answer["preparation"] = preparation.into() }
        Ok(answer)
    }
    pub(super) fn cmd_builds(&self) -> Result<Value> {
        let store = nodecore::imagestore::ImageStore::new(self.root())?;
        let builds = self.connect(|db| Ok(::store::builds::all(db)?))?;
        builds.into_iter().map(|b| {
            let in_store = store.has(&b.tag)?;
            Ok(serde_json::json!({"tag":b.tag, "phase":b.phase, "base":b.base, "setup":b.setup,
                "submitted_by":b.submitted_by, "operation_id":b.operation_id, "error":b.error,
                "created":b.created, "updated":b.updated, "in_store":in_store}))
        }).collect()
    }
    pub(super) fn cmd_tags(&self) -> Result<Value> {
        let store = nodecore::imagestore::ImageStore::new(self.root())?;
        store.tags()?.into_iter().map(|tag| Ok(serde_json::json!({"tag":tag, "metadata":store.get(&tag)?}))).collect()
    }
    pub(super) fn resolve_build(&self, request: &BuildRequest<'_>, require_assets: bool) -> Result<(crate::orchestration::builds::BuildInput, Value)> {
        use serde_json::json;
        let name = nodecore::imagestore::BUILD_IMAGE_NAME;
        let mut image = json!({"base": request.base});
        if let Some(setup) = request.setup { image["setup"] = json!({"asset":setup}); }
        if let Some(size) = request.size_mib { image["sizeMiB"] = size.into(); }
        let mut spec = json!({"command": "image build", "images": {name: image},
                              "agents": [{"id": "builder", "vm": null}], "vms": []});
        if !request.seeds.is_empty() {
            let volumes: std::collections::BTreeMap<_, _> = request.seeds.iter().map(|(volume, seed)| {
                (volume, json!({"mount":seed.mount, "readOnly":true, "archive":false, "scope":"fleet",
                    "seed":{"dataset":format!("{volume}@{}", seed.digest), "digest":seed.digest}}))
            }).collect();
            spec["volumes"] = json!(volumes);
        }
        let doc = json!({"apiVersion":"fleet/v1alpha1", "kind":"Fleet", "metadata":{"name":"build-submit"}, "spec":spec});
        let doc = crate::manifest::normalize(&doc, true)?;
        let spec = &doc["spec"];
        if let Some(digest) = request.setup.filter(|_| require_assets) {
            nodecore::assets::asset_path(self.root(), digest)?;
        }
        let images = spec["images"].as_object().ok_or_else(|| Error::control("expected a mapping"))?;
        let (inputs, config) = crate::orchestration::builds::build_inputs(&self.store, &self.effects.digests()?, images, &request.seeds)?;
        let input = inputs.into_iter().find(|i| i.name == name).ok_or_else(|| Error::control("an image tag is text"))?;
        Ok((input, config))
    }

    // The content tag a build request resolves to and its current state, with
    // no side effects: nothing is queued and the asset bytes need not be here.
    //
    // The caller is told "built" and creates its fleet after: hold the image
    // until then (as datasets.reserve).
    pub fn cmd_build_resolve(&self, request: &BuildRequest<'_>) -> Result<crate::orchestration::builds::BuildStatus> {
        let (input, _) = self.resolve_build(request, false)?;
        let tag = input.tag;
        let store = nodecore::imagestore::ImageStore::new(self.root())?;
        store.hold(&tag, Some(self.now()))?;
        self.effects.build_status(&tag, None)
    }
    // Submit a standalone build (base image + optional setup script) and get
    // back its immutable content tag. Reuses an existing tag
    // or enqueues a build; re-enqueues a previously failed tag. Runs under the
    // mutation lock (via command()).
    //
    // Optional ``seeds`` (``{volume: {digest, mount}}``, dataset versions)
    // are mounted read-only in the build VM at their mounts and hashed into the tag
    // as a fleet with those seeded volumes would (orchestration::builds), so an
    // operator can pre-build a seed-dependent image exactly as a fleet submission
    // would. The build waits until each version is in this node's cache.
    //
    // The status carries ``enqueued``: true when this call started a build
    // attempt (a new queue row, or a failed tag queued again), false when the
    // tag was already built or already queued/building for someone else. The
    // node API's callers bill the build VM to the request that enqueued it.
    //
    // The attempt is attributed to this request, so the control plane can tell
    // which org it ran for (a fleet's attempt is attributed to the fleet).
    //
    // Named by a build request: a tenant may reference the tag by name, so
    // the store holds it longer (nodecore::imagestore), and holds it now until the
    // caller has acted on this answer.
    //
    // A failed tag, or one the store evicted, is built again.
    //
    // Preserve the first enqueue/payer decision even if the reply is
    // lost after this transaction and another consumer sees the tag.
    pub(super) fn cmd_build_submit(&self, request: &BuildRequest<'_>, assets: nodecore::assets::InlineAssets, funding: Option<u64>)
        -> Result<crate::orchestration::builds::BuildStatus> {
        assets.store(self.root())?;
        let allowance = funding.unwrap_or(15300);
        if !(1..=15300).contains(&allowance) {
            return Err(Error::control("build funded_seconds must be a positive integer at most 15300"));
        }
        let (input, config) = self.resolve_build(request, true)?;
        let store = nodecore::imagestore::ImageStore::new(self.root())?;
        let now = self.now();
        let tag_name = input.tag.as_str();
        let submitter = match current_request(self) {
            Some(id) if !id.is_empty() => format!("request:{id}"),
            _ => "build-submit".to_owned(),
        };
        let enqueued=self.mutation(||self.connect(|db|{
            store.mark_prebuilt(tag_name, Some(now));
            let enqueued = if store.hold(tag_name, Some(now))? {
                store.touch(tag_name, Some(now));
                false
            } else if ::store::builds::get(db, tag_name)?.is_none() {
                input.queue(db, &config, Some(&submitter), now)?;
                true
            } else {
                self.effects.requeue(db, tag_name, Some(&submitter), now)?
            };
            let id = current_request(self);
            if enqueued {
                ::store::kept::set(db, Kept::BuildAuthorization(tag_name), &serde_json::json!({"seconds": allowance, "request_id": id}))?;
            }
            if let Some(id) = id.filter(|id| !id.is_empty()) {
                let mut status = self.effects.build_status(tag_name, Some(db))?;
                status.enqueued = Some(enqueued);
                ::store::requests::anchor(
                    db,
                    &id,
                    &kernel::json::canonical_text(&status)?,
                    &kernel::json::canonical_text(&serde_json::json!({"_accepted": true, "tag": tag_name, "enqueued": enqueued}))?,
                    now,
                )?;
            }
            Ok(enqueued)
        })).map_err(|e|e.error)?;
        let mut status = self.effects.build_status(tag_name, None)?;
        status.enqueued = Some(enqueued);
        Ok(status)
    }
}
pub(super) fn pending(text: impl Into<String>) -> Error {
    Error::class("Pending", ErrorKind::Control, text)
}

#[derive(Default, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct AgentReplacements {
    pub(super) lineage: std::collections::BTreeMap<String, String>,
    pub(super) count: std::collections::BTreeMap<String, i64>,
    pub(super) exhausted: Vec<String>,
    #[serde(flatten)]
    pub(super) details: serde_json::Map<String, serde_json::Value>,
}

#[derive(serde::Serialize)]
pub(super) struct ReplacementExhausted {
    pub(super) agent: String,
    pub(super) original: String,
    pub(super) replacements: i64,
}

#[derive(serde::Serialize)]
pub(super) struct AgentsReplaced<'a> {
    pub(super) replacements: &'a std::collections::BTreeMap<String, String>,
    pub(super) attempts: std::collections::BTreeMap<&'a str, i64>,
    pub(super) evidence: &'static str,
}

impl<E: RevisionEffects> Controller<E>
{
    // The reclaimer ledger is read from this durable
    // cursor (oldest first, bounded per observation), not as the
    // newest 200 records, so a burst past 200 is not lost.
    //
    // The samples live in the workspace, under the fleet's quota: a full one
    // (EDQUOT) loses a sample, never the observation, its recovery, or the rest
    // of the tick.
    //
    // A stale incident can be overtaken by a successful external recovery.
    // Process liveness alone is insufficient: require this boot's ready proof.
    //
    // The host revoked execution and stopped this work itself: the fleet
    // is stopping (the host's stop is imported), not failing.
    //
    // A stopped agent is a journaled fact: restarting the harness replays
    // the stop and cannot repair it, while the restart costs every other
    // agent its in-flight work. Recover only when the runtime itself is
    // unhealthy; crashed agents get fresh replacements. Each lost
    // agent is recorded once by agent_stops as an incident.agent_lost.
    pub fn observe(&self, fleet: &Fleet, at: f64) -> Result<()> {
        if !self.effects.capabilities()?.iter().any(|s| s == "observe")
            || fleet.phase != Phase::Running
            || fleet.desired() != RunState::Running
        {
            return Ok(());
        }
        if self.busy(&fleet.name)? { return Ok(()) }
        let uid = &fleet.uid;
        let uid_text = uid.as_str();
        let Some(cursor) = self.write_lock(|| self.connect(|db| {
            Ok(crate::observe::claim_observation(db, uid_text, at)?)
        }))? else { return Ok(()) };
        let work = self.work(fleet);
        let request = hostbase::hostops::Observe { workspace: work.clone(), spec: from_value(&fleet.spec)?, fleet_uid: uid.clone(), memory_after_seq: cursor };
        let mut observation = self.effects.observe(&request)?;
        match self.record_telemetry(&work, &observation) {
            Err(e) if e.is_os() => self.fault(
                &fleet.name,
                &Error::unavailable(format!("health samples not recorded: {}", e.text)),
            )?,
            r => r?,
        }
        self.first_model_call(fleet)?;
        let health: Health = from_value(&observation)?;
        // A WireGuard tunnel that died while the fleet ran was replaced (or its VMs moved).
        if let Some(report) = &health.wireguard {
            self.event(&fleet.name, "network.wireguard", report)?;
        }
        if let Some(ledger) = observation.get("memory_ledger").filter(|v| !v.is_null()) {
            let entries = crate::observe::LedgerEntry::decode_batch(ledger)?;
            self.record_memory_events(&fleet.name, uid_text, &entries)?;
        }
        let state = self.recovery_state(uid)?;
        let bad: Vec<&str> = health.issues.iter().filter_map(|i| i["vm"].as_str()).collect();
        let (resolved, state): (Recovery, Recovery) = state.into_iter().partition(|(_, c)| {
            c.kind == RecoveryKind::Vm && c.vm.as_deref().is_some_and(|vm| {
                health.vms.iter().any(|m| m.id == vm && m.process_alive && m.ready) && !bad.contains(&vm)
            })
        });
        if !resolved.is_empty() {
            self.write_lock(||self.connect(|db|{
                self.save_recovery(db, fleet, &state)?;
                for op in operation_ids(resolved.values()).difference(&operation_ids(state.values())) {
                    ops::supersede(db, op, &kernel::json::canonical_text(&serde_json::json!({"recovered_externally": true}))?, ops::Superseding { failed_only: true, at: Some(at), ..Default::default() })?;
                }
                if state.is_empty() {
                    ::store::fleets::clear_note(db, &fleet.name, ::store::fleets::Note::Any)?;
                }
                Ok(())
            }))?;
            self.sync_recovery(fleet, None)?;
            let mut components: Vec<&str> = resolved.keys().map(String::as_str).collect();
            components.sort_unstable();
            self.event(&fleet.name, "recovery.observed_healthy", &serde_json::json!({"components": components}))?;
        }
        if !health.healthy {
            if health.revoked {
                return Ok(());
            }
            let issues = nodecore::recovery::actionable(&health.issues, state.values(), &agents_of(fleet.body())?);
            if issues.is_empty() {
                return Ok(());
            }
            let actionable: Vec<&str> = issues.iter().filter_map(|i| i["agent"].as_str().filter(|a| !a.is_empty())).collect();
            let failed: Vec<&str> = health.failed_agents.iter().map(String::as_str).filter(|a| actionable.contains(a)).collect();
            observation["failed_agents"] = serde_json::json!(failed);
            let runtime: Vec<Value> = issues.iter().filter(|i| i["kind"].as_str() != Some("agent-stopped")).cloned().collect();
            if runtime.is_empty() {
                return self.replace_failed_agents(fleet, &failed);
            }
            observation["issues"] = Value::Array(runtime);
            let mut incident = serde_json::Map::from_iter([("severity".to_owned(), Value::from("critical"))]);
            incident.extend(incident_summary(observation.mapping()?));
            observation["issues"] = Value::Array(issues);
            self.event(&fleet.name, "incident.runtime_failure", &incident)?;
            self.enqueue(&fleet.name, "recover", &serde_json::json!({"observation": observation}), None, None, None)?;
        }
        Ok(())
    }
    // Give each crashed agent a fresh replacement.
    //
    // Only agents the harness reports ``failed`` (a crash) are replaced; an
    // agent that ``stopped`` (its view ended it, max turns, prompt over limit)
    // is left as it is. The replacement is a new agent id bound to the same VM,
    // written as a new revision that the next admission step reconciles; the
    // failed agent is retired with its journal kept as evidence. Each original
    // agent gets at most AGENT_REPLACEMENT_LIMIT replacements across its
    // lineage, then it stays failed. Both outcomes are fleet events; the crash
    // itself is the agent's incident.agent_lost, so a replacement never hides it.
    pub fn replace_failed_agents(&self, fleet: &Fleet, failed: &[&str]) -> Result<()> {
        let path = self.work(fleet).join("agents/observed.json");
        let raw = match crate::fileio::read_text(&path) {
            Err(e) if e.is_os() || e.is_value() => return Ok(()),
            result => result?,
        };
        let Ok(observed) = serde_json::from_str::<nodecore::agent_stops::Observed>(&raw) else {
            return Ok(());
        };
        let states: HashMap<_, _> = observed.agents.into_iter()
            .filter_map(|agent| agent.id.map(|id| (id, agent.state))).collect();
        let shape = fleet.shape()?;
        let current: std::collections::BTreeSet<_> = shape.agent_ids().collect();
        let crashed: Vec<_> = failed.iter().copied().filter(|id| {
            current.contains(id) && states.get(*id).and_then(Option::as_deref) == Some("failed")
        }).collect();
        if crashed.is_empty() {
            return Ok(());
        }
        let uid = &fleet.uid;
        let key = format!("agent_replacements:{uid}");
        let mut record: AgentReplacements = self.connect(|db| {
            Ok(::store::settings::get(db, &key)?.unwrap_or_default())
        })?;
        let mut replacements = std::collections::BTreeMap::new();
        let mut exhausted = Vec::new();
        for agent in crashed {
            let root = record.lineage.get(agent).map_or(agent, String::as_str).to_owned();
            let attempts = record.count.entry(root.clone()).or_default();
            if *attempts >= i64::from(AGENT_REPLACEMENT_LIMIT) {
                if !record.exhausted.contains(&root) {
                    record.exhausted.push(root.clone());
                    exhausted.push(ReplacementExhausted {
                        agent: agent.to_owned(), original: root, replacements: *attempts,
                    });
                }
                continue;
            }
            let suffix = nodecore::assets::uuid4_hex()?;
            let fresh = format!("{root:.48}-r-{suffix:.8}");
            *attempts += 1;
            record.lineage.insert(fresh.clone(), root);
            replacements.insert(agent.to_owned(), fresh);
        }
        let mut committed = false;
        self.write_lock(|| {
            self.connect(|db| {
                let Some(identity) = ::store::fleets::identity(db, &fleet.name)? else {
                    return Ok(());
                };
                if identity.uid != fleet.uid || identity.generation != fleet.generation {
                    return Ok(());
                }
                let head = nodecore::intents::head(db, &fleet.name)?;
                if head.requested != Requested::Running {
                    return Ok(());
                }
                if !replacements.is_empty() {
                    let mut doc = fleet.spec.clone();
                    // Each crashed agent renamed in place (a stored document's agents are objects with text ids).
                    let agents = doc.pointer_mut("/spec/agents").and_then(Value::as_array_mut).into_iter().flatten();
                    for agent in agents.filter_map(Value::as_object_mut) {
                        if let Some(fresh) = agent.get("id").and_then(Value::as_str).and_then(|id| replacements.get(id)) {
                            agent.insert("id".into(), fresh.as_str().into());
                        }
                    }
                    self.write_revision(
                        db,
                        &fleet.name,
                        &doc,
                        self.now(),
                        Some(fleet),
                        RevisionIntentMode::PreserveRequested,
                    )?;
                }
                ::store::settings::set(db, &key, &record)?;
                committed = true;
                Ok(())
            })
        })?;
        if !committed {
            return Ok(());
        }
        let name = fleet.name.as_str();
        if !replacements.is_empty() {
            let attempts = replacements.iter().map(|(agent, fresh)| {
                (agent.as_str(), record.count[&record.lineage[fresh]])
            }).collect();
            self.emit(Some(name), "agent.replaced", &AgentsReplaced {
                replacements: &replacements,
                attempts,
                evidence: "the failed agents' journals are kept in their retired agent directories",
            })?;
        }
        for item in exhausted {
            self.emit(Some(name), "agent.replacement_exhausted", &item)?;
        }
        Ok(())
    }
}
// Last fleet seq considered by observation, per control root. Tick-thread only.
pub(super) static OBSERVE_CURSOR: std::sync::LazyLock<std::sync::Mutex<HashMap<std::path::PathBuf, i64>>> =
    std::sync::LazyLock::new(Default::default);
impl<E: RevisionEffects> Controller<E>
{
    // Poll runtime health and queue recovery where needed (driver call off-lock).
    //
    // Samples rotate through the fleets and stop once OBSERVATION_BUDGET_S has
    // passed, after at least one fleet is considered. The cursor lives with the
    // process so the next tick continues where this one stopped instead of
    // always resampling the front of the list. One reconciler thread owns the
    // cursor; this step does not start another.
    //
    // Every tick, not with the budgeted samples below: with a dozen fleets
    // running, a fleet's turn came seconds after its first turn, and the
    // stage (the end of its start) was late by that much.
    pub fn step_observation(&self, at: f64) -> Result<()> {
        // Only starting and running fleets are sampled; their first model call is looked
        // for every tick (the runtime can call while VM readiness is still checked).
        let fleets = self.observed_fleets()?;
        self.expire_unused(&fleets, at)?;
        if fleets.is_empty() {
            return Ok(());
        }
        for fleet in &fleets {
            self.first_model_call(fleet)?
        }
        let root = self.root();
        let cursor = OBSERVE_CURSOR.lock().unwrap().get(root).copied().unwrap_or(-1);
        let fleets = fleets.iter().map(|fleet| {
            (fleet.seq, fleet)
        }).collect::<Vec<_>>();
        let order = fleets.iter().filter(|(seq, _)| *seq > cursor)
            .chain(fleets.iter().filter(|(seq, _)| *seq <= cursor));
        let deadline = kernel::clock::monotonic() + OBSERVATION_BUDGET_S;
        for (i, &(seq, fleet)) in order.enumerate() {
            if i != 0 && kernel::clock::monotonic() >= deadline {
                break;
            }
            OBSERVE_CURSOR.lock().unwrap().insert(root.into(), seq);
            // An in-flight lifecycle operation or a stop can be taking down the harness.
            let name = fleet.name.as_str();
            let active: bool = self.connect(|db| {
                Ok(ops::any(db, &ops::Filter { fleet: Some(name), kinds: &ops::LIFECYCLE, statuses: &ops::UNFINISHED, ..Default::default() })?)
            })?;
            if active || self.fleet(name)?.desired() != Requested::Running {
                continue;
            }
            match self.observe(fleet, at) {
                Err(e) if e.is_control() => self.emit(
                    Some(name), "incident.observation_failed",
                    &serde_json::json!({"severity":"error","error":e.text}),
                )?,
                r => r?,
            }
        }
        // The window's summary of the readings, once it is due.
        let due = self.samples.lock().unwrap().take_due();
        if let Some(batch) = due {
            multiplet_meter::effects::ingest::append(self.root(), &[batch]).map_err(meter_failure)?;
        }
        Ok(())
    }
    /// This tick's VM readings go to the node's sample window; the fleet's new calls
    /// are appended now.
    pub(super) fn record_telemetry(&self, work: &std::path::Path, observation: &Value) -> Result<()> {
        let samples = nodecore::telemetry::record(work, observation)?;
        if !samples.is_empty() {
            self.samples.lock().unwrap().add(samples);
        }
        multiplet_meter::effects::ingest::ingest_workspace(self.root(), work, false).map_err(meter_failure)?;
        Ok(())
    }
}
impl<
        E: OperationEffects
            + FleetBuilds<Database>
            + ColdStore,
    > Controller<E>
{
    // Continue a stopped fleet, whatever stopped it, unless it is refused
    // (``NotResumable`` with its reason). It lifts the gates its stop left (a failed
    // build, recovery or start, the host's fence of a spent allowance), re-arms one
    // recovery cycle and builds again what failed. A fleet whose run data was
    // released is restored from its saved copy first (``restoring``), then starts
    // as any stopped fleet does. Resuming a running fleet changes nothing.
    //
    // usage_reconciliation clears itself once the meter is exact again
    // (a reboot closes it): no operator, no hand edit.
    //
    // Its own build step that failed for good runs again as a new operation.
    //
    // Resuming builds again what failed for good, and what was evicted.
    pub fn cmd_resume(&self, request: FleetRequest) -> Result<FleetView> {
        let name = request.fleet()?;
        let fleet = self.fleet(name)?;
        self.account(&fleet, self.now())?;
        let fleet = self.fleet(name)?;
        if fleet.requested() == RunState::Stopped {
            if let Some((reason, message)) = self.resume_refusal(&fleet.workspace, fleet.control.as_ref(), fleet.lifetime_mode, fleet.remaining_seconds)? {
                return Err(Error::class("NotResumable", ErrorKind::Control, message).with_attr("reason", reason.into()));
            }
        }
        if fleet.funding.is_some_and(|funding| funding.remaining_seconds <= 0.0) {
            return Err(conflict("renew credits before resuming this fleet"));
        }
        let rearmed=self.connect(|db|{
            let head = nodecore::intents::head(db, name)?;
            let mut intents = vec![];
            for gate in [
                gate(
                    "funding-stop",
                    "funding",
                    "authorization_exhausted",
                    false,
                ),
                gate(
                    "host-stop",
                    "host",
                    "authorization_exhausted",
                    false,
                ),
                BUILD_FAILED.intent(),
                RECOVERY_FAILED.intent(),
            ] {
                if gate.key == "host-stop" {
                    if let Some(host) = head.constraints.get("host-stop") {
                        match host.cause.as_str() {
                            "authorization_exhausted" | "startup_timeout" => {}
                            "usage_reconciliation" if self.meter_exact(&fleet) => {}
                            _ => continue,
                        }
                    }
                }
                intents.extend(constraint_change(&head, &gate, true, None)?);
            }
            let rearmed = self.rearm_recovery(db, &fleet)?;
            if head.requested != Requested::Running {
                intents.push(Intent::Resumed);
            }
            ::store::kept::clear(db, Kept::StartCancels(&fleet.uid))?;
            ops::supersede_failed(db, &fleet.name, "build", &kernel::json::canonical_text(&serde_json::json!({"resumed": true}))?, self.now())?;
            if !fleet.prepared {
                let spec = fleet.body();
                let tags = self
                    .effects
                    .resolve_tags(crate::fleet::image_specs(&spec["images"])?, &self.effects.seeds_of(spec)?)?;
                for tag in tags.values().collect::<std::collections::BTreeSet<_>>() {
                    self.effects.requeue(db, tag, Some(name), self.now())?;
                }
            }
            self.record(db, name, &intents)?;
            self.accept_request(db, name, None)?;
            Ok(rearmed)
        })?;
        if rearmed {
            self.sync_recovery(&self.fleet(name)?, None)?
        }
        self.resume_billing(name, None)?;
        Ok(self.view(name)?)
    }
}
impl<E: RevisionEffects> Controller<E>
{
    pub fn cmd_priority(&self, request: Priority) -> Result<FleetView> {
        let name = request.name.ok_or_else(|| Error::control("a fleet name is text"))?;
        self.fleet(&name)?;
        nodecore::fleetfile::number(&request.priority, "priority", -100000.0, true)?;
        self.mutate(&name, |body| Ok(body["priority"] = request.priority))
    }
    pub fn cmd_extend(&self, request: Extend) -> Result<FleetView> {
        let name = request.name.ok_or_else(|| Error::control("a fleet name is text"))?;
        if self.fleet(&name)?.shape()?.lifetime.mode == LifetimeMode::Manual {
            return Err(conflict("manual lifetime has no deadline to extend"));
        }
        nodecore::fleetfile::number(&request.seconds, "extension seconds", 1.0, false)?;
        self.mutate(&name, |body| {
            let seconds = &mut body["lifetime"]["seconds"];
            *seconds = match (seconds.as_i64(), request.seconds.as_i64()) {
                (Some(stored), Some(more)) => Value::from(stored + more),
                _ => Value::from(seconds.as_f64().unwrap_or(f64::NAN) + request.seconds.as_f64().unwrap_or(f64::NAN)),
            };
            Ok(())
        })
    }
}
/// `priority`: a stored fleet's new priority.
#[derive(serde::Deserialize)]
pub struct Priority {
    #[serde(default, deserialize_with = "fleet_name")]
    pub(super) name: Option<String>,
    #[serde(default)]
    pub(super) priority: Value,
}
/// `extend`: seconds added to a finite fleet's lifetime.
#[derive(serde::Deserialize)]
pub struct Extend {
    #[serde(default, deserialize_with = "fleet_name")]
    pub(super) name: Option<String>,
    #[serde(default)]
    pub(super) seconds: Value,
}
impl<E: OperationEffects> Controller<E>
{
    // Checkpoint a running fleet's harness and resume it on the installed runtime.
    //
    // Queues a reconcile against the unchanged spec: the harness pauses gracefully,
    // then every agent resumes from its journal. VMs, disks and guest processes are
    // untouched. This is how a new runtime binary reaches already-running fleets.
    pub fn cmd_restart_harness(&self, request: RestartHarnessRequest) -> Result<OperationQueued> {
        let fleet = self.fleet(&request.name.ok_or_else(|| Error::control("a fleet name is text"))?)?;
        if fleet.phase != Phase::Running || fleet.desired() != RunState::Running {
            return Err(conflict("restart-harness requires a running fleet"));
        }
        let name = &fleet.name;
        if self.busy(name)? { return Err(conflict("fleet has an unfinished operation; retry after it completes"))}
        let op = self.enqueue(name, "reconcile", &serde_json::json!({"restart": "harness"}), request.request_key.as_deref(), None, None)?;
        self.event(name, "harness.restart_requested", &serde_json::json!({"operation": &op}))?;
        Ok(OperationQueued { operation: op, status: "queued" })
    }
    // Retry a failed stop (its attempts again), or a running fleet's failed VM recovery:
    // the only failure that does not stop a fleet (a degraded fleet's healthy VMs keep
    // working). Every other failure stops the fleet with its reason, and ``resume``
    // continues it.
    //
    // Clear only the selected breaker before freezing its new grant.
    pub fn cmd_retry(&self, request: RetryRequest) -> Result<OperationQueued> {
        let id = request.operation;
        let op = self.connect(|db| whole(db, ops::get(db, id.as_str())?.into_iter().collect()))?.into_iter().next()
            .ok_or_else(|| conflict(format!("no operation '{id}': retry takes the operation id of a failed recovery (`operations FLEET` lists them)")))?;
        if op.status != OperationStatus::Failed {
            return Err(conflict(format!("operation {} is {}: only failed operations can be retried", op.id, op.status.as_str())));
        }
        let fleet_name = op.fleet.as_deref().ok_or_else(|| Error::control("a fleet name is text"))?;
        if op.kind == "stop" {
            self.connect(|db| {
                ops::retry(db, &op.id)?;
                self.accept_request(db, fleet_name, Some(&id))
            })?;
            return Ok(OperationQueued { operation: id, status: "pending" });
        }
        if op.kind != "recover" {
            return Err(conflict("only a failed stop or recovery is retried; resume continues a stopped fleet"));
        }
        let target = self.fleet(fleet_name)?;
        if target.phase != Phase::Running || target.desired() != RunState::Running {
            return Err(conflict("resume the fleet before retrying a failed recovery"));
        }
        let name = &target.name;
        if self.connect(|db| Ok(ops::any(db, &ops::Filter { fleet: Some(name), not_kinds: &["message"], statuses: &["pending", "running", "retry"], ..Default::default() })?))? {return Err(conflict("wait for the fleet's active lifecycle operation before retrying recovery"))}
        let mut retry_id = op.id.clone();
        self.connect(|db| {
            let snap: String = ::store::outbox::staged(db, name)?.map(|staged| staged.body)
                .ok_or_else(|| Error::type_error(format!("fleet {name} has no control snapshot")))?;
            let snap: Epoch = serde_json::from_str(&snap).map_err(kernel::Error::from)?;
            let context: FrozenContext = serde_json::from_str(op.context.as_deref().unwrap_or("null")).map_err(kernel::Error::from)?;
            let replaced = context.replaced(target.generation, snap.epoch);
            let mut state = self.recovery_state(&target.uid)?;
            if replaced {
                // The observation narrowed to the fleet's current VMs and agents.
                let mut payload: RecoverPayload = serde_json::from_str(&op.payload).map_err(kernel::Error::from)?;
                let shape = target.shape()?;
                let (vms, agents): (Vec<&str>, Vec<&str>) = (shape.vm_ids().collect(), shape.agent_ids().collect());
                let member = |v: &Value, ids: &[&str]| v.as_str().is_none_or(|s| s.is_empty() || ids.contains(&s));
                let observation = &mut payload.observation;
                let issues: Vec<Value> = observation.get("issues").and_then(Value::as_array).into_iter().flatten()
                    .filter(|i| member(&i["vm"], &vms) && member(&i["agent"], &agents)).cloned().collect();
                let failed: Vec<Value> = observation.get("failed_agents").and_then(Value::as_array).into_iter().flatten()
                    .filter(|a| a.as_str().is_some_and(|a| agents.contains(&a))).cloned().collect();
                observation.insert("issues".into(), issues.into());
                observation.insert("failed_agents".into(), failed.into());
                mark_retrying(&mut state, &op.id, None, self.now());
                self.save_recovery(db, &target, &state)?;
                retry_id = self.enqueue(name, "recover", &to_value(&payload)?, None, Some(db), None)?;
                ops::supersede(db, &op.id, &kernel::json::canonical_text(&serde_json::json!({"retried_as": &retry_id}))?, ops::Superseding::default())?;
            }
            mark_retrying(&mut state, &op.id, Some(&retry_id), self.now());
            self.save_recovery(db, &target, &state)?;
            ops::retry(db, &retry_id)?;
            ::store::fleets::clear_note(db, name, ::store::fleets::Note::Any)?;
            self.accept_request(db, &name, Some(&retry_id))
        })?;
        Ok(OperationQueued { operation: retry_id, status: "pending" })
    }
}
/// The `restart-harness` verb: a running fleet, and the node's request key.
#[derive(serde::Deserialize)]
pub struct RestartHarnessRequest {
    #[serde(default, deserialize_with = "fleet_name")]
    pub name: Option<String>,
    #[serde(default, rename = "requestKey")]
    pub request_key: Option<String>,
}
/// The `retry` verb: the id of a failed stop or recovery.
#[derive(serde::Deserialize)]
pub struct RetryRequest {
    pub operation: String,
}
/// An answer naming the operation a verb queued (retry: the one that runs again, a new
/// one for a recovery frozen for an older revision) and its status.
#[derive(serde::Serialize)]
pub struct OperationQueued {
    pub operation: String,
    pub status: &'static str,
}
/// An operation's frozen context as retry reads it: the revision and the permission epoch.
#[derive(serde::Deserialize)]
pub struct FrozenContext {
    pub(super) generation: i64,
    #[serde(default)]
    pub(super) permission: Option<Epoch>,
}
impl FrozenContext {
    pub fn replaced(&self, generation: i64, epoch: Option<i64>) -> bool {
        self.generation != generation || self.permission.as_ref().is_some_and(|p| p.epoch.is_some() && p.epoch != epoch)
    }
}

#[derive(serde::Deserialize)]
pub(super) struct Epoch {
    #[serde(default)]
    pub(super) epoch: Option<i64>,
}
/// A recover operation's payload: the observation it recovers from (kept whole), and
/// whatever else it carries.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct RecoverPayload {
    #[serde(default)]
    pub(super) observation: serde_json::Map<String, Value>,
    #[serde(flatten)]
    pub(super) rest: serde_json::Map<String, Value>,
}
/// The components failed by operation `id` are being retried (by operation `retry`).
pub(super) fn mark_retrying(state: &mut Recovery, id: &str, retry: Option<&str>, now: f64) {
    for c in state.values_mut().filter(|c| c.operation_id.as_deref() == Some(id)) {
        c.status = Some(RecoveryStatus::Retrying);
        c.retry_at = Some(now);
        if let Some(retry) = retry {
            c.operation_id = Some(retry.into());
        }
    }
}
