use std::{
    fs::OpenOptions,
    io::{Read, Seek},
    path::Path,
};

use notarium_canonical::{codec, peers::archive_import::import_folder_key};
use notarium_core::{
    DomainError,
    classes::DocClass,
    document::{LinkNavigation, WikiTargetKind},
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, JobId, NoteId},
    model::HistoryScope,
    ports::{Cancellation, ImportDiagnostic},
};
use notarium_syntax::{
    encrypted, extract, frontmatter, markdown,
    unicode::{PortableFilename, lookup_key},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};

use crate::{
    ArchiveStorage,
    backup_format::invalid,
    range_source::RangeSource,
    zip_layout::{ZipLimits, open_zip},
};

mod plan;
pub(crate) use plan::{ImportBatch, bind_paths, read_batch, validate_plan};

const MIB: u64 = 1024 * 1024;
const PLAN_VERSION: u32 = 1;
const INSERT_FOLDER: &str = "INSERT INTO entries(key, path, parent, slug, id)
    VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(key) DO NOTHING";

#[derive(Clone, Copy, Debug)]
pub struct ImportLimits {
    pub compressed_bytes: u64,
    pub expanded_bytes: u64,
    pub entries: usize,
    pub depth: usize,
    pub carrier_bytes: u64,
    pub max_ratio: u32,
}

impl Default for ImportLimits {
    fn default() -> Self {
        Self {
            compressed_bytes: 2048 * MIB,
            expanded_bytes: 8192 * MIB,
            entries: 100_000,
            depth: ImportDiagnostic::MAX_PATH_DEPTH,
            carrier_bytes: 16 * MIB,
            max_ratio: 200,
        }
    }
}

impl ImportLimits {
    pub(crate) fn check(self) -> Result<(), PortError> {
        let hard = Self::default();
        if self.compressed_bytes == 0
            || self.compressed_bytes > hard.compressed_bytes
            || self.expanded_bytes == 0
            || self.expanded_bytes > hard.expanded_bytes
            || self.entries == 0
            || self.entries > hard.entries
            || self.depth == 0
            || self.depth > hard.depth
            || self.carrier_bytes == 0
            || self.carrier_bytes > hard.carrier_bytes
            || self.max_ratio == 0
            || self.max_ratio > hard.max_ratio
        {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct PreflightError {
    error: PortError,
    path: Option<String>,
}

impl From<PortError> for PreflightError {
    fn from(error: PortError) -> Self {
        Self { error, path: None }
    }
}

impl From<DomainError> for PreflightError {
    fn from(error: DomainError) -> Self {
        PortError::from(error).into()
    }
}

impl PreflightError {
    fn at(error: PortError, path: &str) -> Self {
        let path =
            notarium_syntax::unicode::portable_archive_path(path, ImportDiagnostic::MAX_PATH_DEPTH)
                .ok();
        Self { error, path }
    }

    fn for_entry<T>(path: &str, work: impl FnOnce() -> Result<T, PortError>) -> Result<T, Self> {
        work().map_err(|error| Self::at(error, path))
    }

    pub(crate) fn outcome(self) -> Result<notarium_canonical::JobCompletionOutcome, PortError> {
        let reason = match self.error {
            // Claim-scoped `InvalidAuthority` (e.g. lease/fence loss) must escape
            // to the worker for clean reclaim rather than failing a live job.
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason != ValidationReason::InvalidAuthority =>
            {
                diagnostic.reason
            }
            PortError::Domain(DomainError::PathConflict { .. }) => {
                ValidationReason::ArchivePathConflict
            }
            PortError::Domain(DomainError::UnsafePlaintextOutsideAgeFence) => {
                ValidationReason::InvalidAgeCarrier
            }
            PortError::Domain(
                DomainError::SpaceReadOnly
                | DomainError::AccessDenied
                | DomainError::AbilityWriteForbidden,
            ) => ValidationReason::InvalidAuthority,
            other => return Err(other),
        };
        Ok(notarium_canonical::JobCompletionOutcome::ImportRejected(
            ImportDiagnostic {
                reason,
                path: self.path,
            },
        ))
    }
}

/// A private staging index. Canonical path checks and sealing happen after
/// archive preflight, so a rejected archive cannot allocate canonical IDs.
pub(crate) fn prepare_import(
    source: impl Read + Seek,
    path: &Path,
    scope: &HistoryScope,
    job: &JobId,
    source_digest: ContentDigest,
    limits: ImportLimits,
    cancellation: &Cancellation,
) -> Result<(), PreflightError> {
    limits.check()?;
    check_cancelled(cancellation)?;
    let source = RangeSource::new(source);
    check_cancelled(cancellation)?;
    let source = source
        .map_err(io_error)?
        .with_cancellation(cancellation.clone());
    let result = index_zip(
        source.clone(),
        path,
        scope,
        job,
        source_digest,
        limits,
        cancellation,
    );
    // ZIP readers can translate a raw file error into a format or CRC
    // failure. Only reject input if the materialized file was readable.
    check_cancelled(cancellation)?;
    if let Some(kind) = source.source_error() {
        return Err(io_error(kind.into()).into());
    }
    result
}

fn index_zip<R: Read + Seek>(
    source: RangeSource<R>,
    path: &Path,
    scope: &HistoryScope,
    job: &JobId,
    source_digest: ContentDigest,
    limits: ImportLimits,
    cancellation: &Cancellation,
) -> Result<(), PreflightError> {
    let opened = open_zip(
        source.clone(),
        ZipLimits {
            bytes: limits.compressed_bytes,
            metadata_bytes: 32 * MIB,
            entries: limits.entries,
        },
    );
    check_cancelled(cancellation)?;
    let (mut zip, spans) = opened?;
    let mut plan = create_plan(
        path,
        scope,
        job,
        source_digest,
        ArchiveStorage::plan_limit(),
    )?;
    let tx = plan.transaction().map_err(plan_error)?;
    let mut expanded = 0_u64;
    let mut encrypted_bytes = 0_u64;
    let mut remaining_entries = limits.entries;
    let metadata = zip.metadata();
    for (index, &span) in spans.iter().enumerate().take(metadata.len()) {
        check_cancelled(cancellation)?;
        // Classify the entry before opening a decoder or charging carrier bytes.
        let entry = metadata
            .entry(index)
            .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        let name = std::str::from_utf8(entry.name_raw())
            .map_err(|_| invalid(ValidationReason::InvalidUtf8))?;
        if entry
            .name()
            .map_err(|_| invalid(ValidationReason::InvalidArchive))?
            .as_ref()
            != name
        {
            return Err(invalid(ValidationReason::InvalidArchive).into());
        }
        let directory = name.ends_with('/');
        let name = name.strip_suffix('/').unwrap_or(name);
        let components = valid_path(name)?;
        PreflightError::for_entry(name, || {
            if components.len() > limits.depth {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            let ext = entry.external_attributes();
            let unix_type = entry.unix_mode().unwrap_or(0) & 0o170000;
            // Also inspect the upper 16-bit Unix mode bits regardless of
            // version-made-by (e.g. DOS entries carrying Unix symlink/device bits),
            // and reject Windows NTFS reparse points (0x0400), volume labels (0x08),
            // and DOS directory attributes (0x10) on non-directory entries.
            let raw_upper_type = (ext >> 16) & 0o170000;
            let expected_type = if directory { 0o040000 } else { 0o100000 };
            if (unix_type != 0 && unix_type != expected_type)
                || (raw_upper_type != 0 && raw_upper_type != expected_type)
                || entry.is_symlink()
                || (ext & 0x08 != 0)
                || (ext & 0x0400 != 0)
                || (!directory && (ext & 0x10 != 0))
            {
                return Err(invalid(ValidationReason::UnsupportedArchiveEntry));
            }
            if lookup_key(components[0]) == notarium_syntax::ability::NOTARIUM_FOLDER_SLUG {
                return Err(invalid(ValidationReason::UnsupportedArchiveEntry));
            }
            let (parent, slug) = if directory {
                (components.as_slice(), None)
            } else {
                let (leaf, parent) = components.split_last().expect("validated nonempty path");
                let (slug, _) = leaf
                    .rsplit_once('.')
                    .filter(|(_, extension)| extension.eq_ignore_ascii_case("md"))
                    .ok_or_else(|| invalid(ValidationReason::UnsupportedArchiveEntry))?;
                if notarium_syntax::ability::is_folder_cover_slug(slug) {
                    return Err(invalid(ValidationReason::UnsupportedArchiveEntry));
                }
                (parent, Some(slug))
            };
            let parent_key = insert_directories(&tx, parent, &mut remaining_entries)?;
            if directory {
                if entry.size() != 0 {
                    return Err(invalid(ValidationReason::InvalidArchive));
                }
            } else {
                use_entry(&mut remaining_entries)?;
            }
            let allowed = entry
                .compressed_size()
                .saturating_mul(u64::from(limits.max_ratio))
                .min(limits.carrier_bytes)
                .min(limits.expanded_bytes.saturating_sub(expanded));
            let stored_expanded = entry.size();
            if stored_expanded > allowed {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            let carrier = if entry.compression() == zip::CompressionMethod::Zstd {
                // Bound Zstd decode window to 8 MiB (window_log_max = 23) instead
                // of relying on `zip`'s default decoder window limit.
                let raw = source
                    .view(span.offset, span.len)
                    .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
                let mut decoder = zstd::stream::read::Decoder::new(raw)
                    .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
                decoder
                    .window_log_max(23)
                    .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
                let carrier = read_carrier(
                    &mut decoder,
                    stored_expanded,
                    allowed,
                    Some(entry.crc32()),
                    cancellation,
                )?;
                let mut trailing = [0u8; 1];
                if decoder
                    .finish()
                    .read(&mut trailing)
                    .map_err(|_| invalid(ValidationReason::InvalidArchive))?
                    != 0
                {
                    return Err(invalid(ValidationReason::InvalidArchive));
                }
                carrier
            } else {
                let mut reader = zip
                    .by_index(index)
                    .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
                read_carrier(&mut reader, stored_expanded, allowed, None, cancellation)?
            };
            expanded += stored_expanded;
            if let Some(slug) = slug {
                let class = insert_note(&tx, index, name, &parent_key, slug, carrier)?;
                if class == DocClass::EncryptedNote {
                    encrypted_bytes += stored_expanded;
                }
            }
            Ok(())
        })?;
    }
    rebind_links(&tx, encrypted_bytes, limits, cancellation)?;
    tx.execute(
        "INSERT INTO plan_order(ordinal, key) SELECT row_number() OVER (ORDER BY key), key FROM entries",
        [],
    ).map_err(plan_error)?;
    tx.commit().map_err(plan_error)?;
    plan.close().map_err(|(_, error)| plan_error(error))?;
    Ok(sync_plan(path)?)
}

// SQLite's page limit belongs to the connection. Apply it before writing
// the schema and again when binding the staged paths to existing folders.
fn open_plan_writer(path: &Path, max_bytes: u64) -> Result<Connection, PortError> {
    let db =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(plan_error)?;
    let page_size: u32 = db
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .map_err(plan_error)?;
    let pages = i64::try_from(max_bytes / u64::from(page_size))
        .map_err(|_| invalid(ValidationReason::BudgetExceeded))?;
    let applied: i64 = db
        .pragma_update_and_check(None, "max_page_count", pages, |row| row.get(0))
        .map_err(plan_error)?;
    // SQLite cannot reduce the page limit below the current database size.
    if applied > pages {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    Ok(db)
}

fn create_plan(
    path: &Path,
    scope: &HistoryScope,
    job: &JobId,
    digest: ContentDigest,
    max_bytes: u64,
) -> Result<Connection, PortError> {
    let mut file = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        file.mode(0o600);
    }
    file.write(true)
        .create_new(true)
        .open(path)
        .map_err(io_error)?;
    let plan = open_plan_writer(path, max_bytes)?;
    plan.pragma_update(None, "user_version", PLAN_VERSION)
        .map_err(plan_error)?;
    plan.execute_batch(
        "PRAGMA journal_mode=DELETE;
         PRAGMA synchronous=FULL;
         PRAGMA cache_size=-4096;
         CREATE TABLE plan (
            singleton INTEGER PRIMARY KEY CHECK (singleton=1),
            space TEXT NOT NULL,
            history BLOB NOT NULL,
            job TEXT NOT NULL,
            source_digest BLOB NOT NULL
         );
         CREATE TABLE entries (
            key TEXT PRIMARY KEY,
            path TEXT NOT NULL,
            parent TEXT NOT NULL,
            slug TEXT NOT NULL,
            id TEXT NOT NULL UNIQUE,
            resolved_folder TEXT,
            archive_entry INTEGER UNIQUE,
            class TEXT,
            filename_key TEXT,
            title_key TEXT,
            slug_key TEXT,
            raw_digest BLOB,
            final_digest BLOB,
            carrier TEXT
         ) WITHOUT ROWID;
         CREATE TABLE plan_order (
            ordinal INTEGER PRIMARY KEY,
            key TEXT NOT NULL UNIQUE REFERENCES entries(key)
         );
         CREATE TABLE aliases (
            alias TEXT NOT NULL,
            id TEXT NOT NULL,
            PRIMARY KEY(alias, id)
         ) WITHOUT ROWID;
         CREATE INDEX by_filename ON entries(filename_key,parent) WHERE filename_key IS NOT NULL;
         CREATE INDEX by_title ON entries(title_key,parent) WHERE title_key IS NOT NULL;
         CREATE INDEX by_slug ON entries(slug_key,parent) WHERE slug_key IS NOT NULL;",
    )
    .map_err(plan_error)?;
    plan.execute(
        "INSERT INTO plan VALUES (1, ?1, ?2, ?3, ?4)",
        params![
            scope.space_id.as_str(),
            scope.incarnation.as_bytes().as_slice(),
            job.as_str(),
            digest.as_bytes().as_slice(),
        ],
    )
    .map_err(plan_error)?;
    Ok(plan)
}

fn valid_path(path: &str) -> Result<Vec<&str>, PortError> {
    let mut components = Vec::new();
    for part in path.split('/') {
        PortableFilename::parse(part)?;
        if components.len() == ImportDiagnostic::MAX_PATH_DEPTH {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        components.push(part);
    }
    Ok(components)
}

fn insert_directories(
    tx: &Transaction<'_>,
    components: &[&str],
    remaining_entries: &mut usize,
) -> Result<String, PortError> {
    let mut parent = String::new();
    let mut path = String::new();
    for component in components {
        push_component(&mut path, component);
        let mut key = parent.clone();
        push_component(&mut key, &import_folder_key(component, parent.is_empty())?);
        let existing: Option<(String, bool)> = tx
            .query_row(
                "SELECT path, archive_entry IS NULL FROM entries WHERE key=?1",
                [&key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(plan_error)?;
        if let Some((existing_path, directory)) = existing {
            if existing_path != path || !directory {
                return Err(invalid(ValidationReason::ArchivePathConflict));
            }
        } else {
            use_entry(remaining_entries)?;
            let id = FolderId::from_bytes(codec::ordered_id_16()?);
            tx.execute(
                INSERT_FOLDER,
                params![key, path, parent, component, id.as_str()],
            )
            .map_err(plan_error)?;
        }
        parent = key;
    }
    Ok(parent)
}

fn insert_note(
    tx: &Transaction<'_>,
    index: usize,
    path: &str,
    parent: &str,
    slug: &str,
    carrier: String,
) -> Result<DocClass, PortError> {
    PortableFilename::note_slug(slug)?;
    let class = frontmatter::declared_class(&carrier)?;
    if !matches!(class, DocClass::UserDoc | DocClass::EncryptedNote) {
        return Err(invalid(ValidationReason::UnsupportedArchiveEntry));
    }
    let (filename_key, title_key, slug_key, aliases) = if class == DocClass::EncryptedNote {
        encrypted::validate_for_write(&carrier)?;
        // Encrypted notes occupy their paths but have no graph lookup keys.
        (None, None, None, Vec::new())
    } else {
        let head = frontmatter::analyze(&carrier, class)?;
        if let Some(diagnostic) = head.diagnostic {
            return Err(invalid(diagnostic));
        }
        let parsed = markdown::analyze(&carrier, head.carrier.body)?;
        let title = markdown::note_title(head.fields.as_ref(), &parsed.headings)?;
        let (slug_key, aliases) = head
            .fields
            .as_ref()
            .map(extract::authored_frontmatter_link_keys)
            .unwrap_or_default();
        (
            Some(lookup_key(slug)),
            title.map(lookup_key),
            slug_key,
            aliases,
        )
    };
    let id = NoteId::from_bytes(codec::ordered_id_16()?);
    let digest = notarium_syntax::content_digest(&carrier);
    let key = lookup_key(path);
    let inserted = tx.execute(
        "INSERT INTO entries(key, path, parent, slug, id, archive_entry, class, filename_key, title_key, slug_key, raw_digest, final_digest, carrier)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, ?12)
         ON CONFLICT(key) DO NOTHING",
        params![
            key, path, parent, slug, id.as_str(), index as i64, codec::doc_class_to_db(class),
            filename_key, title_key, slug_key, digest.as_bytes().as_slice(), carrier,
        ],
    ).map_err(plan_error)?;
    if inserted == 0 {
        return Err(invalid(ValidationReason::ArchivePathConflict));
    }
    if !aliases.is_empty() {
        let mut insert = tx
            .prepare_cached("INSERT INTO aliases VALUES (?1, ?2) ON CONFLICT DO NOTHING")
            .map_err(plan_error)?;
        for alias in aliases {
            insert
                .execute(params![alias, id.as_str()])
                .map_err(plan_error)?;
        }
    }
    Ok(class)
}

fn use_entry(remaining: &mut usize) -> Result<(), PortError> {
    *remaining = remaining
        .checked_sub(1)
        .ok_or_else(|| invalid(ValidationReason::BudgetExceeded))?;
    Ok(())
}

fn read_carrier(
    reader: &mut impl Read,
    declared: u64,
    limit: u64,
    expected_crc32: Option<u32>,
    cancellation: &Cancellation,
) -> Result<String, PortError> {
    let mut bytes = Vec::with_capacity(declared.min(64 * 1024) as usize);
    let mut buffer = [0; 64 * 1024];
    let mut crc = 0xffff_ffff_u32;
    loop {
        check_cancelled(cancellation)?;
        let max_read =
            ((limit + 1).saturating_sub(bytes.len() as u64)).min(buffer.len() as u64) as usize;
        let read = reader
            .read(&mut buffer[..max_read])
            .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        if read == 0 {
            break;
        }
        if bytes.len() as u64 + read as u64 > declared {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        if expected_crc32.is_some() {
            crc = crc32_ieee_update(crc, &buffer[..read]);
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    if bytes.len() as u64 != declared {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    if let Some(expected) = expected_crc32
        && !crc != expected
    {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    String::from_utf8(bytes).map_err(|_| invalid(ValidationReason::InvalidUtf8))
}

const CRC32_IEEE_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

pub(crate) fn crc32_ieee_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc = (crc >> 8) ^ CRC32_IEEE_TABLE[((crc as u8) ^ byte) as usize];
    }
    crc
}

fn rebind_links(
    tx: &Transaction<'_>,
    encrypted_bytes: u64,
    limits: ImportLimits,
    cancellation: &Cancellation,
) -> Result<(), PreflightError> {
    // Only encrypted carriers have a known final size before rebinding.
    let mut remaining = limits.expanded_bytes - encrypted_bytes;
    let mut next = tx
        .prepare(
            "SELECT key, path, parent, carrier FROM entries
         WHERE key>?1 AND class IS NOT NULL AND class<>'encrypted-note' ORDER BY key LIMIT 1",
        )
        .map_err(plan_error)?;
    let mut cursor = String::new();
    while let Some((key, path, parent, carrier)) = next
        .query_row([&cursor], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .optional()
        .map_err(plan_error)?
    {
        check_cancelled(cancellation)?;
        PreflightError::for_entry(&path, || {
            let header = notarium_syntax::carrier::Carrier::scan(&carrier)?;
            let parsed = markdown::analyze(&carrier, header.body)?;
            let links = extract::import_wikilinks(&carrier, &parsed)?;
            let limit = limits.carrier_bytes.min(remaining) as usize;
            // Keep at most one edit per bounded link candidate. Charge only the
            // resolved prefix, since a later replacement can shrink the suffix.
            let mut edits = Vec::new();
            let mut copied = 0;
            let mut final_len = 0;
            for link in links {
                check_cancelled(cancellation)?;
                let WikiTargetKind::NamePath {
                    absolute,
                    directory,
                    leaf_key,
                } = link.target
                else {
                    continue;
                };
                if leaf_key.is_empty() {
                    continue;
                }
                let Some(id) = resolve_link(tx, &parent, absolute, &directory, &leaf_key)? else {
                    continue;
                };
                let source = link.span.slice(&carrier)?;
                let inside = &source[2..source.len() - 2];
                let target = inside.split_once('|').map_or(inside, |(target, _)| target);
                let start = link.span.start() + 2 + (target.len() - target.trim_start().len());
                let end = start + target.trim().len();
                let prefix = &carrier[copied..start];
                final_len += prefix.len() + id.len();
                if final_len > limit {
                    return Err(invalid(ValidationReason::BudgetExceeded));
                }
                edits.push((prefix, id));
                copied = end;
            }
            let tail = &carrier[copied..];
            final_len += tail.len();
            if final_len > limit {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            remaining -= final_len as u64;
            if !edits.is_empty() {
                let mut output = String::with_capacity(final_len);
                for (prefix, id) in edits {
                    output.push_str(prefix);
                    output.push_str(&id);
                }
                output.push_str(tail);
                let digest = notarium_syntax::content_digest(&output);
                tx.execute(
                    "UPDATE entries SET carrier=?1, final_digest=?2 WHERE key=?3",
                    params![output, digest.as_bytes().as_slice(), key],
                )
                .map_err(plan_error)?;
            }
            Ok(())
        })?;
        cursor = key;
    }
    Ok(())
}

fn resolve_link(
    tx: &Transaction<'_>,
    parent: &str,
    absolute: bool,
    dirs: &[LinkNavigation],
    leaf: &str,
) -> Result<Option<String>, PortError> {
    let mut parts = Vec::new();
    if !absolute && !parent.is_empty() {
        parts.extend(parent.split('/'));
    }
    for dir in dirs {
        match dir {
            LinkNavigation::Current => {}
            LinkNavigation::Parent => {
                if parts.pop().is_none() {
                    return Ok(None);
                }
            }
            LinkNavigation::Named(part) => parts.push(part),
        }
    }
    // Match the projection's precedence. Only a tie in the first nonempty
    // tier is ambiguous. Explicit paths never fall back to global candidates.
    let folder = parts.join("/");
    for sql in [
        "SELECT id FROM entries WHERE filename_key=?1 AND parent=?2 LIMIT 2",
        "SELECT id FROM entries WHERE title_key=?1 AND parent=?2 LIMIT 2",
        "SELECT id FROM entries WHERE slug_key=?1 AND parent=?2 LIMIT 2",
    ] {
        if let Some(id) = unique_candidate(tx, sql, [leaf, &folder])? {
            return Ok(Some(id));
        }
    }
    if !absolute && dirs.is_empty() {
        for sql in [
            "SELECT id FROM entries WHERE filename_key=?1 LIMIT 2",
            "SELECT id FROM entries WHERE title_key=?1 LIMIT 2",
            "SELECT id FROM entries WHERE slug_key=?1 LIMIT 2",
            "SELECT id FROM aliases WHERE alias=?1 LIMIT 2",
        ] {
            if let Some(id) = unique_candidate(tx, sql, [leaf])? {
                return Ok(Some(id));
            }
        }
    }
    Ok(None)
}

fn unique_candidate(
    tx: &Transaction<'_>,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Option<String>, PortError> {
    let mut query = tx.prepare_cached(sql).map_err(plan_error)?;
    let mut matches = query.query(params).map_err(plan_error)?;
    let result = matches
        .next()
        .map_err(plan_error)?
        .map(|row| row.get(0))
        .transpose()
        .map_err(plan_error)?;
    if matches.next().map_err(plan_error)?.is_some() {
        return Err(invalid(ValidationReason::ArchivePathConflict));
    }
    Ok(result)
}

fn push_component(path: &mut String, component: &str) {
    if !path.is_empty() {
        path.push('/');
    }
    path.push_str(component);
}

pub(crate) fn sync_plan(path: &Path) -> Result<(), PortError> {
    crate::artifacts::sync_file_path(path).map_err(io_error)?;
    let parent = path
        .parent()
        .ok_or_else(|| invalid(ValidationReason::InvalidPathComponent))?;
    crate::artifacts::sync_dir_path(parent).map_err(io_error)
}

pub(crate) fn check_cancelled(cancellation: &Cancellation) -> Result<(), PortError> {
    if cancellation.is_cancelled() {
        return Err(codec::cancelled_not_committed(
            "archive_cancelled",
            "archive operation cancelled",
        ));
    }
    Ok(())
}

fn plan_error(error: rusqlite::Error) -> PortError {
    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
        return invalid(ValidationReason::BudgetExceeded);
    }
    codec::internal_not_committed("archive_plan", error.to_string())
}

fn io_error(error: std::io::Error) -> PortError {
    codec::internal_not_committed("archive_import_io", error.kind().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_core::ids::{HistoryIncarnation, SpaceId};
    use std::{
        fs::{self, File},
        io::{Cursor, Write},
        path::PathBuf,
    };
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(codec::new_prefixed_hex_id("archive_test_").unwrap());
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn zip(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (&(name, body), method) in entries.iter().zip(
            [
                CompressionMethod::Stored,
                CompressionMethod::Deflated,
                CompressionMethod::Zstd,
            ]
            .into_iter()
            .cycle(),
        ) {
            zip.start_file(
                name,
                SimpleFileOptions::default()
                    .compression_method(method)
                    .large_file(true),
            )
            .unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn prepare(bytes: Vec<u8>, plan: &Path) -> Result<(), PortError> {
        prepare_with_limits(bytes, plan, ImportLimits::default()).map_err(|failure| failure.error)
    }

    fn prepare_with_limits(
        bytes: Vec<u8>,
        plan: &Path,
        limits: ImportLimits,
    ) -> Result<(), PreflightError> {
        let digest = ContentDigest::from_bytes(*blake3::hash(&bytes).as_bytes());
        prepare_import(
            Cursor::new(bytes),
            plan,
            &HistoryScope {
                space_id: SpaceId::from_bytes([1; 16]),
                incarnation: HistoryIncarnation::from_bytes([2; 16]),
            },
            &JobId::from_bytes([3; 16]),
            digest,
            limits,
            &Cancellation::default(),
        )
    }

    #[tokio::test]
    async fn materialized_source_faults_allow_retry_with_the_same_locator() {
        use notarium_core::{epoch::DataRoot, error::CommitEffect, ids::InstallationId};
        use std::io::{self, ErrorKind, SeekFrom};

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Fault {
            Seek(SeekFrom),
            Read(u64),
            Eof(u64),
            Interrupt(u64),
        }

        struct FaultOnce {
            file: File,
            fault: Option<Fault>,
        }

        impl Seek for FaultOnce {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                if self.fault == Some(Fault::Seek(pos)) {
                    self.fault = None;
                    return Err(ErrorKind::TimedOut.into());
                }
                self.file.seek(pos)
            }
        }

        impl Read for FaultOnce {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let at = self.file.stream_position()?;
                if self.fault == Some(Fault::Read(at)) {
                    self.fault = None;
                    return Err(ErrorKind::TimedOut.into());
                }
                if self.fault == Some(Fault::Interrupt(at)) {
                    self.fault = None;
                    return Err(ErrorKind::Interrupted.into());
                }
                if self.fault == Some(Fault::Eof(at)) {
                    self.fault = None;
                    return Ok(0);
                }
                self.file.read(buf)
            }
        }

        let root = Scratch::new();
        let storage = ArchiveStorage::local(
            &DataRoot::new(root.0.clone()),
            InstallationId::from_bytes([4; 16]),
        )
        .unwrap();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([1; 16]),
            incarnation: HistoryIncarnation::from_bytes([2; 16]),
        };
        let job = JobId::from_bytes([3; 16]);
        let cancel = Cancellation::default();
        let bytes = zip(&[("a.md", "# A"), ("b.md", "# B"), ("c.md", "# C")]);
        let limits = ImportLimits::default();
        let pool = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let io = crate::worker::BlockingIo::Pool(&pool, &cancel);
        let request =
            crate::request_deadline::RequestDeadline::new(notarium_core::ports::CallBudget {
                request: notarium_core::ids::RequestId::from_bytes([5; 16]),
                cancellation: cancel.clone(),
                remaining: std::time::Duration::from_secs(30),
            })
            .unwrap();
        let source = storage
            .stage_source(
                bytes.as_slice(),
                limits.compressed_bytes,
                &request,
                io,
                |layout| {
                    storage.seal(
                        &scope,
                        notarium_canonical::peers::archive_import::ArchiveObjectKind::Source,
                        layout,
                        io,
                        None,
                    )
                },
            )
            .await
            .unwrap();
        let (_, spans) = open_zip(
            Cursor::new(&bytes),
            ZipLimits {
                bytes: limits.compressed_bytes,
                metadata_bytes: MIB,
                entries: 3,
            },
        )
        .unwrap();
        for fault in [
            Some(Fault::Seek(SeekFrom::End(0))),
            Some(Fault::Seek(SeekFrom::Start(0))),
            Some(Fault::Read(0)),
            Some(Fault::Read(spans[0].offset)),
            Some(Fault::Seek(SeekFrom::Start(spans[1].offset))),
            Some(Fault::Read(spans[2].offset)),
            Some(Fault::Eof(spans[2].offset)),
            Some(Fault::Interrupt(0)),
            None,
        ] {
            let scratch = storage.scratch().unwrap();
            let file = storage
                .materialize(&source, &scratch, "source.zip", io)
                .await
                .unwrap();
            let mut reader = FaultOnce { file, fault };
            let path = scratch.file("plan.sqlite");
            let result = prepare_import(
                &mut reader,
                &path,
                &scope,
                &job,
                source.digest,
                limits,
                &cancel,
            );
            assert!(reader.fault.is_none(), "fault not exercised: {fault:?}");
            if matches!(fault, None | Some(Fault::Interrupt(_))) {
                result.unwrap();
                validate_plan(&path, &scope, &job, source.digest, 3).unwrap();
                continue;
            }
            assert!(
                matches!(result.unwrap_err().outcome(),
                    Err(PortError::Internal(error)) if error.effect() == CommitEffect::NotCommitted
                ),
                "{fault:?}"
            );
            // An error in a later payload must roll back earlier entries too.
            if path.exists() {
                let db =
                    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
                let count: i64 = db
                    .query_row("SELECT count(*) FROM entries", [], |row| row.get(0))
                    .unwrap();
                assert_eq!(count, 0, "{fault:?}");
            }
        }
    }

    #[test]
    fn cancellation_during_zip_layout_stops_io_before_plan_creation() {
        struct StopAtHeader {
            bytes: Cursor<Vec<u8>>,
            offset: u64,
            on_seek: bool,
            cancellation: Cancellation,
        }

        impl Read for StopAtHeader {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                assert!(!self.cancellation.is_cancelled(), "read after cancellation");
                let position = self.bytes.position();
                let read = self.bytes.read(out)?;
                if !self.on_seek && position == self.offset {
                    self.cancellation.cancel();
                }
                Ok(read)
            }
        }

        impl Seek for StopAtHeader {
            fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
                assert!(!self.cancellation.is_cancelled(), "seek after cancellation");
                let position = self.bytes.seek(pos)?;
                if self.on_seek && position == self.offset {
                    self.cancellation.cancel();
                }
                Ok(position)
            }
        }

        let scratch = Scratch::new();
        let bytes = zip(&[("a.md", "A"), ("b.md", "B"), ("c.md", "C")]);
        for (case, signature, on_seek) in [
            ("central", b"PK\x01\x02", false),
            ("local", b"PK\x03\x04", true),
        ] {
            let offset = bytes
                .windows(4)
                .enumerate()
                .filter(|(_, header)| *header == signature)
                .nth(1)
                .unwrap()
                .0 as u64;
            let path = scratch.0.join(case);
            let cancellation = Cancellation::default();
            let failure = prepare_import(
                StopAtHeader {
                    bytes: Cursor::new(bytes.clone()),
                    offset,
                    on_seek,
                    cancellation: cancellation.clone(),
                },
                &path,
                &HistoryScope {
                    space_id: SpaceId::from_bytes([1; 16]),
                    incarnation: HistoryIncarnation::from_bytes([2; 16]),
                },
                &JobId::from_bytes([3; 16]),
                ContentDigest::from_bytes(*blake3::hash(&bytes).as_bytes()),
                ImportLimits::default(),
                &cancellation,
            )
            .unwrap_err();
            assert!(
                matches!(failure.outcome(), Err(PortError::Cancelled(_))),
                "{case}"
            );
            assert!(!path.exists(), "{case}");
        }
    }

    #[test]
    fn cancellation_during_placement_stops_the_plan_page() {
        let scratch = Scratch::new();
        let path = scratch.0.join("plan.sqlite");
        prepare(zip(&[("a.md", "A"), ("b.md", "B")]), &path).unwrap();
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let cancellation = Cancellation::default();
        let stop = cancellation.clone();
        db.progress_handler(
            1,
            Some(move || {
                stop.cancel();
                false
            }),
        )
        .unwrap();
        assert!(matches!(
            plan::collect_batch(&db, &FolderId::from_bytes([4; 16]), 1, &cancellation),
            Err(PortError::Cancelled(_))
        ));
    }

    #[test]
    fn limits_plan_growth_on_creation_and_reopen() {
        const LIMIT: u64 = 128 * 1024;
        let scratch = Scratch::new();
        let path = scratch.0.join("plan.sqlite");
        let mut db = create_plan(
            &path,
            &HistoryScope {
                space_id: SpaceId::from_bytes([1; 16]),
                incarnation: HistoryIncarnation::from_bytes([2; 16]),
            },
            &JobId::from_bytes([3; 16]),
            ContentDigest::from_bytes([4; 32]),
            LIMIT,
        )
        .unwrap();
        // The carrier fits. Storing and indexing its title exceeds the limit.
        let tx = db.transaction().unwrap();
        insert_note(&tx, 0, "A.md", "", "A", "# A".into()).unwrap();
        let error = insert_note(
            &tx,
            1,
            "B.md",
            "",
            "B",
            format!("# {}", "t".repeat(64 * 1024)),
        )
        .unwrap_err();
        assert_eq!(error, invalid(ValidationReason::BudgetExceeded));
        drop(tx);
        drop(db);

        let db = open_plan_writer(&path, LIMIT).unwrap();
        let count: i64 = db
            .query_row("SELECT count(*) FROM entries", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
        let error = db
            .execute(
                "INSERT INTO aliases VALUES (zeroblob(?1), 'id')",
                [LIMIT as i64],
            )
            .map_err(plan_error)
            .unwrap_err();
        assert_eq!(error, invalid(ValidationReason::BudgetExceeded));
        assert!(fs::metadata(&path).unwrap().len() <= LIMIT);
        drop(db);
        assert_eq!(
            open_plan_writer(&path, 4096).unwrap_err(),
            invalid(ValidationReason::BudgetExceeded)
        );
    }

    #[test]
    fn plans_links_against_minted_ids_without_touching_code_or_labels() {
        let scratch = Scratch::new();
        let plan = scratch.0.join("plan.sqlite");
        prepare(
            zip(&[
                (
                    "A/Start.md",
                    "# Start\r\n\r\n[[  ../End | label ]] and `[[End]]`\r\n",
                ),
                ("End.md", "# End\n"),
                ("Other.md", "# Other\n\n[[A/Start]]\n"),
            ]),
            &plan,
        )
        .unwrap();
        let db = Connection::open_with_flags(plan, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let end: String = db
            .query_row("SELECT id FROM entries WHERE path='End.md'", [], |row| {
                row.get(0)
            })
            .unwrap();
        let (carrier, raw, final_digest): (String, Vec<u8>, Vec<u8>) = db
            .query_row(
                "SELECT carrier, raw_digest, final_digest FROM entries WHERE path='A/Start.md'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            carrier,
            format!("# Start\r\n\r\n[[  {end} | label ]] and `[[End]]`\r\n")
        );
        assert_ne!(raw, final_digest);
        assert_eq!(
            final_digest,
            notarium_syntax::content_digest(&carrier).as_bytes()
        );
    }

    #[test]
    fn link_and_file_order_do_not_change_rebinding_limits() {
        fn check(entries: &[(&str, &str)], limits: ImportLimits, expected: Result<i64, &str>) {
            let scratch = Scratch::new();
            let plan = scratch.0.join("plan.sqlite");
            let result = prepare_with_limits(zip(entries), &plan, limits);
            let expected_bytes = match expected {
                Ok(bytes) => {
                    result.unwrap();
                    bytes
                }
                Err(path) => {
                    let failure = result.unwrap_err();
                    assert_eq!(failure.error, invalid(ValidationReason::BudgetExceeded));
                    assert_eq!(failure.path.as_deref(), Some(path));
                    0
                }
            };
            let db = Connection::open_with_flags(plan, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let bytes: i64 = db
                .query_row(
                    "SELECT coalesce(sum(length(CAST(carrier AS BLOB))), 0) FROM entries",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(bytes, expected_bytes);
        }

        // A 35-byte ID grows one link by 34 bytes and shrinks the other
        // by 34 or 33. The input always fits, the output can be one byte over.
        for (len, over) in [(69, false), (68, true)] {
            let long = "B".repeat(len);
            let path = format!("{long}.md");
            let link = format!("[[{long}]]");
            let a = ("A.md", "# Alpha\n");
            let b = (path.as_str(), "# Bravo\n");
            for (first, second) in [("[[A]]", link.as_str()), (link.as_str(), "[[A]]")] {
                let together = format!("{first} {second}");
                check(
                    &[a, b, ("X.md", &together)],
                    ImportLimits {
                        carrier_bytes: together.len() as u64,
                        ..ImportLimits::default()
                    },
                    if over { Err("X.md") } else { Ok(95) },
                );
                check(
                    &[a, b, ("X.md", first), ("Y.md", second)],
                    ImportLimits {
                        expanded_bytes: (a.1.len() + b.1.len() + first.len() + second.len()) as u64,
                        ..ImportLimits::default()
                    },
                    if over { Err("Y.md") } else { Ok(94) },
                );
            }
        }
    }

    #[test]
    fn encrypted_notes_keep_their_paths_and_bytes_without_binding_links() {
        let scratch = Scratch::new();
        let armor = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
        let sealed = format!(
            "---\nclass: encrypted-note\ntitle: Private\nslug: Secret\naliases: [Hidden]\n---\n\
             # Private\n\n```age\n{armor}```\n"
        );
        let links = "[[Guide]] [[./Guide.md|read]] [[Private]] [[Secret]] [[Hidden]]";
        for include_open in [false, true] {
            let mut entries = vec![("Guide.md", sealed.as_str()), ("From.md", links)];
            if include_open {
                entries.push(("Other.md", "# Guide\n"));
            }
            let path = scratch.0.join(format!("plan-{include_open}.sqlite"));
            prepare(zip(&entries), &path).unwrap();
            let Some(ImportBatch::Notes(notes)) = read_batch(
                &path,
                &FolderId::from_bytes([4; 16]),
                1,
                &Cancellation::default(),
            )
            .unwrap() else {
                panic!("expected planned notes");
            };
            let note = |slug: &str| &notes.iter().find(|row| row.note.slug == slug).unwrap().note;
            assert_eq!(note("Guide").class, DocClass::EncryptedNote);
            assert_eq!(note("Guide").carrier, sealed);
            if include_open {
                let id = &note("Other").note;
                assert_eq!(
                    note("From").carrier,
                    format!("[[{id}]] [[{id}|read]] [[Private]] [[Secret]] [[Hidden]]")
                );
                let total = notes
                    .iter()
                    .map(|row| row.note.carrier.len() as u64)
                    .sum::<u64>();
                let retry = |expanded_bytes| {
                    prepare_with_limits(
                        zip(&entries),
                        &scratch.0.join(format!("limit-{expanded_bytes}.sqlite")),
                        ImportLimits {
                            expanded_bytes,
                            ..ImportLimits::default()
                        },
                    )
                };
                retry(total).unwrap();
                let failure = retry(total - 1).unwrap_err();
                assert_eq!(failure.error, invalid(ValidationReason::BudgetExceeded));
                assert_eq!(failure.path.as_deref(), Some("Other.md"));
            } else {
                assert_eq!(note("From").carrier, links);
            }
        }
        assert_eq!(
            prepare(
                zip(&[("Guide.md", &sealed), ("GUIDE.md", "# Other")]),
                &scratch.0.join("collision.sqlite"),
            )
            .unwrap_err(),
            invalid(ValidationReason::ArchivePathConflict)
        );
    }

    #[test]
    fn resolves_local_and_global_link_tiers_before_rebinding() {
        let scratch = Scratch::new();
        let plan = scratch.0.join("plan.sqlite");
        let external = NoteId::from_bytes([31; 16]);
        let folder = FolderId::from_bytes([32; 16]);
        let filename = format!("P/{folder}.md");
        let links = format!(
            "[[Guide]] [[./Guide.MD]] [[/P/Launch]] [[Architecture]] [[Other]] \
             [[../Q/Guide]] [[Global]] [[Topic]] [[Autumn]] [[Piano]] \
             [[./Autumn]] [[../Q/Architecture]] [[{external}]] \
             [[{folder}]] [[ {folder} |Folder]] [[./{folder}.md]]"
        );
        prepare(
            zip(&[
                ("P/Start.md", &links),
                (
                    "P/A.md",
                    "---\ntitle: Guide\nslug: Launch\naliases: [Autumn, AUTUMN, Topic]\n---\n",
                ),
                ("P/B.md", "---\nslug: Guide\n---\n# Architecture\n"),
                ("P/Other.md", "---\n# comment only\n---\n# Other\n"),
                ("Q/Guide.md", "---\n---\n# Global\n"),
                ("Q/Launch.md", "# Other\n"),
                (
                    "Q/C.md",
                    "---\nslug: Topic\naliases: [Global]\n---\n# Piano\n",
                ),
                ("Q/Piano.md", "# Title\n"),
                (&format!("P/{external}.md"), "# Not the external target\n"),
                (&filename, "# Named after a folder\n"),
            ]),
            &plan,
        )
        .unwrap();
        let db = Connection::open_with_flags(plan, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let id = |path| -> String {
            db.query_row("SELECT id FROM entries WHERE path=?1", [path], |row| {
                row.get(0)
            })
            .unwrap()
        };
        let a = id("P/A.md");
        let b = id("P/B.md");
        let other = id("P/Other.md");
        let guide = id("Q/Guide.md");
        let c = id("Q/C.md");
        let piano = id("Q/Piano.md");
        let named = id(&filename);
        let carrier: String = db
            .query_row(
                "SELECT carrier FROM entries WHERE path='P/Start.md'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            carrier,
            format!(
                "[[{a}]] [[{a}]] [[{a}]] [[{b}]] [[{other}]] \
                 [[{guide}]] [[{guide}]] [[{c}]] [[{a}]] [[{piano}]] \
                 [[./Autumn]] [[../Q/Architecture]] [[{external}]] \
                 [[{folder}]] [[ {folder} |Folder]] [[{named}]]"
            )
        );
    }

    #[test]
    fn import_keeps_yaml_bytes_and_only_indexes_nul_free_link_keys() {
        let scratch = Scratch::new();
        let plan = scratch.0.join("plan.sqlite");
        let target =
            "---\nslug: \"Bad\\0Slug\"\naliases: [First, \"Bad\\u0000Alias\", Last]\n---\n";
        prepare(
            zip(&[
                ("Source.md", "[[first]] [[LAST]] [[BadSlug]] [[BadAlias]]"),
                ("Target.md", target),
            ]),
            &plan,
        )
        .unwrap();
        let db = Connection::open_with_flags(plan, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let (id, carrier, slug, aliases): (String, String, Option<String>, i64) = db
            .query_row(
                "SELECT id, carrier, slug_key, (SELECT count(*) FROM aliases)
                 FROM entries WHERE path='Target.md'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(carrier, target);
        assert_eq!(slug, None);
        assert_eq!(aliases, 2);
        let source: String = db
            .query_row(
                "SELECT carrier FROM entries WHERE path='Source.md'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            source,
            format!("[[{id}]] [[{id}]] [[BadSlug]] [[BadAlias]]")
        );
    }

    #[test]
    fn resolves_colons_in_titles_and_preserves_external_targets() {
        let scratch = Scratch::new();
        let plan = scratch.0.join("plan.sqlite");
        let external = "[[//P/A]] [[https://example.org/A]] [[mailto:a@example.org|Mail]] \
                        [[X+app.v1-2:external]]";
        prepare(
            zip(&[
                (
                    "Source.md",
                    &format!("[[P/Release notes: v1|Notes]] [[Release: v2]] [[P/X:v3]] {external}"),
                ),
                ("P/A.md", "# Release notes: v1"),
                ("P/B.md", "# Release: v2"),
                ("P/C.md", "# X:v3"),
                ("Mail.md", "# mailto:a@example.org"),
                ("External.md", "# X+app.v1-2:external"),
            ]),
            &plan,
        )
        .unwrap();
        let db = Connection::open_with_flags(plan, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let id = |path| -> String {
            db.query_row("SELECT id FROM entries WHERE path=?1", [path], |row| {
                row.get(0)
            })
            .unwrap()
        };
        let carrier: String = db
            .query_row(
                "SELECT carrier FROM entries WHERE path='Source.md'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            carrier,
            format!(
                "[[{}|Notes]] [[{}]] [[{}]] {external}",
                id("P/A.md"),
                id("P/B.md"),
                id("P/C.md")
            )
        );
    }

    #[test]
    fn rejects_tied_candidates_in_the_winning_link_tier() {
        let scratch = Scratch::new();
        let slug = "---\nslug: Guide\n---\n";
        let alias = "---\naliases: [Guide]\n---\n";
        for (case, target, first, second) in [
            ("title", "P/Guide", "# Guide", "# gUide"),
            (
                "colon-title",
                "P/Release notes: v1",
                "# Release notes: v1",
                "# release notes: V1",
            ),
            ("slug", "/P/guide.md", slug, slug),
            ("global-title", "Guide", "# Guide", "# guide"),
            ("global-slug", "Guide", slug, slug),
            ("global-alias", "Guide", alias, alias),
        ] {
            assert_eq!(
                prepare(
                    zip(&[
                        ("Source.md", &format!("[[{target}]]")),
                        ("P/a.md", first),
                        ("P/b.md", second),
                    ]),
                    &scratch.0.join(case),
                )
                .unwrap_err(),
                invalid(ValidationReason::ArchivePathConflict),
                "{case}"
            );
        }
    }

    #[test]
    fn unicode_path_must_match_each_raw_zip_name() {
        let scratch = Scratch::new();
        let archive = |name: &str, data: &[u8], central_only| {
            let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
            let mut options = SimpleFileOptions::default().into_full_options();
            options.add_extra_field(0x7075, data, central_only).unwrap();
            writer.start_file(name, options).unwrap();
            writer.write_all(b"# Guide").unwrap();
            writer.finish().unwrap().into_inner()
        };
        // Version 1, CRC32 of the raw name, and the optional Unicode name.
        let matching = b"\x01\x7e\xb8\xc4\x1fGuide.md";
        let valid = archive("Guide.md", matching, false);
        prepare(valid.clone(), &scratch.0.join("matching")).unwrap();
        let mut local = valid;
        let offset = local
            .windows(matching.len())
            .position(|v| v == matching)
            .unwrap();
        local[offset + 5..offset + matching.len()].copy_from_slice(b"index.md");
        for (case, bytes) in [
            ("local", local),
            (
                "central",
                archive("index.md", b"\x01\x02\xb5\x6c\xb5Guide.md", true),
            ),
            (
                "both",
                archive("index.md", b"\x01\x02\xb5\x6c\xb5Guide.md", false),
            ),
        ] {
            let plan = scratch.0.join(case);
            assert_eq!(
                prepare(bytes, &plan).unwrap_err(),
                invalid(ValidationReason::InvalidArchive),
                "{case}"
            );
            assert!(!plan.exists());
        }
    }

    #[test]
    fn rejects_an_incomplete_link_plan_before_any_rebinding() {
        let scratch = Scratch::new();
        for (name, body) in [
            ("links", "[[Target]] ".repeat(4097)),
            ("depth", format!("[[{}Target]]", "x/".repeat(129))),
        ] {
            assert_eq!(
                prepare(
                    zip(&[("Source.md", &body), ("Target.md", "# Target")]),
                    &scratch.0.join(name),
                )
                .unwrap_err(),
                invalid(ValidationReason::BudgetExceeded)
            );
        }
    }

    #[test]
    fn rejects_late_plaintext_and_rolls_back_the_plan() {
        let scratch = Scratch::new();
        let plan = scratch.0.join("plan.sqlite");
        let err = prepare(
            zip(&[
                ("first.md", "# First\n"),
                (
                    "last.md",
                    "---\nclass: encrypted-note\n---\n# Title\n\nUnsafe body\n",
                ),
            ]),
            &plan,
        )
        .unwrap_err();
        assert_eq!(
            err,
            PortError::Domain(DomainError::UnsafePlaintextOutsideAgeFence)
        );
        let db = Connection::open_with_flags(plan, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let entries: i64 = db
            .query_row("SELECT count(*) FROM entries", [], |row| row.get(0))
            .unwrap();
        assert_eq!(entries, 0);
    }

    #[test]
    fn depth_limit_reports_only_valid_portable_paths() {
        let scratch = Scratch::new();
        let limits = ImportLimits {
            depth: 1,
            ..ImportLimits::default()
        };
        let too_deep = format!("{}b.md", "a/".repeat(ImportDiagnostic::MAX_PATH_DEPTH));
        for (case, name, reason, path) in [
            (
                "configured",
                "a/Cafe\u{301}.md",
                ValidationReason::BudgetExceeded,
                Some("a/Café.md"),
            ),
            (
                "hard",
                too_deep.as_str(),
                ValidationReason::BudgetExceeded,
                None,
            ),
            (
                "unsafe",
                "a/../b.md",
                ValidationReason::InvalidPathComponent,
                None,
            ),
        ] {
            let failure = prepare_with_limits(zip(&[(name, "# B")]), &scratch.0.join(case), limits)
                .unwrap_err();
            assert_eq!(failure.error, invalid(reason), "{case}");
            assert_eq!(failure.path.as_deref(), path, "{case}");
        }
    }

    #[test]
    fn rejects_service_entries_before_applying_carrier_limits() {
        let scratch = Scratch::new();
        let limits = ImportLimits::default();
        let chat = "chats/Cafe\u{301}.jsonl";
        let bytes = zip(&[(chat, &"{}\n".repeat(limits.carrier_bytes as usize / 3 + 1))]);
        let failure = prepare_with_limits(bytes, &scratch.0.join("chat"), limits).unwrap_err();
        assert_eq!(
            failure.error,
            invalid(ValidationReason::UnsupportedArchiveEntry)
        );
        assert_eq!(failure.path.as_deref(), Some("chats/Café.jsonl"));

        let limits = ImportLimits {
            carrier_bytes: 1,
            ..limits
        };
        for (case, name, reason) in [
            (
                "schema",
                ".Notarium/fields/schema.yaml",
                ValidationReason::UnsupportedArchiveEntry,
            ),
            (
                "metadata",
                ".Notarium/readme.md",
                ValidationReason::UnsupportedArchiveEntry,
            ),
            (
                "skill",
                "P/.AbiLities/a.md",
                ValidationReason::UnsupportedArchiveEntry,
            ),
            (
                "root-project",
                ".Project-Abilities/a.md",
                ValidationReason::UnsupportedArchiveEntry,
            ),
            (
                "note",
                "chats/large.jsonl.MD",
                ValidationReason::BudgetExceeded,
            ),
        ] {
            let bytes = zip(&[("first.md", "x"), (name, "{}")]);
            let failure = prepare_with_limits(bytes, &scratch.0.join(case), limits).unwrap_err();
            assert_eq!(failure.error, invalid(reason), "{case}");
            assert_eq!(failure.path.as_deref(), Some(name), "{case}");
        }
        prepare(
            zip(&[("chats.jsonl/a.b.Md", "# A")]),
            &scratch.0.join("ordinary"),
        )
        .unwrap();
    }

    #[test]
    fn rejects_portable_collisions_corruption_and_operational_entries() {
        let scratch = Scratch::new();
        assert_eq!(
            prepare(
                zip(&[("Straße/first.md", "# A"), ("STRASSE/second.md", "# B")]),
                &scratch.0.join("fold.sqlite")
            )
            .unwrap_err(),
            invalid(ValidationReason::ArchivePathConflict),
        );
        assert_eq!(
            prepare(
                zip(&[("first.md", "# A"), (".notarium/fields/schema.yaml", "{}")]),
                &scratch.0.join("metadata.sqlite")
            )
            .unwrap_err(),
            invalid(ValidationReason::UnsupportedArchiveEntry),
        );
        for (name, entry, carrier) in [
            ("skill", "policy.md", "---\nclass: skill\n---\n# Policy"),
            ("memory", "note.md", "---\nclass: agent-memory\n---\n# Note"),
            ("profile", "note.md", "---\nclass: profile\n---\n# Note"),
            ("ability", "team/project/.AbiLities/note.md", "# Policy"),
            ("root-project", ".Project-Abilities/note.md", "# Policy"),
        ] {
            assert_eq!(
                prepare(
                    zip(&[("first.md", "# A"), (entry, carrier)]),
                    &scratch.0.join(name)
                )
                .unwrap_err(),
                invalid(ValidationReason::UnsupportedArchiveEntry),
            );
        }
        assert_eq!(
            prepare(
                zip(&[("ok/\u{a0}/note.md", "# Note")]),
                &scratch.0.join("blank-folder"),
            )
            .unwrap_err(),
            invalid(ValidationReason::InvalidPathComponent),
        );
        prepare(
            zip(&[("team/.project-abilities/note.md", "# Note")]),
            &scratch.0.join("ordinary-nested-folder"),
        )
        .unwrap();
        for (name, bytes) in [
            ("truncated", {
                let mut bytes = zip(&[("first.md", "# A")]);
                bytes.pop();
                bytes
            }),
            ("header", {
                let mut bytes = zip(&[("first.md", "# A")]);
                bytes[30] ^= 1;
                bytes
            }),
            ("crc", {
                let mut bytes = zip(&[("first.md", "# A")]);
                let data_at = 30
                    + usize::from(u16::from_le_bytes(bytes[26..28].try_into().unwrap()))
                    + usize::from(u16::from_le_bytes(bytes[28..30].try_into().unwrap()));
                bytes[data_at] ^= 1;
                bytes
            }),
        ] {
            assert_eq!(
                prepare(bytes, &scratch.0.join(name)).unwrap_err(),
                invalid(ValidationReason::InvalidArchive)
            );
        }
    }

    #[test]
    fn preflight_outcome_escapes_claim_invalid_authority_but_rejects_write_denials() {
        let claim_err = PreflightError::from(invalid(ValidationReason::InvalidAuthority))
            .outcome()
            .unwrap_err();
        assert_eq!(claim_err, invalid(ValidationReason::InvalidAuthority));

        // Hidden-occupant collisions must escape `ImportRejected` without
        // exposing `ArchivePathConflict` or the colliding entry path.
        let hidden_err = PreflightError::at(DomainError::ResourceNotFound.into(), "hidden.md")
            .outcome()
            .unwrap_err();
        assert_eq!(hidden_err, PortError::Domain(DomainError::ResourceNotFound));

        for domain in [
            DomainError::SpaceReadOnly,
            DomainError::AccessDenied,
            DomainError::AbilityWriteForbidden,
        ] {
            let outcome = PreflightError::at(domain.into(), "note.md")
                .outcome()
                .unwrap();
            assert!(matches!(
                outcome,
                notarium_canonical::JobCompletionOutcome::ImportRejected(diag)
                    if diag.reason == ValidationReason::InvalidAuthority
                        && diag.path.as_deref() == Some("note.md")
            ));
        }
    }

    #[test]
    fn entry_budget_exhausted_by_implicit_dir_rejects_before_decoding_note() {
        let scratch = Scratch::new();
        let body = "# Valid note payload\n";
        let mut bytes = zip(&[("docs/A.md", body)]);
        let pos = bytes
            .windows(body.len())
            .position(|window| window == body.as_bytes())
            .expect("stored payload bytes must appear in fixture archive");
        // Corrupt the stored payload so decoding the note would fail CRC with InvalidArchive.
        bytes[pos] ^= 0xff;

        let tight = ImportLimits {
            entries: 1,
            ..ImportLimits::default()
        };
        let err = prepare_with_limits(bytes.clone(), &scratch.0.join("plan-1.sqlite"), tight)
            .unwrap_err();
        assert_eq!(err.error, invalid(ValidationReason::BudgetExceeded));
        assert_eq!(err.path.as_deref(), Some("docs/A.md"));

        let permissive = ImportLimits {
            entries: 2,
            ..ImportLimits::default()
        };
        let err =
            prepare_with_limits(bytes, &scratch.0.join("plan-2.sqlite"), permissive).unwrap_err();
        assert_eq!(err.error, invalid(ValidationReason::InvalidArchive));
        assert_eq!(err.path.as_deref(), Some("docs/A.md"));
    }
}
