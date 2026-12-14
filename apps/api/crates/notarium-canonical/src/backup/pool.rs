use std::{
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex},
};

use crate::codec::internal_not_committed;
use notarium_core::error::PortError;
use tokio::sync::oneshot;

const BACKUP_IO_THREADS: usize = 4;

type IoTask = Box<dyn FnOnce() + Send>;

struct IoQueue {
    tasks: VecDeque<IoTask>,
    closed: bool,
}

pub(super) struct BackupIoPool {
    queue: Mutex<IoQueue>,
    ready: Condvar,
}

impl BackupIoPool {
    fn global() -> Result<Arc<Self>, PortError> {
        static POOL: Mutex<Option<Arc<BackupIoPool>>> = Mutex::new(None);
        let mut slot = POOL.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(pool) = slot.as_ref() {
            return Ok(Arc::clone(pool));
        }
        let pool = Arc::new(Self {
            queue: Mutex::new(IoQueue {
                tasks: VecDeque::new(),
                closed: false,
            }),
            ready: Condvar::new(),
        });
        let mut spawned = Vec::with_capacity(BACKUP_IO_THREADS);
        for index in 0..BACKUP_IO_THREADS {
            let worker_pool = Arc::clone(&pool);
            match std::thread::Builder::new()
                .name(format!("notarium-backup-io-{index}"))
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
                    return Err(internal_not_committed(
                        "spawn_backup_io_pool",
                        error.to_string(),
                    ));
                }
            }
        }
        *slot = Some(Arc::clone(&pool));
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

    pub(super) fn execute(&self, task: IoTask) {
        let mut queue = self.queue.lock().unwrap_or_else(|err| err.into_inner());
        queue.tasks.push_back(task);
        self.ready.notify_one();
    }
}

/// Run synchronous backup filesystem or archive-parsing work on the dedicated
/// bounded pool so backup progress and spool cleanup never stall behind a
/// saturated caller Tokio blocking pool.
pub(super) async fn run_io<T: Send + 'static>(
    op: &'static str,
    work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
) -> Result<T, PortError> {
    let pool = BackupIoPool::global()?;
    let (reply, done) = oneshot::channel();
    pool.execute(Box::new(move || {
        let outcome = match catch_unwind(AssertUnwindSafe(work)) {
            Ok(result) => result,
            Err(_) => Err(internal_not_committed(op, "backup I/O worker panicked")),
        };
        let _ = reply.send(outcome);
    }));
    done.await
        .map_err(|error| internal_not_committed(op, error.to_string()))?
}

/// Submit a long-running synchronous task (such as a channel-fed spool writer)
/// onto the bounded backup I/O pool without awaiting it immediately.
pub(super) fn spawn_io<T: Send + 'static>(
    op: &'static str,
    work: impl FnOnce() -> Result<T, PortError> + Send + 'static,
) -> Result<oneshot::Receiver<Result<T, PortError>>, PortError> {
    let pool = BackupIoPool::global()?;
    let (reply, done) = oneshot::channel();
    pool.execute(Box::new(move || {
        let outcome = match catch_unwind(AssertUnwindSafe(work)) {
            Ok(result) => result,
            Err(_) => Err(internal_not_committed(op, "backup I/O worker panicked")),
        };
        let _ = reply.send(outcome);
    }));
    Ok(done)
}
