//! Fleet folders: each fleet's journal projected to its workspace, under a per-fleet lock.
use kernel::{Error, Result};
use std::path::{Path, PathBuf};

/// The exclusive lock of one fleet's folder (not the global
/// writer lock), ``<root>/project-locks/<sha256(name)>``, held until dropped.
pub struct FolderLock {
    _lock: kernel::fs::Locked,
}
impl nodecore::authority::GateGuard for FolderLock {}

pub fn fleet_lock(root: &Path, name: &str) -> Result<FolderLock> {
    use sha2::{Digest, Sha256};
    let directory = root.join("project-locks");
    let digest = format!("{:x}", Sha256::digest(name.as_bytes()));
    Ok(FolderLock { _lock: kernel::fs::locked(&directory.join(digest))? })
}

/// `fleet_lock` if no one holds it now; `None` while another holder has it.
pub fn try_fleet_lock(root: &Path, name: &str) -> Result<Option<FolderLock>> {
    use sha2::{Digest, Sha256};
    let digest = format!("{:x}", Sha256::digest(name.as_bytes()));
    Ok(kernel::fs::try_locked(&root.join("project-locks").join(digest))?.map(|lock| FolderLock { _lock: lock }))
}

use super::views::{FleetRow, FleetViews};
use multiplet_meter::usage::UsageView;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

#[derive(Clone)]
struct Published {
    stable: (Option<String>, FleetRow),
    accounting: (f64, Option<f64>, Option<UsageView>),
    journal_tip: i64,
    /// Adopted at this process's start from the fleet's durable record that its folder is
    /// current (`fleets.projected_seq`), not published by this process: its physical
    /// usage was not read (a settled fleet's is closed), so only the row's accounting is
    /// compared until it is published again.
    adopted: bool,
}

struct ProjectionState {
    published: HashMap<String, Published>,
    cursor: i64,
    /// When `pending` last compared every fleet with what was published, every fleet
    /// having been published, and the newest fleet and journal row it saw then.
    swept: Option<(std::time::Instant, i64, i64)>,
    /// The fleets the last `pending` found changed or unpublished (`seq`): looked at again
    /// until they are not, whatever of them the pass budget left.
    carried: Vec<i64>,
}

/// What this process last published per node root.
static PROCESS_PROJECTION: LazyLock<Mutex<HashMap<PathBuf, ProjectionState>>> = LazyLock::new(Default::default);

fn with_state<T>(root: &Path, f: impl FnOnce(&mut ProjectionState) -> T) -> T {
    let mut all = PROCESS_PROJECTION.lock().unwrap_or_else(|p| p.into_inner());
    f(all.entry(root.to_path_buf()).or_insert_with(|| ProjectionState { published: HashMap::new(), cursor: -1, swept: None, carried: vec![] }))
}

/// A forgotten fleet's folder is no longer remembered as published.
pub fn forget_published(root: &Path, fid: &str) {
    with_state(root, |state| {
        state.published.remove(fid);
    });
}

/// Nothing under `root` is remembered as published, as when a process starts on the node.
pub fn forget_all_published(root: &Path) {
    PROCESS_PROJECTION.lock().unwrap_or_else(|p| p.into_inner()).remove(root);
}

/// What a fleet's folder holds of its journal (project::sync's result).
pub type Projection = nodecore::project::Projection;

/// Each fleet's durable journal projected to its workspace.
pub struct WorkspaceProjection<'a> {
    pub views: &'a FleetViews<'a>,
}

impl WorkspaceProjection<'_> {
    fn root(&self) -> &Path {
        &self.views.store.root
    }

    /// Each fleet's newest journal row (indexed seeks).
    fn journal_tips(&self) -> Result<HashMap<String, i64>> {
        Ok(self.views.store.connect(|db| Ok(::store::journal::tips(db)?))?)
    }

    /// Each fleet's folder recorded current (`fleets.projected_seq`, by name) in this
    /// release's format (`nodecore::project::FOLDER_FORMAT`), and the `seq`s of the fleets
    /// that may change (`phases::maybe_active`): a read of the fleets table, no file; of
    /// the fleets named in `only` when given (a narrow pass's unpublished ones).
    fn durable(&self, only: Option<Vec<&str>>) -> Result<(HashMap<String, i64>, std::collections::HashSet<i64>)> {
        let now = kernel::clock::wall_time();
        Ok(self.views.store.connect(|db| {
            let record = ::store::journal::recorded_current(db, nodecore::project::FOLDER_FORMAT, only.as_deref())?;
            Ok((record, ::store::journal::maybe_active(db, now)?))
        })?)
    }

    /// Whether the fleet's folder still has its checkpoint (`history/projection.json`, the
    /// folder's own record of what of the journal it holds) and `current.json`: two `stat`s.
    fn folder_present(&self, row: &FleetRow) -> bool {
        let work = self.views.workspace(&row.workspace);
        work.join(nodecore::retention::CHECKPOINT).is_file() && work.join("current.json").is_file()
    }

    /// Records each named folder current as of journal row `seq`, in this release's format:
    /// a settled fleet's just published, or found unchanged by a full comparison since this
    /// process published it. One transaction; a fleet whose journal moved meanwhile is left.
    fn record_current(&self, current: &[(String, i64)]) -> Result<()> {
        if current.is_empty() {
            return Ok(());
        }
        Ok(self.views.store.connect(|db| Ok(::store::journal::record_current(db, current, nodecore::project::FOLDER_FORMAT)?))?)
    }

    /// After a publication of fleet `name` through journal row `seq`: its folder recorded
    /// current if the fleet is settled (not in `phases::maybe_active`: its row and usage no
    /// longer change without a journal row) and the record says otherwise. A read first, so
    /// a running fleet's publications (every pass) write nothing.
    fn record_if_settled(&self, name: &str, seq: i64) -> Result<()> {
        let now = kernel::clock::wall_time();
        let stale = self.views.store.connect(|db| Ok(::store::journal::settled_and_stale(db, name, seq, nodecore::project::FOLDER_FORMAT, now)?))?;
        if stale {
            self.record_current(&[(name.to_owned(), seq)])?;
        }
        Ok(())
    }

    /// Publish current state under the folder lock, not the writer lock.
    pub fn sync_one(&self, name: &str) -> Result<Projection> {
        let _lock = fleet_lock(self.root(), name)?;
        let mut row = self.views.get_row(name)?;
        let spec = row.spec.take();
        let (active, accounted, seq) = (row.active_seconds, row.accounted_at, row.seq);
        let fleet = self.views.decode(FleetRow { spec, ..row.clone() }, true)?;
        let stable = (self.views.backend_kind.clone(), FleetRow { active_seconds: 0.0, accounted_at: None, ..row });
        let projection = nodecore::project::sync(self.views.store, self.root(), &fleet)?;
        let usage = match fleet.usage { Some(nodecore::fleet_view::Usage::Measured(u)) => Some(u), _ => None };
        self.record_if_settled(name, projection.history_sequence)?;
        let published = Published { stable, accounting: (active, accounted, usage), journal_tip: projection.history_sequence, adopted: false };
        with_state(self.root(), |state| {
            state.published.insert(name.to_string(), published);
            state.cursor = seq;
        });
        Ok(projection)
    }

    /// Each named fleet projected; an I/O failure is that fleet's failure, a fleet
    /// deleted meanwhile is skipped.
    pub fn sync(&self, pending: &[String]) -> Result<Vec<(String, Error)>> {
        let mut failures = vec![];
        for name in pending {
            match self.sync_one(name) {
                Ok(_) => {}
                Err(e) if e.kind == kernel::Kind::Io => failures.push((name.clone(), e)),
                Err(e) if e.kind == kernel::Kind::Control => {
                    let exists = self.views.store.connect(|db| Ok(::store::fleets::identity(db, name)?.is_some()))?;
                    if exists {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(failures)
    }

    /// `fleets` with those after the cursor first.
    fn rotate(fleets: Vec<FleetRow>, cursor: i64) -> Vec<FleetRow> {
        let (mut after, before): (Vec<_>, Vec<_>) = fleets.into_iter().partition(|f| f.seq > cursor);
        after.extend(before);
        after
    }

    /// The fleets to project, in order: spec, phase and journal changes, then
    /// never-published folders, then accounting refreshes, each rotated past the cursor.
    ///
    /// Every fleet is compared until each has been published, then every
    /// `controller.projection_full_compare_s`; between, only the fleets that may change: newer than the last
    /// comparison, not settled (`phases::maybe_active`), or with journal rows since. A node
    /// keeps thousands of stopped fleets, and reading each one's usage every pass would be most
    /// of an idle node's work.
    pub fn pending(&self) -> Result<Vec<FleetRow>> {
        let (cursor, swept, carried) = with_state(self.root(), |s| (s.cursor, s.swept, s.carried.clone()));
        let (newest, journal): (i64, i64) = self.views.store.connect(|db| Ok(::store::journal::newest(db)?))?;
        let full = swept.is_none_or(|(at, _, _)| at.elapsed().as_secs_f64() >= multiplet_config::get().controller.projection_full_compare_s);
        let (rows, tips) = if full {
            (self.views.joined(super::views::Which::All, false)?, self.journal_tips()?)
        } else {
            let (_, seen_fleet, seen_journal) = swept.expect("a narrow pass follows a full one");
            let which = super::views::Which::MayHaveChanged { after_fleet: seen_fleet, after_journal: seen_journal, now: kernel::clock::wall_time(), carried: &carried };
            let rows = self.views.joined(which, false)?;
            let tips = self.views.store.connect(|db| {
                let mut tips = HashMap::new();
                for row in &rows {
                    if let Some(seq) = ::store::journal::tip(db, &row.name)? {
                        tips.insert(row.name.clone(), seq);
                    }
                }
                Ok(tips)
            })?;
            (rows, tips)
        };
        // Only clone the published snapshots for rows inspected in this pass (a narrow pass
        // inspects 0..few fleets instead of cloning thousands of stopped fleets' control documents).
        let published: HashMap<String, Published> = with_state(self.root(), |s| {
            rows.iter()
                .filter_map(|r| s.published.get(&r.name).map(|p| (r.name.clone(), p.clone())))
                .collect()
        });
        // The durable record of each folder (`fleets.projected_seq`) and the fleets that may
        // change (`phases::maybe_active`): read when a fleet is not published in this process
        // (its start) or on a full comparison, which records the settled folders it finds current.
        let unpublished: Vec<&str> = rows.iter().filter(|r| !published.contains_key(&r.name)).map(|r| r.name.as_str()).collect();
        let durable = if full { Some(self.durable(None)?) } else if unpublished.is_empty() { None } else { Some(self.durable(Some(unpublished))?) };
        let (mut urgent, mut backfill, mut refresh, mut adopted, mut current) = (vec![], vec![], vec![], vec![], vec![]);
        for row in rows {
            let tip = tips.get(&row.name).copied().unwrap_or(0);
            let (recorded, settled) = durable.as_ref().map_or((None, false), |(record, active)| (record.get(&row.name).copied(), !active.contains(&row.seq)));
            match published.get(&row.name) {
                // A folder an earlier process recorded current as of the fleet's journal, in
                // this format, while the fleet is settled (its row and usage no longer change
                // without a journal row), and still there: adopted, not published again.
                None if settled && recorded.is_some_and(|seq| seq >= tip) && self.folder_present(&row) => {
                    let name = row.name.clone();
                    let accounting = (row.active_seconds, row.accounted_at, None);
                    let stable = (self.views.backend_kind.clone(), FleetRow { active_seconds: 0.0, accounted_at: None, ..row });
                    adopted.push((name, Published { stable, accounting, journal_tip: tip, adopted: true }));
                }
                None => backfill.push(row),
                Some(previous) => {
                    let (active_seconds, accounted_at) = (row.active_seconds, row.accounted_at);
                    let stable = FleetRow { active_seconds: 0.0, accounted_at: None, ..row };
                    let changed = stable != previous.stable.1 || self.views.backend_kind != previous.stable.0;
                    let row = FleetRow { active_seconds, accounted_at, ..stable };
                    if changed || tip > previous.journal_tip {
                        urgent.push(row);
                    } else {
                        let usage = if previous.adopted { None } else { self.views.physical_usage(&row)? };
                        if (row.active_seconds, row.accounted_at, usage) != previous.accounting {
                            refresh.push(row);
                        } else if full && settled && recorded != Some(previous.journal_tip) {
                            current.push((row.name.clone(), previous.journal_tip));
                        }
                    }
                }
            }
        }
        self.record_current(&current)?;
        let all_published = backfill.is_empty();
        let changed: Vec<i64> = urgent.iter().chain(&backfill).map(|r: &FleetRow| r.seq).collect();
        with_state(self.root(), |s| {
            s.published.extend(adopted);
            s.carried = changed;
            match (full, s.swept.as_mut()) {
                (true, _) if all_published => s.swept = Some((std::time::Instant::now(), newest, journal)),
                (false, Some(swept)) => (swept.1, swept.2) = (newest, journal),
                _ => (),
            }
        });
        let mut out = Self::rotate(urgent, cursor);
        out.extend(Self::rotate(backfill, cursor));
        out.extend(Self::rotate(refresh, cursor));
        Ok(out)
    }

    /// Project each fleet's journal to its workspace, within the pass budget, each
    /// fleet at most once per pass.
    pub fn backfill(&self, monotonic: &dyn Fn() -> f64, mut fault: impl FnMut(&str, &Error) -> Result<()>) -> Result<()> {
        let deadline = monotonic() + multiplet_config::get().controller.projection_budget_s;
        let mut did = false;
        for fleet in self.pending()? {
            if did && monotonic() >= deadline {
                return Ok(());
            }
            for (failed, exc) in self.sync(std::slice::from_ref(&fleet.name))? {
                with_state(self.root(), |s| s.cursor = fleet.seq);
                fault(&failed, &exc)?;
            }
            did = true;
        }
        Ok(())
    }
}

