//! Per-call observations for the offline projection benchmark. Scope the
//! counters to the reader future so a concurrent projector cannot inflate them.

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadWork {
    /// Derived SELECTs, excluding transaction setup and teardown.
    pub selects: usize,
    /// Rows returned to the adapter, including watermark checks.
    pub rows: usize,
    /// Checkpoint bitmap lookups, including misses.
    pub bitmap_lookups: usize,
    /// Cardinality intersections between the visible set and a class posting.
    pub class_intersections: usize,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ReadProfile {
    pub aggregate: ReadWork,
    pub dictionary: ReadWork,
    pub dictionary_time: Duration,
}

#[derive(Default)]
struct State {
    profile: ReadProfile,
    dictionary_started: Option<Instant>,
}

tokio::task_local! {
    static PROBE: Arc<Mutex<State>>;
}

pub async fn measure<F: Future>(read: F) -> (F::Output, ReadProfile) {
    let probe = Arc::new(Mutex::new(State::default()));
    let output = PROBE.scope(probe.clone(), read).await;
    let profile = probe.lock().unwrap().profile;
    (output, profile)
}

/// The SQLite read pool runs the transaction on a blocking worker.
pub(crate) fn inherit<T>(read: impl FnOnce() -> T) -> impl FnOnce() -> T {
    let probe = PROBE.try_with(Arc::clone).ok();
    move || match probe {
        Some(probe) => PROBE.sync_scope(probe, read),
        None => read(),
    }
}

fn record(update: impl FnOnce(&mut ReadWork)) {
    let _ = PROBE.try_with(|probe| {
        let mut state = probe.lock().unwrap();
        if state.dictionary_started.is_some() {
            update(&mut state.profile.dictionary);
        } else {
            update(&mut state.profile.aggregate);
        }
    });
}

pub(crate) fn select(rows: usize) {
    record(|work| {
        work.selects += 1;
        work.rows += rows;
    });
}

pub(crate) fn bitmap_lookup() {
    record(|work| work.bitmap_lookups += 1);
}

pub(crate) fn class_intersection() {
    record(|work| work.class_intersections += 1);
}

pub(crate) fn start_dictionary() -> impl Drop {
    struct Dictionary;
    impl Drop for Dictionary {
        fn drop(&mut self) {
            let _ = PROBE.try_with(|probe| {
                let mut state = probe.lock().unwrap();
                if let Some(started) = state.dictionary_started.take() {
                    state.profile.dictionary_time += started.elapsed();
                }
            });
        }
    }

    let _ = PROBE.try_with(|probe| probe.lock().unwrap().dictionary_started = Some(Instant::now()));
    Dictionary
}
