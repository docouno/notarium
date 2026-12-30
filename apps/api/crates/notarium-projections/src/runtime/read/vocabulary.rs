//! Bounded vocabulary at the same projection cut as project counts.

use super::*;
use crate::{derived::DerivedStore, runtime::checkpoint_error};

const MAX_SCAN_NOTES: usize = 1_000;

pub(super) async fn collect(
    store: &DerivedStore,
    scope: &HistoryScope,
    seq: SpaceSeq,
    index: &IndexView,
    mut members: Bitmap,
) -> Result<(Vec<String>, Vec<String>), PortError> {
    index
        .andnot_posting_inplace(&mut members, &PostingKey::Encrypted)
        .map_err(checkpoint_error)?;
    if members.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut remaining = MAX_BATCH_METADATA_BYTES;
    let indexed_tags = index
        .visible_tags(&members, MAX_PROJECT_BOOTSTRAP_VALUES)
        .map_err(checkpoint_error)?
        .map(|tags| own_visible_tags(tags, &mut remaining))
        .transpose()?;
    let mut memory = index
        .posting(&PostingKey::DocClass(DocClass::AgentMemory))
        .map_err(checkpoint_error)?;
    memory.and_inplace(&members);
    // Exact tag postings need no card hydration. Bucketed tags use two
    // independent dense-order scans so neither population starves the other.
    let other = if indexed_tags.is_none() {
        members.andnot_inplace(&memory);
        members
    } else {
        Bitmap::new()
    };
    let mut tags = BTreeSet::new();
    let mut categories = BTreeSet::new();
    for subset in [memory, other] {
        let mut left = MAX_SCAN_NOTES;
        for mut page in query::dense_pages(&subset) {
            page.truncate(left);
            left -= page.len();
            for row in store
                .hydrate_tag_candidates(scope, seq, &page, &mut remaining)
                .await?
                .into_iter()
                .flatten()
            {
                if indexed_tags.is_none() {
                    for tag in row.tags {
                        remember_value(&mut tags, tag);
                    }
                }
                if row.doc_class == DocClass::AgentMemory
                    && let Some(category) =
                        row.memory_slot.map(|slot| slot.category).or_else(|| {
                            row.slug
                                .strip_prefix("memory-")
                                .filter(|c| !c.is_empty())
                                .map(str::to_owned)
                        })
                {
                    remember_value(&mut categories, category);
                }
            }
            if left == 0 {
                break;
            }
        }
    }
    Ok((
        indexed_tags.unwrap_or_else(|| tags.into_iter().collect()),
        categories.into_iter().collect(),
    ))
}

fn remember_value(values: &mut BTreeSet<String>, value: String) {
    values.insert(value);
    if values.len() > MAX_PROJECT_BOOTSTRAP_VALUES {
        values.pop_last();
    }
}

fn own_visible_tags(tags: Vec<&str>, remaining: &mut usize) -> DomainResult<Vec<String>> {
    for tag in &tags {
        charge_metadata(remaining, tag.len())?;
    }
    Ok(tags.into_iter().map(str::to_owned).collect())
}

#[cfg(test)]
mod tests;
