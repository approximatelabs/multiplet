//! The privileged driver, background maintenance and Unix socket listener.

use crate::{
    host_coldstore::HostStorage,
    host_egress::HostEgress,
    host_forget::Eraser,
    host_guest::HostGuest,
    host_harness::{HarnessPrograms, HostHarness},
    host_mounts::{disk_error, HostMounts},
    host_network::HostNetwork,
    host_observe::HostLedger,
    host_sleep::HostSleep,
    host_vms::HostVms,
};
use driver::driver::RealOs;
use driver::errors::{Error, Result};
use driver::host::Host;
use serde::Deserialize as _;
use serde_json::Value;
use driver::{
    dispatch,
    seam::{Deps, Egress, LiveDeps},
    system,
};
use nodecore::{host_socket, image_validation};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct Programs {
    pub harness: HarnessPrograms,
    pub connection_log: String,
    pub sealed_nfs: String,
    pub archive_job: String,
}

impl Programs {
    fn for_release(exe: &Path) -> Result<Self> {
        let bin = exe
            .parent()
            .ok_or_else(|| Error::value("host binary has no directory"))?;
        let release = bin
            .parent()
            .ok_or_else(|| Error::value("host release has no directory"))?;
        let program = |name| system::path_str(&bin.join(name));
        Ok(Self {
            harness: HarnessPrograms {
                launcher: bin.join("launcher"),
                vm_exec: bin.join("vm_exec"),
                outbox: bin.join("outbox_post"),
                image_worker: bin.join("image_validation_worker"),
                package: release.to_owned(),
                release: Some(release.to_owned()),
            },
            connection_log: program("connection_log"),
            sealed_nfs: program("multiplet-nfs-sealed"),
            archive_job: program("archive_job"),
        })
    }
}

pub struct HostService {
    pub driver: Arc<Deps>,
    pub mounts: Arc<HostMounts>,
    eraser: Arc<Eraser>,
    /// Runs the fleets' due storage jobs (run_storage).
    storage: Arc<HostStorage>,
    /// Coordinates VM sleep/wake snapshot requests and the idle-sleep watcher.
    sleep: Arc<HostSleep>,
}

/// The same binary listens and runs the durable one-shot jobs the listener starts.
pub fn main(argv: &[OsString]) -> Result<()> {
    let [_, platform, action, ..] = argv else {
        return Err(Error::value(
            "usage: multiplet-host PLATFORM SOCKET | PLATFORM --work JOB",
        ));
    };
    let platform = Path::new(platform);
    let config = system::read_platform(platform)?
        .ok_or_else(|| Error::value(format!("missing platform file {}", platform.display())))?;
    // The node's config store: imported (the store wins) and bound, or no start at all.
    let import = multiplet_config::start_file(platform, "host").map_err(Error::value)?;
    import.messages().for_each(|e| eprintln!("multiplet-host: config store: {e}"));
    let exe = std::env::current_exe().map_err(|err| Error::io(err, None))?;
    let programs = Programs::for_release(&exe)?;
    let image_worker = programs.harness.image_worker.clone();
    let egress = Arc::new(HostEgress {
        launcher: programs.harness.launcher.clone(),
        program: exe.with_file_name("multiplet-egress"),
    });
    let service = HostService::assemble(&config, programs, egress)?;
    if action == "--work" && argv.len() == 4 {
        let job = Path::new(&argv[3]);
        let request = system::read(&job.join("request.json"))?
            .ok_or_else(|| Error::value("host job has no request.json"))?;
        return dispatch::work(
            &Host::new(config, service.driver.as_ref().clone())?,
            job,
            &request,
        );
    }
    if argv.len() != 3 {
        return Err(Error::value(
            "usage: multiplet-host PLATFORM SOCKET | PLATFORM --work JOB",
        ));
    }
    image_validation::native_preflight(&image_worker)?;
    serve(service, config, platform, Path::new(action), &exe)
}

/// What the service reads of its platform config before it binds its socket.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Start {
    control_root: PathBuf,
    /// The account the socket belongs to; the control directory's owner when unset.
    #[serde(default)]
    service: Option<Account>,
    #[serde(default)]
    capacity: Option<resources::vms::model::Capacity>,
}

#[derive(serde::Deserialize)]
struct Account { user: Option<String> }

impl Start {
    fn of(config: &Value) -> Result<Self> {
        let start = Start::deserialize(config).map_err(|err| Error::value(format!("platform config: {err}")))?;
        Ok(Start { control_root: system::lexical(&start.control_root), ..start })
    }
}

fn socket_owner(start: &Start) -> Result<(u32, u32)> {
    if let Some(name) = start.service.as_ref().and_then(|service| service.user.as_deref()).filter(|name| !name.is_empty()) {
        return network::effects::getpwnam(name).ok_or_else(|| Error::value(format!("unknown service account {name}")));
    }
    let metadata = fs::metadata(&start.control_root).map_err(|err| Error::io(err, Some(&start.control_root)))?;
    network::effects::getpwuid(metadata.uid())
        .ok_or_else(|| Error::value(format!("unknown control directory owner {}", metadata.uid())))
}

fn prepare_host(host: &Host, start: &Start) -> Result<()> {
    if !start.capacity.as_ref().and_then(|capacity| capacity.memory_mib).is_some_and(|mib| mib != 0) {
        return Err(Error::control("platform config has no capacity.memoryMiB; refusing to leave the fleet uncapped"));
    }
    match host.cap_fleet_root() {
        Ok(removed) => eprintln!("removed empty cgroups: {removed}"),
        Err(err)
            if err.kind() == kernel::Kind::Capacity
                && fs::read_to_string(host.tunables.cg.join("memory.max"))
                    .is_ok_and(|limit| limit.trim().parse::<u64>().is_ok()) =>
        {
            eprintln!("keeping the caps in force: {err}");
        }
        Err(err) => return Err(err),
    }
    if let Err(err) = host.convert_earlier_records() {
        eprintln!("host: could not reconcile fleet placements with the allocation ledger: {err}");
    }
    Ok(())
}

fn serve(
    service: HostService,
    config: Value,
    platform: &Path,
    socket: &Path,
    exe: &Path,
) -> Result<()> {
    let start = Start::of(&config)?;
    let control_root = Arc::new(start.control_root.clone());
    let (uid, gid) = socket_owner(&start)?;
    let platform = Arc::new(platform.to_owned());
    let exe = Arc::new(exe.to_owned());
    let host = Host::new(config.clone(), service.driver.as_ref().clone())?;
    prepare_host(&host, &start)?;
    // Remove leftover WireGuard links and tables after a crash.
    let swept = network::record::sweep(&control_root);
    match swept {
        Ok(gone) if !gone.is_empty() => eprintln!("wireguard egress: removed leftover tunnels {}", gone.join(", ")),
        Ok(_) => {}
        Err(err) => eprintln!("wireguard egress: leftover tunnels not checked: {err}"),
    }
    // bind_socket uses a process-wide umask. Start worker threads only after it returns.
    let listener = host_socket::bind_socket(socket, uid, gid)?;
    let _ = kernel::fs::atomic_write(
        &control_root.join("host-socket"),
        format!("{}\n", socket.display()).as_bytes(),
    );
    let guest = Arc::new(HostGuest::new(control_root.as_ref().clone()));
    let idle_sleep = service.sleep.clone();
    let retention = hostmisc::job_retention::start(&config).map_err(Error::from)?;
    let _maintenance = hostmisc::daemon::start_maintenance(
        retention,
        control_root.as_ref(),
        platform.as_ref(),
        "host",
        move |root, plat| idle_sleep.tick_idle_watcher(root, plat),
    )?;
    service.storage.run(platform.as_ref().clone(), control_root.as_ref().clone())?;
    eprintln!("host: serving {}", socket.display());
    // Release unused images after the service can answer.
    let (workspaces, mounts) = (control_root.clone(), service.mounts.clone());
    std::thread::Builder::new()
        .name("start-housekeeping".into())
        .spawn(move || {
            if let Err(err) = mounts.release_unheld(&workspaces) {
                eprintln!("export images: could not release unheld mounts: {err}");
            }
        })
        .map_err(|err| Error::io(err, None))?;

    let (driver_deps, eraser, sleep) = (service.driver.clone(), service.eraser.clone(), service.sleep.clone());
    let sock_cfg = hostmisc::daemon::SocketConfig {
        socket: socket.to_path_buf(),
        control_root: control_root.as_ref().clone(),
        uid,
        gid,
        label: "host",
        thread_name: "host-request",
    };
    hostmisc::daemon::serve_socket(
        listener,
        sock_cfg,
        move |request| guest.serve(request),
        move |raw| {
            if let Some(res) = sleep.serve_bytes(raw, &platform, &control_root) {
                return res;
            }
            let request: Value =
                serde_json::from_slice(raw).map_err(|e| Error::value(e.to_string()))?;
            let host = || -> Result<Host> {
                let config = system::read_platform(&platform)?
                    .ok_or_else(|| Error::value("missing platform file"))?;
                Host::new(config, driver_deps.as_ref().clone())
            };
            let reply = eraser
                .serve(&request, host)
                .unwrap_or_else(|| dispatch::dispatch(&request, &platform, &exe, &driver_deps))?;
            serde_json::to_vec(&reply).map_err(|e| Error::value(e.to_string()))
        },
    )
}

impl HostService {
    pub fn assemble(config: &Value, programs: Programs, egress: Arc<dyn Egress>) -> Result<Self> {
        let launcher = driver::system::path_str(&programs.harness.launcher);
        let mounts = Arc::new(HostMounts::new(launcher.clone(), programs.sealed_nfs));
        let network = Arc::new(HostNetwork);
        let archive = hostmisc::node::Node::new(&programs.archive_job, &launcher);
        let storage = Arc::new(HostStorage::new(mounts.images.clone(), Arc::new(archive)));

        let quotas = Arc::new(multiplet_disk::disk_quota::Quotas::new(config.clone(), Default::default()).map_err(disk_error)?);
        let eraser = Arc::new(Eraser {
            mounts: mounts.clone(),
            network: network.clone(),
            quotas: quotas.clone(),
        });
        let driver = Arc::new(Deps::live(LiveDeps {
            os: Arc::new(RealOs {
                launcher: vec![launcher],
                connection_log: vec![programs.connection_log],
            }),
            network: network.clone(),
            images: Arc::new(multiplet_disk::images::Images::default()),
            vms: Arc::new(HostVms::default()),
            harness: Arc::new(HostHarness::new(programs.harness)),
            egress,
            storage: storage.clone(),
            quotas,
            exportfs: mounts.clone(),
            nfs: mounts.clone(),
            unmounts: mounts.unmounts.clone(),
            ledger: Arc::new(HostLedger),
        }));
        Ok(Self {
            driver,
            mounts,
            eraser,
            storage,
            sleep: Arc::new(HostSleep::new()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use driver::{dispatch, seam::Recorder, system};
    use serde_json::json;
    use nodecore::{guest_files, host_socket};
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::path::Path;

    #[test]
    fn host_start_restores_missing_placement_and_clears_unreserved_placement() {
        use kernel::fleet_record;
        use resources::placement::{Placement, Plan};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = json!({"hostRoot": root.join("host"), "controlRoot": root, "capacity":{"memoryMiB":4096}});
        let start = Start::of(&config).unwrap();
        let rec = Recorder::new();
        rec.on("vms.prepare_root", |_| Err(Error::capacity("retain the existing cap")));
        let mut host = Host::new(config, Deps::recorded(&rec)).unwrap();
        host.tunables.cg = root.join("cgroup");
        fs::create_dir(&host.tunables.cg).unwrap();
        fs::write(host.tunables.cg.join("memory.max"), "4294967296").unwrap();

        let held = root.join("projects/held");
        let gone = root.join("projects/gone");
        let allocation = json!({"cpuByNode":{"0":1},"memoryByNode":{"0":1024},"vms":[],"harnessMemoryMiB":0,"work":held});
        let plan: Plan = serde_json::from_value(allocation.clone()).unwrap();
        fleet_record::update::<Placement, _>(&gone, |p| Ok(p.plan = Some(plan.clone()))).unwrap();
        let home = fleet_record::made_home(&held).unwrap();
        fs::write(home.join(fleet_record::NAME), "{}").unwrap();
        resources::ledger::Ledger::new(&host.root).unwrap().replace(&[("held".into(), allocation)].into_iter().collect()).unwrap();

        prepare_host(&host, &start).unwrap();

        assert_eq!(fleet_record::read::<Placement>(&gone).unwrap().plan, None);
        assert_eq!(fleet_record::read::<Placement>(&held).unwrap().plan, Some(plan));
    }

    #[test]
    fn native_socket_dispatch_advertises_the_assembled_host() {
        let state = tempfile::tempdir().unwrap();
        let root = state.path();
        let host_root = root.join("host");
        std::fs::create_dir(&host_root).unwrap();
        let config = json!({"hostRoot": host_root, "controlRoot": root, "appView": "session.tsx"});
        let platform = root.join("platform.json");
        system::atomic_json(&platform, &config).unwrap();
        // Advertisement exercises native storage health. Egress is separate,
        // and any call into it would make this socket test fail.
        let unfinished = Recorder::new();
        let service = HostService::assemble(
            &config,
            Programs {
                harness: HarnessPrograms {
                    launcher: "unused-launcher".into(),
                    vm_exec: "unused-vm-exec".into(),
                    outbox: "unused-outbox".into(),
                    image_worker: "unused-image-worker".into(),
                    package: "unused-package".into(),
                    release: None,
                },
                connection_log: "unused-log".into(),
                sealed_nfs: "unused-nfs".into(),
                archive_job: "unused-archive-job".into(),
            },
            unfinished,
        )
        .unwrap();
        let body = json!({"protocol": driver::driver::PROTOCOL, "operation": "capabilities"}).to_string();
        let (mut client, server) = UnixStream::pair().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                host_socket::serve_connection(
                    server,
                    root,
                    |_| panic!("unexpected guest request"),
                    |request| {
                        dispatch::dispatch(
                            request,
                            &platform,
                            Path::new("unused-driver"),
                            &service.driver,
                        )
                    },
                )
                .unwrap()
            });
            client
                .write_all(&(body.len() as u32).to_be_bytes())
                .unwrap();
            client.write_all(body.as_bytes()).unwrap();
            let (answer, files) = guest_files::_read_answer(&client).unwrap();
            assert!(files.is_empty());
            assert!(answer["storage"]["ready"].is_boolean());
            assert_eq!(answer["resource_contract"]["mode"], "unconfigured");
            assert_eq!(answer["apps"][0]["name"], "session");
        });
    }

    /// What the service reads of its platform config before it binds its socket: whose
    /// the socket is, and whether the fleets' memory is capped. Pinned in
    /// tests/data/host_service_start.txt.
    #[test]
    fn the_start_reads_of_the_platform_config_are_pinned() {
        let state = tempfile::tempdir().unwrap();
        let root = state.path();
        let me = unsafe { libc::getuid() };
        let mut lines = vec![];
        for service in [
            "null", "false", "true", "\"x\"", "{}", "{\"user\": null}", "{\"user\": \"\"}", "{\"user\": \"root\"}",
            "{\"user\": \"no-such-account-here\"}", "{\"user\": 5}", "{\"user\": false}",
        ] {
            let mut config = serde_json::json!({"hostRoot": root, "controlRoot": root});
            if service != "null" {
                config["service"] = serde_json::from_str(service).unwrap();
            }
            let owner = match Start::of(&config).and_then(|start| socket_owner(&start)) {
                Ok((0, 0)) => "root".to_owned(),
                Ok((uid, _)) if uid == me => "the control directory's owner".to_owned(),
                Ok(other) => format!("{other:?}"),
                Err(err) => format!("error {err}"),
            };
            lines.push(format!("service {service}: {owner}"));
        }
        let rec = Recorder::new();
        rec.on("vms.prepare_root", |_| Err(driver::errors::Error::control("past the check")));
        for capacity in [
            "absent", "null", "{}", "{\"memoryMiB\": null}", "{\"memoryMiB\": 0}", "{\"memoryMiB\": \"\"}",
            "{\"memoryMiB\": 4096}", "{\"memoryMiB\": \"4096\"}", "{\"memoryMiB\": 0.5}", "[]", "5",
        ] {
            let mut config = serde_json::json!({"hostRoot": root.join("host"), "controlRoot": root});
            if capacity != "absent" {
                config["capacity"] = serde_json::from_str(capacity).unwrap();
            }
            let answer = Start::of(&config).and_then(|start| prepare_host(&Host::new(config, driver::seam::Deps::recorded(&rec))?, &start));
            lines.push(format!("capacity {capacity}: {}", answer.map_or_else(|err| format!("error {err}"), |()| "ok".into())));
        }
        let got = lines.join("\n") + "\n";
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/host_service_start.txt");
        if std::env::var_os("PIN_RECORD").is_some() {
            std::fs::write(&path, &got).unwrap();
        }
        assert_eq!(got, std::fs::read_to_string(&path).unwrap());
    }
}
