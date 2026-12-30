use super::*;

#[test]
fn historical_parent_windows_cover_moves_between_unchanged_leaf_revisions() {
    let id = |n: usize| FolderId::from_bytes((n as u128 + 1).to_be_bytes());
    let cancel = Cancellation::default();
    let (parent, leaf) = (MAX_FOLDER_DEPTH, MAX_FOLDER_DEPTH + 1);
    for (destination, service, leave, valid) in [
        (parent - 2, false, false, true),
        (parent - 1, false, false, false),
        (parent - 1, false, true, true),
        (1, true, false, false),
        (0, true, false, true),
    ] {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE edges(space TEXT, id TEXT, cut INTEGER, metadata BLOB, PRIMARY KEY(space,id,cut))").unwrap();
        let mut edges = Vec::new();
        let mut add = |n, parent: Option<usize>, cut| {
            let name = if service && n == 1 {
                ".abilities"
            } else {
                "root"
            };
            let folder = FolderRevisionMetadata {
                confirmation: None,
                folder_id: id(n),
                parent_folder_id: parent.map(id),
                is_root: n == 0,
                slug: name.into(),
                slug_fold: name.into(),
                display_name: "/".into(),
                is_project: n == leaf,
                project_slug: (n == leaf).then(|| "leaf".into()),
                project_archived: false,
                root_project_display_name: None,
                description: None,
                cover_note_id: None,
                write_locked: false,
                lifecycle: Lifecycle::Active,
            };
            let payload =
                RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Folder(folder.clone()))
                    .encode()
                    .unwrap();
            db.execute(
                "INSERT INTO edges VALUES ('s',?1,?2,?3)",
                params![id(n).as_str(), cut, payload],
            )
            .unwrap();
            edges.push((cut, folder));
        };
        add(0, None, 0);
        for n in 1..parent {
            add(n, Some(n - 1), n as i64);
        }
        add(parent, Some(0), 256);
        add(leaf, Some(parent), 257);
        if leave {
            add(leaf, Some(0), 258);
        }
        add(parent, Some(destination), 259);
        add(parent, Some(0), 260);
        let mut stmt = db
            .prepare(
                "SELECT metadata,cut,(SELECT min(cut) FROM edges WHERE space=?1 AND id=?2 AND cut>?3)
            FROM edges WHERE space=?1 AND id=?2 AND cut<=?3 ORDER BY cut DESC LIMIT 1",
            )
            .unwrap();
        assert_eq!(
            check_parent_chain(
                &mut stmt,
                "s",
                id(leaf).as_str(),
                257,
                Placement::Folder,
                &mut Coverage::default(),
                &cancel
            )
            .is_ok(),
            valid
        );
        assert!(
            check_parent_chain(
                &mut stmt,
                "s",
                id(parent).as_str(),
                258,
                Placement::Project,
                &mut Coverage::default(),
                &cancel
            )
            .is_err()
        );
        assert!(
            check_parent_chain(
                &mut stmt,
                "s",
                id(leaf).as_str(),
                258,
                Placement::Project,
                &mut Coverage::default(),
                &cancel
            )
            .is_ok()
        );
        for reverse in [false, true] {
            let mut history = HistoricalParents::default();
            if reverse {
                edges.reverse();
            }
            for (cut, folder) in &edges {
                history.observe("s", (*cut, *cut), folder).unwrap();
            }
            history.require("s", id(leaf).as_str(), 257, Placement::Folder);
            history.require("s", id(parent).as_str(), 258, Placement::Document);
            history.require("s", id(parent).as_str(), 260, Placement::Document);
            assert_eq!(
                history.verify(&cancel).is_ok(),
                valid,
                "reverse {reverse}, destination {destination}"
            );
        }
    }
}

#[test]
fn historical_parent_windows_batch_long_unordered_histories() {
    let (a, b, folder, leaf) = ("a", "b", "ancestor", "leaf");
    let id = |name: &str| node_key("s", name);
    let edge = |parent: Option<&str>, project| Edge {
        parent: parent.map(id),
        project,
        name: FolderName::Ordinary,
    };
    for bad in [None, Some(3), Some(2052), Some(4102)] {
        let mut history = HistoricalParents::default();
        history.require("s", leaf, 2, Placement::Folder);
        for cut in (1..=4106).rev() {
            let parent = if Some(cut) == bad {
                leaf
            } else if cut % 2 == 0 {
                a
            } else {
                b
            };
            history
                .record(id(folder), (cut, cut), edge(Some(parent), true))
                .unwrap();
        }
        history
            .record(id(leaf), (2, 2), edge(Some(folder), true))
            .unwrap();
        history.record(id(a), (0, 0), edge(None, true)).unwrap();
        history.record(id(b), (0, 0), edge(None, true)).unwrap();
        assert_eq!(
            history.verify(&Cancellation::default()).is_ok(),
            bad.is_none()
        );
    }
    let mut history = HistoricalParents::default();
    history.record(id(a), (1, 1), edge(None, true)).unwrap();
    history.record(id(a), (0, 0), edge(None, false)).unwrap();
    for (cut, valid) in [(1, true), (2, true), (0, false)] {
        let mut next = HistoricalParents::default();
        history.require("s", a, cut, Placement::Project);
        assert_eq!(history.verify(&Cancellation::default()).is_ok(), valid);
        next.reuse(history.verified_index());
        history = next;
    }
}

#[test]
fn historical_parent_windows_share_long_histories_across_depths() {
    let cancel = Cancellation::default();
    let mut proofs = Proofs::default();
    let mut reads = 0;
    let project = MAX_FOLDER_DEPTH / 2;
    let last = MAX_KEYS_PER_PARTITION as i64;
    // 257 folders, then 130,816 flips of the archive bit on the middle
    // project. No leaf has its own new revision during those flips.
    for node in project + 1..=MAX_FOLDER_DEPTH {
        verify_path(
            &node,
            node as i64,
            Placement::Folder,
            &mut proofs,
            &cancel,
            |&n, cut| {
                reads += 1;
                let (start, end) = if n != project || cut >= last {
                    (if n == project { last } else { n as i64 }, i64::MAX)
                } else {
                    (cut, cut.max(MAX_FOLDER_DEPTH as i64))
                };
                Ok((
                    Edge {
                        parent: n.checked_sub(1),
                        project: n == project,
                        name: FolderName::Ordinary,
                    },
                    start,
                    end,
                ))
            },
        )
        .unwrap();
    }
    assert!(
        reads <= MAX_KEYS_PER_PARTITION + MAX_FOLDER_DEPTH * 2,
        "{reads} lookups"
    );
}

#[test]
fn historical_parent_windows_keep_prefixes_and_shorter_suffixes() {
    let cancel = Cancellation::default();
    let mut proofs = Proofs::default();
    let mut reads = 0;
    // The parent moves from depth 255 to depth 1, then changes its
    // archive flag repeatedly. Only a suffix allows grandchildren.
    let mut check = |node, at| {
        verify_path(
            &node,
            at,
            Placement::Folder,
            &mut proofs,
            &cancel,
            |&id, cut| {
                reads += 1;
                let (parent, start, end) = match id {
                    0 => (None, 0, i64::MAX),
                    255 if cut >= 1000 => (
                        Some(0),
                        if cut < 5000 { cut } else { 5000 },
                        if cut < 5000 { cut } else { i64::MAX },
                    ),
                    255 => (Some(254), 0, 999),
                    256..=383 => (Some(255), 0, i64::MAX),
                    384..=511 => (Some(id - 128), 0, i64::MAX),
                    _ => (Some(id - 1), 0, i64::MAX),
                };
                Ok((
                    Edge {
                        parent,
                        project: id == 255,
                        name: FolderName::Ordinary,
                    },
                    start,
                    end,
                ))
            },
        )
    };
    for n in 256..384 {
        check(n, n).unwrap();
    }
    for n in 384..512 {
        check(n, n + 1000).unwrap();
    }
    assert!(check(384, 999).is_err());
    assert!(reads < 10000, "{reads} lookups");

    let mut proofs = Proofs::default();
    let mut reads = 0;
    // Read each child's two revisions consecutively. A later revision
    // must not replace the overlapping proof for the previous one.
    for n in 1..=1024 {
        for at in [n, 2048 + n] {
            verify_path(
                &n,
                at,
                Placement::Folder,
                &mut proofs,
                &cancel,
                |&id, cut| {
                    reads += 1;
                    let (start, end) = if id == 0 {
                        match cut {
                            ..=2047 => (cut, cut.max(1024)),
                            2048..=4095 => (cut, cut.max(3072)),
                            _ => (4096, i64::MAX),
                        }
                    } else if cut < 2048 + id {
                        (id, 2047 + id)
                    } else {
                        (2048 + id, i64::MAX)
                    };
                    Ok((
                        Edge {
                            parent: (id != 0).then_some(0),
                            project: id == 0,
                            name: FolderName::Ordinary,
                        },
                        start,
                        end,
                    ))
                },
            )
            .unwrap();
        }
    }
    assert!(reads < 6000, "{reads} lookups");
}

#[test]
fn folder_tree_accepts_root_and_nested_projects_but_rejects_cycles_and_excess_depth() {
    let db = trusted(true).unwrap();
    db.pragma_update(None, "foreign_keys", false).unwrap();
    let insert_folder = |id: &str, parent: Option<&str>, is_root: i64, is_project: i64| {
        let pslug = (is_project == 1).then_some(id);
        let marked = (is_project == 1).then_some(1_i64);
        db.execute(
            "INSERT INTO folder_heads
                (space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,display_name,
                 is_project,project_slug,project_slug_fold,project_marked_seq,lifecycle_state,rev_seq,head_rev_id,
                 created_seq,updated_seq,updated_at_sec,updated_at_nsec)
             VALUES('s',?1,?2,?3,?1,?1,?1,?4,?5,?5,?6,'active',0,'rev',0,0,0,0)",
            rusqlite::params![id, parent, is_root, is_project, pslug, marked],
        )
        .unwrap();
    };
    db.execute(
        "INSERT INTO spaces
            (space_id,history_incarnation,slug,slug_fold,space_kind,root_folder_id,owner_id,
             lifecycle_state,active_epoch,last_seq,erasure_batch_seq,settings_json,
             created_at_sec,created_at_nsec)
         VALUES('s',zeroblob(16),'s','s','personal','root','owner','active',1,0,0,'{}',0,0)",
        [],
    )
    .unwrap();
    insert_folder("root", None, 1, 0);
    // Valid chain of depth MAX_FOLDER_DEPTH (256 hops from root).
    let mut prev = "root".to_owned();
    for depth in 1..=MAX_FOLDER_DEPTH {
        let next = format!("f{depth:03}");
        insert_folder(&next, Some(&prev), 0, i64::from(depth == 1));
        prev = next;
    }
    check_both(
        &db,
        true,
        "depth == MAX_FOLDER_DEPTH with root-child project",
    );

    // Depth MAX_FOLDER_DEPTH + 1 (257) must fail.
    db.execute_batch("SAVEPOINT deep").unwrap();
    insert_folder("too_deep", Some(&prev), 0, 0);
    check_both(&db, false, "depth == MAX_FOLDER_DEPTH + 1");
    db.execute_batch("ROLLBACK TO deep; RELEASE deep").unwrap();

    // 2-node cycle A <-> B must fail.
    db.execute_batch("SAVEPOINT cycle2").unwrap();
    insert_folder("cyc_a", Some("cyc_b"), 0, 0);
    insert_folder("cyc_b", Some("cyc_a"), 0, 0);
    check_both(&db, false, "two-node cycle A <-> B");
    db.execute_batch("ROLLBACK TO cycle2; RELEASE cycle2")
        .unwrap();

    db.execute_batch(
        "SAVEPOINT detached;
         UPDATE folder_heads SET parent_folder_id='missing' WHERE folder_id='f002';",
    )
    .unwrap();
    check_both(&db, false, "detached project subtree");
    db.execute_batch("ROLLBACK TO detached; RELEASE detached")
        .unwrap();

    db.execute_batch(
        "UPDATE folder_heads SET is_project=1,project_slug=folder_id,project_slug_fold=folder_id,project_marked_seq=1
         WHERE folder_id IN ('root','f002','f256');",
    )
    .unwrap();
    check_both(&db, true, "root and nested projects at the depth limit");
    db.execute_batch("UPDATE folder_heads SET project_archived=1 WHERE folder_id='f002'")
        .unwrap();
    check_both(&db, true, "independent archive state");
    db.execute_batch("UPDATE folder_heads SET slug_fold='.abilities' WHERE folder_id='f003'")
        .unwrap();
    check_both(&db, false, "project in a service subtree");
}

fn rows(db: &Connection, table: &str) -> Vec<Vec<PostgresSpoolValue>> {
    use PostgresSpoolValue::{Bytes, Int, Null, Text};
    let mut statement = db
        .prepare(&format!("SELECT * FROM {table} ORDER BY 1,2"))
        .unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| {
            Ok((0..columns)
                .map(|i| match row.get_ref(i).unwrap() {
                    ValueRef::Null => Null,
                    ValueRef::Integer(n) => Int(n),
                    ValueRef::Text(s) => Text(std::str::from_utf8(s).unwrap().to_owned()),
                    ValueRef::Blob(b) => Bytes(b.to_vec()),
                    ValueRef::Real(_) => unreachable!(),
                })
                .collect())
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

// Feed the same rows to both structural validators. Isolate these checks
// from CAS, history and command witnesses, tested on full paired archives.
fn check_both(db: &Connection, valid: bool, case: &str) {
    let cancel = Cancellation::default();
    let local =
        sqlite_note_heads(db, &cancel).and_then(|_| sqlite_folder_tree_and_covers(db, &cancel));
    assert_eq!(local.is_ok(), valid, "SQLite {case}: {local:?}");
    let spaces = rows(db, "spaces");
    let folders = rows(db, "folder_heads");
    let notes = rows(db, "note_heads");
    let fences = rows(db, "revision_purge_fences");
    for force_replay in [false, true] {
        let spool = Relations::default().verify(&cancel, |partition| {
            if partition.replay == ReplayMode::FolderTree {
                for row in &folders {
                    partition.folder_replay_row(row)?;
                }
                return Ok(());
            }
            if force_replay && partition.bits == 0 {
                partition.full = true;
                return Ok(());
            }
            partition.history.folders.known_complete = !force_replay;
            for row in &spaces {
                partition.check_cut("spaces", row)?;
            }
            for row in &folders {
                partition.project_references("folder_heads", row)?;
            }
            for row in &notes {
                partition.project_references("note_heads", row)?;
                if SpoolRow(row).text(const { col("note_heads", "lifecycle_state") })? == "purged" {
                    partition.record_blob_owners("note_heads", row, None)?;
                }
            }
            for row in &fences {
                partition.record_blob_owners("revision_purge_fences", row, None)?;
            }
            Ok(())
        });
        assert_eq!(
            spool.is_ok(),
            valid,
            "PG spool (replay={force_replay}) {case}: {:?}",
            spool.err()
        );
    }
}

fn service_folders() -> Connection {
    let db = trusted(true).unwrap();
    db.execute_batch(
        "INSERT INTO spaces VALUES('sp_00000000000000000000000000000001',zeroblob(16),'fld_00000000000000000000000000000001','s','s','personal','principal_00000000000000000000000000000001','active',1,0,0,'{}',0,0);
         INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,display_name,
             is_project,project_slug,project_slug_fold,project_marked_seq,lifecycle_state,rev_seq,head_rev_id,
             created_seq,updated_seq,updated_at_sec,updated_at_nsec)
         VALUES ('sp_00000000000000000000000000000001','fld_00000000000000000000000000000001',NULL,1,'root','root','/',1,'home','home',1,'active',0,'rev_00000000000000000000000000000001',0,0,0,0),
                ('sp_00000000000000000000000000000001','fld_00000000000000000000000000000002','fld_00000000000000000000000000000001',0,'team','team','Team',0,NULL,NULL,NULL,'active',0,'rev_00000000000000000000000000000001',0,0,0,0),
                ('sp_00000000000000000000000000000001','fld_00000000000000000000000000000003','fld_00000000000000000000000000000002',0,'docs','docs','Docs',1,'con','con',1,'active',0,'rev_00000000000000000000000000000001',0,0,0,0),
                ('sp_00000000000000000000000000000001','fld_00000000000000000000000000000011','fld_00000000000000000000000000000001',0,'.abilities','.abilities','a',0,NULL,NULL,NULL,'active',0,'rev_00000000000000000000000000000001',0,0,0,0),
                ('sp_00000000000000000000000000000001','fld_00000000000000000000000000000012','fld_00000000000000000000000000000001',0,'.project-abilities','.project-abilities','b',0,NULL,NULL,NULL,'active',0,'rev_00000000000000000000000000000001',0,0,0,0),
                ('sp_00000000000000000000000000000001','fld_00000000000000000000000000000013','fld_00000000000000000000000000000003',0,'.abilities','.abilities','c',0,NULL,NULL,NULL,'active',0,'rev_00000000000000000000000000000001',0,0,0,0);"
    ).unwrap();
    db
}

#[test]
fn projects_cannot_claim_instance_or_reserved_paths() {
    let db = service_folders();
    check_both(
        &db,
        true,
        "separate Space, root project and nested project directories",
    );
    for change in [
        "UPDATE spaces SET space_kind='instance'",
        "UPDATE folder_heads SET is_project=0,project_slug=NULL,project_slug_fold=NULL,project_marked_seq=NULL WHERE is_root=1",
        "UPDATE folder_heads SET is_project=1,project_slug='x',project_slug_fold='x',project_marked_seq=1 WHERE folder_id='fld_00000000000000000000000000000011'",
        "UPDATE folder_heads SET is_project=1,project_slug='x',project_slug_fold='x',project_marked_seq=1 WHERE folder_id='fld_00000000000000000000000000000012'",
        "UPDATE folder_heads SET is_project=1,project_slug='x',project_slug_fold='x',project_marked_seq=1 WHERE folder_id='fld_00000000000000000000000000000013'",
        "UPDATE folder_heads SET parent_folder_id='fld_00000000000000000000000000000011' WHERE folder_id='fld_00000000000000000000000000000002'",
    ] {
        db.execute_batch("SAVEPOINT change").unwrap();
        assert_eq!(db.execute(change, []).unwrap(), 1);
        check_both(&db, false, change);
        db.execute_batch("ROLLBACK TO change; RELEASE change")
            .unwrap();
    }
}

#[test]
fn separate_ability_limits_use_active_skills_in_each_structural_directory() {
    let db = service_folders();
    let cap = MAX_ABILITIES_PER_FOLDER;
    db.execute(
        "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<?1)
         INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,
             head_rev_id,content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,
             created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
         SELECT 'sp_00000000000000000000000000000001','nt_'||substr(folder_id,35,2)||printf('%030x',i),folder_id,'skill-'||i,'skill-'||i,'','','skill',
                'rev_00000000000000000000000000000001',zeroblob(32),0,'active',1,1,0,0,0,0,'principal_00000000000000000000000000000001'
         FROM folder_heads, seq WHERE folder_id IN ('fld_00000000000000000000000000000011','fld_00000000000000000000000000000012','fld_00000000000000000000000000000013')",
         [cap as i64]
    ).unwrap();
    db.execute_batch(
        "INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,
             head_rev_id,content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,
             created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
         VALUES('sp_00000000000000000000000000000001','nt_0000000000000000000000000000ff01','fld_00000000000000000000000000000013','purged-nt_0000000000000000000000000000ff01','purged-nt_0000000000000000000000000000ff01','','','skill',
                'rev_00000000000000000000000000000002',NULL,0,'purged',1,1,0,0,0,0,'principal_00000000000000000000000000000001');
         INSERT INTO revision_purge_fences VALUES('sp_00000000000000000000000000000001',zeroblob(16),'nt_0000000000000000000000000000ff01',1,'purged',NULL,0,0,0);"
    ).unwrap();
    check_both(
        &db,
        true,
        "512 active in each directory and one purged skill",
    );
    db.execute("UPDATE revision_purge_fences SET was_project_memory=1", [])
        .unwrap();
    check_both(
        &db,
        false,
        "a purged skill cannot carry a project memory fence",
    );
    db.execute_batch(
        "DELETE FROM revision_purge_fences;
         UPDATE note_heads SET lifecycle_state='active',slug='extra',slug_fold='extra',content_blake3=zeroblob(32)
         WHERE note_id='nt_0000000000000000000000000000ff01';"
    ).unwrap();
    for dir in [
        "fld_00000000000000000000000000000011",
        "fld_00000000000000000000000000000012",
        "fld_00000000000000000000000000000013",
    ] {
        db.execute(
            "UPDATE note_heads SET parent_folder_id=?1 WHERE note_id='nt_0000000000000000000000000000ff01'",
            [dir],
        )
        .unwrap();
        check_both(&db, false, dir);
    }
    db.execute_batch("UPDATE folder_heads SET is_project=0,project_slug=NULL,project_slug_fold=NULL,project_marked_seq=NULL WHERE folder_id='fld_00000000000000000000000000000003'").unwrap();
    check_both(&db, true, "ordinary directory below an unmarked folder");
}

#[test]
fn trashed_ability_directories_enforce_active_skill_limit() {
    let db = service_folders();
    let cap = MAX_ABILITIES_PER_FOLDER;
    db.execute(
        "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<?1)
         INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,
             head_rev_id,content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,
             created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
         SELECT 'sp_00000000000000000000000000000001','nt_'||substr(folder_id,35,2)||printf('%030x',i),folder_id,'skill-'||i,'skill-'||i,'','','skill',
                'rev_00000000000000000000000000000001',zeroblob(32),0,'active',1,1,0,0,0,0,'principal_00000000000000000000000000000001'
         FROM folder_heads, seq WHERE folder_id IN ('fld_00000000000000000000000000000011','fld_00000000000000000000000000000012','fld_00000000000000000000000000000013')",
        [cap as i64],
    )
    .unwrap();
    db.execute_batch(
        "UPDATE folder_heads SET lifecycle_state='trashed'
         WHERE folder_id IN ('fld_00000000000000000000000000000011','fld_00000000000000000000000000000012','fld_00000000000000000000000000000013');",
    )
    .unwrap();
    check_both(
        &db,
        true,
        "512 active skills inside each trashed structural ability directory",
    );
    db.execute_batch(
        "INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,
             head_rev_id,content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,
             created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
         VALUES('sp_00000000000000000000000000000001','nt_0000000000000000000000000000ff02','fld_00000000000000000000000000000013','extra','extra','','','skill',
                'rev_00000000000000000000000000000002',zeroblob(32),0,'active',1,1,0,0,0,0,'principal_00000000000000000000000000000001');",
    )
    .unwrap();
    for dir in [
        "fld_00000000000000000000000000000011",
        "fld_00000000000000000000000000000012",
        "fld_00000000000000000000000000000013",
    ] {
        db.execute(
            "UPDATE note_heads SET parent_folder_id=?1 WHERE note_id='nt_0000000000000000000000000000ff02'",
            [dir],
        )
        .unwrap();
        check_both(&db, false, dir);
    }
    // Also reject when the owning nested project itself is trashed (non-purged).
    db.execute_batch(
        "UPDATE folder_heads SET lifecycle_state='trashed' WHERE folder_id='fld_00000000000000000000000000000003';",
    )
    .unwrap();
    check_both(
        &db,
        false,
        "trashed project with 513 active skills in trashed .abilities",
    );
    // An ordinary unmarked folder still allows >512 skills in a non-structural folder.
    db.execute_batch(
        "UPDATE folder_heads SET is_project=0,project_slug=NULL,project_slug_fold=NULL,project_marked_seq=NULL WHERE folder_id='fld_00000000000000000000000000000003';",
    )
    .unwrap();
    check_both(
        &db,
        true,
        "trashed ordinary .abilities below an unmarked folder",
    );
}

#[test]
fn project_memory_requires_a_project_even_when_the_parent_exists() {
    let db = service_folders();
    db.execute_batch(
        "INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,
             head_rev_id,content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,
             created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id,
             memory_slot_kind,memory_slot_owner,memory_slot_category)
         VALUES('sp_00000000000000000000000000000001','nt_0000000000000000000000000000ee01','fld_00000000000000000000000000000003','memo','memo','','','agent-memory',
                'rev_00000000000000000000000000000001',zeroblob(32),0,'active',1,1,0,0,0,0,'principal_00000000000000000000000000000001',
                'project','fld_00000000000000000000000000000003','memo');"
    ).unwrap();
    check_both(&db, true, "project owns the slot");
    db.execute_batch(
        "UPDATE folder_heads SET is_project=0,project_slug=NULL,project_slug_fold=NULL,project_marked_seq=NULL
                      WHERE folder_id='fld_00000000000000000000000000000003'",
    )
    .unwrap();
    check_both(&db, false, "ordinary folder cannot own the slot");
}

#[test]
fn portable_physical_namespace_rejects_active_md_folder_colliding_with_active_note() {
    let db = service_folders();
    db.execute_batch(
        "INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,display_name,
             is_project,lifecycle_state,rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
         VALUES('sp_00000000000000000000000000000001','fld_0000000000000000000000000000aa01','fld_00000000000000000000000000000001',0,'guide','guide','guide',0,'active',1,'rev_00000000000000000000000000000001',1,1,0,0);
         INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,
             head_rev_id,content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,
             created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
         VALUES('sp_00000000000000000000000000000001','nt_0000000000000000000000000000aa01','fld_00000000000000000000000000000001','guide','guide','','','user-doc',
                'rev_00000000000000000000000000000001',zeroblob(32),0,'active',1,1,0,0,0,0,'principal_00000000000000000000000000000001');",
    )
    .unwrap();
    check_both(&db, true, "folder 'guide' and note 'guide' coexist cleanly");
    db.execute_batch(
        "UPDATE folder_heads SET slug='guide.md', slug_fold='guide.md'
         WHERE folder_id='fld_0000000000000000000000000000aa01'",
    )
    .unwrap();
    check_both(
        &db,
        false,
        "active folder 'guide.md' cannot coexist with active note 'guide'",
    );
    db.execute_batch(
        "UPDATE folder_heads SET lifecycle_state='trashed'
         WHERE folder_id='fld_0000000000000000000000000000aa01'",
    )
    .unwrap();
    check_both(
        &db,
        true,
        "trashed folder 'guide.md' can coexist with active note 'guide'",
    );
}

#[test]
fn memory_revision_checks_identity_even_when_the_head_agrees() {
    use notarium_core::{ids::SpaceId, model::FolderRef};

    let space = SpaceId::from_bytes([1; 16]);
    let owner = PrincipalId::from_bytes([2; 16]);
    let root = FolderId::from_bytes([3; 16]);
    let identity = SpaceIdentity::canonical("personal", owner.as_str()).unwrap();
    let valid = |note: &NoteRevisionMetadata, identity| {
        check_note_revision(
            note,
            space.as_str(),
            note.parent_folder_id == root,
            identity,
        )
        .is_ok()
    };
    for target in [
        MemoryTarget::User {
            owner: owner.clone(),
        },
        MemoryTarget::Project {
            folder: FolderRef {
                space_id: space.clone(),
                folder_id: root.clone(),
            },
        },
    ] {
        let binding = MemorySlotBinding {
            target,
            category: "decisions".into(),
        };
        let note = NoteRevisionMetadata {
            folder_page: false,
            note_id: notarium_canonical::fixed_note_id(&binding.target, &binding.category).unwrap(),
            parent_folder_id: root.clone(),
            is_root_child: true,
            slug: "memo".into(),
            slug_fold: "memo".into(),
            title: String::new(),
            doc_class: DocClass::AgentMemory,
            memory_slot: Some(binding),
            lifecycle: Lifecycle::Trashed,
            visibility_mask: 0,
            byte_size: 0,
            content_digest: None,
            schema_revision: None,
            raw_fields: None,
            evaluated_fields: BTreeMap::new(),
            diagnostics: Vec::new(),
            logical_updated_at: None,
        };
        assert!(valid(&note, identity));
        assert!(!valid(&note, SpaceIdentity::Instance));
        if !note.memory_slot.as_ref().unwrap().is_project() {
            let other = SpaceIdentity::canonical("personal", "other").unwrap();
            assert!(!valid(&note, other));
            assert!(!valid(&note, SpaceIdentity::Shared));
        } else {
            let other = SpaceId::from_bytes([6; 16]);
            assert!(
                check_note_revision(&note, other.as_str(), true, SpaceIdentity::Shared).is_err()
            );
        }
        let mut plain = note.clone();
        plain.memory_slot = None;
        plain.doc_class = DocClass::UserDoc;
        assert!(valid(&plain, identity));
        plain.is_root_child = false;
        assert!(!valid(&plain, identity));
        let mut edited = note.clone();
        edited.parent_folder_id = FolderId::from_bytes([4; 16]);
        edited.is_root_child = false;
        assert!(!valid(&edited, identity));
        let mut edited = note.clone();
        edited.memory_slot.as_mut().unwrap().category = "other".into();
        assert!(!valid(&edited, identity));
        let mut edited = note.clone();
        edited.doc_class = DocClass::UserDoc;
        assert!(!valid(&edited, identity));
        let mut edited = note;
        edited.lifecycle = Lifecycle::Purged;
        assert!(!valid(&edited, identity));
    }
}

#[test]
fn verify_path_height_ladder_avoids_quadratic_rewalks() {
    let cancel = Cancellation::default();
    let mut proofs = Proofs::default();
    let mut reads = 0usize;
    let moves = 200_i64;
    // Nodes 0..=254 form a static depth-254 chain.
    // Node 255 alternates every cut between parent 254 (height 255) and parent 0 (height 1)
    // for `moves` cuts, then settles at parent 0 for `[moves, i64::MAX]`.
    // 255 children (ids 300..555) query node 255 across various cut ranges.
    let mut check = |node: usize, at: i64| {
        verify_path(
            &node,
            at,
            Placement::Folder,
            &mut proofs,
            &cancel,
            |&id, cut| {
                reads += 1;
                let (parent, start, end) = match id {
                    0 => (None, 0, i64::MAX),
                    1..=254 => (Some(id - 1), 0, i64::MAX),
                    255 => {
                        if cut < moves {
                            let p = if cut % 2 == 0 { 254 } else { 0 };
                            (Some(p), cut, cut)
                        } else {
                            (Some(0), moves, i64::MAX)
                        }
                    }
                    300..=399 => (Some(255), at, i64::MAX),
                    400..=499 => (Some(id - 100), moves, i64::MAX),
                    _ => unreachable!(),
                };
                Ok((
                    Edge {
                        parent,
                        project: false,
                        name: FolderName::Ordinary,
                    },
                    start,
                    end,
                ))
            },
        )
    };
    // Direct children of 255 can survive height 255 across [0, MAX].
    for i in 0..100 {
        check(300 + i, i as i64).unwrap();
    }
    // Grandchildren of 255 require height <= 254, which holds on [moves, MAX].
    for i in 0..100 {
        check(400 + i, moves + i as i64).unwrap();
    }
    assert!(
        reads < 1500,
        "height ladder rewalked excessively: {reads} lookups"
    );
}

#[test]
fn verify_path_reverse_order_static_tree_and_document_cache() {
    let cancel = Cancellation::default();
    let mut proofs = Proofs::default();
    let mut reads = 0usize;
    let leaf_count = 500_usize;
    // Static depth-255 chain (0..=255), with 500 leaf folders created at cuts 1..=500
    // queried in REVERSE order (simulating SQLite's entity_key DESC scan).
    for i in (1..=leaf_count).rev() {
        let node = 1000 + i;
        verify_path(
            &node,
            i as i64,
            Placement::Folder,
            &mut proofs,
            &cancel,
            |&id, _cut| {
                reads += 1;
                let (parent, start, end) = if id == 0 {
                    (None, 0, i64::MAX)
                } else if id <= 255 {
                    (Some(id - 1), 0, i64::MAX)
                } else {
                    (Some(255), (id - 1000) as i64, i64::MAX)
                };
                Ok((
                    Edge {
                        parent,
                        project: id == 255,
                        name: FolderName::Ordinary,
                    },
                    start,
                    end,
                ))
            },
        )
        .unwrap();
    }
    // 500 leaf lookups + 256 ancestor lookups on the first leaf = 756 total (not 257 * 500 = 128,500).
    assert_eq!(reads, leaf_count + 256);

    // 10,000 Document and Project placements in folder 255 should hit the node cache after 1 lookup.
    let before = reads;
    for cut in 1..=10_000_i64 {
        let placement = if cut % 2 == 0 {
            Placement::Project
        } else {
            Placement::Document
        };
        verify_path(
            &255_usize,
            cut,
            placement,
            &mut proofs,
            &cancel,
            |&id, _at| {
                reads += 1;
                Ok((
                    Edge {
                        parent: Some(id - 1),
                        project: true,
                        name: FolderName::Ordinary,
                    },
                    0,
                    i64::MAX,
                ))
            },
        )
        .unwrap();
    }
    assert_eq!(reads - before, 1, "document/project node cache missed");
}

#[test]
fn proofs_eviction_preserves_high_work_ancestor_proofs() {
    let mut proofs = Proofs::default();
    let ancestor = (0_usize, true, false);
    proofs.remember(ancestor, 128, 0, i64::MAX, 255);
    for i in 1..=(MAX_KEYS_PER_PARTITION + 100) {
        proofs.remember((i, false, false), 1, i as i64, i as i64, 1);
    }
    assert_eq!(
        proofs.covered(&ancestor, 42, 200),
        Some((128, 0, i64::MAX)),
        "cost-weighted eviction must retain high-work ancestor proof"
    );
    assert!(proofs.exact.intervals <= MAX_KEYS_PER_PARTITION);
}

#[test]
fn verify_path_alternating_height_envelope_stays_linear_past_eviction_cap() {
    let cancel = Cancellation::default();
    let cap = 64usize;
    let mut proofs = Proofs::with_caps(cap, cap / 4);
    let mut reads = 0usize;
    let moves = 200_i64;
    let children = 100usize;
    // Root = 0, Mid = 1 (parent 0), Ancestor = 2 alternates between parent 0 (height 1)
    // and parent 1 (height 2) on every cut in [0, moves), then stays at parent 0.
    // Because adjacent segments alternate height 1/2, `exact` cannot coalesce them and
    // exceeds `cap = 64`; the multi-segment `envelopes` map must absorb the whole
    // span so children 1..K complete in O(1) each.
    let check = |proofs: &mut Proofs<usize>, reads: &mut usize, node: usize, at: i64| {
        verify_path(&node, at, Placement::Folder, proofs, &cancel, |&id, cut| {
            *reads += 1;
            let (parent, start, end) = match id {
                0 => (None, 0, i64::MAX),
                1 => (Some(0), 0, i64::MAX),
                2 => {
                    if cut < moves {
                        let p = if cut % 2 == 0 { 0 } else { 1 };
                        (Some(p), cut, cut)
                    } else {
                        (Some(0), moves, i64::MAX)
                    }
                }
                10..=109 => (Some(2), 0, i64::MAX),
                // Deep chain of length MAX_FOLDER_DEPTH - 2 rooted at node 2:
                // leaf sits at depth MAX_FOLDER_DEPTH - 1 from node 2, so node 2
                // may have height at most 1 (height 2 at odd cuts must FAIL!).
                200..=500 => {
                    let depth_idx = id - 200;
                    if depth_idx == 0 {
                        (Some(2), 0, i64::MAX)
                    } else {
                        (Some(id - 1), 0, i64::MAX)
                    }
                }
                _ => unreachable!(),
            };
            Ok((
                Edge {
                    parent,
                    project: false,
                    name: FolderName::Ordinary,
                },
                start,
                end,
            ))
        })
    };
    for i in 0..children {
        check(&mut proofs, &mut reads, 10 + i, 0).unwrap();
    }
    // First child walks all `moves` + 1 segments of node 2 (~204 reads); each of the
    // remaining 99 children does 1 leaf read + 1 envelope hit (0 ancestor reads).
    assert!(
        reads < (moves as usize) + children + 32,
        "alternating-height ancestor rewalked past envelope: {reads} lookups"
    );
    assert!(
        proofs.envelopes.intervals >= 1 && proofs.envelopes.intervals <= cap / 4,
        "expected compact bounded envelope map, got {}",
        proofs.envelopes.intervals
    );
    // Soundness check: a leaf whose remaining depth budget at node 2 is 1 (height 2 exceeds
    // MAX_FOLDER_DEPTH) must NOT falsely pass via the height-2 envelope.
    let too_deep_leaf = 200 + (MAX_FOLDER_DEPTH - 2);
    assert!(
        check(&mut proofs, &mut reads, too_deep_leaf, 0).is_err(),
        "height-2 envelope must not hide a depth violation for a tight-budget descendant"
    );
}

#[test]
fn verify_path_desc_scan_short_lower_height_envelopes_do_not_fragment_wide_envelopes() {
    let cancel = Cancellation::default();
    let mut proofs = Proofs::default();
    let mut reads = 0usize;
    let cycles = 300_i64;
    let long_children = 300usize;
    // Root = 0, P = 1 (height 1), Q = 2 (height 2). Ancestor = 3 cycles through
    // parents 0 (h=1), 1 (h=2), 2 (h=3) on cuts [0, 3*cycles), then stays under 0.
    // Short-lived children 1000..1000+cycles live on [3k, 3k+1] (matching SQLite's
    // `entity_key DESC` order where newer short-lived folders are verified first),
    // populating M envelopes of height 2 before long-lived children 10..10+K on [0, MAX]
    // verify height 3 across the whole span.
    let check = |proofs: &mut Proofs<usize>, reads: &mut usize, node: usize, at: i64| {
        verify_path(&node, at, Placement::Folder, proofs, &cancel, |&id, cut| {
            *reads += 1;
            let (parent, start, end) = match id {
                0 => (None, 0, i64::MAX),
                1 => (Some(0), 0, i64::MAX),
                2 => (Some(1), 0, i64::MAX),
                3 => {
                    if cut < cycles * 3 {
                        let p = match cut % 3 {
                            0 => 0,
                            1 => 1,
                            _ => 2,
                        };
                        (Some(p), cut, cut)
                    } else {
                        (Some(0), cycles * 3, i64::MAX)
                    }
                }
                10..=999 => (Some(3), 0, i64::MAX),
                1000..=1999 => {
                    let k = (id - 1000) as i64;
                    if cut <= k * 3 + 1 {
                        (Some(3), k * 3, k * 3 + 1)
                    } else {
                        (Some(0), k * 3 + 2, i64::MAX)
                    }
                }
                2000..=2500 => {
                    let depth_idx = id - 2000;
                    if depth_idx == 0 {
                        (Some(3), 0, i64::MAX)
                    } else {
                        (Some(id - 1), 0, i64::MAX)
                    }
                }
                _ => unreachable!(),
            };
            Ok((
                Edge {
                    parent,
                    project: false,
                    name: FolderName::Ordinary,
                },
                start,
                end,
            ))
        })
    };

    // 1. Short-lived children first (descending ID order, like SQLite).
    for k in 0..(cycles as usize) {
        check(&mut proofs, &mut reads, 1000 + k, (k as i64) * 3).unwrap();
    }
    let after_short = reads;
    // 2. Long-lived children second: first child walks remaining height-3 gaps
    // and records one coalesced height-3 envelope on [0, MAX]; children 1..K
    // must hit that envelope in O(1) each instead of O(M).
    for j in 0..long_children {
        check(&mut proofs, &mut reads, 10 + j, 0).unwrap();
    }
    let long_reads = reads - after_short;
    assert!(
        long_reads < (cycles as usize) * 2 + long_children + 32,
        "height-2 short envelopes fragmented height-3 long walk: {long_reads} reads for {long_children} children"
    );
    // Soundness: a leaf allowing at most height 2 at ancestor 3 must still fail
    // because cut 2 has height 3.
    let too_deep_leaf = 2000 + (MAX_FOLDER_DEPTH - 3);
    assert!(
        check(&mut proofs, &mut reads, too_deep_leaf, 0).is_err(),
        "height-3 envelope must not satisfy a height-2 depth budget"
    );
}

#[test]
fn historical_parents_compacts_non_structural_revisions() {
    let id = |name: &str| node_key("s", name);
    let edge = |parent: Option<&str>, project| Edge {
        parent: parent.map(id),
        project,
        name: FolderName::Ordinary,
    };
    let mut history = HistoricalParents::default();
    history
        .record(id("root"), (0, 0), edge(None, false))
        .unwrap();
    for cut in 1..=2000 {
        history
            .record(id("branch"), (cut, cut), edge(Some("root"), true))
            .unwrap();
    }
    history
        .record(id("leaf"), (10, 10), edge(Some("branch"), false))
        .unwrap();
    history.require("s", "leaf", 10, Placement::Folder);
    history.verify(&Cancellation::default()).unwrap();
    let count: i64 = history
        .index
        .as_ref()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM edges WHERE node=?1",
            [id("branch")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        count, 1,
        "consecutive identical structural edges must compact"
    );
}
