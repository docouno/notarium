//! Check the MessagePack framing without allocating a value tree. Serde can
//! buffer an entire adjacently tagged payload (including ignored fields) when
//! the content precedes its tag. The SQL byte limit alone cannot bound that tree.
use super::{PortError, ValidationReason, invalid, invalid_history};
use notarium_canonical::codec::{MAX_MSGPACK_DECODE_BYTES, decode_msgpack_bounded, encode_msgpack};
use notarium_core::query::{FieldObservation, FieldSchema, FieldType};

// Allow the 8,192 authored field nodes in both raw and evaluated form,
// including their variant tags and wrappers. A nested YAML collection
// contributes two containers (tagged value and collection) per level.
const MAX_NODES: usize = 128 * 1024;
const MAX_DEPTH: usize = 2 * 64 + 16;
const MAX_NOTE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy)]
enum Path {
    Other,
    Envelope,
    Payload,
    Data { tagged: bool },
    Title,
    EvaluatedFields,
}

fn exhausted() -> PortError {
    invalid(ValidationReason::BudgetExceeded)
}

pub(super) fn check(kind: &str, raw: &[u8]) -> Result<(), PortError> {
    let limit = if kind == "note" {
        MAX_NOTE_BYTES
    } else {
        MAX_MSGPACK_DECODE_BYTES
    };
    if raw.len() > limit {
        return Err(exhausted());
    }
    // A selected export can fill the body with 12-byte legacy NoteIds,
    // one string marker apiece. Leave room for the envelope and delegation.
    let max_nodes = if kind == "content_job" {
        MAX_MSGPACK_DECODE_BYTES / 13 + 128
    } else {
        MAX_NODES
    };
    let mut scan = Scan {
        bytes: raw,
        nodes_left: max_nodes - 1, // The envelope itself is one node.
        schema_left: MAX_MSGPACK_DECODE_BYTES,
    };
    // A smaller envelope cannot exhaust either the node or scalar budget.
    let path = if kind == "note" && raw.len() > MAX_NODES {
        Path::Envelope
    } else {
        Path::Other
    };
    scan.value(0, path)?;
    if !scan.bytes.is_empty() {
        return Err(invalid_history());
    }
    Ok(())
}

struct Scan<'a> {
    bytes: &'a [u8],
    nodes_left: usize,
    schema_left: usize,
}

impl<'a> Scan<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], PortError> {
        let (value, rest) = self
            .bytes
            .split_at_checked(len)
            .ok_or_else(invalid_history)?;
        self.bytes = rest;
        Ok(value)
    }

    fn length(&mut self, width: usize) -> Result<usize, PortError> {
        let bytes = self.take(width)?;
        Ok(bytes.iter().fold(0, |n, &b| (n << 8) | usize::from(b)))
    }

    // Charge all children before descending. Each needs at least a marker.
    fn reserve(&mut self, count: usize) -> Result<(), PortError> {
        if count > self.bytes.len() {
            return Err(invalid_history());
        }
        self.nodes_left = self.nodes_left.checked_sub(count).ok_or_else(exhausted)?;
        Ok(())
    }

    // evaluate_fields_with_schema adds one Absent per missing key. If the
    // header cannot be read, it repeats a single Bad diagnostic for every key.
    // Only these exact encodings may draw on the descriptor's byte budget.
    fn evaluated_fields(&mut self, depth: usize, len: usize) -> Result<(), PortError> {
        if len > self.bytes.len() / 2 {
            return Err(invalid_history());
        }
        let absent = encode_msgpack(&FieldObservation::<()>::Absent)?;
        // Map is the smallest declaration. Charge the encoded key as well.
        let declaration = encode_msgpack(&FieldSchema {
            kind: FieldType::Map,
            nullable: false,
        })?
        .len();
        let mut bad = None;
        for i in 0..len {
            let before = self.nodes_left;
            self.reserve(2)?;
            let start = self.bytes.len();
            let key = self.value(depth + 1, Path::Other)?;
            let value = self.bytes;
            let cost = start - value.len() + declaration;
            self.value(depth + 1, Path::Other)?;
            let encoded = &value[..value.len() - self.bytes.len()];
            if i == 0
                && let Ok(observation @ FieldObservation::Bad { .. }) =
                    decode_msgpack_bounded::<FieldObservation<()>>(
                        encoded,
                        MAX_MSGPACK_DECODE_BYTES,
                    )
                && encode_msgpack(&observation)? == encoded
            {
                bad = Some(encoded);
            }
            if key.is_some()
                && (encoded == absent || bad == Some(encoded))
                && let Some(left) = self.schema_left.checked_sub(cost)
            {
                self.schema_left = left;
                self.nodes_left = before;
            }
        }
        Ok(())
    }

    // Return the borrowed key for a string. Only the historical title in
    // payload.data can exceed the ordinary scalar limit. Bound other strings
    // before an unexpected type can be escaped into a decoder diagnostic.
    fn value(&mut self, depth: usize, path: Path) -> Result<Option<&'a [u8]>, PortError> {
        let marker = self.take(1)?[0];
        let width = match marker {
            0x00..=0x7f | 0xc0 | 0xc2 | 0xc3 | 0xe0..=0xff => 0,
            0xcc | 0xd0 => 1,
            0xcd | 0xd1 => 2,
            0xca | 0xce | 0xd2 => 4,
            0xcb | 0xcf | 0xd3 => 8,
            0xa0..=0xbf | 0xc4..=0xc6 | 0xd9..=0xdb => {
                let len = match marker {
                    0xc4 | 0xd9 => self.length(1)?,
                    0xc5 | 0xda => self.length(2)?,
                    0xc6 | 0xdb => self.length(4)?,
                    _ => usize::from(marker & 31),
                };
                // A bin value can also deserialize as a sequence of bytes.
                if (0xc4..=0xc6).contains(&marker) {
                    self.reserve(len)?;
                    self.take(len)?;
                    return Ok(None);
                }
                let value = self.take(len)?;
                if len > MAX_MSGPACK_DECODE_BYTES {
                    if !matches!(path, Path::Title) {
                        return Err(exhausted());
                    }
                    // Invalid UTF-8 can fall back to a byte visitor.
                    std::str::from_utf8(value).map_err(|_| invalid_history())?;
                }
                return Ok(Some(value));
            }
            0x80..=0x9f | 0xdc..=0xdf => {
                if depth >= MAX_DEPTH {
                    return Err(exhausted());
                }
                let len = match marker {
                    0xdc | 0xde => self.length(2)?,
                    0xdd | 0xdf => self.length(4)?,
                    _ => usize::from(marker & 15),
                };
                if matches!(marker, 0x80..=0x8f | 0xde | 0xdf) {
                    if matches!(path, Path::EvaluatedFields) {
                        self.evaluated_fields(depth, len)?;
                        return Ok(None);
                    }
                    self.reserve(len.checked_mul(2).ok_or_else(invalid_history)?)?;
                    let mut tagged = false;
                    for _ in 0..len {
                        let key = self.value(depth + 1, Path::Other)?;
                        let next = match (path, key) {
                            (Path::Envelope, Some(b"payload")) => Path::Payload,
                            (Path::Payload, Some(b"data")) => Path::Data { tagged },
                            (Path::Data { .. }, Some(b"title")) => Path::Title,
                            // Data before its tag can be buffered as a generic
                            // tree. Keep that entire form on the node budget.
                            (Path::Data { tagged: true }, Some(b"evaluated_fields")) => {
                                Path::EvaluatedFields
                            }
                            _ => Path::Other,
                        };
                        let value = self.value(depth + 1, next)?;
                        if matches!(path, Path::Payload) && key == Some(b"kind") {
                            tagged = value == Some(b"note");
                        }
                    }
                } else {
                    self.reserve(len)?;
                    for _ in 0..len {
                        self.value(depth + 1, Path::Other)?;
                    }
                }
                return Ok(None);
            }
            // No extension types or reserved markers in revision metadata v1.
            0xc1 | 0xc7..=0xc9 | 0xd4..=0xd8 => return Err(invalid_history()),
        };
        self.take(width)?;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_integrity::revisions::metadata;
    use notarium_canonical::codec::RevisionMetadataPayload;

    fn data_before_kind(extra: &[u8]) -> Vec<u8> {
        let mut bytes = encode_msgpack(&serde_json::json!({
            "version": 1, "payload": {
                "data": {"run_id": "legacyRun001", "last_seq": 1, "extra": null},
                "kind": "agent_run"
            }
        }))
        .unwrap();
        let key = b"\xa5extra";
        let offset = bytes.windows(key.len()).position(|s| s == key).unwrap() + key.len();
        bytes.splice(offset..=offset, extra.iter().copied());
        bytes
    }

    #[test]
    fn ignored_contents_are_bounded_before_tagged_deserialization() {
        let decode = |extra: &[u8]| metadata("agent_run", "legacyRun001", &data_before_kind(extra));
        assert!(matches!(
            decode(&[0x91, 0xc0]),
            Ok(RevisionMetadataPayload::AgentRun(_))
        ));

        let mut wide = vec![0xdd, 0, 0x30, 0, 0];
        wide.resize(5 + 3 * 1024 * 1024, 0xc0);
        assert_eq!(decode(&wide), Err(exhausted()));

        // Each sibling fits individually. Charge both map keys and values.
        let mut maps = vec![0x92];
        for _ in 0..2 {
            maps.extend_from_slice(&[0xde, 0x80, 0]);
            maps.resize(maps.len() + 2 * 32768, 0xc0);
        }
        assert_eq!(decode(&maps), Err(exhausted()));

        let mut deep = vec![0x91; MAX_DEPTH];
        deep.push(0xc0);
        assert_eq!(decode(&deep), Err(exhausted()));
    }

    #[test]
    fn only_direct_schema_observations_can_use_the_descriptor_budget() {
        use notarium_canonical::codec::evaluate_fields_with_schema;
        use notarium_core::error::Diagnostic;
        let schema = (0..16_384)
            .map(|i| {
                (
                    format!("field{i}"),
                    FieldSchema {
                        kind: FieldType::Map,
                        nullable: true,
                    },
                )
            })
            .collect();
        let diagnostic = Diagnostic {
            reason: ValidationReason::InvalidYaml,
            location: None,
        };
        let fields = evaluate_fields_with_schema(None, Some(&diagnostic), Some(&schema));
        let encoded = encode_msgpack(&fields).unwrap();
        let envelope = b"\x81\xa7payload\x82".as_slice();
        let tag = b"\xa4kind\xa4note".as_slice();
        let data = b"\xa4data\x81\xb0evaluated_fields".as_slice();
        let direct = [envelope, tag, data, &encoded].concat();
        check("note", &direct).unwrap();
        let buffered = [envelope, data, &encoded, tag].concat();
        assert_eq!(check("note", &buffered), Err(exhausted()));
        // The same bytes below an ignored key would be an arbitrary tree.
        let mut ignored = direct;
        ignored[envelope.len() + tag.len() + data.len() - 1] = b'X';
        assert_eq!(check("note", &ignored), Err(exhausted()));
        // A wide array instead of an observation still consumes every node.
        let mut forged = [envelope, tag, data, b"\x81\xa1k\xdd\x00\x02\x00\x00"].concat();
        forged.resize(forged.len() + MAX_NODES, 0xc0);
        assert_eq!(check("note", &forged), Err(exhausted()));
    }

    #[test]
    fn rejects_forged_lengths_truncation_and_trailing_values() {
        for marker in [0xc6, 0xdb, 0xdd, 0xdf] {
            assert!(check("note", &[marker, 0xff, 0xff, 0xff, 0xff]).is_err());
            assert!(check("note", &[marker, 0, 0]).is_err());
        }
        let mut raw = data_before_kind(&[0xc0]);
        raw.push(0xc0);
        assert_eq!(
            metadata("agent_run", "legacyRun001", &raw),
            Err(invalid_history())
        );
    }

    #[test]
    fn historical_note_title_can_fill_the_materialized_value_limit() {
        let mut raw = encode_msgpack(&serde_json::json!({
            "version": 1, "payload": { "kind": "note", "data": {
                "note_id": "legacyNote01", "parent_folder_id": "legacyRoot01", "is_root_child": true,
                "slug": "history", "slug_fold": "history", "title": "",
                "doc_class": "user-doc", "lifecycle": "Purged", "visibility_mask": 0,
                "byte_size": 0, "content_digest": null, "schema_revision": null,
                "raw_fields": null, "evaluated_fields": {}, "diagnostics": []
            }}
        }))
        .unwrap();
        let key = b"\xa5title";
        let offset = raw.windows(key.len()).position(|s| s == key).unwrap() + key.len();
        let title_len = MAX_NOTE_BYTES - raw.len() - 4;
        let tail = raw.split_off(offset + 1);
        raw[offset] = 0xdb;
        raw.extend_from_slice(&(title_len as u32).to_be_bytes());
        raw.resize(raw.len() + title_len, b'x');
        raw.extend_from_slice(&tail);
        assert_eq!(raw.len(), MAX_NOTE_BYTES);
        assert!(matches!(
            metadata("note", "legacyNote01", &raw),
            Ok(RevisionMetadataPayload::Note(n)) if n.title.len() == title_len
        ));
        assert_eq!(check("thread", &raw), Err(exhausted()));
        raw[offset + 5] = 0xff;
        assert_eq!(check("note", &raw), Err(invalid_history()));
        raw[offset + 5] = b'x';
        raw[offset] = 0xc6;
        assert_eq!(check("note", &raw), Err(exhausted()));
        raw[offset] = 0xdb;
        let payload = raw.windows(7).position(|s| s == b"payload").unwrap();
        raw[payload] = b'X';
        assert_eq!(check("note", &raw), Err(exhausted()));
    }
}
