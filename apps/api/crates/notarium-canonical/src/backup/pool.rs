use std::{
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex},
};

use crate::codec::internal_not_committed;
use notarium_core::error::PortError;
use tokio::sync::oneshot;

const CONTROL_IO_THREADS: usize = 4;
const STREAM_IO_THREADS: usize = 6;

type IoTask = Box<dyn FnOnce() + Send>;

struct IoQueue {
    tasks: VecDeque<IoTask>,
    closed: bool,
}

/// Fallible, fixed-size worker pool isolated from Tokio's blocking pool.
/// If any worker thread fails to spawn during lazy initialization, already
/// spawned threads are torn down and an error is returned without installing
/// an empty pool or panicking.
pub struct BoundedIoPool {
    queue: Mutex<IoQueue>,
    ready: Condvar,
}

impl BoundedIoPool {
    pub fn get_or_init(
        slot: &'static Mutex<Option<Arc<Self>>>,
        prefix: &'static str,
        threads: usize,
        op: &'static str,
    ) -> Result<Arc<Self>, PortError> {
        let mut guard = slot.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(pool) = guard.as_ref() {
            return Ok(Arc::clone(pool));
        }
        let pool = Arc::new(Self {
            queue: Mutex::new(IoQueue {
                tasks: VecDeque::new(),
                closed: false,
            }),
            ready: Condvar::new(),
        });
        let mut spawned = Vec::with_capacity(threads);
        for index in 0..threads {
            let worker_pool = Arc::clone(&pool);
            match std::thread::Builder::new()
                .name(format!("{prefix}-{index}"))
                .spawn(move || worker_pool.worker_loop())
            {
                Ok(handle) => spawned.push(handle),
                Err(error) => {
                    {
                        let mut queue = pool.queue.lock().unwrap_or_else(|err| err.into_inner());
                        queue.closed = true;
                        pool.ready.notify_all();
                    }
                    for handle in spawned {
                        let _ = handle.join();
                    }
                    return Err(internal_not_committed(op, error.to_string()));
                }
            }
        }
        *guard = Some(Arc::clone(&pool));
        Ok(pool)
    }

    fn worker_loop(&self) {
        loop {
            let task = {
                let mut queue = self.queue.lock().unwrap_or_else(|err| err.into_inner());
                loop {
                    if let Some(task) = queue.tasks.pop_front() {
                        break task;
                    }
                    if queue.closed {
                        return;
                    }
                    queue = self
                        .ready
                        .wait(queue)
                        .unwrap_or_else(|err| err.into_inner());
                }
            };
            let _ = catch_unwind(AssertUnwindSafe(task));
        }
    }

    pub fn spawn<T: Send + 'static>(
        &self,
        op: &'static str,
        work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
    ) -> oneshot::Receiver<Result<T, PortError>> {
        let (reply, done) = oneshot::channel();
        let mut queue = self.queue.lock().unwrap_or_else(|err| err.into_inner());
        queue.tasks.push_back(Box::new(move || {
            let outcome = match catch_unwind(AssertUnwindSafe(work)) {
                Ok(result) => result,
                Err(_) => Err(internal_not_committed(op, "bounded I/O worker panicked")),
            };
            let _ = reply.send(outcome);
        }));
        self.ready.notify_one();
        done
    }
}

fn control_pool() -> Result<Arc<BoundedIoPool>, PortError> {
    static CONTROL_POOL: Mutex<Option<Arc<BoundedIoPool>>> = Mutex::new(None);
    BoundedIoPool::get_or_init(
        &CONTROL_POOL,
        "notarium-canon-io",
        CONTROL_IO_THREADS,
        "spawn_backup_control_io_pool",
    )
}

fn stream_pool() -> Result<Arc<BoundedIoPool>, PortError> {
    static STREAM_POOL: Mutex<Option<Arc<BoundedIoPool>>> = Mutex::new(None);
    BoundedIoPool::get_or_init(
        &STREAM_POOL,
        "notarium-canon-stream",
        STREAM_IO_THREADS,
        "spawn_backup_stream_io_pool",
    )
}

/// Run short-lived backup control, prepare, publish, or cleanup filesystem I/O
/// on the dedicated control pool so cleanup never starves behind long-running
/// spool streams or a saturated caller Tokio blocking pool.
pub(super) async fn run_io<T: Send + 'static>(
    op: &'static str,
    work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
) -> Result<T, PortError> {
    spawn_io(op, work)?
        .await
        .map_err(|error| internal_not_committed(op, error.to_string()))?
}

/// Submit a short-lived synchronous control/prepare task onto the control pool.
pub(super) fn spawn_io<T: Send + 'static>(
    op: &'static str,
    work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
) -> Result<oneshot::Receiver<Result<T, PortError>>, PortError> {
    Ok(control_pool()?.spawn(op, work))
}

/// Submit a long-running streaming task (spool writer or spool parser) onto
/// the dedicated streaming pool isolated from short-lived cleanup/control tasks.
pub(super) fn spawn_stream_io<T: Send + 'static>(
    op: &'static str,
    work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
) -> Result<oneshot::Receiver<Result<T, PortError>>, PortError> {
    Ok(stream_pool()?.spawn(op, work))
}
