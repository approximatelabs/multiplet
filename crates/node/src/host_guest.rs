//! Bound concurrent guest reads on the privileged listener (`driver.guest_reads`) so
//! heavy concurrent fleet read traffic does not queue behind a low fixed concurrency cap.

use nodecore::{guest_files, Error, Result};
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

const GUEST_WAIT: Duration = Duration::from_secs(20);

pub struct HostGuest {
    control_root: PathBuf,
    /// The bound a test gives; the configured one otherwise, read at each turn.
    at_once: Option<usize>,
    active: Mutex<usize>,
    available: Condvar,
}

impl HostGuest {
    pub fn new(control_root: PathBuf) -> Self {
        Self {
            control_root,
            at_once: None,
            active: Mutex::new(0),
            available: Condvar::new(),
        }
    }

    pub fn serve(&self, request: &guest_files::Request) -> Result<guest_files::Reply> {
        let _turn = self.turn(GUEST_WAIT)?;
        guest_files::serve(request, &self.control_root, true)
    }

    fn turn(&self, timeout: Duration) -> Result<Turn<'_>> {
        let at_once = self.at_once.unwrap_or_else(|| multiplet_config::get().driver.guest_reads as usize);
        let (mut active, _) = self
            .available
            .wait_timeout_while(self.active.lock().unwrap(), timeout, |active| *active >= at_once)
            .unwrap();
        if *active >= at_once {
            return Err(Error::new(
                "Timeout",
                "the host service is busy with other file reads",
            ));
        }
        *active += 1;
        Ok(Turn(self))
    }
}

struct Turn<'a>(&'a HostGuest);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0.active.lock().unwrap() -= 1;
        self.0.available.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two at once for the whole node made every read of twenty fleets' files wait its
    /// turn; the configured bound lets a burst through.
    #[test]
    fn more_than_two_guest_reads_run_at_once_as_configured() {
        let service = HostGuest::new(PathBuf::new());
        let turns: Vec<_> = (0..8).map(|_| service.turn(Duration::ZERO).unwrap()).collect();
        assert_eq!(turns.len(), 8);
    }

    #[test]
    fn guest_reads_take_turns_up_to_the_bound_and_return_them_on_error() {
        let service = HostGuest { at_once: Some(2), ..HostGuest::new(PathBuf::new()) };
        let first = service.turn(Duration::ZERO).unwrap();
        let second = service.turn(Duration::ZERO).unwrap();
        assert!(matches!(service.turn(Duration::ZERO), Err(err) if err.kind() == kernel::Kind::Timeout));
        drop(first);
        let request = guest_files::Request { workspace: "missing".into(), action: guest_files::Action::Stat { paths: vec![] } };
        assert!(service.serve(&request).is_err());
        assert!(service.turn(Duration::ZERO).is_ok());
        drop(second);
    }
}
