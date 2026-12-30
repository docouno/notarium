use super::*;
use notarium_core::epoch::DataRoot;
use std::fs;
#[cfg(unix)]
use std::time::{Duration, UNIX_EPOCH};
use tempfile::TempDir;

const NOTE: &str = "note.md";
const OPERATION: &str = "0202020202020202";

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    vault: PathBuf,
    data: DataRoot,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        // macOS exposes the system temp directory through /var.
        let root = fs::canonicalize(temp.path()).unwrap();
        let vault = root.join("vault");
        fs::create_dir(&vault).unwrap();
        let data = DataRoot::new(root.join("private"));
        Self {
            _temp: temp,
            root,
            vault,
            data,
        }
    }

    #[cfg(unix)]
    fn open(&self) -> ValidatedRoots {
        ValidatedRoots::open(&self.data, Some(&self.vault)).unwrap()
    }

    #[cfg(windows)]
    fn open_vault(&self) -> VaultDir {
        let open = |path| Dir::open_ambient_dir(path, cap_std::ambient_authority()).unwrap();
        let recovery = recovery::RecoveryRoot::new(open(&self.root), self.root.clone());
        VaultDir::new(self.vault.clone(), open(&self.vault), recovery).unwrap()
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        fs::write(self.vault.join(name), bytes).unwrap();
    }

    #[cfg(unix)]
    fn edit_by_replacing(&self, name: &str, bytes: &[u8]) {
        let staged = self.vault.join("editor.tmp");
        fs::write(&staged, bytes).unwrap();
        fs::rename(staged, self.vault.join(name)).unwrap();
    }
}

fn path() -> &'static Path {
    Path::new(NOTE)
}

fn slot() -> PathBuf {
    VaultDir::operation_slot(path(), OPERATION).unwrap()
}

#[test]
fn overlapping_or_missing_roots_do_not_create_private_data() {
    let fixture = Fixture::new();
    let nested = DataRoot::new(fixture.vault.join("private/inside"));
    assert!(ValidatedRoots::open(&nested, Some(&fixture.vault)).is_err());
    assert!(!fixture.vault.join("private").exists());

    assert!(ValidatedRoots::open(&fixture.data, Some(&fixture.vault.join("missing"))).is_err());
    assert!(!fixture.data.root().exists());

    let private = DataRoot::new(&fixture.root);
    assert!(ValidatedRoots::open(&private, Some(&fixture.vault)).is_err());
    assert!(ValidatedRoots::open(&private, Some(&fixture.root)).is_err());
}

#[cfg(unix)]
#[test]
fn held_roots_detect_replacement_and_sidecar_lock_is_exclusive() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let lock = roots.acquire_sidecar_lock().unwrap();
    assert_eq!(
        roots.acquire_sidecar_lock().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(lock);
    assert!(roots.acquire_sidecar_lock().is_ok());

    fs::rename(&fixture.vault, fixture.root.join("retired")).unwrap();
    fs::create_dir(&fixture.vault).unwrap();
    assert!(roots.verify_current().is_err());
}

#[cfg(unix)]
#[test]
fn private_root_rejects_replaceable_ancestor_and_accepts_sticky_temp() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let shared = fixture.root.join("shared");
    fs::create_dir(&shared).unwrap();
    let data = DataRoot::new(shared.join(".local/share/notarium"));
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
    let denied = ValidatedRoots::open(&data, Some(&fixture.vault)).unwrap_err();
    assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
    assert!(!shared.join(".local").exists());

    fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
    let roots = ValidatedRoots::open(&data, Some(&fixture.vault)).unwrap();
    assert_eq!(roots.data_root(), &data);
    assert_eq!(
        fs::metadata(data.root()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(roots.acquire_sidecar_lock().is_ok());
}

#[cfg(unix)]
#[test]
fn insecure_data_root_and_vault_links_are_rejected() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let fixture = Fixture::new();
    fs::create_dir(fixture.data.root()).unwrap();
    fs::set_permissions(fixture.data.root(), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        ValidatedRoots::open(&fixture.data, Some(&fixture.vault))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied,
    );
    assert_eq!(
        fs::metadata(fixture.data.root())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    fs::remove_dir(fixture.data.root()).unwrap();

    symlink(&fixture.vault, fixture.root.join("alias")).unwrap();
    assert!(ValidatedRoots::open(&fixture.data, Some(&fixture.root.join("alias"))).is_err());
    assert!(!fixture.data.root().exists());

    let roots = fixture.open();
    assert_eq!(
        fs::metadata(fixture.data.root())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let vault = roots.vault().unwrap();
    let secret = fixture.data.root().join("secret");
    fs::write(&secret, b"private").unwrap();
    symlink(&secret, fixture.vault.join("link.md")).unwrap();
    symlink(fixture.data.root(), fixture.vault.join("child")).unwrap();
    fs::hard_link(&secret, fixture.vault.join("hard.md")).unwrap();
    assert_eq!(
        vault.entry_kind(Path::new("link.md")).unwrap(),
        Some(EntryKind::Special)
    );
    assert!(vault.read(Path::new("link.md"), 99).is_err());
    assert_eq!(
        vault.entry_kind_exact(Path::new("link.md")).unwrap(),
        Some(EntryKind::Special)
    );
    assert!(vault.read(Path::new("hard.md"), 99).is_err());
    assert!(vault.read(Path::new("child/secret"), 99).is_err());
    assert!(vault.entry_kind_exact(Path::new("child/secret")).is_err());
    assert!(vault.create_dir_all(Path::new("child/new")).is_err());
    assert!(vault.create_dir_all(Path::new("../outside")).is_err());
    assert!(vault.create_dir_all(Path::new("valid/./child")).is_err());
    assert!(vault.read(Path::new("note.md/."), 32).is_err());
    assert!(!fixture.data.root().join("new").exists());
    assert_eq!(fs::read(secret).unwrap(), b"private");
}

#[cfg(unix)]
#[test]
fn a_disappearing_entry_does_not_hide_its_siblings_from_inventory() {
    let fixture = Fixture::new();
    fixture.write("a.md", b"before");
    fixture.write("temp.txt", b"transient");
    fixture.write("neighbor.md", b"unrelated");
    fs::rename(fixture.vault.join("a.md"), fixture.vault.join("b.md")).unwrap();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let entries = vault
        .list_with_metadata(Path::new(""), |dir, name| {
            if name == "temp.txt" {
                dir.remove_file(name)?;
            }
            dir.symlink_metadata(name)
        })
        .unwrap();
    assert!(!fixture.vault.join("temp.txt").exists());
    let mut names: Vec<_> = entries.into_iter().map(|entry| entry.name).collect();
    names.sort();
    assert_eq!(names, ["b.md", "neighbor.md"].map(OsString::from));
    assert_eq!(
        vault
            .list_with_metadata(Path::new(""), |_, _| Err(
                io::ErrorKind::PermissionDenied.into()
            ))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn exact_entry_checks_the_leaf_and_every_parent_spelling() {
    let fixture = Fixture::new();
    #[cfg(unix)]
    let roots = fixture.open();
    #[cfg(unix)]
    let vault = roots.vault().unwrap();
    #[cfg(windows)]
    let vault = fixture.open_vault();
    fs::create_dir(fixture.vault.join("Drafts")).unwrap();
    fixture.write("Drafts/Note.md", b"content");
    fixture.write("Alpha.md", b"root content");

    #[cfg(windows)]
    {
        // Default NTFS lookup reaches those objects despite the wrong spelling.
        assert!(fixture.vault.join("drafts/note.md").is_file());
        assert!(fixture.vault.join("alpha.md").is_file());
    }
    assert_eq!(
        vault.entry_kind_exact(Path::new("Drafts/Note.md")).unwrap(),
        Some(EntryKind::File)
    );
    assert_eq!(
        vault.entry_kind_exact(Path::new("Drafts")).unwrap(),
        Some(EntryKind::Directory)
    );
    assert_eq!(
        vault.entry_kind_exact(Path::new("drafts/Note.md")).unwrap(),
        None
    );
    assert_eq!(
        vault.entry_kind_exact(Path::new("Drafts/note.md")).unwrap(),
        None
    );
    assert_eq!(vault.entry_kind_exact(Path::new("alpha.md")).unwrap(), None);
    assert_eq!(
        vault.entry_kind_exact(Path::new("Alpha.md")).unwrap(),
        Some(EntryKind::File)
    );
}

#[cfg(unix)]
#[test]
fn exact_entry_does_not_treat_denied_traversal_as_absence() {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let denied = fixture.vault.join("Denied");
    fs::create_dir(&denied).unwrap();
    fixture.write("Denied/note.md", b"content");
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
    let result = vault.entry_kind_exact(Path::new("Denied/note.md"));
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
}

#[cfg(unix)]
#[test]
fn equal_size_identity_and_mtime_still_compare_file_bytes() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();

    let write = |bytes: &[u8]| {
        fixture.write(NOTE, bytes);
        fs::File::options()
            .write(true)
            .open(fixture.vault.join(NOTE))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(10_000)))
            .unwrap();
        vault.read(path(), 10).unwrap().unwrap().stamp
    };
    let first = write(b"one");
    let second = write(b"two");
    assert_eq!(first.identity, second.identity);
    assert_eq!(first.mtime_ns, second.mtime_ns);
    assert_eq!(first.size, second.size);
    assert_ne!(first.digest, second.digest);
}

#[cfg(unix)]
#[test]
fn fresh_sibling_checks_detect_late_ascii_and_unicode_aliases() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let dir = roots.vault().unwrap().open_dir(Path::new("")).unwrap();
    let mut elapsed = Duration::ZERO;
    for i in 0..300 {
        let name = format!("doc-{i}.md");
        let start = std::time::Instant::now();
        reject_alias(&dir, OsStr::new(&name), None).unwrap();
        elapsed += start.elapsed();
        fixture.write(&name, b"");
    }
    eprintln!("300 sibling checks in a growing directory: {elapsed:?}");
    for (spelling, alias) in [
        ("DOC-299.md", "doc-299.md"),
        ("kite.md", "KITE.md"),
        ("straße.md", "STRASSE.md"),
    ] {
        if !fixture.vault.join(alias).exists() {
            fixture.write(alias, b"");
        }
        assert_eq!(
            reject_alias(&dir, OsStr::new(spelling), None)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
    }
}

#[cfg(unix)]
#[test]
fn no_replace_protects_concurrent_create_and_portable_name_collisions() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let slot = slot();
    let staged = vault.stage(path(), &slot, b"canonical").unwrap();
    let outcome = vault
        .publish_after_check(path(), &slot, None, &staged, PublishMode::Regular, || {
            fixture.write(NOTE, b"user-created");
        })
        .unwrap();
    assert!(matches!(outcome, Publication::Conflict));
    assert_eq!(
        vault.read(path(), 32).unwrap().unwrap().bytes,
        b"user-created"
    );
    assert_eq!(vault.read(&slot, 32).unwrap().unwrap().bytes, b"canonical");

    fs::remove_file(fixture.vault.join(NOTE)).unwrap();
    fixture.write("Note.md", b"neighbor");
    let outcome = vault.publish(path(), &slot, None, &staged, PublishMode::Regular);
    assert!(matches!(outcome, Ok(Publication::Conflict) | Err(_)));
    assert_eq!(
        vault.read(Path::new("Note.md"), 32).unwrap().unwrap().bytes,
        b"neighbor"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn spelling_change_requires_the_exact_source_and_rejects_other_aliases() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fixture.write(NOTE, b"original");
    let expected = vault.read(path(), 32).unwrap().unwrap().stamp;
    let mode = PublishMode::Retiring(path(), &expected);
    let target = Path::new("Note.md");
    let slot = slot();
    let staged = vault.stage(target, &slot, b"canonical").unwrap();

    fixture.write("NOTE.md", b"unrelated");
    assert!(vault.publish(target, &slot, None, &staged, mode).is_err());
    assert_eq!(
        fs::read(fixture.vault.join("NOTE.md")).unwrap(),
        b"unrelated"
    );
    fs::remove_file(fixture.vault.join("NOTE.md")).unwrap();
    fixture.write("Note.md", b"occupied");
    assert!(matches!(
        vault.publish(target, &slot, None, &staged, mode),
        Ok(Publication::Conflict)
    ));
    assert_eq!(fs::read(fixture.vault.join(target)).unwrap(), b"occupied");
    fs::remove_file(fixture.vault.join(target)).unwrap();
    fixture.edit_by_replacing(NOTE, b"new edit");
    assert!(vault.publish(target, &slot, None, &staged, mode).is_err());
    assert!(!fixture.vault.join(target).exists());
    assert_eq!(fs::read(fixture.vault.join(NOTE)).unwrap(), b"new edit");
}

#[cfg(target_os = "linux")]
#[test]
fn spelling_change_rechecks_folder_aliases_after_staging() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let old = Path::new("inbox/note.md");
    let target = Path::new("Inbox/revised.md");
    fs::create_dir(fixture.vault.join("inbox")).unwrap();
    fixture.write("inbox/note.md", b"original");
    let expected = vault.read(old, 32).unwrap().unwrap().stamp;
    let mode = PublishMode::Retiring(old, &expected);
    vault.prepare_parent(target, mode).unwrap();
    let slot = VaultDir::operation_slot(target, OPERATION).unwrap();
    let staged = vault.stage(target, &slot, b"canonical").unwrap();
    fs::create_dir(fixture.vault.join("INBOX")).unwrap();
    fixture.write("INBOX/user.txt", b"unrelated");
    assert!(vault.publish(target, &slot, None, &staged, mode).is_err());
    assert!(!fixture.vault.join(target).exists());
    assert_eq!(fs::read(fixture.vault.join(old)).unwrap(), b"original");
    assert_eq!(
        fs::read(fixture.vault.join("INBOX/user.txt")).unwrap(),
        b"unrelated"
    );
}

#[cfg(unix)]
#[test]
fn replacement_preserves_bytes_saved_after_the_last_check() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fixture.write(NOTE, b"original");
    let expected = vault.read(path(), 32).unwrap().unwrap().stamp;
    let slot = slot();
    let staged = vault.stage(path(), &slot, b"canonical").unwrap();

    let outcome = vault
        .publish_after_check(
            path(),
            &slot,
            Some(&expected),
            &staged,
            PublishMode::Regular,
            || {
                fixture.edit_by_replacing(NOTE, b"external");
            },
        )
        .unwrap();
    assert!(matches!(outcome, Publication::Conflict));
    assert_eq!(vault.read(path(), 32).unwrap().unwrap().bytes, b"canonical");
    assert_eq!(vault.read(&slot, 32).unwrap().unwrap().bytes, b"external");
    assert_retained(vault, &slot, &expected, b"external");
}

#[cfg(target_os = "linux")]
#[test]
fn cleanup_of_verified_capture_preserves_a_later_save() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fixture.write(NOTE, b"original");
    let expected = vault.read(path(), 32).unwrap().unwrap().stamp;
    let slot = slot();
    let staged = vault.stage(path(), &slot, b"canonical").unwrap();

    let Publication::Applied {
        published,
        displaced: Some(displaced),
    } = vault
        .publish(
            path(),
            &slot,
            Some(&expected),
            &staged,
            PublishMode::Regular,
        )
        .unwrap()
    else {
        panic!("original inode was not captured");
    };
    assert_eq!(published.identity, staged.identity);
    assert_eq!(displaced.stamp.identity, expected.identity);
    fixture.edit_by_replacing(NOTE, b"later");
    assert!(matches!(
        vault
            .clean_capture(&displaced.path, &displaced.stamp, || Ok(()))
            .unwrap(),
        CaptureCleanup::Removed
    ));
    assert!(vault.read(&displaced.path, 32).unwrap().is_none());
    assert_eq!(vault.read(path(), 32).unwrap().unwrap().bytes, b"later");
}

#[cfg(target_os = "linux")]
thread_local! {
    pub(super) static BEFORE_LEASE: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    static REMOVE_BEFORE_CLEAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(target_os = "linux")]
pub(super) fn before_clean_slot(path: &Path) {
    if REMOVE_BEFORE_CLEAN.replace(false) {
        fs::remove_file(path).unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn cleanup_reports_a_parked_capture_that_disappeared_before_disposal_as_unlocated() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let slot = slot();
    let expected = vault.stage(path(), &slot, b"captured").unwrap();

    REMOVE_BEFORE_CLEAN.set(true);
    let cleanup = vault
        .clean_capture_durable(&slot, &expected, false, || {
            panic!("disposal callback called for an absent capture")
        })
        .unwrap();
    assert!(matches!(cleanup, CaptureCleanup::Unlocated));
    assert!(!REMOVE_BEFORE_CLEAN.get());
}

#[cfg(target_os = "linux")]
#[test]
fn cleanup_retry_propagates_the_source_directory_sync_failure() {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let source = fixture.vault.join("Drafts");
    fs::create_dir(&source).unwrap();
    let target = Path::new("Drafts/note.md");
    let slot = VaultDir::operation_slot(target, OPERATION).unwrap();
    let expected = vault.stage(target, &slot, b"captured").unwrap();
    let parked = fixture
        .data
        .root()
        .join("vault-recovery")
        .join(slot.file_name().unwrap());

    // Rename needs search and write access. Reopening for sync also needs read access.
    fs::set_permissions(&source, fs::Permissions::from_mode(0o300)).unwrap();
    let first = vault.clean_capture_durable(&slot, &expected, false, || Ok(()));
    let retries = [0o300, 0o200, 0o000].map(|mode| {
        fs::set_permissions(&source, fs::Permissions::from_mode(mode)).unwrap();
        let lookup = vault.recovered_capture(&slot);
        let retry = vault.clean_capture_durable(&slot, &expected, false, || Ok(()));
        (mode, lookup, retry, fs::read(&parked))
    });
    fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(first.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    for (mode, lookup, retry, retained) in retries {
        assert_eq!(
            lookup.unwrap(),
            Some(parked.clone()),
            "lookup with source mode {mode:#o}"
        );
        assert!(
            matches!(
                retry.unwrap(),
                CaptureCleanup::Retained { path, parked: false } if path == parked
            ),
            "cleanup with source mode {mode:#o} must retain the private capture without unlinking"
        );
        assert_eq!(retained.unwrap(), b"captured", "source mode {mode:#o}");
    }
    let final_cleanup = vault
        .clean_capture_durable(&slot, &expected, false, || Ok(()))
        .unwrap();
    assert!(matches!(final_cleanup, CaptureCleanup::Removed));
    assert!(!parked.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn cleanup_rechecks_the_private_slot_after_the_disposal_callback() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let slot = slot();
    let expected = vault.stage(path(), &slot, b"captured").unwrap();
    let parked = fixture.data.root().join("vault-recovery").join(&slot);
    let saved = parked.with_file_name("saved");

    let result = vault
        .clean_capture(&slot, &expected, || {
            fs::rename(&parked, &saved)?;
            fs::write(&parked, b"replacement")
        })
        .unwrap();
    assert!(
        matches!(result, CaptureCleanup::Retained { path, parked: false } if path == parked),
        "a replacement inode in private recovery must stay preserved without parked=true"
    );
    assert_eq!(fs::read(parked).unwrap(), b"replacement");
    assert_eq!(fs::read(saved).unwrap(), b"captured");
}

#[cfg(target_os = "linux")]
#[test]
fn refused_unlink_retains_the_private_capture() {
    for mode in [0o500, 0o400] {
        check_refused_unlink(mode);
    }
}

#[cfg(target_os = "linux")]
fn check_refused_unlink(mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let slot = slot();
    let expected = vault.stage(path(), &slot, b"captured").unwrap();
    let recovery = fixture.data.root().join("vault-recovery");
    let parked = recovery.join(&slot);
    let cleanup = vault.clean_capture_durable(&slot, &expected, false, || {
        fs::set_permissions(&recovery, fs::Permissions::from_mode(mode))
    });
    fs::set_permissions(&recovery, fs::Permissions::from_mode(0o700)).unwrap();
    if matches!(cleanup, Ok(CaptureCleanup::Removed)) {
        // Privileged test processes may bypass the directory mode.
        assert!(!parked.exists());
        return;
    }
    match cleanup.unwrap() {
        CaptureCleanup::Retained { path, parked: true } => assert_eq!(path, parked),
        CaptureCleanup::Unlocated if mode == 0o400 => {}
        _ => panic!("a refused unlink must be distinguished from absence"),
    }
    assert_eq!(fs::read(parked).unwrap(), b"captured");
}

#[cfg(target_os = "linux")]
#[test]
fn cleanup_reports_loss_when_the_disposal_callback_removes_the_slot() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let slot = slot();
    let expected = vault.stage(path(), &slot, b"captured").unwrap();
    let parked = fixture.data.root().join("vault-recovery").join(&slot);

    let cleanup = vault
        .clean_capture_durable(&slot, &expected, false, || fs::remove_file(parked))
        .unwrap();
    assert!(matches!(cleanup, CaptureCleanup::Unlocated));
}

#[cfg(unix)]
#[test]
fn withdrawing_after_a_concurrent_save_preserves_the_third_object() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fixture.write(NOTE, b"original");
    let expected = vault.read(path(), 32).unwrap().unwrap().stamp;
    let outcome = vault
        .withdraw_after_check(path(), &slot(), &expected, || {
            fixture.edit_by_replacing(NOTE, b"external");
        })
        .unwrap();
    assert!(matches!(outcome, Withdrawal::CapturedConflict));
    assert!(vault.read(path(), 32).unwrap().is_none());
    assert_eq!(vault.read(&slot(), 32).unwrap().unwrap().bytes, b"external");
    assert_retained(vault, &slot(), &expected, b"external");
}

#[cfg(unix)]
#[test]
fn withdrawing_a_modified_file_reports_conflict_without_moving_it() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fixture.write(NOTE, b"original");
    let expected = vault.read(path(), 32).unwrap().unwrap().stamp;
    fixture.edit_by_replacing(NOTE, b"external");
    let outcome = vault.withdraw(path(), &slot(), &expected).unwrap();
    assert!(matches!(outcome, Withdrawal::Conflict));
    assert_eq!(vault.read(path(), 32).unwrap().unwrap().bytes, b"external");
    assert!(vault.read(&slot(), 32).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn withdrawing_a_raced_unreadable_file_reports_captured_conflict() {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fixture.write(NOTE, b"original");
    let expected = vault.read(path(), 32).unwrap().unwrap().stamp;
    let abs_note = fixture.vault.join(NOTE);
    let abs_slot = fixture.vault.join(slot());
    let outcome = vault.withdraw_after_check(path(), &slot(), &expected, || {
        fixture.edit_by_replacing(NOTE, b"secret-external");
        fs::set_permissions(&abs_note, fs::Permissions::from_mode(0o000)).unwrap();
    });
    let _ = fs::set_permissions(&abs_slot, fs::Permissions::from_mode(0o600));
    let _ = fs::set_permissions(&abs_note, fs::Permissions::from_mode(0o600));
    assert!(matches!(outcome.unwrap(), Withdrawal::CapturedConflict));
    assert!(vault.read(path(), 32).unwrap().is_none());
    assert_eq!(
        vault.read(&slot(), 32).unwrap().unwrap().bytes,
        b"secret-external"
    );
}

#[cfg(unix)]
#[test]
fn publishing_over_a_raced_unreadable_file_reports_conflict_and_preserves_slot() {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fixture.write(NOTE, b"original");
    let expected = vault.read(path(), 32).unwrap().unwrap().stamp;
    let staged = vault.stage(path(), &slot(), b"canonical").unwrap();
    let abs_note = fixture.vault.join(NOTE);
    let abs_slot = fixture.vault.join(slot());
    let outcome = vault.publish_after_check(
        path(),
        &slot(),
        Some(&expected),
        &staged,
        PublishMode::Regular,
        || {
            fixture.edit_by_replacing(NOTE, b"secret-external");
            fs::set_permissions(&abs_note, fs::Permissions::from_mode(0o000)).unwrap();
        },
    );
    let _ = fs::set_permissions(&abs_slot, fs::Permissions::from_mode(0o600));
    let _ = fs::set_permissions(&abs_note, fs::Permissions::from_mode(0o600));
    assert!(matches!(outcome.unwrap(), Publication::Conflict));
    assert_eq!(vault.read(path(), 32).unwrap().unwrap().bytes, b"canonical");
    assert_eq!(
        vault.read(&slot(), 32).unwrap().unwrap().bytes,
        b"secret-external"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn cleaning_an_in_place_chmod_0000_capture_retains_it_in_private_recovery() {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fixture.write(NOTE, b"original");
    let expected = vault.read(path(), 32).unwrap().unwrap().stamp;
    let abs_note = fixture.vault.join(NOTE);
    let abs_slot = fixture.vault.join(slot());
    let parked_path = fixture.data.root().join("vault-recovery").join(slot());

    // Edit in place (preserving inode) and chmod 0000 between precheck and rename.
    let outcome = vault.withdraw_after_check(path(), &slot(), &expected, || {
        fs::write(&abs_note, b"in-place-secret").unwrap();
        fs::set_permissions(&abs_note, fs::Permissions::from_mode(0o000)).unwrap();
    });
    assert!(matches!(outcome.unwrap(), Withdrawal::CapturedConflict));

    // clean_capture_durable must park the unreadable same-inode capture into
    // vault-recovery and return Retained { parked: true } instead of Err(PermissionDenied).
    let cleanup = vault.clean_capture_durable(&slot(), &expected, false, || Ok(()));
    let _ = fs::set_permissions(&parked_path, fs::Permissions::from_mode(0o600));
    let _ = fs::set_permissions(&abs_slot, fs::Permissions::from_mode(0o600));
    let _ = fs::set_permissions(&abs_note, fs::Permissions::from_mode(0o600));
    assert!(
        matches!(
            cleanup.unwrap(),
            CaptureCleanup::Retained { parked: true, .. }
        ),
        "expected parked Retained capture"
    );
    assert_eq!(fs::read(&parked_path).unwrap(), b"in-place-secret");
}

#[cfg(target_os = "linux")]
#[test]
fn cleaning_a_parked_capture_that_grew_or_was_hardlinked_retains_without_error() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fixture.write(NOTE, b"original");
    let expected = vault.read(path(), 32).unwrap().unwrap().stamp;
    let abs_note = fixture.vault.join(NOTE);
    let parked_path = fixture.data.root().join("vault-recovery").join(slot());

    let mut writer = fs::OpenOptions::new().append(true).open(&abs_note).unwrap();
    let outcome = vault.withdraw(path(), &slot(), &expected).unwrap();
    assert!(matches!(outcome, Withdrawal::Captured(_)));
    use std::io::Write as _;
    BEFORE_LEASE.set(Some(Box::new(move || {
        writer.write_all(b"-appended-after-capture").unwrap();
    })));

    let cleanup = vault
        .clean_capture_durable(&slot(), &expected, false, || Ok(()))
        .unwrap();
    assert!(
        matches!(cleanup, CaptureCleanup::Retained { parked: true, .. }),
        "expected parked Retained capture when file grew past expected.size: {cleanup:?}"
    );
    assert_eq!(
        fs::read(&parked_path).unwrap(),
        b"original-appended-after-capture"
    );

    // Restore the length and introduce a second name in the same window.
    fs::write(&parked_path, b"original").unwrap();
    let alias = fixture.vault.join("alias");
    let source = parked_path.clone();
    BEFORE_LEASE.set(Some(Box::new(move || {
        fs::hard_link(source, alias).unwrap()
    })));
    let cleanup = vault
        .clean_capture_durable(&slot(), &expected, true, || Ok(()))
        .unwrap();
    assert!(matches!(
        cleanup,
        CaptureCleanup::Retained { parked: false, .. }
    ));
    assert_eq!(fs::read(parked_path).unwrap(), b"original");
}

#[cfg(unix)]
#[test]
fn cleanup_retains_an_inode_with_an_open_editor_writer() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fixture.write(NOTE, b"original");
    let mut editor = fs::File::options()
        .write(true)
        .open(fixture.vault.join(NOTE))
        .unwrap();
    let expected = vault.read(path(), 32).unwrap().unwrap().stamp;
    let slot = slot();
    let staged = vault.stage(path(), &slot, b"canonical").unwrap();

    let Publication::Applied {
        displaced: Some(capture),
        ..
    } = vault
        .publish(
            path(),
            &slot,
            Some(&expected),
            &staged,
            PublishMode::Regular,
        )
        .unwrap()
    else {
        panic!("original inode was not captured");
    };
    let parked = assert_retained(vault, &capture.path, &capture.stamp, b"original");
    editor.write_all(b"external").unwrap();
    drop(editor);
    assert_eq!(
        assert_retained(vault, &capture.path, &capture.stamp, b"external"),
        parked
    );
    assert_eq!(
        vault.recovered_capture(&capture.path).unwrap(),
        Some(parked)
    );
    assert_eq!(vault.read(path(), 32).unwrap().unwrap().bytes, b"canonical");
}

#[cfg(unix)]
#[test]
fn conversion_has_no_plaintext_copy_and_checks_atomic_support() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    vault.probe_conversion(path()).unwrap();
    assert!(vault.list(Path::new("")).unwrap().is_empty());
    fixture.write(NOTE, b"plaintext example");
    let expected = vault.read(path(), 32).unwrap().unwrap().stamp;
    let staged = vault.stage(path(), &slot(), b"ciphertext example").unwrap();

    let Publication::Applied { displaced, .. } = vault
        .publish(
            path(),
            &slot(),
            Some(&expected),
            &staged,
            PublishMode::Conversion,
        )
        .unwrap()
    else {
        panic!("conversion could not publish");
    };
    assert_eq!(
        vault.read(path(), 32).unwrap().unwrap().bytes,
        b"ciphertext example"
    );
    if let Some(displaced) = displaced {
        // A successful Unix exchange keeps the one old inode until the
        // journal acknowledges publication. No backup copies were produced.
        assert_eq!(displaced.stamp.identity, expected.identity);
        #[cfg(target_os = "macos")]
        {
            let parked = assert_retained(
                vault,
                &displaced.path,
                &displaced.stamp,
                b"plaintext example",
            );
            assert_eq!(
                vault.recovered_capture(&displaced.path).unwrap(),
                Some(parked)
            );
        }
        #[cfg(not(target_os = "macos"))]
        assert!(matches!(
            vault
                .clean_capture(&displaced.path, &displaced.stamp, || Ok(()))
                .unwrap(),
            CaptureCleanup::Removed
        ));
    }
    assert_eq!(vault.list(Path::new("")).unwrap().len(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn stage_survives_an_inherited_write_only_owner_acl() {
    use rustix::fs::{XattrFlags, setxattr};
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fixture.write(NOTE, b"original");
    // Linux POSIX ACL xattr version 2, owner -w-, group and other ---.
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, mode) in [(1u16, 2u16), (4, 0), (32, 0)] {
        acl.extend(tag.to_le_bytes());
        acl.extend(mode.to_le_bytes());
        acl.extend(u32::MAX.to_le_bytes());
    }
    match setxattr(
        &fixture.vault,
        "system.posix_acl_default",
        &acl,
        XattrFlags::empty(),
    ) {
        Err(rustix::io::Errno::OPNOTSUPP) => return,
        result => result.unwrap(),
    }
    vault.probe_conversion(path()).unwrap();
    let staged = vault.stage(path(), &slot(), b"replacement").unwrap();
    assert_eq!(
        fs::metadata(fixture.vault.join(slot()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(vault.matches_stamp(&slot(), Some(&staged)).unwrap());
    assert_eq!(fs::read(fixture.vault.join(NOTE)).unwrap(), b"original");
}

#[cfg(target_os = "linux")]
#[test]
fn conversion_preflight_rejects_a_parent_that_cannot_be_synced() {
    use std::os::unix::fs::PermissionsExt;

    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let parent = fixture.vault.join("Drafts");
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o300)).unwrap();
    let result = vault.probe_conversion(Path::new("Drafts/note.md"));
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert!(fs::read_dir(parent).unwrap().next().is_none());
}

#[cfg(unix)]
#[test]
fn cleanup_parks_an_in_place_modified_capture_and_preserves_it() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let slot = slot();
    let expected = vault.stage(path(), &slot, b"expected").unwrap();
    let cleanup = vault
        .clean_capture_after_observation(&slot, &expected, || {
            let path = fixture.vault.join(&slot);
            fs::write(path, b"edited-in-place").unwrap();
        })
        .unwrap();
    let CaptureCleanup::Retained { path, parked: true } = cleanup else {
        panic!("the same displaced inode modified in place must stay parked and preserved");
    };
    assert!(path.starts_with(fixture.data.root()));
    assert_eq!(fs::read(&path).unwrap(), b"edited-in-place");
    assert!(vault.read(&slot, 32).unwrap().is_none());
    drop(roots);

    let roots = fixture.open();
    let reopened = roots.vault().unwrap();
    assert_eq!(
        reopened.recovered_capture(&slot).unwrap(),
        Some(path.clone())
    );
    assert_eq!(
        assert_retained(reopened, &slot, &expected, b"edited-in-place"),
        path
    );
}

#[cfg(unix)]
#[test]
fn cleanup_refuses_to_park_substituted_entries_into_private_recovery() {
    use std::os::unix::fs::symlink;

    for kind in ["file", "dir", "symlink", "hardlink"] {
        let fixture = Fixture::new();
        let roots = fixture.open();
        let vault = roots.vault().unwrap();
        let slot = slot();
        let expected = vault.stage(path(), &slot, b"expected").unwrap();
        let cleanup = vault
            .clean_capture_after_observation(&slot, &expected, || {
                let slot_path = fixture.vault.join(&slot);
                fs::rename(&slot_path, fixture.vault.join("external-original")).unwrap();
                match kind {
                    "file" => fs::write(&slot_path, b"substitute").unwrap(),
                    "dir" => fs::create_dir(&slot_path).unwrap(),
                    "symlink" => {
                        symlink(fixture.vault.join("external-original"), &slot_path).unwrap()
                    }
                    "hardlink" => {
                        fs::hard_link(fixture.vault.join("external-original"), &slot_path).unwrap()
                    }
                    _ => unreachable!(),
                }
            })
            .unwrap();
        let CaptureCleanup::Retained {
            path,
            parked: false,
        } = cleanup
        else {
            panic!("substituted {kind} must not be treated as parked");
        };
        assert_eq!(path, fixture.vault.join(&slot));
        assert_eq!(
            fs::read(fixture.vault.join("external-original")).unwrap(),
            b"expected"
        );
        assert!(vault.recovered_capture(&slot).unwrap().is_none());
    }
}

#[cfg(unix)]
#[test]
fn cleanup_marks_an_unexpected_entry_in_private_recovery_as_unparked() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let slot = slot();
    let expected = vault.stage(path(), &slot, b"expected").unwrap();
    fs::remove_file(fixture.vault.join(&slot)).unwrap();
    let recovery = fixture.data.root().join("vault-recovery");
    fs::create_dir_all(&recovery).unwrap();
    fs::set_permissions(&recovery, fs::Permissions::from_mode(0o700)).unwrap();
    let parked_path = recovery.join(slot.file_name().unwrap());
    fs::write(&parked_path, b"substitute").unwrap();

    let cleanup = vault
        .clean_capture_durable(&slot, &expected, true, || Ok(()))
        .unwrap();
    let CaptureCleanup::Retained {
        path,
        parked: false,
    } = cleanup
    else {
        panic!("a substitute in private recovery must remain preserved without parked=true");
    };
    assert_eq!(path, parked_path);
    assert_eq!(fs::read(&parked_path).unwrap(), b"substitute");
}

#[cfg(unix)]
#[test]
fn parked_capture_replays_after_the_original_parent_changes_case() {
    let fixture = Fixture::new();
    let old_dir = fixture.vault.join("Drafts");
    let new_dir = fixture.vault.join("drafts");
    let intermediate = fixture.vault.join("renaming");
    fs::create_dir(&old_dir).unwrap();
    let target = Path::new("Drafts/note.md");
    let slot = VaultDir::operation_slot(target, OPERATION).unwrap();
    let unparked = VaultDir::operation_slot(target, "0303030303030303").unwrap();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let expected = vault.stage(target, &slot, b"before").unwrap();
    let unparked_stamp = vault.stage(target, &unparked, b"still shared").unwrap();
    fs::write(fixture.vault.join(&slot), b"edited").unwrap();
    let parked = assert_retained(vault, &slot, &expected, b"edited");
    assert!(parked.starts_with(fixture.data.root()));

    drop(roots);
    fs::rename(&old_dir, &intermediate).unwrap();
    fs::rename(&intermediate, &new_dir).unwrap();
    let unrelated = new_dir.join(slot.file_name().unwrap());
    let still_shared = new_dir.join(unparked.file_name().unwrap());
    fs::write(&unrelated, b"unrelated").unwrap();

    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    if old_dir.is_dir() {
        // On a case-insensitive volume, ordinary reads still reject aliases.
        assert_eq!(
            vault.open_dir(Path::new("Drafts")).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }
    assert!(matches!(
        vault.clean_capture(&unparked, &unparked_stamp, || Ok(())).unwrap(),
        CaptureCleanup::Retained { path, parked: false } if path == fixture.vault.join(&unparked)
    ));
    assert_eq!(
        vault.recovered_capture(&slot).unwrap(),
        Some(parked.clone())
    );
    assert_eq!(assert_retained(vault, &slot, &expected, b"edited"), parked);
    assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated");
    assert_eq!(fs::read(&still_shared).unwrap(), b"still shared");
}

#[cfg(unix)]
#[test]
fn a_capture_moved_after_precheck_is_absent_without_a_disposal_witness() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let slot = slot();
    let expected = vault.stage(path(), &slot, b"moved by editor").unwrap();
    let relocated = fixture.vault.join("relocated");

    let result = vault
        .clean_capture_after_observation(&slot, &expected, || {
            fs::rename(fixture.vault.join(&slot), &relocated).unwrap();
        })
        .unwrap();

    assert!(matches!(result, CaptureCleanup::Absent));
    assert!(vault.recovered_capture(&slot).unwrap().is_none());
    assert_eq!(fs::read(&relocated).unwrap(), b"moved by editor");
}

#[cfg(unix)]
#[test]
fn parked_capture_replays_after_the_original_parent_is_replaced() {
    let fixture = Fixture::new();
    let old_dir = fixture.vault.join("Drafts");
    let relocated = fixture.vault.join("relocated");
    let new_dir = relocated.join("Drafts");
    fs::create_dir(&old_dir).unwrap();
    fs::create_dir(&relocated).unwrap();
    let target = Path::new("Drafts/note.md");
    let slot = VaultDir::operation_slot(target, OPERATION).unwrap();
    let unparked = VaultDir::operation_slot(target, "0303030303030303").unwrap();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let expected = vault.stage(target, &slot, b"before").unwrap();
    let unparked_stamp = vault.stage(target, &unparked, b"still shared").unwrap();
    fs::write(fixture.vault.join(&slot), b"edited").unwrap();
    let parked = assert_retained(vault, &slot, &expected, b"edited");
    assert!(parked.starts_with(fixture.data.root()));

    drop(roots);
    fs::rename(&old_dir, &new_dir).unwrap();
    let still_shared = new_dir.join(unparked.file_name().unwrap());
    let check_replay = || {
        let roots = fixture.open();
        let vault = roots.vault().unwrap();
        assert!(vault.entry_kind_exact(&unparked).is_err());
        assert_eq!(
            vault.recovered_capture(&slot).unwrap(),
            Some(parked.clone())
        );
        assert_eq!(assert_retained(vault, &slot, &expected, b"edited"), parked);
        assert!(vault.recovered_capture(&unparked).unwrap().is_none());
        assert!(matches!(
            vault.clean_capture(&unparked, &unparked_stamp, || Ok(())).unwrap(),
            CaptureCleanup::Retained { path, parked: false } if path == fixture.vault.join(&unparked)
        ));
        assert_eq!(fs::read(&still_shared).unwrap(), b"still shared");
    };

    fs::write(&old_dir, b"unrelated file").unwrap();
    check_replay();
    assert_eq!(fs::read(&old_dir).unwrap(), b"unrelated file");

    #[cfg(unix)]
    {
        fs::remove_file(&old_dir).unwrap();
        // The target has the former basename and the exact shared inode. A
        // basename or content check alone would not reject this indirection.
        std::os::unix::fs::symlink(&new_dir, &old_dir).unwrap();
        check_replay();
        assert_eq!(fs::read_link(&old_dir).unwrap(), new_dir);

        if rustix::process::geteuid().as_raw() != 0 {
            use std::os::unix::fs::PermissionsExt;

            fs::remove_file(&old_dir).unwrap();
            fs::create_dir(&old_dir).unwrap();
            fs::set_permissions(&old_dir, fs::Permissions::from_mode(0o000)).unwrap();
            check_replay();
            fs::set_permissions(&old_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
}

fn assert_retained(vault: &VaultDir, slot: &Path, expected: &FileStamp, bytes: &[u8]) -> PathBuf {
    let cleanup = vault.clean_capture(slot, expected, || Ok(())).unwrap();
    let CaptureCleanup::Retained { path, .. } = cleanup else {
        panic!("unverified capture was removed");
    };
    assert!(path.is_absolute());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    path
}

#[cfg(target_os = "linux")]
#[test]
fn private_storage_checks_preserve_live_sqlite_record_locks() {
    use rustix::fs::{FlockOperation, fcntl_lock};
    use std::os::fd::AsRawFd;

    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fixture.write("sample.md", b"sample");
    let sample = vault
        .read(Path::new("sample.md"), 64)
        .unwrap()
        .unwrap()
        .stamp;
    let v1 = roots.data_root().root().join("v1");
    for name in super::roots::STORAGE_FILES {
        let file = File::create(v1.join(name)).unwrap();
        // Like SQLite, use process-associated fcntl locks, not flock.
        fcntl_lock(&file, FlockOperation::NonBlockingLockExclusive).unwrap();
        let fdinfo = format!("/proc/self/fdinfo/{}", file.as_raw_fd());
        let locked = || fs::read_to_string(&fdinfo).unwrap().contains("POSIX");
        assert!(locked(), "missing initial lock on {name}");
        roots.verify_current().unwrap();
        assert!(locked(), "revalidation released the lock on {name}");
        drop(fixture.open());
        assert!(locked(), "root opening released the lock on {name}");
        let alias = fixture.vault.join(NOTE);
        fs::hard_link(v1.join(name), &alias).unwrap();
        assert_eq!(
            vault.entry_kind_exact(path()).unwrap(),
            Some(EntryKind::File)
        );
        assert!(vault.matches_file_metadata(path(), &sample).is_err());
        assert!(
            locked(),
            "matches_file_metadata on a vault alias released the lock on {name}"
        );
        assert!(vault.read(path(), 64).is_err());
        assert!(
            locked(),
            "checking a vault alias released the lock on {name}"
        );
        fs::remove_file(alias).unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn replacing_a_checked_name_with_a_database_link_keeps_its_posix_lock() {
    use rustix::fs::{FlockOperation, fcntl_lock};
    use std::os::fd::AsRawFd;

    let fixture = Fixture::new();
    let roots = fixture.open();
    let database = roots.data_root().root().join("v1/canonical.sqlite");
    let file = File::create(&database).unwrap();
    fcntl_lock(&file, FlockOperation::NonBlockingLockExclusive).unwrap();
    let target = fixture.vault.join(NOTE);
    fs::write(&target, b"vault bytes").unwrap();

    let vault = roots.vault().unwrap();
    let mut checked =
        super::unix::open_observed_file_after_check(&vault.dir, OsStr::new(NOTE), || {
            fs::rename(&target, fixture.vault.join("original.md")).unwrap();
            fs::hard_link(&database, &target).unwrap();
        })
        .unwrap()
        .unwrap();
    let mut contents = Vec::new();
    checked.read_to_end(&mut contents).unwrap();
    assert_eq!(contents, b"vault bytes");
    assert!(!super::unix::still_names(&vault.dir, OsStr::new(NOTE), &checked).unwrap());
    drop(checked);
    let fdinfo = format!("/proc/self/fdinfo/{}", file.as_raw_fd());
    assert!(fs::read_to_string(fdinfo).unwrap().contains("POSIX"));
}

#[cfg(target_os = "linux")]
#[test]
fn name_too_long_is_a_local_path_error() {
    assert!(path_error(&io::Error::from_raw_os_error(
        libc::ENAMETOOLONG
    )));
}

#[cfg(unix)]
#[test]
fn private_storage_rejects_an_existing_v1_symlink() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let fixture = Fixture::new();
    fs::create_dir(fixture.data.root()).unwrap();
    fs::set_permissions(fixture.data.root(), fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&fixture.vault, fixture.data.root().join("v1")).unwrap();
    assert!(ValidatedRoots::open(&fixture.data, Some(&fixture.vault)).is_err());
    assert!(fs::read_dir(&fixture.vault).unwrap().next().is_none());
    assert!(!fixture.data.sidecar_lock().exists());
}

#[cfg(unix)]
#[test]
fn private_storage_rejects_symlinks_in_each_sqlite_entry() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let roots = fixture.open();
    let v1 = roots.data_root().root().join("v1");
    let outside = fixture.vault.join("existing");
    fs::write(&outside, b"original").unwrap();
    for name in super::roots::STORAGE_FILES {
        let path = v1.join(name);
        symlink(&outside, &path).unwrap();
        assert!(roots.verify_current().is_err(), "{name}");
        assert!(
            ValidatedRoots::open(&fixture.data, Some(&fixture.vault)).is_err(),
            "{name}"
        );
        fs::remove_file(path).unwrap();
    }
    assert_eq!(fs::read(&outside).unwrap(), b"original");
}

#[cfg(unix)]
#[test]
fn private_storage_rejects_hard_links_and_nonfiles() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let v1 = roots.data_root().root().join("v1");
    let outside = fixture.vault.join("external");
    fs::write(&outside, b"original").unwrap();
    let wal = v1.join("control.sqlite-wal");
    fs::hard_link(&outside, &wal).unwrap();
    assert!(roots.verify_current().is_err());
    fs::remove_file(wal).unwrap();
    let owner_lock = v1.join("canonical-owner.lock");
    fs::create_dir(&owner_lock).unwrap();
    assert!(roots.verify_current().is_err());
    fs::remove_dir(owner_lock).unwrap();
    assert!(roots.verify_current().is_ok());
    assert_eq!(fs::read(&outside).unwrap(), b"original");
}

#[cfg(windows)]
#[test]
fn windows_rejects_hard_links_even_when_the_alias_is_inside_the_vault() {
    let fixture = Fixture::new();
    let vault = fixture.open_vault();
    let secret = fixture.root.join("secret");
    fs::write(&secret, b"private").unwrap();
    fs::hard_link(&secret, fixture.vault.join("hard.md")).unwrap();
    assert!(vault.read(Path::new("hard.md"), 99).is_err());
    assert_eq!(fs::read(secret).unwrap(), b"private");
}

#[cfg(windows)]
#[test]
fn windows_private_directory_creation_fails_closed() {
    let fixture = Fixture::new();
    let vault = fixture.open_vault();
    fixture.write(NOTE, b"existing");
    assert_eq!(
        platform::create_private_dir(&vault.dir, OsStr::new("private"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    assert!(vault.create_dir_all(Path::new("../private")).is_err());
    assert!(!fixture.vault.join("private").exists());
    assert!(!fixture.root.join("private").exists());
    assert_eq!(fs::read(fixture.vault.join(NOTE)).unwrap(), b"existing");
}

#[cfg(windows)]
#[test]
fn windows_replacement_and_conversion_fail_closed() {
    let fixture = Fixture::new();
    let vault = fixture.open_vault();
    let slot = slot();
    fixture.write(NOTE, b"original");
    fs::write(fixture.vault.join(&slot), b"staged").unwrap();
    let expected = vault.read(path(), 32).unwrap().unwrap().stamp;
    let staged = vault.read(&slot, 32).unwrap().unwrap().stamp;

    assert_eq!(
        vault
            .publish(
                path(),
                &slot,
                Some(&expected),
                &staged,
                PublishMode::Regular
            )
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        vault.probe_conversion(path()).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(fs::read(fixture.vault.join(NOTE)).unwrap(), b"original");
    assert_eq!(fs::read(fixture.vault.join(&slot)).unwrap(), b"staged");
    assert!(vault.recovered_capture(&slot).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn entry_kind_exact_checks_special_entry_spelling_without_following() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    symlink(
        fixture.root.join("outside.md"),
        fixture.vault.join("Link.md"),
    )
    .unwrap();

    assert_eq!(
        vault.entry_kind_exact(Path::new("Link.md")).unwrap(),
        Some(EntryKind::Special)
    );
    assert_eq!(vault.entry_kind_exact(Path::new("link.md")).unwrap(), None);
}

#[cfg(windows)]
#[test]
fn windows_retains_a_shared_capture_when_private_creation_is_unavailable() {
    let fixture = Fixture::new();
    let vault = fixture.open_vault();
    let slot = slot();
    let full = fixture.vault.join(&slot);
    fs::write(&full, b"captured").unwrap();
    let stamp = vault.read(&slot, 32).unwrap().unwrap().stamp;
    assert_retained(&vault, &slot, &stamp, b"captured");
    assert!(vault.recovered_capture(&slot).unwrap().is_none());
    assert_eq!(fs::read(full).unwrap(), b"captured");
}

#[cfg(unix)]
#[test]
fn sticky_conversion_requires_directory_or_target_ownership() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fixture.write(NOTE, b"source");
    let (parent, name) = vault.parent(path()).unwrap();
    let uid = rustix::process::geteuid().as_raw();
    let other = uid ^ 1;
    platform::check_sticky_entry(&parent, name, other).unwrap();
    fs::set_permissions(&fixture.vault, fs::Permissions::from_mode(0o1777)).unwrap();
    vault.probe_conversion(path()).unwrap();
    assert_eq!(
        platform::check_sticky_entry(&parent, name, other)
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[cfg(target_os = "linux")]
#[test]
fn private_and_storage_dirs_enforce_posix_acl_via_kernel_xattrs() {
    use rustix::fs::{XattrFlags, removexattr, setxattr};
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let _roots = fixture.open();
    let target = fixture.data.root().join("acl-check");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    let dir = Dir::open_ambient_dir(&target, cap_std::ambient_authority()).unwrap();

    let encode = |entries: &[(u16, u16, u32)]| -> Vec<u8> {
        let mut acl = 2u32.to_le_bytes().to_vec();
        for &(tag, perm, id) in entries {
            acl.extend_from_slice(&tag.to_le_bytes());
            acl.extend_from_slice(&perm.to_le_bytes());
            acl.extend_from_slice(&id.to_le_bytes());
        }
        acl
    };

    let minimal = encode(&[
        (0x01, 7, u32::MAX),
        (0x04, 0, u32::MAX),
        (0x20, 0, u32::MAX),
    ]);
    match setxattr(
        &target,
        "system.posix_acl_access",
        &minimal,
        XattrFlags::empty(),
    ) {
        Err(rustix::io::Errno::OPNOTSUPP) => return,
        result => result.unwrap(),
    }
    platform::verify_private_dir(&dir).unwrap();
    platform::verify_storage_dir(&dir).unwrap();

    // A named user entry with zero mask leaves st_mode at 0700 while still
    // recording an extended ACL entry that must be rejected.
    let other_uid = rustix::process::geteuid().as_raw() ^ 1;
    let extended_access = encode(&[
        (0x01, 7, u32::MAX),
        (0x02, 4, other_uid),
        (0x04, 0, u32::MAX),
        (0x10, 0, u32::MAX),
        (0x20, 0, u32::MAX),
    ]);
    setxattr(
        &target,
        "system.posix_acl_access",
        &extended_access,
        XattrFlags::empty(),
    )
    .unwrap();
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        platform::verify_private_dir(&dir).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        platform::verify_storage_dir(&dir).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );

    // Restore minimal access ACL and attach a non-owner default ACL (mode stays 0700).
    setxattr(
        &target,
        "system.posix_acl_access",
        &minimal,
        XattrFlags::empty(),
    )
    .unwrap();
    let non_owner_default = encode(&[
        (0x01, 7, u32::MAX),
        (0x04, 5, u32::MAX),
        (0x20, 0, u32::MAX),
    ]);
    setxattr(
        &target,
        "system.posix_acl_default",
        &non_owner_default,
        XattrFlags::empty(),
    )
    .unwrap();
    assert_eq!(
        platform::verify_private_dir(&dir).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        platform::verify_storage_dir(&dir).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );

    removexattr(&target, "system.posix_acl_default").unwrap();
    platform::verify_private_dir(&dir).unwrap();
    platform::verify_storage_dir(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn matches_file_metadata_checks_exact_name_and_rejects_changes() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fs::create_dir(fixture.vault.join("Sub")).unwrap();
    fixture.write("Sub/Note.md", b"initial");
    let exact = Path::new("Sub/Note.md");
    let stamp = vault.read(exact, 64).unwrap().unwrap().stamp;

    assert!(vault.matches_file_metadata(exact, &stamp).unwrap());
    assert!(
        !vault
            .matches_file_metadata(Path::new("Sub/note.md"), &stamp)
            .unwrap()
    );
    assert!(
        !vault
            .matches_file_metadata(Path::new("sub/Note.md"), &stamp)
            .unwrap()
    );

    // Size change must return false.
    fixture.write("Sub/Note.md", b"initial-and-more");
    assert!(!vault.matches_file_metadata(exact, &stamp).unwrap());

    // Symlink at target must return false without following.
    let outside = fixture.root.join("outside.md");
    fs::write(&outside, b"initial").unwrap();
    fs::remove_file(fixture.vault.join(exact)).unwrap();
    symlink(&outside, fixture.vault.join(exact)).unwrap();
    assert!(!vault.matches_file_metadata(exact, &stamp).unwrap());
}

#[cfg(target_os = "linux")]
#[test]
fn matches_file_metadata_raced_to_database_link_keeps_posix_lock() {
    use rustix::fs::{FlockOperation, fcntl_lock};
    use std::os::fd::AsRawFd;

    let fixture = Fixture::new();
    let roots = fixture.open();
    let database = roots.data_root().root().join("v1/canonical.sqlite");
    let db_file = File::create(&database).unwrap();
    fcntl_lock(&db_file, FlockOperation::NonBlockingLockExclusive).unwrap();
    let fdinfo = format!("/proc/self/fdinfo/{}", db_file.as_raw_fd());
    assert!(fs::read_to_string(&fdinfo).unwrap().contains("POSIX"));

    let target = fixture.vault.join(NOTE);
    fs::write(&target, b"single-link note").unwrap();
    let vault = roots.vault().unwrap();
    let stamp = vault.read(path(), 64).unwrap().unwrap().stamp;

    // Swap the single-link regular file to a hard link of canonical.sqlite
    // after symlink_metadata passes and right before open_with.
    let result = vault.matches_file_metadata_with_hooks(
        path(),
        &stamp,
        || {
            fs::rename(&target, fixture.vault.join("original.md")).unwrap();
            fs::hard_link(&database, &target).unwrap();
        },
        || {},
    );
    assert!(
        result.is_err(),
        "hard-linked database substitute must be rejected"
    );
    assert!(
        fs::read_to_string(&fdinfo).unwrap().contains("POSIX"),
        "O_PATH open in matches_file_metadata must not release SQLite POSIX locks on close"
    );
}

#[cfg(unix)]
#[test]
fn matches_file_metadata_rejects_file_renamed_after_open() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    fs::create_dir(fixture.vault.join("Sub")).unwrap();
    fixture.write("Sub/Note.md", b"unchanged");
    let exact = Path::new("Sub/Note.md");
    let stamp = vault.read(exact, 64).unwrap().unwrap().stamp;

    // Rename the file after open_with while keeping the exact same inode, size, and mtime.
    let matched = vault
        .matches_file_metadata_with_hooks(
            exact,
            &stamp,
            || {},
            || {
                fs::rename(
                    fixture.vault.join("Sub/Note.md"),
                    fixture.vault.join("Sub/Renamed.md"),
                )
                .unwrap();
            },
        )
        .unwrap();
    assert!(
        !matched,
        "file renamed away after open must fail file_name_matches / still_names"
    );
}

pub(crate) fn oversized_slot_target() -> PathBuf {
    // The target is 32,716 bytes, but its sibling with a 64-digit ID needs 32,792.
    let mut path: PathBuf = std::iter::repeat_n("a".repeat(231), 141).collect();
    path.push("x.md");
    assert_eq!(path.as_os_str().len(), 32_716);
    assert!(validate_relative_path(&path).is_ok());
    path
}

#[test]
fn operation_slot_and_publication_path_reject_oversized_stage_slot() {
    let fixture = Fixture::new();
    #[cfg(unix)]
    let roots = fixture.open();
    #[cfg(unix)]
    let vault = roots.vault().unwrap();
    #[cfg(windows)]
    let vault = fixture.open_vault();
    let path = oversized_slot_target();
    assert!(VaultDir::operation_slot(&path, &"0".repeat(64)).is_err());
    let err = vault.validate_publication_path(&path).unwrap_err();
    assert!(err.raw_os_error().is_none());
    assert_eq!(err.kind(), io::ErrorKind::InvalidFilename);
}

#[cfg(unix)]
pub(crate) fn target_near_path_max(root: &Path, prefix: &str) -> PathBuf {
    // Leave room for the note but not its 80-byte staging name.
    let mut path = PathBuf::from(prefix);
    let limit = libc::PATH_MAX as usize - root.as_os_str().len() - 1;
    while path.as_os_str().len() < limit - 64 {
        let remaining = limit - 64 - path.as_os_str().len();
        path.push("d".repeat(remaining.saturating_sub(1).clamp(1, 200)));
    }
    path.push("x.md");
    assert!(validate_relative_path(&path).is_ok());
    assert!(path.parent().unwrap().components().count() <= notarium_core::model::MAX_FOLDER_DEPTH);
    assert!(path.as_os_str().len() < limit);
    path
}

#[cfg(unix)]
#[test]
fn withdrawal_rejects_an_unreadable_stage_before_renaming_the_target() {
    let fixture = Fixture::new();
    let roots = fixture.open();
    let vault = roots.vault().unwrap();
    let target = target_near_path_max(&fixture.vault, "notes");
    let slot = VaultDir::operation_slot(&target, &"0".repeat(64)).unwrap();
    let parent = target.parent().unwrap();
    fs::create_dir_all(fixture.vault.join(parent)).unwrap();
    fs::write(fixture.vault.join(&target), b"keep").unwrap();
    let original = vault.read(&target, 16).unwrap().unwrap();
    let err = vault.withdraw(&target, &slot, &original.stamp).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ENAMETOOLONG));
    let dir = vault.open_dir(parent).unwrap();
    assert_eq!(
        dir.read(target.file_name().unwrap()).unwrap(),
        original.bytes
    );
    assert_eq!(
        dir.symlink_metadata(slot.file_name().unwrap())
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
}

#[cfg(unix)]
#[test]
fn prepared_generation_dir_cleanup_refuses_swapped_inode() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let roots = fixture.open();
    let space_dir = "vault-notes-swaptest".to_owned();
    let gen_dir = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned();
    let prepared = super::PreparedGenerationDir::prepare(
        roots.private_dir(),
        space_dir.clone(),
        gen_dir.clone(),
    )
    .unwrap();
    let gen_path = fixture.data.root().join(&space_dir).join(&gen_dir);
    assert!(gen_path.is_dir());

    // Replace the generation directory with a brand-new empty directory at the
    // exact same path (different inode). cleanup_empty must refuse to delete it.
    let backup = fixture.data.root().join(&space_dir).join("moved-orig");
    fs::rename(&gen_path, &backup).unwrap();
    fs::create_dir(&gen_path).unwrap();
    fs::set_permissions(&gen_path, fs::Permissions::from_mode(0o700)).unwrap();

    prepared.cleanup_empty(roots.private_dir());
    assert!(
        gen_path.is_dir(),
        "cleanup_empty must never delete a directory whose inode changed"
    );

    // Restoring the original inode (even with widened mode 0755) allows cleanup_empty
    // to remove our own empty directory cleanly.
    fs::remove_dir(&gen_path).unwrap();
    fs::rename(&backup, &gen_path).unwrap();
    fs::set_permissions(&gen_path, fs::Permissions::from_mode(0o755)).unwrap();
    prepared.cleanup_empty(roots.private_dir());
    assert!(
        !gen_path.exists(),
        "cleanup_empty must remove the original self-created directory even after mode drift"
    );
}
