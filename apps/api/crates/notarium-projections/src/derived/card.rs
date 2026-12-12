use std::collections::BTreeMap;

use notarium_core::{
    DomainError,
    classes::DocClass,
    document::charge_metadata,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, HistoryIncarnation, NoteId, RevisionId, SpaceSeq},
    model::{HistoryScope, Lifecycle},
    ports::PageLimit,
};

use super::{
    DerivedStore, invalid_row, mismatch, not_ready,
    read::{assert_cut, watermark},
    sql::{Kind, SqlColumn, SqlValue, pad_sqlite_in, placeholders, value},
};

#[derive(Clone)]
pub(crate) struct ListCardRow {
    pub space_id: notarium_core::ids::SpaceId,
    pub note_id: NoteId,
    pub rev_id: RevisionId,
    pub parent_folder_id: FolderId,
    pub doc_class: DocClass,
    pub lifecycle: Lifecycle,
    pub content_digest: Option<ContentDigest>,
    pub title: String,
    pub slug: String,
    pub tags: Vec<String>,
    pub view_type: Option<String>,
}

#[derive(Clone)]
pub(crate) struct CurrentCard {
    pub note: NoteId,
    pub revision: RevisionId,
    pub class: DocClass,
    pub lifecycle: Lifecycle,
    pub digest: ContentDigest,
    pub title: String,
    pub path: String,
    pub preview: String,
}

impl DerivedStore {
    /// One narrow SELECT checks the active cut and hydrates its current card
    /// rows and projected folder paths. None requests historical fallback.
    pub(crate) async fn hydrate_current_cards(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        ids: &[u32],
    ) -> Result<Option<Vec<Option<CurrentCard>>>, PortError> {
        if ids.is_empty() {
            return Ok(Some(Vec::new()));
        }
        PageLimit::new(
            u16::try_from(ids.len())
                .map_err(|_| DomainError::validation(ValidationReason::InvalidLimit))?,
        )?;
        let ids = ids.to_vec();
        let space = scope.space_id.clone();
        let incarnation = scope.incarnation;
        let kinds = [
            Kind::Bytes,
            Kind::Integer,
            Kind::Integer,
            Kind::Integer,
            Kind::Text,
            Kind::Text,
            Kind::Text,
            Kind::Text,
            Kind::Bytes,
            Kind::Text,
            Kind::Text,
            Kind::Text,
            Kind::Text,
        ];
        self.database
            .read(move |mut tx| {
                Box::pin(async move {
                    let rows = if tx.postgres() {
                        let sql = "SELECT w.history_incarnation, w.projected_seq, w.seed_in_progress,
                                    n.dense_id, n.note_id, n.rev_id, n.doc_class, n.lifecycle, n.content_digest,
                                    n.title, n.slug, n.preview, f.display_path_prefix
                             FROM space_projection_watermarks AS w
                             LEFT JOIN projected_notes AS n ON n.space_id = w.space_id AND n.dense_id = ANY(?)
                             LEFT JOIN projected_folders AS f ON f.space_id = n.space_id AND f.folder_id = n.parent_folder_id
                             WHERE w.space_id = ?";
                        let pg_ids = ids.iter().map(|&id| i64::from(id)).collect();
                        tx.select(sql, vec![SqlValue::IntArray(pg_ids), value(&space)], &kinds)
                            .await?
                    } else {
                        let padded = pad_sqlite_in(&ids);
                        let sql = format!(
                            "SELECT w.history_incarnation, w.projected_seq, w.seed_in_progress,
                                    n.dense_id, n.note_id, n.rev_id, n.doc_class, n.lifecycle, n.content_digest,
                                    n.title, n.slug, n.preview, f.display_path_prefix
                             FROM space_projection_watermarks AS w
                             LEFT JOIN projected_notes AS n ON n.space_id = w.space_id AND n.dense_id IN ({})
                             LEFT JOIN projected_folders AS f ON f.space_id = n.space_id AND f.folder_id = n.parent_folder_id
                             WHERE w.space_id = ?",
                            placeholders(padded.len()),
                        );
                        let params = padded
                            .iter()
                            .map(value)
                            .chain(std::iter::once(value(&space)))
                            .collect();
                        tx.select(&sql, params, &kinds).await?
                    };
                    if rows.is_empty() {
                        return Err(not_ready());
                    }
                    let mut cards = BTreeMap::new();
                    for row in rows {
                        let mut columns = row.into_iter();
                        if take::<HistoryIncarnation>(&mut columns)? != incarnation {
                            return Err(mismatch());
                        }
                        let actual = take::<SpaceSeq>(&mut columns)?;
                        if take::<bool>(&mut columns)? || actual < cut {
                            return Err(not_ready());
                        }
                        if actual > cut {
                            return Ok(None);
                        }
                        let Some(dense) = take::<Option<u32>>(&mut columns)? else {
                            continue;
                        };
                        let note = take(&mut columns)?;
                        let revision = take(&mut columns)?;
                        let class = take(&mut columns)?;
                        let lifecycle = take(&mut columns)?;
                        let Some(digest) = take::<Option<ContentDigest>>(&mut columns)? else {
                            continue;
                        };
                        let title = take(&mut columns)?;
                        let slug = take::<String>(&mut columns)?;
                        let preview = take(&mut columns)?;
                        let prefix =
                            take::<Option<String>>(&mut columns)?.ok_or_else(invalid_row)?;
                        let path = if prefix.is_empty() {
                            format!("{slug}.md")
                        } else {
                            format!("{prefix}/{slug}.md")
                        };
                        if cards
                            .insert(
                                dense,
                                CurrentCard {
                                    note,
                                    revision,
                                    class,
                                    lifecycle,
                                    digest,
                                    title,
                                    path,
                                    preview,
                                },
                            )
                            .is_some()
                        {
                            return Err(invalid_row());
                        }
                    }
                    Ok(Some(
                        ids.iter().map(|dense| cards.get(dense).cloned()).collect(),
                    ))
                })
            })
            .await
    }

    /// Hydrate directory metadata from the same projection cut as its keyset.
    pub(crate) async fn hydrate_list_rows(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        ids: &[u32],
        remaining: &mut usize,
    ) -> Result<Vec<Option<ListCardRow>>, PortError> {
        self.hydrate_card_rows(scope, cut, ids, remaining, true)
            .await
    }

    /// The tag filter needs the sorted effective tags, never the view blocks.
    pub(crate) async fn hydrate_tag_candidates(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        ids: &[u32],
        remaining: &mut usize,
    ) -> Result<Vec<Option<ListCardRow>>, PortError> {
        self.hydrate_card_rows(scope, cut, ids, remaining, false)
            .await
    }

    async fn hydrate_card_rows(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        ids: &[u32],
        remaining: &mut usize,
        include_views: bool,
    ) -> Result<Vec<Option<ListCardRow>>, PortError> {
        if ids.is_empty() {
            self.check_cut(scope, cut).await?;
            return Ok(Vec::new());
        }
        PageLimit::new(
            u16::try_from(ids.len())
                .map_err(|_| DomainError::validation(ValidationReason::InvalidLimit))?,
        )?;
        let scope = scope.clone();
        let req_ids = ids.to_vec();
        let kinds = [
            Kind::Integer,
            Kind::Text,
            Kind::Text,
            Kind::Text,
            Kind::Text,
            Kind::Text,
            Kind::Bytes,
            Kind::Text,
            Kind::Text,
            Kind::Bytes,
            Kind::Bytes,
            Kind::Bytes,
        ];
        let mut budget = *remaining;
        let (rows, left) = self
            .database
            .read(move |mut tx| {
                Box::pin(async move {
                    let row = watermark(&mut tx, &scope.space_id)
                        .await?
                        .ok_or_else(not_ready)?;
                    assert_cut(&row, &scope, cut)?;
                    let mut params = vec![value(&scope.space_id)];
                    let filter = if tx.postgres() {
                        let pg_ids = req_ids.iter().map(|&id| i64::from(id)).collect();
                        params.push(SqlValue::IntArray(pg_ids));
                        "dense_id = ANY(?)".to_owned()
                    } else {
                        let padded = pad_sqlite_in(&req_ids);
                        params.extend(padded.iter().map(value));
                        format!("dense_id IN ({})", placeholders(padded.len()))
                    };
                    let source = format!("FROM projected_notes WHERE space_id = ? AND {filter}");
                    // Charge each requested slot, including duplicates but not
                    // SQLite padding, before fetching any payload in this snapshot.
                    let mut counts = BTreeMap::<u32, usize>::new();
                    for &id in &req_ids {
                        *counts.entry(id).or_default() += 1;
                    }
                    let (view_size, view_column, kinds) = if include_views {
                        (
                            " + octet_length(view_blocks_msgpack)",
                            ", view_blocks_msgpack",
                            &kinds[..],
                        )
                    } else {
                        ("", "", &kinds[..kinds.len() - 1])
                    };
                    let sizes = format!(
                        "SELECT dense_id, CAST(octet_length(title) AS BIGINT) + octet_length(slug)
                            + octet_length(tags_msgpack) + octet_length(raw_fields_msgpack)
                            {view_size} {source}"
                    );
                    for raw in tx
                        .select(&sizes, params.clone(), &[Kind::Integer; 2])
                        .await?
                    {
                        let mut cols = raw.into_iter();
                        let id = take::<u32>(&mut cols)?;
                        let bytes = usize::try_from(take::<u64>(&mut cols)?).unwrap_or(usize::MAX);
                        let count = *counts.get(&id).ok_or_else(invalid_row)?;
                        charge_metadata(&mut budget, bytes.saturating_mul(count))?;
                    }
                    let sql = format!(
                        "SELECT dense_id, note_id, rev_id, parent_folder_id,
                                doc_class, lifecycle, content_digest, title, slug,
                                tags_msgpack, raw_fields_msgpack{view_column}
                         {source}"
                    );
                    let rows = tx.select(&sql, params, kinds).await?;
                    let mut map = BTreeMap::new();
                    for raw in rows {
                        let mut cols = raw.into_iter();
                        let dense_id = take::<u32>(&mut cols)?;
                        map.insert(
                            dense_id,
                            ListCardRow {
                                space_id: scope.space_id.clone(),
                                note_id: take(&mut cols)?,
                                rev_id: take(&mut cols)?,
                                parent_folder_id: take(&mut cols)?,
                                doc_class: take(&mut cols)?,
                                lifecycle: take(&mut cols)?,
                                content_digest: take(&mut cols)?,
                                title: take(&mut cols)?,
                                slug: take(&mut cols)?,
                                tags: {
                                    let inline: Vec<String> =
                                        super::decode_payload(&take::<Vec<u8>>(&mut cols)?)?;
                                    let raw = super::decode_payload::<Option<_>>(
                                        &take::<Vec<u8>>(&mut cols)?,
                                    )?;
                                    crate::runtime::records::effective_tags(&inline, raw.as_ref())
                                },
                                view_type: if include_views {
                                    crate::nota::first_view_type(&take::<Vec<u8>>(&mut cols)?)?
                                } else {
                                    None
                                },
                            },
                        );
                    }
                    let mut rows = Vec::with_capacity(req_ids.len());
                    for id in req_ids {
                        let count = counts.get_mut(&id).ok_or_else(invalid_row)?;
                        *count -= 1;
                        rows.push(if *count == 0 {
                            map.remove(&id)
                        } else {
                            map.get(&id).cloned()
                        });
                    }
                    Ok((rows, budget))
                })
            })
            .await?;
        *remaining = left;
        Ok(rows)
    }
}

fn take<T: SqlColumn>(values: &mut std::vec::IntoIter<SqlValue>) -> Result<T, PortError> {
    T::read(values.next().ok_or_else(invalid_row)?)
}
