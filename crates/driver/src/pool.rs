//! Scoped worker pool with on-demand threads up to `max_workers`, FIFO task
//! submission, cancellation of pending futures, `Executor::map` (submitting all
//! items and cancelling the rest on first error), `as_completed`, and clean
//! shutdown at the end of the enclosing `std::thread::scope`.

use crate::errors::{Error, Result};
use std::collections::VecDeque;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::Scope;

#[cfg(test)]
thread_local! {
    pub(crate) static LAUNCH_POOL: std::cell::RefCell<Option<(usize, mpsc::Sender<usize>)>> =
        const { std::cell::RefCell::new(None) };
}

enum State<T> {
    Pending,
    Running,
    Cancelled,
    CancelledAndNotified,
    Finished(Result<T>),
}

struct Inner<T> {
    state: Mutex<State<T>>,
    changed: Condvar,
    waiters: Mutex<Vec<(mpsc::Sender<usize>, usize)>>,
    #[cfg(test)]
    cancel_observers: Mutex<Vec<(mpsc::Sender<usize>, usize)>>,
}

/// Handle to an asynchronous task running on a scoped worker [`Executor`].
pub struct Future<T>(Arc<Inner<T>>);

impl<T> Clone for Future<T> {
    fn clone(&self) -> Self { Future(self.0.clone()) }
}

impl<T: Clone> Future<T> {
    fn new() -> Future<T> { Future(Arc::new(Inner { state: Mutex::new(State::Pending), changed: Condvar::new(), waiters: Mutex::new(Vec::new()), #[cfg(test)] cancel_observers: Mutex::default() })) }

    /// Return whether the task has finished or been cancelled.
    pub fn done(&self) -> bool { matches!(*self.0.state.lock().unwrap(), State::Cancelled | State::CancelledAndNotified | State::Finished(_)) }

    /// Attempt to cancel the task; returns `false` once it is running or finished.
    pub fn cancel(&self) -> bool {
        let mut state = self.0.state.lock().unwrap();
        match *state {
            State::Running | State::Finished(_) => false,
            State::Cancelled | State::CancelledAndNotified => true,
            State::Pending => {
                *state = State::Cancelled;
                self.0.changed.notify_all();
                #[cfg(test)]
                for (sender, tag) in self.0.cancel_observers.lock().unwrap().iter() { let _ = sender.send(*tag); }
                true
            }
        }
    }

    /// Waits for the task result; returns `Cancelled` if the future was cancelled.
    pub fn result(&self) -> Result<T> {
        let mut state = self.0.state.lock().unwrap();
        loop {
            match &*state {
                State::Finished(result) => return result.clone(),
                State::Cancelled | State::CancelledAndNotified => return Err(Error::with_args("Cancelled", vec![])),
                _ => state = self.0.changed.wait(state).unwrap(),
            }
        }
    }

    /// Called with the state lock held, so `as_completed` sees a finish or is sent it.
    fn notify(&self) {
        self.0.changed.notify_all();
        for (sender, tag) in self.0.waiters.lock().unwrap().iter() {
            let _ = sender.send(*tag);
        }
    }

    /// Whether the worker may run it (`set_running_or_notify_cancel`).
    fn start(&self) -> bool {
        let mut state = self.0.state.lock().unwrap();
        if matches!(*state, State::Pending) {
            *state = State::Running;
            true
        } else {
            if matches!(*state, State::Cancelled) {
                *state = State::CancelledAndNotified;
                self.notify();
            }
            false
        }
    }

    fn finish(&self, result: Result<T>) {
        let mut state = self.0.state.lock().unwrap();
        *state = State::Finished(result);
        self.notify();
    }
}

/// Yield each future as it finishes (those already finished first).
pub fn as_completed<T: Clone>(futures: &[Future<T>]) -> impl Iterator<Item = Future<T>> {
    let (sender, receiver) = mpsc::channel();
    let mut seen = std::collections::HashSet::new();
    let futures: Vec<_> = futures.iter().filter(|f| seen.insert(Arc::as_ptr(&f.0))).cloned().collect();
    // Lock by object identity before classifying tasks or installing waiters.
    let address = |i: usize| Arc::as_ptr(&futures[i].0) as usize;
    let mut lock_order: Vec<_> = (0..futures.len()).collect();
    lock_order.sort_unstable_by_key(|&i| address(i));
    let locked: Vec<_> = lock_order.iter().map(|&i| futures[i].0.state.lock().unwrap()).collect();
    let mut finished = vec![false; futures.len()];
    for (&i, state) in lock_order.iter().zip(&locked) {
        if matches!(**state, State::CancelledAndNotified | State::Finished(_)) {
            finished[i] = true;
        } else {
            futures[i].0.waiters.lock().unwrap().push((sender.clone(), i));
        }
    }
    for (i, done) in finished.iter().enumerate() {
        if *done {
            let _ = sender.send(i);
        }
    }
    drop(locked);
    drop(sender);
    let mut left = futures.len();
    std::iter::from_fn(move || {
        if left == 0 {
            return None;
        }
        left -= 1;
        receiver.recv().ok().map(|tag| futures[tag].clone())
    })
}

type Job<'env, T> = (Future<T>, Box<dyn FnOnce() -> Result<T> + Send + 'env>);

struct Queue<'env, T> {
    jobs: VecDeque<Job<'env, T>>,
    /// Workers waiting for work.
    idle: usize,
    threads: usize,
    shutdown: bool,
}

struct Shared<'env, T> {
    queue: Mutex<Queue<'env, T>>,
    wake: Condvar,
}

/// Scoped worker pool inside a `std::thread::scope`. Dropping it signals shutdown;
/// the scope's end waits for all active workers to finish.
pub struct Executor<'scope, 'env: 'scope, T: Clone + Send + 'env> {
    scope: &'scope Scope<'scope, 'env>,
    shared: Arc<Shared<'env, T>>,
    max_workers: usize,
    pub finish_on_submit: bool,
}

impl<'scope, 'env: 'scope, T: Clone + Send + 'env> Executor<'scope, 'env, T> {
    pub fn new(scope: &'scope Scope<'scope, 'env>, max_workers: usize) -> Result<Self> {
        #[cfg(test)]
        let max_workers = LAUNCH_POOL.with(|p| p.borrow().as_ref().filter(|_| max_workers == 128).map_or(max_workers, |(size,_)| *size));
        if max_workers == 0 {
            return Err(Error::value("max_workers must be greater than 0"));
        }
        Ok(Executor { scope, shared: Arc::new(Shared { queue: Mutex::new(Queue { jobs: VecDeque::new(), idle: 0, threads: 0, shutdown: false }), wake: Condvar::new() }), max_workers, finish_on_submit: false })
    }

    /// Submit a job, spawning a new worker thread unless an idle one can take it.
    pub fn submit(&self, job: impl FnOnce() -> Result<T> + Send + 'env) -> Result<Future<T>> {
        let future = Future::new();
        #[cfg(test)]
        LAUNCH_POOL.with(|p| {
            if let Some((_, sender)) = &*p.borrow() {
                future.0.cancel_observers.lock().unwrap().push((sender.clone(), 0));
            }
        });
        let mut queue = self.shared.queue.lock().unwrap();
        queue.jobs.push_back((future.clone(), Box::new(job)));
        if queue.idle > 0 {
            queue.idle -= 1;
        } else if queue.threads < self.max_workers {

            let shared = self.shared.clone();
            std::thread::Builder::new().spawn_scoped(self.scope, move || worker(shared))
                .map_err(|_| Error::new("Runtime", "can't start new thread"))?;
            queue.threads += 1;
        }
        self.shared.wake.notify_one();
        drop(queue);
        if self.finish_on_submit { let _ = future.result(); }
        Ok(future)
    }

    /// Maps `f` over `items` in order; on the first error, unstarted futures are
    /// cancelled and the error is returned.
    pub fn map_list<I: Send + 'env>(&self, items: Vec<I>, f: impl Fn(I) -> Result<T> + Send + Sync + 'env) -> Result<Vec<T>> {
        let f = Arc::new(f);
        let futures: Vec<Future<T>> = items
            .into_iter()
            .map(|item| {
                let f = f.clone();
                self.submit(move || f(item))
            })
            .collect::<Result<_>>()?;
        ordered_results(&futures)
    }
}

fn ordered_results<T: Clone>(futures: &[Future<T>]) -> Result<Vec<T>> {
        let mut out = Vec::with_capacity(futures.len());
        for (n, future) in futures.iter().enumerate() {
            match future.result() {
                Ok(value) => out.push(value),
                Err(error) => {
                    for later in futures[n + 1..].iter().rev() {
                        later.cancel();
                    }
                    return Err(error);
                }
            }
        }
        Ok(out)
}

impl<'scope, 'env: 'scope, T: Clone + Send + 'env> Drop for Executor<'scope, 'env, T> {
    fn drop(&mut self) {
        self.shared.queue.lock().unwrap().shutdown = true;
        self.shared.wake.notify_all();
    }
}

fn worker<T: Clone + Send>(shared: Arc<Shared<'_, T>>) {
    loop {
        let job = {
            let mut queue = shared.queue.lock().unwrap();
            loop {
                if let Some(job) = queue.jobs.pop_front() {
                    break Some(job);
                }
                if queue.shutdown {
                    break None;
                }
                queue.idle += 1;
                queue = shared.wake.wait_while(queue, |q| q.jobs.is_empty() && !q.shutdown).unwrap();
            }
        };
        let Some((future, job)) = job else { return };
        if !future.start() {
            continue;
        }
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)) {
            Ok(result) => result,
            Err(panic) => {
                let text = panic.downcast_ref::<String>().cloned().or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_else(|| "panic".into());
                Err(Error::new("Panic", text))
            }
        };
        future.finish(result);
    }
}
