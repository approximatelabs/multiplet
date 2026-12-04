//! The service loop: one reclaimer per node, a pass every ``reclaim.interval_s``.

use std::path::Path;

use crate::memreclaim::deps::Env;
use crate::memreclaim::ledger::flock;
use crate::memreclaim::errors::{Error, Result};
use crate::memreclaim::reclaimer::Reclaimer;
use crate::memreclaim::views::settings;

fn config_of(config_path: &Path) -> Result<crate::memreclaim::Config> {
    crate::memreclaim::system::read_json::<crate::memreclaim::Config>(config_path)?
        .ok_or_else(|| Error::value(format!("{}: no platform configuration", config_path.display())))
}

/// Run the reclaimer loop indefinitely: one reclaimer per node, one pass per interval.
pub fn run_forever(config_path: &Path, env: Env) -> Result<()> {
    run_while(config_path, env, &mut || true)
}

/// The same loop, for as long as ``go_on`` says.
pub fn run_while(config_path: &Path, env: Env, go_on: &mut dyn FnMut() -> bool) -> Result<()> {
    let lock_dir = crate::memreclaim::system::host_root(&config_of(config_path)?)?.join("memreclaim");
    crate::memreclaim::system::mkdir_all(&lock_dir)?;
    let (handle, _) = crate::memreclaim::system::append_file(&lock_dir.join("loop.lock"))?;
    flock(&handle, libc::LOCK_EX | libc::LOCK_NB)?; // one reclaimer per node
    // The node's config store: imported (the store wins) and bound, or no start at all.
    let import = multiplet_config::start_file(config_path, "memreclaim").map_err(hostbase::errors::Error::value)?;
    import.messages().for_each(|e| eprintln!("memreclaim: config store: {e}"));
    let mut reclaimer: Option<Reclaimer> = None;
    while go_on() {
        let config = config_of(config_path)?;
        let s = settings()?;
        if s.enabled {
            if reclaimer.is_none() {
                reclaimer = Some(Reclaimer::new(config.clone(), env.clone())?);
            }
            let reclaimer = reclaimer.as_mut().expect("just made");
            reclaimer.set_config(config);
            // never let one bad pass end the loop
            if let Err(error) = reclaimer.step() {
                eprintln!("memreclaim pass failed: {error}");
            }
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(s.interval_s.max(0.0)));
    }
    if let Some(reclaimer) = reclaimer.as_mut() {
        reclaimer.finish();
    }
    drop(handle);
    Ok(())
}
