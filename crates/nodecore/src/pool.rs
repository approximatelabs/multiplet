//! A bounded thread pool: FIFO submission, idle workers reused, results received in
//! submission order. Threads drain submitted work before the call returns.
use kernel::Error;
use std::{
    collections::VecDeque,
    sync::{mpsc, Condvar, Mutex},
};
struct Queue<E> {
    jobs: VecDeque<(usize, mpsc::Sender<Result<(), E>>)>,
    idle: usize,
    shutdown: bool,
}
pub(crate) fn ordered<T: Sync, E: From<Error> + Send>(
    items: &[T],
    max: usize,
    run: impl Fn(&T) -> Result<(), E> + Sync,
    mut receive: impl FnMut(Result<(), E>),
) -> Result<(), E> {
    ordered_groups(items, &[0..items.len()], max, run, |r| {
        receive(r);
        Ok(())
    })
}
/// Wait for every result in a group before submitting the following group, keeping
/// the same threads and idle tokens across both groups as the archive-fetch pool does.
pub(crate) fn ordered_groups<T: Sync, E: From<Error> + Send>(
    items: &[T],
    groups: &[std::ops::Range<usize>],
    max: usize,
    run: impl Fn(&T) -> Result<(), E> + Sync,
    mut receive: impl FnMut(Result<(), E>) -> Result<(), E>,
) -> Result<(), E> {
    if max == 0 {
        return Err(Error::invalid("a pool needs at least one worker").into());
    }
    let state = Mutex::new(Queue::<E> {
        jobs: VecDeque::new(),
        idle: 0,
        shutdown: false,
    });
    let wake = Condvar::new();
    std::thread::scope(|scope| {
        let mut threads = 0;
        let result = (|| {
            for group in groups {
                let mut futures = vec![];
                for i in group.clone() {
                    let (tx, rx) = mpsc::channel();
                    state.lock().unwrap().jobs.push_back((i, tx));
                    wake.notify_one();
                    futures.push(rx);
                    {
                        let mut q = state.lock().unwrap();
                        if q.idle > 0 {
                            q.idle -= 1;
                            continue;
                        }
                    }
                    if threads == max {
                        continue;
                    }
                    let worker = || loop {
                        let job = {
                            let mut q = state.lock().unwrap();
                            if q.jobs.is_empty() && !q.shutdown {
                                q.idle += 1;
                                q = wake
                                    .wait_while(q, |q| q.jobs.is_empty() && !q.shutdown)
                                    .unwrap();
                            }
                            q.jobs.pop_front()
                        };
                        let Some((i, tx)) = job else { return };
                        let _ = tx.send(run(&items[i]));
                    };
                    std::thread::Builder::new()
                        .spawn_scoped(scope, worker)
                        .map_err(|e| E::from(Error::other(format!("cannot start a worker thread: {e}"))))?;
                    threads += 1;
                }
                for rx in futures {
                    receive(
                        rx.recv()
                            .map_err(|_| E::from(Error::other("a worker stopped")))?,
                    )?;
                }
            }
            Ok(())
        })();
        state.lock().unwrap().shutdown = true;
        wake.notify_all();
        result
    })
}
