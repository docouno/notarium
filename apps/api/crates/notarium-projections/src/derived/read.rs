use std::collections::BTreeMap;

use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ids::{ChatThreadId, FolderId, NoteId, SpaceId, SpaceSeq, ThreadEntrySeq},
    model::HistoryScope,
    ports::{PageLimit, ViewRef},
};

use super::{
    DerivedStore, invalid_row, mismatch, not_ready,
    records::*,
    sql::{
        Kind, SqlColumn, SqlRecord, SqlTransaction, SqlValue, pad_sqlite_in, placeholders, value,
    },
    stale,
};

pub(crate) struct GroupRankRange<'a> {
    pub after: Option<(&'a str, &'a NoteId)>,
    pub through: Option<(&'a str, &'a NoteId)>,
}

impl DerivedStore {
    /// Keep the full comparison for exact matches, bytewise ranges and
    /// pagination. The additional condition can only narrow the index scan.
    pub(super) fn add_prefix_bound(
        &self,
        filter: &mut String,
        params: &mut Vec<SqlValue>,
        column: &'static str,
        op: &'static str,
        text: &str,
    ) {
        use super::schema::KEY_CHARS;
        use std::fmt::Write;
        if self.database.is_postgres() {
            write!(filter, " AND substr({column}, 1, {KEY_CHARS}) {op} ?")
                .expect("writing a String");
            params.push(value(&text.chars().take(KEY_CHARS).collect::<String>()));
        }
    }

    pub async fn watermarks(
        &self,
        space: &SpaceId,
    ) -> Result<Option<ProjectionWatermark>, PortError> {
        let space = space.clone();
        self.database
            .read(move |mut tx| {
                Box::pin(async move {
                    watermark(&mut tx, &space)
                        .await?
                        .map(WatermarkRecord::watermark)
                        .transpose()
                })
            })
            .await
    }

    pub async fn hydrate(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        dense_ids: &[u32],
    ) -> Result<Vec<Option<ProjectedNote>>, PortError> {
        if dense_ids.is_empty() {
            self.check_cut(scope, cut).await?;
            return Ok(Vec::new());
        }
        check_batch(dense_ids.len())?;
        let rows = self
            .at_cut_in_u32::<ProjectedNote>(scope, cut, "dense_id", dense_ids)
            .await?;
        Ok(in_request_order(dense_ids, rows, |row| row.dense_id))
    }

    pub async fn hydrate_folders(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        folder_ids: &[FolderId],
    ) -> Result<BTreeMap<FolderId, ProjectedFolder>, PortError> {
        Ok(self
            .folder_rows::<ProjectedFolder>(scope, cut, folder_ids)
            .await?
            .into_iter()
            .map(|row| (row.folder_id.clone(), row))
            .collect())
    }

    pub(crate) async fn card_folders(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        folder_ids: &[FolderId],
    ) -> Result<BTreeMap<FolderId, CardFolder>, PortError> {
        Ok(self
            .folder_rows::<CardFolder>(scope, cut, folder_ids)
            .await?
            .into_iter()
            .map(|row| (row.folder_id.clone(), row))
            .collect())
    }

    async fn folder_rows<R: SqlRecord + Send + 'static>(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        folder_ids: &[FolderId],
    ) -> Result<Vec<R>, PortError> {
        if folder_ids.is_empty() {
            self.check_cut(scope, cut).await?;
            return Ok(Vec::new());
        }
        check_batch(folder_ids.len())?;
        let keys = folder_ids.iter().map(|id| id.as_str().to_owned()).collect();
        self.at_cut_in_text(scope, cut, "folder_id", keys).await
    }

    pub async fn notes_page(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        after: Option<u32>,
        limit: PageLimit,
    ) -> Result<Vec<ProjectedNote>, PortError> {
        // Measure only the next keyset before fetching full rows. The
        // scalar upper bound keeps both scans on (space_id, dense_id).
        // Allow 512 bytes per row for IDs, digests and scalars. Always
        // admit the first row even if it exceeds the staging budget.
        let after = after.map_or(-1, i64::from);
        self.at_cut(
            scope,
            cut,
            "dense_id > ? AND dense_id <= (
                WITH sizes AS (
                    SELECT dense_id,
                        512 + octet_length(slug) + octet_length(slug_fold)
                        + octet_length(title) + octet_length(title_fold) + octet_length(preview)
                        + coalesce(octet_length(memory_slot), 0)
                        + octet_length(tags_msgpack) + octet_length(view_blocks_msgpack)
                        + octet_length(raw_fields_msgpack) + octet_length(header_diagnostic_msgpack)
                        + octet_length(evaluated_fields_msgpack) + octet_length(diagnostics_msgpack)
                        AS row_bytes
                    FROM projected_notes
                    WHERE space_id = ? AND dense_id > ?
                    ORDER BY dense_id LIMIT ?
                ), totals AS (
                    SELECT dense_id, SUM(row_bytes) OVER (ORDER BY dense_id) AS page_bytes
                    FROM sizes
                )
                SELECT COALESCE(MAX(dense_id) FILTER (WHERE page_bytes <= ?), MIN(dense_id))
                FROM totals
            )",
            vec![
                value(&after),
                value(&scope.space_id),
                value(&after),
                value(&limit.get()),
                value(&(super::MAX_STAGE_BYTES as i64)),
                value(&limit.get()),
            ],
            "ORDER BY dense_id LIMIT ?",
        )
        .await
    }

    pub async fn folders_page(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        after: Option<u32>,
        limit: PageLimit,
    ) -> Result<Vec<ProjectedFolder>, PortError> {
        #[cfg(test)]
        self.folder_page_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.dense_page(scope, cut, "dense_folder_id", after, limit)
            .await
    }

    /// Active paths already exclude folders below a trashed ancestor.
    pub(crate) async fn active_descendants(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        folder: &FolderId,
        path: &str,
        project: Option<&FolderId>,
    ) -> Result<Vec<FolderId>, PortError> {
        let mut filter = "norm_path_prefix IS NOT NULL AND folder_id <> ?".to_owned();
        let mut args = vec![value(folder)];
        if let Some(project) = project {
            filter.push_str(" AND project_folder_id IS NOT NULL AND project_folder_id = ?");
            args.push(value(project));
        }
        if !path.is_empty() {
            let lower = format!("{path}/");
            let upper = format!("{path}0");
            filter.push_str(" AND norm_path_prefix >= ? AND norm_path_prefix < ?");
            args.extend([value(&lower), value(&upper)]);
            self.add_prefix_bound(&mut filter, &mut args, "norm_path_prefix", ">=", &lower);
            self.add_prefix_bound(&mut filter, &mut args, "norm_path_prefix", "<=", &upper);
        }
        let rows = self
            .at_cut::<FolderIdentity>(scope, cut, filter, args, "")
            .await?;
        let mut ids: Vec<FolderId> = rows.into_iter().map(|row| row.folder_id).collect();
        ids.sort_unstable();
        Ok(ids)
    }

    pub async fn folder_alias_page(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        after: Option<&ProjectedFolderAlias>,
        limit: PageLimit,
    ) -> Result<Vec<ProjectedFolderAlias>, PortError> {
        #[cfg(test)]
        self.folder_page_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut args = Vec::new();
        let filter = if let Some(alias) = after {
            if alias.space_id != scope.space_id {
                return Err(DomainError::validation(ValidationReason::CursorScopeMismatch).into());
            }
            args.extend([
                value(&alias.old_parent_folder_id),
                value(&alias.old_slug_fold),
                value(&alias.created_seq),
                value(&alias.target_folder_id),
            ]);
            "(old_parent_folder_id, old_slug_fold, created_seq, target_folder_id) > (?, ?, ?, ?)"
        } else {
            "1 = 1"
        };
        args.push(value(&limit.get()));
        self.at_cut(
            scope,
            cut,
            filter,
            args,
            "ORDER BY old_parent_folder_id, old_slug_fold, created_seq, target_folder_id LIMIT ?",
        )
        .await
    }

    async fn dense_page<R: SqlRecord + Send + 'static>(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        id: &'static str,
        after: Option<u32>,
        limit: PageLimit,
    ) -> Result<Vec<R>, PortError> {
        let filter = format!("{id} > ?");
        let suffix = format!("ORDER BY {id} ASC LIMIT ?");
        let after = after.map_or(-1, i64::from);
        self.at_cut(
            scope,
            cut,
            filter,
            vec![value(&after), value(&limit.get())],
            suffix,
        )
        .await
    }

    pub async fn note_by_id(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        note: &NoteId,
    ) -> Result<Option<ProjectedNote>, PortError> {
        Ok(self
            .at_cut(scope, cut, "note_id = ?", vec![value(note)], "")
            .await?
            .pop())
    }

    pub async fn folder_by_id(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        folder: &FolderId,
    ) -> Result<Option<ProjectedFolder>, PortError> {
        Ok(self
            .at_cut(scope, cut, "folder_id = ?", vec![value(folder)], "")
            .await?
            .pop())
    }

    pub async fn view_descriptor(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        view: &ViewRef,
    ) -> Result<Option<ProjectedViewDescriptor>, PortError> {
        Ok(self
            .at_cut(
                scope,
                cut,
                "view_note_id = ? AND view_key = ?",
                vec![value(&view.note), value(&view.key)],
                "",
            )
            .await?
            .pop())
    }

    pub async fn view_rank_page(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        view: &ViewRef,
        after: Option<&NoteId>,
        limit: PageLimit,
    ) -> Result<Vec<ProjectedViewRank>, PortError> {
        let mut params = vec![value(&view.note), value(&view.key)];
        let filter = if let Some(after) = after {
            params.push(value(after));
            "view_note_id = ? AND view_key = ? AND target_note_id > ?"
        } else {
            "view_note_id = ? AND view_key = ?"
        };
        params.push(value(&limit.get()));
        self.at_cut(
            scope,
            cut,
            filter,
            params,
            "ORDER BY target_note_id ASC LIMIT ?",
        )
        .await
    }

    pub(crate) async fn candidate_ranks(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        view: &ViewRef,
        targets: &[NoteId],
    ) -> Result<Vec<ProjectedViewRank>, PortError> {
        if targets.is_empty() {
            self.check_cut(scope, cut).await?;
            return Ok(Vec::new());
        }
        check_batch(targets.len())?;
        #[cfg(test)]
        {
            self.rank_read_work.lock().unwrap().targets += targets.len();
        }
        let scope = scope.clone();
        let view = view.clone();
        let ids: Vec<String> = targets.iter().map(|id| id.as_str().to_owned()).collect();
        self.database
            .read(move |mut tx| {
                Box::pin(async move {
                    let row = watermark(&mut tx, &scope.space_id)
                        .await?
                        .ok_or_else(not_ready)?;
                    assert_cut(&row, &scope, cut)?;
                    let cols = ProjectedViewRank::columns();
                    let table = ProjectedViewRank::TABLE;
                    if tx.postgres() {
                        let sql = format!(
                            "SELECT {cols} FROM {table} WHERE space_id = ? AND view_note_id = ? AND view_key = ? AND target_note_id = ANY(?)"
                        );
                        tx.records(
                            &sql,
                            vec![
                                value(&scope.space_id),
                                value(&view.note),
                                value(&view.key),
                                SqlValue::TextArray(ids),
                            ],
                        )
                        .await
                    } else {
                        let padded = pad_sqlite_in(&ids);
                        let mut params = Vec::with_capacity(3 + padded.len());
                        params.extend([
                            value(&scope.space_id),
                            value(&view.note),
                            value(&view.key),
                        ]);
                        params.extend(padded.iter().map(value));
                        let sql = format!(
                            "SELECT {cols} FROM {table} WHERE space_id = ? AND view_note_id = ? AND view_key = ? AND target_note_id IN ({})",
                            placeholders(padded.len())
                        );
                        tx.records(&sql, params).await
                    }
                })
            })
            .await
    }

    pub(crate) async fn group_rank_page(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        view: &ViewRef,
        group: &str,
        range: GroupRankRange<'_>,
        limit: PageLimit,
    ) -> Result<Vec<GroupRankPosition>, PortError> {
        let mut filter = String::from("view_note_id = ? AND view_key = ? AND group_key_hex = ?");
        let mut params = vec![
            value(&view.note),
            value(&view.key),
            value(&group.to_owned()),
        ];
        if let Some((rank, note)) = range.after {
            filter.push_str(" AND (sort_rank_lexo, target_note_id) > (?, ?)");
            params.extend([value(&rank.to_owned()), value(note)]);
        }
        if let Some((rank, note)) = range.through {
            filter.push_str(" AND (sort_rank_lexo, target_note_id) <= (?, ?)");
            params.extend([value(&rank.to_owned()), value(note)]);
        }
        params.push(value(&limit.get()));
        let rows = self
            .at_cut(
                scope,
                cut,
                filter,
                params,
                "ORDER BY sort_rank_lexo, target_note_id LIMIT ?",
            )
            .await?;
        #[cfg(test)]
        {
            self.rank_read_work.lock().unwrap().positions += rows.len();
        }
        Ok(rows)
    }

    pub(crate) async fn unranked_candidates(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        view: &ViewRef,
        group: &str,
        candidates: &[u32],
    ) -> Result<Vec<u32>, PortError> {
        if candidates.is_empty() {
            self.check_cut(scope, cut).await?;
            return Ok(Vec::new());
        }
        check_batch(candidates.len())?;
        #[cfg(test)]
        {
            self.rank_read_work.lock().unwrap().targets += candidates.len();
        }
        let scope = scope.clone();
        let view = view.clone();
        let group = group.to_owned();
        let ids = candidates
            .iter()
            .map(|&id| i64::from(id))
            .collect::<Vec<_>>();
        self.database
            .read(move |mut tx| {
                Box::pin(async move {
                    let row = watermark(&mut tx, &scope.space_id)
                        .await?
                        .ok_or_else(not_ready)?;
                    assert_cut(&row, &scope, cut)?;
                    let mut params = vec![value(&scope.space_id)];
                    let predicate = if tx.postgres() {
                        params.push(SqlValue::IntArray(ids));
                        "n.dense_id = ANY(?)".to_owned()
                    } else {
                        let padded = pad_sqlite_in(&ids);
                        let marks = placeholders(padded.len());
                        params.extend(padded.iter().map(value));
                        format!("n.dense_id IN ({marks})")
                    };
                    params.extend([value(&view.note), value(&view.key), value(&group)]);
                    let sql = format!(
                        "SELECT n.dense_id FROM projected_notes n
                WHERE n.space_id = ? AND {predicate} AND NOT EXISTS (
                SELECT 1 FROM projected_view_ranks r WHERE r.space_id = n.space_id
                AND r.view_note_id = ? AND r.view_key = ? AND r.group_key_hex = ?
                AND r.target_note_id = n.note_id)"
                    );
                    tx.select(&sql, params, &[Kind::Integer])
                        .await?
                        .into_iter()
                        .map(|mut row| u32::read(row.pop().ok_or_else(invalid_row)?))
                        .collect()
                })
            })
            .await
    }

    pub async fn chat_ref_page(
        &self,
        scope: &HistoryScope,
        target: &NoteId,
        after: Option<(&SpaceId, &ChatThreadId, ThreadEntrySeq)>,
        limit: PageLimit,
    ) -> Result<Vec<ProjectedChatRef>, PortError> {
        let scope = scope.clone();
        let mut params = vec![
            value(&scope.space_id),
            value(&scope.incarnation),
            value(target),
        ];
        let mut filter =
            String::from("target_space_id = ? AND target_incarnation = ? AND target_note_id = ?");
        if let Some((space, thread, entry)) = after {
            filter.push_str(" AND (thread_space_id, thread_id, entry_seq) > (?, ?, ?)");
            params.extend([value(space), value(thread), value(&entry)]);
        }
        params.push(value(&limit.get()));
        let columns = ProjectedChatRef::columns();
        let sql = format!(
            "SELECT {columns} FROM chat_note_refs WHERE {filter}
            ORDER BY thread_space_id, thread_id, entry_seq LIMIT ?"
        );
        self.database
            .read(move |mut tx| {
                Box::pin(async move {
                    let row = watermark(&mut tx, &scope.space_id)
                        .await?
                        .ok_or_else(not_ready)?;
                    assert_cut(&row, &scope, row.projected_seq)?;
                    tx.records(&sql, params).await
                })
            })
            .await
    }

    #[cfg(test)]
    pub async fn latest_trusted_checkpoint(
        &self,
        scope: &HistoryScope,
        seq: SpaceSeq,
    ) -> Result<Option<TrustedCheckpoint>, PortError> {
        Ok(self
            .select_current::<TrustedCheckpoint>(
                "WHERE space_id = ? AND history_incarnation = ? AND seq = ?
              ORDER BY format_version DESC, platform_abi, publication_id LIMIT 1",
                vec![
                    value(&scope.space_id),
                    value(&scope.incarnation),
                    value(&seq),
                ],
            )
            .await?
            .pop())
    }

    pub(crate) async fn trusted_checkpoint(
        &self,
        scope: &HistoryScope,
        seq: SpaceSeq,
        format_version: u32,
        platform_abi: &str,
        publication_id: &str,
    ) -> Result<Option<TrustedCheckpoint>, PortError> {
        let values = vec![
            value(&scope.space_id),
            value(&scope.incarnation),
            value(&seq),
            value(&format_version),
            value(&platform_abi.to_owned()),
            value(&publication_id.to_owned()),
        ];
        Ok(self
            .select_current::<TrustedCheckpoint>(
                "WHERE space_id = ? AND history_incarnation = ? AND seq = ?
             AND format_version = ? AND platform_abi = ? AND publication_id = ?",
                values,
            )
            .await?
            .pop())
    }

    pub(super) async fn select_current<R: SqlRecord + Send + 'static>(
        &self,
        filter: impl Into<String>,
        params: Vec<SqlValue>,
    ) -> Result<Vec<R>, PortError> {
        let columns = R::columns();
        let table = R::TABLE;
        let filter = filter.into();
        let sql = format!("SELECT {columns} FROM {table} {filter}");
        self.database
            .read(move |mut tx| Box::pin(async move { tx.records(&sql, params).await }))
            .await
    }

    pub(super) async fn check_cut(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
    ) -> Result<(), PortError> {
        let scope = scope.clone();
        self.database
            .read(move |mut tx| {
                Box::pin(async move {
                    let row = watermark(&mut tx, &scope.space_id)
                        .await?
                        .ok_or_else(not_ready)?;
                    assert_cut(&row, &scope, cut)
                })
            })
            .await
    }

    pub(super) async fn at_cut<R: SqlRecord + Send + 'static>(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        filter: impl Into<String>,
        params: Vec<SqlValue>,
        suffix: impl Into<String>,
    ) -> Result<Vec<R>, PortError> {
        let scope = scope.clone();
        let filter = filter.into();
        let suffix = suffix.into();
        self.database
            .read(move |mut tx| {
                Box::pin(async move {
                    let row = watermark(&mut tx, &scope.space_id)
                        .await?
                        .ok_or_else(not_ready)?;
                    assert_cut(&row, &scope, cut)?;
                    let cols = R::columns();
                    let table = R::TABLE;
                    let mut args = vec![value(&scope.space_id)];
                    args.extend(params);
                    let sql = format!(
                        "SELECT {cols} FROM {table} WHERE space_id = ? AND ({filter}) {suffix}"
                    );
                    tx.records(&sql, args).await
                })
            })
            .await
    }

    pub(super) async fn at_cut_in_u32<R: SqlRecord + Send + 'static>(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        column: &'static str,
        ids: &[u32],
    ) -> Result<Vec<R>, PortError> {
        let scope = scope.clone();
        let ids: Vec<i64> = ids.iter().map(|id| i64::from(*id)).collect();
        self.database
            .read(move |mut tx| {
                Box::pin(async move {
                    let row = watermark(&mut tx, &scope.space_id)
                        .await?
                        .ok_or_else(not_ready)?;
                    assert_cut(&row, &scope, cut)?;
                    let cols = R::columns();
                    let table = R::TABLE;
                    if tx.postgres() {
                        let sql = format!(
                            "SELECT {cols} FROM {table} WHERE space_id = ? AND {column} = ANY(?)"
                        );
                        tx.records(&sql, vec![value(&scope.space_id), SqlValue::IntArray(ids)])
                            .await
                    } else {
                        let padded = pad_sqlite_in(&ids);
                        let mut args = Vec::with_capacity(1 + padded.len());
                        args.push(value(&scope.space_id));
                        args.extend(padded.iter().map(value));
                        let sql = format!(
                            "SELECT {cols} FROM {table} WHERE space_id = ? AND {column} IN ({})",
                            placeholders(padded.len())
                        );
                        if padded.len() <= 256 {
                            tx.records(&sql, args).await
                        } else {
                            tx.records_uncached(&sql, args).await
                        }
                    }
                })
            })
            .await
    }

    async fn at_cut_in_text<R: SqlRecord + Send + 'static>(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        column: &'static str,
        ids: Vec<String>,
    ) -> Result<Vec<R>, PortError> {
        let scope = scope.clone();
        self.database
            .read(move |mut tx| {
                Box::pin(async move {
                    let row = watermark(&mut tx, &scope.space_id)
                        .await?
                        .ok_or_else(not_ready)?;
                    assert_cut(&row, &scope, cut)?;
                    let cols = R::columns();
                    let table = R::TABLE;
                    if tx.postgres() {
                        let sql = format!(
                            "SELECT {cols} FROM {table} WHERE space_id = ? AND {column} = ANY(?)"
                        );
                        tx.records(&sql, vec![value(&scope.space_id), SqlValue::TextArray(ids)])
                            .await
                    } else {
                        let padded = pad_sqlite_in(&ids);
                        let mut args = Vec::with_capacity(1 + padded.len());
                        args.push(value(&scope.space_id));
                        args.extend(padded.iter().map(value));
                        let sql = format!(
                            "SELECT {cols} FROM {table} WHERE space_id = ? AND {column} IN ({})",
                            placeholders(padded.len())
                        );
                        if padded.len() <= 256 {
                            tx.records(&sql, args).await
                        } else {
                            tx.records_uncached(&sql, args).await
                        }
                    }
                })
            })
            .await
    }
}

pub(super) async fn watermark(
    tx: &mut SqlTransaction<'_>,
    space: &SpaceId,
) -> Result<Option<WatermarkRecord>, PortError> {
    let table = WatermarkRecord::TABLE;
    let columns = WatermarkRecord::columns();
    let sql = format!("SELECT {columns} FROM {table} WHERE space_id = ?");
    let mut rows = tx.records(&sql, vec![value(space)]).await?;
    if rows.len() > 1 {
        return Err(invalid_row());
    }
    Ok(rows.pop())
}

pub(super) fn assert_cut(
    row: &WatermarkRecord,
    scope: &HistoryScope,
    cut: SpaceSeq,
) -> Result<(), PortError> {
    if row.history_incarnation != scope.incarnation {
        return Err(mismatch());
    }
    if row.seed_in_progress || cut > row.projected_seq {
        return Err(not_ready());
    }
    if cut < row.projected_seq {
        return Err(stale());
    }
    Ok(())
}

fn check_batch(size: usize) -> Result<(), PortError> {
    if size > usize::from(PageLimit::new(200).expect("maximum page size").get()) {
        Err(DomainError::validation(ValidationReason::InvalidLimit).into())
    } else {
        Ok(())
    }
}

impl DerivedStore {
    pub async fn folder_by_path(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        normalized_path: &str,
    ) -> Result<Option<ProjectedFolder>, PortError> {
        let mut filter = String::from("norm_path_prefix = ?");
        let mut args = vec![value(&normalized_path.to_owned())];
        self.add_prefix_bound(
            &mut filter,
            &mut args,
            "norm_path_prefix",
            "=",
            normalized_path,
        );
        let mut rows = self
            .at_cut::<ProjectedFolder>(scope, cut, filter, args, "LIMIT 2")
            .await?;
        if rows.len() > 1 {
            return Err(invalid_row());
        }
        Ok(rows.pop())
    }

    /// Reads only the metadata needed to compare candidates at the current cut.
    pub async fn hydrate_query_rows(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        dense_ids: &[u32],
    ) -> Result<Vec<Option<ProjectedQueryRow>>, PortError> {
        if dense_ids.is_empty() {
            self.check_cut(scope, cut).await?;
            return Ok(Vec::new());
        }
        check_batch(dense_ids.len())?;
        let rows = self
            .at_cut_in_u32::<ProjectedQueryRow>(scope, cut, "dense_id", dense_ids)
            .await?;
        Ok(in_request_order(dense_ids, rows, |row| row.dense_id))
    }
}

fn in_request_order<R: Clone>(
    ids: &[u32],
    rows: Vec<R>,
    dense: impl Fn(&R) -> u32,
) -> Vec<Option<R>> {
    // Preserve empty slots and duplicate IDs. Transfer each row into its last
    // position so a normal hydration never copies its card or field payload.
    let last_positions: BTreeMap<_, _> =
        ids.iter().enumerate().map(|(pos, id)| (id, pos)).collect();
    let mut rows: BTreeMap<_, _> = rows.into_iter().map(|row| (dense(&row), row)).collect();
    ids.iter()
        .enumerate()
        .map(|(position, id)| {
            if last_positions[id] == position {
                rows.remove(id)
            } else {
                rows.get(id).cloned()
            }
        })
        .collect()
}

#[cfg(test)]
mod query_plan_tests {
    #[test]
    fn sqlite_active_descendants_uses_projected_folder_paths_index() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(&super::super::schema::sqlite_ddl())
            .unwrap();
        for sql in [
            "EXPLAIN QUERY PLAN SELECT folder_id FROM projected_folders
             WHERE space_id = ? AND norm_path_prefix IS NOT NULL AND folder_id <> ?",
            "EXPLAIN QUERY PLAN SELECT folder_id FROM projected_folders
             WHERE space_id = ? AND norm_path_prefix IS NOT NULL AND folder_id <> ?
               AND norm_path_prefix >= ? AND norm_path_prefix < ?",
        ] {
            let mut stmt = db.prepare(sql).unwrap();
            let mut rows = stmt.raw_query();
            let mut plan = Vec::new();
            while let Some(row) = rows.next().unwrap() {
                plan.push(row.get::<_, String>(3).unwrap());
            }
            assert!(
                plan.iter()
                    .any(|step| step.contains("COVERING INDEX projected_folder_paths")),
                "{sql}\nplan={plan:?}"
            );
            assert!(
                !plan.iter().any(|step| step.contains("TEMP B-TREE")),
                "{sql}\nplan={plan:?}"
            );
        }

        for sql in [
            "EXPLAIN QUERY PLAN SELECT folder_id FROM projected_folders
             WHERE space_id = ? AND norm_path_prefix IS NOT NULL AND folder_id <> ?
               AND project_folder_id IS NOT NULL AND project_folder_id = ?",
            "EXPLAIN QUERY PLAN SELECT folder_id FROM projected_folders
             WHERE space_id = ? AND norm_path_prefix IS NOT NULL AND folder_id <> ?
               AND project_folder_id IS NOT NULL AND project_folder_id = ?
               AND norm_path_prefix >= ? AND norm_path_prefix < ?",
        ] {
            let mut stmt = db.prepare(sql).unwrap();
            let mut rows = stmt.raw_query();
            let mut plan = Vec::new();
            while let Some(row) = rows.next().unwrap() {
                plan.push(row.get::<_, String>(3).unwrap());
            }
            assert!(
                plan.iter()
                    .any(|step| step.contains("COVERING INDEX projected_folder_project")),
                "{sql}\nplan={plan:?}"
            );
        }
    }
}
