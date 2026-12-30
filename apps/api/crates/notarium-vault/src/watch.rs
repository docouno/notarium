//! Bounded collection between the OS observer and the single vault worker.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use notify::{
    Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{ModifyKind, RemoveKind, RenameMode},
};
use tokio::{sync::Notify, time::Instant};

#[cfg(target_os = "linux")]
use crate::filesystem::{EntryKind, VaultDir};
use crate::{
    filesystem::{is_internal_name, path_error},
    paths::{GIT_LOCK, PathUse, path_use, watcher_key, watcher_use},
};

const MAX_PATHS: usize = 4096;
const QUIET: Duration = Duration::from_millis(100);
const MAX_WINDOW: Duration = Duration::from_secs(1);
const POLL_FALLBACK: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
pub(crate) struct Dirty {
    pub paths: HashSet<PathBuf>,
    pub renames: Vec<(PathBuf, PathBuf)>,
    pub rescan: bool,
    pub removed_files: HashSet<PathBuf>,
}

impl Dirty {
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && !self.rescan
    }

    pub fn merge(&mut self, next: Self) {
        self.removed_files.retain(|path| !next.paths.contains(path));
        self.removed_files.extend(next.removed_files);
        self.paths.extend(next.paths);
        self.renames.extend(next.renames);
        self.rescan |= next.rescan || self.paths.len() > MAX_PATHS;
        // Inventory supersedes dirty names, but a completed rename pair
        // still identifies a moved file when its header was edited away.
        if self.renames.len() > MAX_PATHS {
            self.renames.clear();
            self.rescan = true;
        }
        if self.rescan {
            self.paths.clear();
            self.removed_files.clear();
        }
    }
}

#[derive(Default)]
struct DirtyTrie {
    terminal: bool,
    children: HashMap<std::ffi::OsString, DirtyTrie>,
}

impl DirtyTrie {
    fn insert(&mut self, path: &Path) {
        let mut node = self;
        let mut inserted = false;
        for component in path.components() {
            if node.terminal {
                return;
            }
            node = node
                .children
                .entry(component.as_os_str().to_os_string())
                .or_default();
            inserted = true;
        }
        if inserted {
            node.terminal = true;
            node.children.clear();
        }
    }

    fn contains_ancestor(&self, path: &Path) -> bool {
        let mut node = self;
        for component in path.components() {
            let Some(next) = node.children.get(component.as_os_str()) else {
                return false;
            };
            if next.terminal {
                return true;
            }
            node = next;
        }
        false
    }

    fn clear(&mut self) {
        self.terminal = false;
        self.children.clear();
    }
}

#[derive(Default)]
struct Window {
    dirty: Dirty,
    dirty_keys: DirtyTrie,
    split: HashMap<usize, SplitRename>,
    untracked: HashSet<PathBuf>,
    completed: HashSet<usize>,
    completed_from: HashSet<PathBuf>,
    completed_to: HashSet<PathBuf>,
    first: Option<Instant>,
    last: Option<Instant>,
}

#[derive(Default)]
struct SplitRename {
    from: Option<PathBuf>,
    to: Option<PathBuf>,
}

struct Inbox {
    root: PathBuf,
    state: Mutex<State>,
    ready: Notify,
}

#[derive(Default)]
struct State {
    window: Window,
    loss: u64,
    // Unlike local queue overflow, a backend loss can also leave entire
    // subtrees unwatched. Keep that fact across drained event windows.
    backend_lost: bool,
    polling: bool,
}

impl Inbox {
    fn push(&self, event: notify::Result<Event>) {
        let now = Instant::now();
        let mut state = self.state.lock().expect("vault watcher inbox");
        let event = match event {
            Ok(event) if !event.need_rescan() => event,
            _ => {
                state.backend_lost = true;
                Self::lose(&mut state, now);
                self.ready.notify_one();
                return;
            }
        };
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        let relative = event
            .paths
            .iter()
            .filter_map(|path| path.strip_prefix(&self.root).ok())
            .map(Path::to_owned)
            .collect::<Vec<_>>();
        let paths = relative
            .iter()
            .filter(|path| !ignored(path, event.kind))
            .collect::<Vec<_>>();
        if paths.is_empty() {
            return;
        }
        // The watched name itself has changed. The actor revalidates the root
        // capability before acting on any subsequent event.
        if paths.iter().any(|p| p.as_os_str().is_empty()) {
            Self::lose(&mut state, now);
            self.ready.notify_one();
            return;
        }
        let window = &mut state.window;
        if !window.dirty.rescan {
            for path in paths {
                if matches!(event.kind, EventKind::Remove(RemoveKind::File)) {
                    window.dirty.removed_files.insert(path.clone());
                } else {
                    window.dirty.removed_files.remove(path);
                }
                if window.dirty.paths.insert(path.clone()) {
                    window.dirty_keys.insert(&watcher_key(path));
                }
            }
            if window.dirty.paths.len() > MAX_PATHS {
                Self::lose(&mut state, now);
                self.ready.notify_one();
                return;
            }
            if window.collect_rename(&event, &relative) {
                Self::lose(&mut state, now);
                self.ready.notify_one();
                return;
            }
        }
        window.first.get_or_insert(now);
        window.last = Some(now);
        self.ready.notify_one();
    }

    fn lose(state: &mut State, now: Instant) {
        state.loss = state.loss.wrapping_add(1);
        let window = &mut state.window;
        window.dirty.rescan = true;
        window.dirty.paths.clear();
        window.dirty_keys.clear();
        window.dirty.removed_files.clear();
        window.dirty.renames.clear();
        window.split.clear();
        window.untracked.clear();
        window.completed.clear();
        window.completed_from.clear();
        window.completed_to.clear();
        window.first.get_or_insert(now);
        window.last = Some(now);
    }

    fn quiet_since(&self, loss: u64) -> bool {
        let state = self.state.lock().expect("vault watcher inbox");
        !state.polling && !state.backend_lost && state.loss == loss && state.window.dirty.is_empty()
    }

    fn paths_quiet_since(&self, loss: u64, paths: &[PathBuf]) -> bool {
        let state = self.state.lock().expect("vault watcher inbox");
        if state.loss != loss || state.window.dirty.rescan {
            return false;
        }
        if state.window.dirty.paths.is_empty() {
            return true;
        }
        if state.window.dirty.paths.contains(Path::new(GIT_LOCK)) {
            return false;
        }
        !paths.iter().any(|path| {
            let key = watcher_key(path);
            state.window.dirty_keys.contains_ancestor(&key)
        })
    }

    fn finish_window(state: &mut State) -> Dirty {
        let Window {
            mut dirty,
            split,
            untracked,
            ..
        } = std::mem::take(&mut state.window);
        // A split rename needs both halves. Only the worker with a vault
        // capability can classify nonportable names in a complete pair.
        if !split.is_empty() || !untracked.is_empty() {
            state.loss = state.loss.wrapping_add(1);
            dirty.rescan = true;
        }
        dirty
    }
}

impl Window {
    fn collect_rename(&mut self, event: &Event, paths: &[PathBuf]) -> bool {
        // Raw pairs involving Git bookkeeping or a staging name still
        // prove a rename completed. They never prove a note identity.
        if paths.len() != event.paths.len() {
            return false;
        }
        match (event.kind, paths) {
            (EventKind::Modify(ModifyKind::Name(RenameMode::Both)), [from, to]) => {
                self.record_pair(event.tracker(), from.clone(), to.clone())
            }
            (
                EventKind::Modify(ModifyKind::Name(mode @ (RenameMode::From | RenameMode::To))),
                [path],
            ) => {
                if path_use(path) != PathUse::Notes {
                    return false;
                }
                let Some(tracker) = event.tracker() else {
                    let observed = if mode == RenameMode::From {
                        self.completed_from.contains(path)
                    } else {
                        self.completed_to.contains(path)
                    };
                    if !observed {
                        if self.untracked.len() == MAX_PATHS && !self.untracked.contains(path) {
                            return true;
                        }
                        self.untracked.insert(path.clone());
                    }
                    return false;
                };
                if self.completed.contains(&tracker) {
                    return false;
                }
                if self.split.len() == MAX_PATHS && !self.split.contains_key(&tracker) {
                    return true;
                }
                let (from, to) = {
                    let pair = self.split.entry(tracker).or_default();
                    if mode == RenameMode::From {
                        pair.from = Some(path.clone());
                    } else {
                        pair.to = Some(path.clone());
                    }
                    (pair.from.clone(), pair.to.clone())
                };
                if let (Some(from), Some(to)) = (from, to) {
                    return self.record_pair(Some(tracker), from, to);
                }
                false
            }
            _ => false,
        }
    }

    fn record_pair(&mut self, tracker: Option<usize>, from: PathBuf, to: PathBuf) -> bool {
        if let Some(tracker) = tracker {
            self.split.remove(&tracker);
            if self.completed.contains(&tracker) {
                return false;
            }
            if self.completed.len() == MAX_PATHS {
                return true;
            }
        }
        let from_note = path_use(&from) == PathUse::Notes;
        let to_note = path_use(&to) == PathUse::Notes;
        if (from_note
            && !self.completed_from.contains(&from)
            && self.completed_from.len() == MAX_PATHS)
            || (to_note && !self.completed_to.contains(&to) && self.completed_to.len() == MAX_PATHS)
            || (from_note && to_note && self.dirty.renames.len() == MAX_PATHS)
        {
            return true;
        }
        if let Some(tracker) = tracker {
            self.completed.insert(tracker);
        }
        self.untracked.remove(&from);
        self.untracked.remove(&to);
        if from_note {
            self.completed_from.insert(from.clone());
        }
        if to_note {
            self.completed_to.insert(to.clone());
        }
        if from_note && to_note {
            self.dirty.renames.push((from, to));
        }
        false
    }

    fn deadline(&self) -> Option<Instant> {
        Some((self.first? + MAX_WINDOW).min(self.last? + QUIET))
    }
}

fn ignored(path: &Path, event: EventKind) -> bool {
    if path.as_os_str().is_empty() {
        return false;
    }
    if path.starts_with(".git") {
        return path != Path::new(GIT_LOCK);
    }
    match watcher_use(path) {
        // A missing capture can return under its internal name.
        PathUse::Ignore => !path.file_name().is_some_and(is_internal_name),
        PathUse::Reserved => {
            if path.file_name().is_some_and(is_internal_name) {
                return false;
            }
            let key = watcher_key(path);
            let schema = Path::new(crate::materials::FIELDS_SCHEMA_PATH);
            if schema.starts_with(&key) {
                return false;
            }
            let Some((crate::paths::ReservedKind::AbilityDir, dir_len)) =
                crate::paths::reserved_kind(&key)
            else {
                return true;
            };
            let mut rest = key.components().skip(dir_len);
            let Some(name) = rest.next() else {
                return false;
            };
            rest.next().is_some()
                || !Path::new(name.as_os_str())
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        }
        PathUse::Notes
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md")) =>
        {
            false
        }
        // An ordinary file can replace a directory, so keep namespace
        // changes unless the name cannot have had any bound descendants.
        PathUse::Notes => matches!(event, EventKind::Modify(ModifyKind::Data(_))),
    }
}

#[cfg(feature = "test-support")]
#[derive(Clone)]
pub(crate) struct WatchProbe(Arc<Inbox>);

#[cfg(feature = "test-support")]
impl WatchProbe {
    pub fn saw(&self, path: &Path, removal: bool) -> bool {
        let state = self.0.state.lock().expect("vault watcher inbox");
        let dirty = &state.window.dirty;
        if removal {
            dirty.removed_files.contains(path)
        } else {
            dirty.paths.contains(path)
        }
    }
}

pub(crate) struct VaultWatch {
    inbox: Arc<Inbox>,
    backend: WatchBackend,
}

pub(crate) enum Coverage {
    Unchanged,
    Restored,
    Poll,
}

enum WatchBackend {
    Native { _watcher: RecommendedWatcher },
    Polling { next_retry: Instant },
}

fn native_watch(inbox: &Arc<Inbox>) -> notify::Result<RecommendedWatcher> {
    let sender = Arc::clone(inbox);
    let mut watcher = RecommendedWatcher::new(
        move |event| sender.push(event),
        Config::default().with_follow_symlinks(false),
    )?;
    watcher.watch(&inbox.root, RecursiveMode::Recursive)?;
    Ok(watcher)
}

fn can_poll(error: &notify::Error, root: &Path) -> bool {
    matches!(error.kind, notify::ErrorKind::MaxFilesWatch)
        // inotify can lose a child between watch registration and its metadata
        // lookup, returning an error without attaching a path.
        || (error.paths.is_empty()
            && matches!(&error.kind, notify::ErrorKind::Io(cause)
                if matches!(cause.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied))
            && root.read_dir().is_ok())
        || (matches!(error.kind, notify::ErrorKind::PathNotFound)
            || matches!(&error.kind, notify::ErrorKind::Io(error) if path_error(error)))
            && !error.paths.is_empty()
            && error
                .paths
                .iter()
                .all(|path| path != root && path.starts_with(root))
}

fn polling() -> WatchBackend {
    WatchBackend::Polling {
        next_retry: Instant::now() + POLL_FALLBACK,
    }
}

impl VaultWatch {
    #[cfg(feature = "test-support")]
    pub fn probe(&self) -> WatchProbe {
        WatchProbe(self.inbox.clone())
    }

    pub fn open(root: &Path) -> notify::Result<Self> {
        let inbox = Arc::new(Inbox {
            root: root.to_owned(),
            state: Mutex::default(),
            ready: Notify::new(),
        });
        let backend = match native_watch(&inbox) {
            Ok(watcher) => WatchBackend::Native { _watcher: watcher },
            Err(error) if can_poll(&error, root) => {
                inbox.state.lock().expect("vault watcher inbox").polling = true;
                polling()
            }
            Err(error) => return Err(error),
        };
        Ok(Self { inbox, backend })
    }

    pub fn is_polling(&self) -> bool {
        matches!(self.backend, WatchBackend::Polling { .. })
    }

    pub fn restore_native(&mut self, restore_coverage: bool) -> notify::Result<Coverage> {
        if let WatchBackend::Polling { next_retry } = &self.backend
            && Instant::now() < *next_retry
        {
            return Ok(Coverage::Unchanged);
        }
        // Clear before registration so another loss during installation
        // invalidates this cut and schedules a fresh subscription.
        let lost = {
            let mut state = self.inbox.state.lock().expect("vault watcher inbox");
            std::mem::take(&mut state.backend_lost)
        };
        if !self.is_polling() && !restore_coverage && !lost {
            return Ok(Coverage::Unchanged);
        }
        match native_watch(&self.inbox) {
            Ok(watcher) => {
                self.inbox
                    .state
                    .lock()
                    .expect("vault watcher inbox")
                    .polling = false;
                self.backend = WatchBackend::Native { _watcher: watcher };
                Ok(Coverage::Restored)
            }
            Err(error) if can_poll(&error, &self.inbox.root) => {
                self.inbox
                    .state
                    .lock()
                    .expect("vault watcher inbox")
                    .polling = true;
                self.backend = polling();
                Ok(Coverage::Poll)
            }
            Err(error) => Err(error),
        }
    }

    // inotify can silently skip a newly created or moved subtree if it
    // cannot enter a directory at event time. Walk only validated vault
    // directories through the held capability and register non-recursive
    // watches so a raced symlink cannot pull inotify outside the vault.
    #[cfg(target_os = "linux")]
    pub fn cover_subtree(&mut self, vault: &VaultDir, path: &Path) {
        use cap_std::fs::{Dir, MetadataExt as _};
        use std::{ffi::OsString, io, os::unix::fs::MetadataExt as _};

        let WatchBackend::Native { _watcher: watcher } = &mut self.backend else {
            return;
        };
        let skippable = |error: &io::Error| {
            matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::InvalidInput
                    | io::ErrorKind::InvalidFilename
            )
        };
        let root_dir = match vault.open_dir(path) {
            Ok(dir) => dir,
            Err(error) if skippable(&error) => return,
            Err(error) => {
                self.inbox.push(Err(notify::Error::io(error)));
                return;
            }
        };
        let mut frames: Vec<(PathBuf, Dir, std::vec::IntoIter<OsString>)> = Vec::new();
        let mut next_dir = Some((path.to_owned(), root_dir));
        let max_depth = notarium_core::model::MAX_FOLDER_DEPTH + 2;
        loop {
            if let Some((current, dir)) = next_dir.take() {
                let expected = match dir.dir_metadata() {
                    Ok(info) => (info.dev(), info.ino()),
                    Err(error) => {
                        self.inbox.push(Err(notify::Error::io(error)));
                        return;
                    }
                };
                let ambient = self.inbox.root.join(&current);
                let same_dir = || {
                    std::fs::symlink_metadata(&ambient).is_ok_and(|info| {
                        info.file_type().is_dir() && (info.dev(), info.ino()) == expected
                    })
                };
                if !same_dir() {
                    self.inbox.push(Err(notify::Error::generic(
                        "vault directory changed before watch registration",
                    )));
                    return;
                }
                if let Err(error) = watcher.watch(&ambient, RecursiveMode::NonRecursive) {
                    self.inbox.push(Err(error));
                    return;
                }
                if !same_dir() {
                    let _ = watcher.unwatch(&ambient);
                    self.inbox.push(Err(notify::Error::generic(
                        "vault directory changed during watch registration",
                    )));
                    return;
                }
                if current.components().count() >= max_depth {
                    continue;
                }
                let entries = match vault.list_dir(&dir) {
                    Ok(entries) => entries,
                    Err(error) if skippable(&error) => continue,
                    Err(error) => {
                        self.inbox.push(Err(notify::Error::io(error)));
                        return;
                    }
                };
                let mut children = Vec::new();
                for entry in entries {
                    if entry.kind != EntryKind::Directory {
                        continue;
                    }
                    let child_path = current.join(&entry.name);
                    if watcher_use(&child_path) == PathUse::Ignore {
                        continue;
                    }
                    children.push(entry.name);
                }
                if !children.is_empty() {
                    frames.push((current, dir, children.into_iter()));
                }
                continue;
            }
            let Some((current, dir, children)) = frames.last_mut() else {
                break;
            };
            let Some(child_name) = children.next() else {
                frames.pop();
                continue;
            };
            let child_path = current.join(&child_name);
            match vault.open_subdirectory(dir, &child_path, &child_name) {
                Ok(child_dir) => next_dir = Some((child_path, child_dir)),
                Err(error) if skippable(&error) => continue,
                Err(error) => {
                    self.inbox.push(Err(notify::Error::io(error)));
                    return;
                }
            }
        }
    }

    pub fn finish_poll(&mut self) {
        // A slow scan must not start another scan immediately.
        if self.is_polling() {
            self.backend = polling();
        }
    }

    pub fn backend_lost(&self) -> bool {
        self.inbox
            .state
            .lock()
            .expect("vault watcher inbox")
            .backend_lost
    }

    pub fn loss(&self) -> u64 {
        self.inbox.state.lock().expect("vault watcher inbox").loss
    }

    /// A later window can already own the file seen by an earlier scan.
    pub fn has_pending_change(&self, path: &Path) -> bool {
        let state = self.inbox.state.lock().expect("vault watcher inbox");
        let dirty = &state.window.dirty;
        dirty.rescan || path.ancestors().any(|name| dirty.paths.contains(name))
    }

    pub fn has_pending_events(&self) -> bool {
        let state = self.inbox.state.lock().expect("vault watcher inbox");
        state.window.first.is_some()
            || !state.window.dirty.is_empty()
            || !state.window.split.is_empty()
            || !state.window.untracked.is_empty()
    }

    #[cfg(all(test, unix))]
    pub fn push_for_test(&self, event: Event) {
        self.inbox.push(Ok(event));
    }

    pub fn quiet_since(&self, loss: u64) -> bool {
        self.inbox.quiet_since(loss)
    }

    pub fn paths_quiet_since(&self, loss: u64, paths: &[PathBuf]) -> bool {
        self.inbox.paths_quiet_since(loss, paths)
    }

    pub fn path_fence(
        &self,
        loss: u64,
        paths: Vec<PathBuf>,
    ) -> impl Fn() -> bool + Send + Sync + 'static {
        let inbox = self.inbox.clone();
        move || inbox.paths_quiet_since(loss, &paths)
    }

    pub fn deletion_fence(&self, loss: u64) -> impl Fn() -> bool + Send + Sync + 'static {
        let inbox = self.inbox.clone();
        move || inbox.quiet_since(loss)
    }

    pub fn take(&self) -> Dirty {
        let mut state = self.inbox.state.lock().expect("vault watcher inbox");
        Inbox::finish_window(&mut state)
    }

    /// Wait for a quiet window, bounded even when notifications keep arriving.
    /// A consumer can also take the current cut after an inventory pass.
    pub async fn next(&self) -> Dirty {
        loop {
            let changed = self.inbox.ready.notified();
            let deadline = {
                let mut state = self.inbox.state.lock().expect("vault watcher inbox");
                let deadline = state.window.deadline();
                if state.window.dirty.rescan || deadline.is_some_and(|end| end <= Instant::now()) {
                    return Inbox::finish_window(&mut state);
                }
                deadline
            };
            if let Some(deadline) = deadline {
                tokio::select! {
                    () = changed => {}
                    () = tokio::time::sleep_until(deadline) => {}
                }
            } else {
                changed.await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inbox() -> Inbox {
        Inbox {
            root: PathBuf::from("/vault"),
            state: Mutex::default(),
            ready: Notify::new(),
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn backend_loss_reinstalls_watch_for_a_missed_directory() {
        let root = tempfile::tempdir().unwrap();
        let mut watch = VaultWatch::open(root.path()).unwrap();
        let WatchBackend::Native { _watcher: watcher } = &mut watch.backend else {
            panic!("expected native watcher");
        };
        // Model a missed directory creation without overflowing the host queue.
        watcher.unwatch(root.path()).unwrap();
        std::fs::create_dir(root.path().join("missed")).unwrap();
        watch.inbox.push(Ok(
            Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
        ));
        assert!(watch.take().rescan);
        assert!(matches!(
            watch.restore_native(false).unwrap(),
            Coverage::Restored
        ));
        let path = Path::new("missed/later.md");
        std::fs::write(root.path().join(path), "new").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !watch.next().await.paths.contains(path) {}
        })
        .await
        .unwrap();
    }

    #[test]
    fn polling_handles_watch_limits_and_blocked_descendants_but_not_root_errors() {
        use std::io;

        let inbox = inbox();
        assert!(can_poll(
            &notify::Error::new(notify::ErrorKind::MaxFilesWatch),
            &inbox.root
        ));
        let gone = || notify::Error::new(notify::ErrorKind::PathNotFound);
        assert!(can_poll(
            &gone().add_path("/vault/gone".into()),
            &inbox.root
        ));
        assert!(!can_poll(&gone().add_path("/vault".into()), &inbox.root));
        let denied = || notify::Error::io(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(can_poll(
            &denied().add_path("/vault/blocked".into()),
            &inbox.root
        ));
        assert!(!can_poll(&denied().add_path("/vault".into()), &inbox.root));
        assert!(!can_poll(&denied(), &inbox.root));
    }

    #[test]
    fn pathless_child_errors_fall_back_only_with_a_readable_root() {
        let root = tempfile::tempdir().unwrap();
        for kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::PermissionDenied,
        ] {
            let gone = || notify::Error::io(kind.into());
            assert!(can_poll(&gone(), root.path()));
            assert!(!can_poll(&gone(), &root.path().join("missing")));
            assert!(!can_poll(
                &gone().add_path(root.path().to_owned()),
                root.path()
            ));
        }
    }

    #[test]
    fn ignored_keeps_root_project_and_nested_ability_events() {
        for watched in [
            ".abilities",
            ".abilities/audit.md",
            ".project-abilities",
            ".project-abilities/audit.md",
            ".Project-Abilities/Audit.MD",
            "team/docs/.abilities",
            "team/docs/.abilities/audit.md",
            "Team/Docs/.ABILITIES/Audit.md",
            ".notarium/fields/schema.yaml",
        ] {
            assert!(
                !ignored(Path::new(watched), EventKind::Any),
                "expected watcher to keep {watched}"
            );
        }
        for skipped in [
            ".project-abilities/sub/audit.md",
            ".project-abilities/readme.txt",
            "team/.project-abilities/audit.md",
            "team/docs/.abilities/sub/audit.md",
            "team/docs/.abilities/readme.txt",
            "team/.hidden/.abilities/audit.md",
            ".notarium/other.txt",
        ] {
            assert!(
                ignored(Path::new(skipped), EventKind::Any),
                "expected watcher to ignore {skipped}"
            );
        }
    }

    #[test]
    fn preserves_rename_pair_without_reading_git_metadata() {
        let inbox = inbox();
        let event = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)));
        inbox.push(Ok(event
            .clone()
            .add_path("/vault/old".into())
            .add_path("/vault/new".into())));
        inbox.push(Ok(event
            .add_path("/vault/.git/index.lock".into())
            .add_path("/vault/.git/index".into())));
        let state = inbox.state.lock().unwrap();
        let dirty = &state.window.dirty;
        assert_eq!(dirty.renames, vec![("old".into(), "new".into())]);
        assert_eq!(dirty.paths.len(), 3);
        assert!(dirty.paths.contains(Path::new(".git/index.lock")));
    }

    #[test]
    fn deduplicates_bursts_and_exposes_lost_observations() {
        let inbox = inbox();
        for _ in 0..=50 {
            inbox.push(Ok(
                Event::new(EventKind::Any).add_path("/vault/doc.md".into())
            ));
        }
        {
            let state = inbox.state.lock().unwrap();
            assert_eq!(state.window.dirty.paths.len(), 1);
        }
        for index in 0..MAX_PATHS {
            let path = format!("/vault/{index}.md");
            inbox.push(Ok(Event::new(EventKind::Any).add_path(path.into())));
        }
        let state = inbox.state.lock().unwrap();
        assert!(state.window.dirty.rescan);
        assert_eq!(state.loss, 1);
        assert!(state.window.dirty.paths.is_empty());
    }

    #[test]
    fn unseen_events_and_lost_events_invalidate_a_delete_cut() {
        let inbox = inbox();
        assert!(inbox.quiet_since(0));
        inbox.push(Ok(
            Event::new(EventKind::Any).add_path("/vault/new.md".into())
        ));
        assert!(!inbox.quiet_since(0));
        {
            let mut state = inbox.state.lock().unwrap();
            Inbox::lose(&mut state, Instant::now());
            std::mem::take(&mut state.window);
        }
        assert!(!inbox.quiet_since(0));
        assert!(inbox.quiet_since(1));
    }

    #[test]
    fn split_rename_at_a_window_boundary_requires_inventory() {
        let inbox = inbox();
        let half = |mode, path: &str| {
            Event::new(EventKind::Modify(ModifyKind::Name(mode)))
                .set_tracker(11)
                .add_path(path.into())
        };
        inbox.push(Ok(half(RenameMode::From, "/vault/old.md")));
        {
            let mut state = inbox.state.lock().unwrap();
            let window = Inbox::finish_window(&mut state);
            assert!(window.rescan);
            assert_eq!(state.loss, 1);
        }
        inbox.push(Ok(half(RenameMode::To, "/vault/new.md")));
        assert!(!inbox.quiet_since(1));
        let mut state = inbox.state.lock().unwrap();
        assert!(Inbox::finish_window(&mut state).rescan);
    }

    #[test]
    fn git_lock_and_staging_renames_do_not_request_inventory() {
        let inbox = inbox();
        let rename = |mode, tracker| {
            Event::new(EventKind::Modify(ModifyKind::Name(mode))).set_tracker(tracker)
        };
        inbox.push(Ok(
            rename(RenameMode::From, 5).add_path("/vault/.git/index.lock".into())
        ));
        inbox.push(Ok(rename(RenameMode::Both, 5)
            .add_path("/vault/.git/index.lock".into())
            .add_path("/vault/.git/index".into())));
        inbox.push(Ok(
            rename(RenameMode::From, 6).add_path("/vault/.notarium-stage-witness".into())
        ));
        inbox.push(Ok(
            rename(RenameMode::From, 7).add_path("/vault/note.md".into())
        ));
        inbox.push(Ok(rename(RenameMode::Both, 7)
            .add_path("/vault/note.md".into())
            .add_path("/vault/.notarium-stage-witness".into())));
        let mut state = inbox.state.lock().unwrap();
        let window = Inbox::finish_window(&mut state);
        assert!(!window.rescan);
        assert!(window.renames.is_empty());
        assert!(window.paths.contains(Path::new(".git/index.lock")));
    }

    #[test]
    fn polling_mode_never_reports_a_quiet_deletion_cut() {
        let inbox = inbox();
        assert!(inbox.quiet_since(0));
        inbox.state.lock().unwrap().polling = true;
        assert!(!inbox.quiet_since(0));
        inbox.state.lock().unwrap().polling = false;
        assert!(inbox.quiet_since(0));
    }

    #[test]
    fn rename_buffer_overflow_increments_loss_and_ignores_temp_sources() {
        let inbox = inbox();
        // Atomic saves from ignored temporary names must not grow completed_from.
        for i in 0..(MAX_PATHS + 16) {
            inbox.push(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
                RenameMode::Both,
            )))
            .add_path(format!("/vault/.tmp-{i}").into())
            .add_path("/vault/target.md".into())));
        }
        {
            let state = inbox.state.lock().unwrap();
            assert_eq!(state.loss, 0);
            assert!(!state.window.dirty.rescan);
            assert!(state.window.completed_from.is_empty());
            assert_eq!(state.window.completed_to.len(), 1);
        }

        // Exceeding MAX_PATHS real renames on a bounded set of paths must increment loss.
        for i in 0..=MAX_PATHS {
            let from = format!("/vault/a-{}.md", i % 16);
            let to = format!("/vault/b-{}.md", i % 16);
            inbox.push(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
                RenameMode::Both,
            )))
            .add_path(from.into())
            .add_path(to.into())));
        }
        let state = inbox.state.lock().unwrap();
        assert_eq!(state.loss, 1);
        assert!(state.window.dirty.rescan);
        assert!(state.window.dirty.paths.is_empty());
        assert!(state.window.dirty.renames.is_empty());
    }

    #[test]
    fn rename_capacity_limit_ignores_non_renames_and_duplicate_trackers() {
        use notify::event::DataChange;

        let inbox = inbox();
        for i in 0..MAX_PATHS {
            let from = format!("/vault/a-{}.md", i % 16);
            let to = format!("/vault/b-{}.md", i % 16);
            inbox.push(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
                RenameMode::Both,
            )))
            .set_tracker(i)
            .add_path(from.into())
            .add_path(to.into())));
        }
        {
            let state = inbox.state.lock().unwrap();
            assert_eq!(state.loss, 0);
            assert!(!state.window.dirty.rescan);
            assert_eq!(state.window.dirty.renames.len(), MAX_PATHS);
            assert_eq!(state.window.completed.len(), MAX_PATHS);
        }

        // At exactly MAX_PATHS renames, non-rename events and duplicate
        // trackers or already-observed untracked halves must not trigger loss.
        inbox.push(Ok(Event::new(EventKind::Modify(ModifyKind::Data(
            DataChange::Content,
        )))
        .add_path("/vault/a-0.md".into())));
        inbox.push(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
            RenameMode::Both,
        )))
        .set_tracker(0)
        .add_path("/vault/a-0.md".into())
        .add_path("/vault/b-0.md".into())));
        inbox.push(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
            RenameMode::From,
        )))
        .set_tracker(0)
        .add_path("/vault/a-0.md".into())));
        inbox.push(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
            RenameMode::From,
        )))
        .add_path("/vault/a-0.md".into())));
        inbox.push(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
            RenameMode::To,
        )))
        .add_path("/vault/b-0.md".into())));
        {
            let state = inbox.state.lock().unwrap();
            assert_eq!(state.loss, 0);
            assert!(!state.window.dirty.rescan);
        }

        // The next distinct rename must overflow and increment loss.
        inbox.push(Ok(Event::new(EventKind::Modify(ModifyKind::Name(
            RenameMode::Both,
        )))
        .set_tracker(MAX_PATHS)
        .add_path("/vault/a-0.md".into())
        .add_path("/vault/b-0.md".into())));
        let state = inbox.state.lock().unwrap();
        assert_eq!(state.loss, 1);
        assert!(state.window.dirty.rescan);
    }

    #[test]
    fn has_pending_events_tracks_window_lifecycle() {
        let root = tempfile::tempdir().unwrap();
        let watch = VaultWatch::open(root.path()).unwrap();
        let _ = watch.take();
        assert!(!watch.has_pending_events());
        watch.inbox.push(Ok(
            Event::new(EventKind::Any).add_path(root.path().join("doc.md"))
        ));
        assert!(watch.has_pending_events());
        let drained = watch.take();
        assert!(drained.paths.contains(Path::new("doc.md")));
        assert!(!watch.has_pending_events());
    }

    #[test]
    fn paths_quiet_since_matches_normalized_casing_and_git_lock() {
        let root = tempfile::tempdir().unwrap();
        let watch = VaultWatch::open(root.path()).unwrap();
        let _ = watch.take();
        let loss = watch.loss();
        let fenced = vec![
            PathBuf::from("Team/docs/guide.md"),
            PathBuf::from("TeAm/docs/guide.md"),
        ];
        assert!(watch.paths_quiet_since(loss, &fenced));

        // A third casing (`TEAM`) on a case-sensitive filesystem still shares
        // the normalized watcher key and must invalidate the fence.
        watch.inbox.push(Ok(
            Event::new(EventKind::Any).add_path(root.path().join("TEAM"))
        ));
        assert!(
            !watch.paths_quiet_since(loss, &fenced),
            "third casing TEAM event must invalidate paths_quiet_since for Team/TeAm paths"
        );
        let _ = watch.take();
        assert!(watch.paths_quiet_since(loss, &fenced));

        // `.git/index.lock` signals an active git operation and must invalidate the fence.
        watch.inbox.push(Ok(
            Event::new(EventKind::Any).add_path(root.path().join(GIT_LOCK))
        ));
        assert!(
            !watch.paths_quiet_since(loss, &fenced),
            ".git/index.lock event must invalidate paths_quiet_since"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cover_subtree_skips_nonportable_and_missing_dirs_without_losing_coverage() {
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let vault_root = base.join("vault");
        std::fs::create_dir(&vault_root).unwrap();
        let data = notarium_core::epoch::DataRoot::new(base.join("private"));
        let roots = crate::filesystem::ValidatedRoots::open(&data, Some(&vault_root)).unwrap();
        let vault = roots.vault().unwrap();

        let mut watch = VaultWatch::open(vault.path_for_watcher()).unwrap();
        let WatchBackend::Native { _watcher: watcher } = &mut watch.backend else {
            panic!("expected native watcher");
        };
        // Stop watching root so new subdirectories are only covered by cover_subtree.
        watcher.unwatch(vault.path_for_watcher()).unwrap();

        std::fs::create_dir_all(vault_root.join("parent/2026:01")).unwrap();
        std::fs::create_dir_all(vault_root.join("parent/valid")).unwrap();

        watch.cover_subtree(vault, Path::new("parent"));
        watch.cover_subtree(vault, Path::new("vanished"));
        watch.cover_subtree(vault, Path::new("parent/2026:01"));
        assert!(!watch.backend_lost());
        assert_eq!(watch.loss(), 0);

        let target = Path::new("parent/valid/after.md");
        std::fs::write(vault_root.join(target), "# Covered\n").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !watch.next().await.paths.contains(target) {}
        })
        .await
        .unwrap();
    }
}
