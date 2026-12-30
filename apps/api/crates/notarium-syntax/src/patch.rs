use crate::content_digest;
use notarium_core::{
    DomainError, DomainResult, error::ValidationReason, ids::*, patch::*, span::*,
};

/// Bind a command to the exact carrier operations without retaining their text.
pub fn plan_digest(plan: &CarrierPatchPlan) -> ContentDigest {
    let mut hash = blake3::Hasher::new();
    hash.update(plan.base_content_hash.as_bytes());
    hash.update(&(plan.body_range.start() as u64).to_be_bytes());
    hash.update(&(plan.body_range.end() as u64).to_be_bytes());
    hash.update(&(plan.edits.len() as u64).to_be_bytes());
    for edit in &plan.edits {
        hash.update(&[match edit.origin {
            CarrierEditOrigin::Header => 0,
            CarrierEditOrigin::Body => 1,
        }]);
        for offset in [
            edit.bytes.0.start(),
            edit.bytes.0.end(),
            edit.utf16.0.start(),
            edit.utf16.0.end(),
            edit.replacement_utf16_len,
            edit.replacement.len(),
        ] {
            hash.update(&(offset as u64).to_be_bytes());
        }
        hash.update(edit.replacement.as_bytes());
    }
    ContentDigest::from_bytes(*hash.finalize().as_bytes())
}

/// Keep the unchanged UTF-8 prefix and suffix out of a single replacement.
/// The returned coordinates refer to the original carrier.
pub fn minimal_edit(
    source: &str,
    origin: CarrierEditOrigin,
    span: ByteSpan,
    replacement: &str,
) -> DomainResult<(CarrierEditOrigin, ByteSpan, String)> {
    let (span, text) = minimal_edit_ref(source, span, replacement)?;
    Ok((origin, span, text.to_owned()))
}

/// Return the changed span in the original carrier and the corresponding
/// slice of the replacement without copying either string.
pub fn minimal_edit_ref<'a>(
    source: &str,
    span: ByteSpan,
    replacement: &'a str,
) -> DomainResult<(ByteSpan, &'a str)> {
    let original = span.slice(source)?;
    let mut prefix = original
        .bytes()
        .zip(replacement.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    while !original.is_char_boundary(prefix) || !replacement.is_char_boundary(prefix) {
        prefix -= 1;
    }
    let mut suffix = original[prefix..]
        .bytes()
        .rev()
        .zip(replacement[prefix..].bytes().rev())
        .take_while(|(a, b)| a == b)
        .count();
    while !original.is_char_boundary(original.len() - suffix)
        || !replacement.is_char_boundary(replacement.len() - suffix)
    {
        suffix -= 1;
    }
    Ok((
        ByteSpan::new(span.start() + prefix, span.end() - suffix)?,
        &replacement[prefix..replacement.len() - suffix],
    ))
}

pub fn plan(
    source: &str,
    body_range: ByteSpan,
    edits: Vec<(CarrierEditOrigin, ByteSpan, String)>,
) -> DomainResult<CarrierPatchPlan> {
    body_range.slice(source)?;
    if body_range.end() != source.len() {
        return Err(DomainError::validation(ValidationReason::OriginMismatch));
    }
    let mut changed = Vec::new();
    for (origin, bytes, replacement) in edits {
        let original = bytes.slice(source)?;
        if (origin == CarrierEditOrigin::Body && bytes.start() < body_range.start())
            || (origin == CarrierEditOrigin::Header && bytes.end() > body_range.start())
        {
            return Err(DomainError::validation(ValidationReason::OriginMismatch));
        }
        if original == replacement {
            continue;
        }
        changed.push((origin, bytes, replacement));
    }
    changed.sort_by_key(|(origin, bytes, _)| {
        (
            bytes.start(),
            bytes.end(),
            matches!(origin, CarrierEditOrigin::Body),
        )
    });
    check_disjoint(
        body_range,
        changed.iter().map(|(origin, bytes, _)| (*origin, *bytes)),
    )?;
    let mut units = UnitCursor::default();
    let mut splices = Vec::with_capacity(changed.len());
    for (origin, bytes, replacement) in changed {
        splices.push(CarrierSplice {
            origin,
            bytes: CarrierByteSpan(bytes),
            utf16: CarrierUtf16Span(units.span(source, bytes)?),
            replacement_utf16_len: replacement.encode_utf16().count(),
            replacement,
        });
    }
    Ok(CarrierPatchPlan {
        base_content_hash: content_digest(source),
        body_range,
        edits: splices,
    })
}

/// Converts sorted, disjoint endpoints without revisiting earlier source text.
#[derive(Default)]
struct UnitCursor {
    bytes: usize,
    units: usize,
}
impl UnitCursor {
    fn span(&mut self, source: &str, span: ByteSpan) -> DomainResult<Utf16Span> {
        let before = source
            .get(self.bytes..span.start())
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidSpan))?;
        let selected = span.slice(source)?;
        let start = self.units + before.encode_utf16().count();
        self.bytes = span.end();
        self.units = start + selected.encode_utf16().count();
        Utf16Span::new(start, self.units)
    }
}
fn check_disjoint(
    body: ByteSpan,
    spans: impl IntoIterator<Item = (CarrierEditOrigin, ByteSpan)>,
) -> DomainResult<()> {
    let mut previous: Option<(CarrierEditOrigin, ByteSpan)> = None;
    for (origin, span) in spans {
        if let Some((previous_origin, previous_span)) = previous {
            // A header insertion at this boundary belongs before a
            // simultaneous edit to the first body byte.
            let adjacent_origins = previous_origin == CarrierEditOrigin::Header
                && previous_span.is_empty()
                && origin == CarrierEditOrigin::Body
                && span.start() == body.start();
            if previous_span.end() > span.start()
                || previous_span.start() == span.start() && !adjacent_origins
            {
                return Err(DomainError::validation(ValidationReason::OverlappingEdits));
            }
        }
        previous = Some((origin, span));
    }
    Ok(())
}
pub fn apply(source: &str, plan: &CarrierPatchPlan) -> DomainResult<String> {
    let bytes = validate(source, plan)?;
    let mut result = String::with_capacity(bytes);
    let mut cursor = 0;
    for edit in &plan.edits {
        result.push_str(&source[cursor..edit.bytes.0.start()]);
        result.push_str(&edit.replacement);
        cursor = edit.bytes.0.end();
    }
    result.push_str(&source[cursor..]);
    Ok(result)
}

/// Validate the patch and return the resulting byte length without allocating
/// the patched document. Applies the same blob limit as [`apply`].
pub fn validate(source: &str, plan: &CarrierPatchPlan) -> DomainResult<usize> {
    if content_digest(source) != plan.base_content_hash {
        return Err(DomainError::validation(ValidationReason::SourceMismatch));
    }
    plan.body_range.slice(source)?;
    if plan.body_range.end() != source.len() {
        return Err(DomainError::validation(ValidationReason::OriginMismatch));
    }
    check_disjoint(
        plan.body_range,
        plan.edits.iter().map(|e| (e.origin, e.bytes.0)),
    )?;
    let mut units = UnitCursor::default();
    let mut retained = source.len();
    let mut added = 0usize;
    for edit in &plan.edits {
        let bytes = edit.bytes.0;
        if (edit.origin == CarrierEditOrigin::Body && bytes.start() < plan.body_range.start())
            || (edit.origin == CarrierEditOrigin::Header && bytes.end() > plan.body_range.start())
        {
            return Err(DomainError::validation(ValidationReason::OriginMismatch));
        }
        if units.span(source, bytes)? != edit.utf16.0
            || edit.replacement.encode_utf16().count() != edit.replacement_utf16_len
        {
            return Err(DomainError::validation(ValidationReason::SourceMismatch));
        }
        retained -= bytes.len();
        added = added.saturating_add(edit.replacement.len());
    }
    let size = retained.saturating_add(added);
    if size > notarium_core::document::MAX_BLOB_BYTES {
        return Err(DomainError::validation(ValidationReason::InvalidRange));
    }
    Ok(size)
}

pub fn body_plan(
    source: &str,
    plan: &CarrierPatchPlan,
    identity: BodyIdentity,
) -> DomainResult<BodyPatchPlan> {
    // Verify all coordinates and units, including header changes that are not copied.
    validate(source, plan)?;
    let body = plan.body_range.slice(source)?;
    let header_units = source[..plan.body_range.start()].encode_utf16().count();
    let mut edits = Vec::new();
    for edit in &plan.edits {
        match edit.origin {
            CarrierEditOrigin::Header => {
                if edit.bytes.0.end() > plan.body_range.start() {
                    return Err(DomainError::validation(ValidationReason::OriginMismatch));
                }
            }
            CarrierEditOrigin::Body => {
                let start = edit
                    .bytes
                    .0
                    .start()
                    .checked_sub(plan.body_range.start())
                    .ok_or_else(|| DomainError::validation(ValidationReason::OriginMismatch))?;
                let end = edit.bytes.0.end() - plan.body_range.start();
                let bytes = ByteSpan::checked(body, start, end)?;
                edits.push(BodySplice {
                    bytes: BodyByteSpan(bytes),
                    utf16: BodyUtf16Span(Utf16Span::new(
                        edit.utf16.0.start() - header_units,
                        edit.utf16.0.end() - header_units,
                    )?),
                    replacement: edit.replacement.clone(),
                    replacement_utf16_len: edit.replacement_utf16_len,
                });
            }
        }
    }
    Ok(BodyPatchPlan {
        base_body_hash: content_digest(body),
        body_identity: identity,
        edits,
    })
}
pub fn apply_body(
    body: &str,
    identity: &BodyIdentity,
    plan: &BodyPatchPlan,
) -> DomainResult<String> {
    if identity != &plan.body_identity || content_digest(body) != plan.base_body_hash {
        return Err(DomainError::validation(ValidationReason::SourceMismatch));
    }
    let carrier = CarrierPatchPlan {
        base_content_hash: plan.base_body_hash,
        body_range: ByteSpan::new(0, body.len())?,
        edits: plan
            .edits
            .iter()
            .map(|s| CarrierSplice {
                origin: CarrierEditOrigin::Body,
                bytes: CarrierByteSpan(s.bytes.0),
                utf16: CarrierUtf16Span(s.utf16.0),
                replacement: s.replacement.clone(),
                replacement_utf16_len: s.replacement_utf16_len,
            })
            .collect(),
    };
    apply(body, &carrier)
}
