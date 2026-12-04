//! A one-shot flag threads wait on: set once, then every waiter returns.

use std::sync::{Condvar, Mutex};

#[derive(Default)]
pub struct Event {
    flag: Mutex<bool>,
    changed: Condvar,
}

impl Event {
    pub fn new() -> Event { Event::default() }
    pub fn set(&self) {
        *self.flag.lock().unwrap() = true;
        self.changed.notify_all();
    }
    pub fn is_set(&self) -> bool { *self.flag.lock().unwrap() }
    /// Wait until set, or at most `timeout` seconds; whether it was set.
    pub fn wait(&self, timeout: Option<f64>) -> bool {
        let guard = self.flag.lock().unwrap();
        match timeout {
            None => *self.changed.wait_while(guard, |set| !*set).unwrap(),
            Some(t) => *self.changed.wait_timeout_while(guard, std::time::Duration::from_secs_f64(t.max(0.0)), |set| !*set).unwrap().0,
        }
    }
}
