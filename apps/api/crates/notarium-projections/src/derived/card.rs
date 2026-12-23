use std::collections::BTreeMap;

use notarium_core::{
    DomainError,
    classes::DocClass,
    document::{MAX_BATCH_METADATA_BYTES, charge_metadata},
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, HistoryIncarnation, NoteId, RevisionId, SpaceSeq},
    model::{HistoryScope, Lifecycle},
    ports::{MemorySlotBinding, PageLimit},
};

use super::{
    DerivedStore, invalid_row, mismatch, not_ready,
    sql::{Kind, SqlColumn, SqlValue, pad_sqlite_in, placeholders, value},
};

#[derive(Clone)]
pub(crate) struct CardRow {
    pub space_id: notarium_core::ids::SpaceId,
    pub note_id: NoteId,
    pub rev_id: RevisionId,
    pub parent_folder_id: FolderId,
    pub doc_class: DocClass,
    pub memory_slot: Option<MemorySlotBinding>,
    pub lifecycle: Lifecycle,
    pub content_digest: Option<ContentDigest>,
    pub title: String,
    pub slug: String,
    pub tags: Vec<String>,
    pub view_type: Option<String>,
    pub preview: String,
    pub path: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardFields {
    List,
    Tags,
    Preview,
}

const TAG_SIZE: &str = "octet_length(n.tags_msgpack) + octet_length(n.raw_fields_msgpack)";
const TAG_COLUMNS: &str = "n.tags_msgpack, n.raw_fields_msgpack";

struct PayloadColumns {
    size: String,
    names: String,
    kinds: Vec<Kind>,
    join: &'static str,
}

impl DerivedStore {
    /// None means that the requested cut is no longer available in this generation.
    pub(crate) async fn hydrate_current_cards(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        ids: &[u32],
    ) -> Result<Option<Vec<Option<CardRow>>>, PortError> {
        let mut remaining = MAX_BATCH_METADATA_BYTES;
        match self
            .hydrate_card_rows(scope, cut, ids, &mut remaining, CardFields::Preview)
            .await
        {
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::CursorStale =>
            {
                Ok(None)
            }
            other => other.map(Some),
        }
    }

    pub(crate) async fn hydrate_tag_candidates(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        ids: &[u32],
        remaining: &mut usize,
    ) -> Result<Vec<Option<CardRow>>, PortError> {
        self.hydrate_card_rows(scope, cut, ids, remaining, CardFields::Tags)
            .await
    }

    pub(crate) async fn hydrate_tag_payloads(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        ids: &[u32],
        remaining: &mut usize,
    ) -> Result<Vec<Option<Vec<String>>>, PortError> {
        let columns = PayloadColumns {
            size: TAG_SIZE.into(),
            names: TAG_COLUMNS.into(),
            kinds: vec![Kind::Integer, Kind::Bytes, Kind::Bytes],
            join: "",
        };
        self.hydrate_rows(scope, cut, ids, remaining, columns, |_, cols| {
            decode_tags(cols)
        })
        .await
    }

    pub(crate) async fn hydrate_card_rows(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        ids: &[u32],
        remaining: &mut usize,
        fields: CardFields,
    ) -> Result<Vec<Option<CardRow>>, PortError> {
        let mut kinds = vec![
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
        ];
        let (extra_size, extra_cols, join) = match fields {
            CardFields::Preview => {
                kinds.extend([Kind::Text, Kind::Text]);
                (
                    "octet_length(n.preview) + octet_length(f.display_path_prefix)
                     + CASE WHEN f.display_path_prefix = '' THEN 3 ELSE 4 END",
                    "n.preview, f.display_path_prefix",
                    "LEFT JOIN projected_folders f ON f.space_id = n.space_id
                        AND f.folder_id = n.parent_folder_id",
                )
            }
            CardFields::List => {
                kinds.extend([Kind::Bytes; 3]);
                (
                    "octet_length(n.tags_msgpack) + octet_length(n.raw_fields_msgpack)
                     + octet_length(n.view_blocks_msgpack)",
                    "n.tags_msgpack, n.raw_fields_msgpack, n.view_blocks_msgpack",
                    "",
                )
            }
            CardFields::Tags => {
                kinds.extend([Kind::Bytes; 2]);
                (TAG_SIZE, TAG_COLUMNS, "")
            }
        };
        let columns = PayloadColumns {
            size: format!(
                "CAST(octet_length(n.title) AS BIGINT) + octet_length(n.slug)
                 + coalesce(octet_length(n.memory_slot), 0) + {extra_size}"
            ),
            names: format!(
                "n.note_id, n.rev_id, n.parent_folder_id, n.doc_class, n.lifecycle,
                 n.content_digest, n.title, n.slug, n.memory_slot, {extra_cols}"
            ),
            kinds,
            join,
        };
        self.hydrate_rows(scope, cut, ids, remaining, columns, move |scope, cols| {
            let mut row = CardRow {
                space_id: scope.space_id.clone(),
                note_id: take(cols)?,
                rev_id: take(cols)?,
                parent_folder_id: take(cols)?,
                doc_class: take(cols)?,
                lifecycle: take(cols)?,
                content_digest: take(cols)?,
                title: take(cols)?,
                slug: take(cols)?,
                memory_slot: take(cols)?,
                tags: Vec::new(),
                view_type: None,
                preview: String::new(),
                path: String::new(),
            };
            if fields == CardFields::Preview {
                row.preview = take(cols)?;
                let prefix = take::<String>(cols)?;
                row.path = if prefix.is_empty() {
                    format!("{}.md", row.slug)
                } else {
                    format!("{prefix}/{}.md", row.slug)
                };
            } else {
                row.tags = decode_tags(cols)?;
                if fields == CardFields::List {
                    row.view_type = crate::nota::first_view_type(&take::<Vec<u8>>(cols)?)?;
                }
            }
            Ok(row)
        })
        .await
    }

    /// The size query and payload query share a read snapshot. Charge the
    /// requested slots, including duplicates but never SQLite padding.
    async fn hydrate_rows<T, F>(
        &self,
        scope: &HistoryScope,
        cut: SpaceSeq,
        ids: &[u32],
        remaining: &mut usize,
        columns: PayloadColumns,
        decode: F,
    ) -> Result<Vec<Option<T>>, PortError>
    where
        T: Clone + Send + 'static,
        F: Fn(&HistoryScope, &mut std::vec::IntoIter<SqlValue>) -> Result<T, PortError>
            + Send
            + 'static,
    {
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
        let mut budget = *remaining;
        let (rows, left) = self
            .database
            .read(move |mut tx| {
                Box::pin(async move {
                    let mut params = Vec::new();
                    let filter = if tx.postgres() {
                        let pg_ids = req_ids.iter().map(|&id| i64::from(id)).collect();
                        params.push(SqlValue::IntArray(pg_ids));
                        "n.dense_id = ANY(?)".to_owned()
                    } else {
                        let padded = pad_sqlite_in(&req_ids);
                        params.extend(padded.iter().map(value));
                        format!("n.dense_id IN ({})", placeholders(padded.len()))
                    };
                    params.push(value(&scope.space_id));
                    let mut counts = BTreeMap::<u32, usize>::new();
                    for &id in &req_ids {
                        *counts.entry(id).or_default() += 1;
                    }
                    let PayloadColumns {
                        size,
                        names,
                        kinds,
                        join,
                    } = columns;
                    let sizes = format!(
                        "SELECT w.history_incarnation, w.projected_seq, w.seed_in_progress,
                                n.dense_id, CAST({size} AS BIGINT)
                         FROM space_projection_watermarks w
                         LEFT JOIN projected_notes n ON n.space_id = w.space_id AND {filter}
                         {join} WHERE w.space_id = ?"
                    );
                    let sizes = tx
                        .select(
                            &sizes,
                            params.clone(),
                            &[
                                Kind::Bytes,
                                Kind::Integer,
                                Kind::Integer,
                                Kind::Integer,
                                Kind::Integer,
                            ],
                        )
                        .await?;
                    if sizes.is_empty() {
                        return Err(not_ready());
                    }
                    for raw in sizes {
                        let mut cols = raw.into_iter();
                        if take::<HistoryIncarnation>(&mut cols)? != scope.incarnation {
                            return Err(mismatch());
                        }
                        let actual = take::<SpaceSeq>(&mut cols)?;
                        if take::<bool>(&mut cols)? || actual < cut {
                            return Err(not_ready());
                        }
                        if actual > cut {
                            return Err(super::stale());
                        }
                        let Some(id) = take::<Option<u32>>(&mut cols)? else {
                            continue;
                        };
                        let bytes = usize::try_from(take::<u64>(&mut cols)?).unwrap_or(usize::MAX);
                        let count = *counts.get(&id).ok_or_else(invalid_row)?;
                        charge_metadata(&mut budget, bytes.saturating_mul(count))?;
                    }
                    let sql = format!(
                        "SELECT n.dense_id, {names} FROM projected_notes n {join}
                         WHERE {filter} AND n.space_id = ?"
                    );
                    let rows = tx.select(&sql, params, &kinds).await?;
                    let mut map = BTreeMap::new();
                    for raw in rows {
                        let mut cols = raw.into_iter();
                        let dense_id = take::<u32>(&mut cols)?;
                        let row = decode(&scope, &mut cols)?;
                        if map.insert(dense_id, row).is_some() {
                            return Err(invalid_row());
                        }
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

fn decode_tags(cols: &mut std::vec::IntoIter<SqlValue>) -> Result<Vec<String>, PortError> {
    let inline: Vec<String> = super::decode_payload(&take::<Vec<u8>>(cols)?)?;
    let raw = super::decode_payload::<Option<_>>(&take::<Vec<u8>>(cols)?)?;
    Ok(crate::runtime::records::effective_tags(
        &inline,
        raw.as_ref(),
    ))
}

fn take<T: SqlColumn>(values: &mut std::vec::IntoIter<SqlValue>) -> Result<T, PortError> {
    T::read(values.next().ok_or_else(invalid_row)?)
}
