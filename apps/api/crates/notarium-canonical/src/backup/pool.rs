use std::{
    collections::VecDeque,
    num::NonZeroUsize,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex},
};

use crate::codec::internal_not_committed;
use notarium_core::error::PortError;
use tokio::sync::oneshot;

const CONTROL_IO_THREADS: NonZeroUsize = NonZeroUsize::new(4).unwrap();
const STREAM_IO_THREADS: NonZeroUsize = NonZeroUsize::new(6).unwrap();

type IoTask = Box<dyn FnOnce() + Send>;

struct IoQueue {
    tasks: VecDeque<IoTask>,
    closed: bool,
}

struct IoPoolInner {
    queue: Mutex<IoQueue>,
    ready: Condvar,
}

impl IoPoolInner {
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

    fn spawn<T: Send + 'static>(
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

/// Fallible, fixed-size worker pool isolated from Tokio's blocking pool.
/// If any worker thread fails to spawn during lazy initialization, already
/// spawned threads are torn down and an error is returned without installing
/// an empty pool or panicking.
#[doc(hidden)]
pub struct BoundedIoPool {
    slot: Mutex<Option<Arc<IoPoolInner>>>,
    prefix: &'static str,
    threads: NonZeroUsize,
    op: &'static str,
}

impl BoundedIoPool {
    pub const fn new(prefix: &'static str, threads: NonZeroUsize, op: &'static str) -> Self {
        Self {
            slot: Mutex::new(None),
            prefix,
            threads,
            op,
        }
    }

    fn get_or_init(&self) -> Result<Arc<IoPoolInner>, PortError> {
        let mut guard = self.slot.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(pool) = guard.as_ref() {
            return Ok(Arc::clone(pool));
        }
        let threads = self.threads.get();
        let pool = Arc::new(IoPoolInner {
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
                .name(format!("{}-{index}", self.prefix))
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
                    return Err(internal_not_committed(self.op, error.to_string()));
                }
            }
        }
        *guard = Some(Arc::clone(&pool));
        Ok(pool)
    }

    pub fn spawn<T: Send + 'static>(
        &self,
        op: &'static str,
        work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
    ) -> Result<oneshot::Receiver<Result<T, PortError>>, PortError> {
        Ok(self.get_or_init()?.spawn(op, work))
    }
}

static CONTROL_POOL: BoundedIoPool = BoundedIoPool::new(
    "notarium-canon-io",
    CONTROL_IO_THREADS,
    "spawn_backup_control_io_pool",
);

static STREAM_POOL: BoundedIoPool = BoundedIoPool::new(
    "notarium-canon-stream",
    STREAM_IO_THREADS,
    "spawn_backup_stream_io_pool",
);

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
    CONTROL_POOL.spawn(op, work)
}

/// Submit a long-running streaming task (spool writer or spool parser) onto
/// the dedicated streaming pool isolated from short-lived cleanup/control tasks.
pub(super) fn spawn_stream_io<T: Send + 'static>(
    op: &'static str,
    work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
) -> Result<oneshot::Receiver<Result<T, PortError>>, PortError> {
    STREAM_POOL.spawn(op, work)
}
