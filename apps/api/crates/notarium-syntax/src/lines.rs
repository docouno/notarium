//! Source-preserving line boundaries shared by readers and edit builders.

pub fn ending(source: &str) -> Option<&'static str> {
    if source.ends_with("\r\n") {
        Some("\r\n")
    } else if source.ends_with('\r') {
        Some("\r")
    } else if source.ends_with('\n') {
        Some("\n")
    } else {
        None
    }
}

pub fn strip_ending(line: &str) -> &str {
    ending(line).map_or(line, |eol| &line[..line.len() - eol.len()])
}

pub fn ends_with_eol(source: &str) -> bool {
    ending(source).is_some()
}

pub fn detect_eol(source: &str) -> &'static str {
    with_endings(source).next().and_then(ending).unwrap_or("\n")
}

/// Convert LF (`\n`) line breaks in a generated template to `eol` (`"\n"`,
/// `"\r\n"`, or `"\r"`).
pub fn convert_lf(text: &str, eol: &str) -> String {
    if eol == "\n" {
        text.to_owned()
    } else {
        text.replace('\n', eol)
    }
}

pub fn with_endings_spans(source: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let bytes = source.as_bytes();
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        if pos >= bytes.len() {
            return None;
        }
        let start = pos;
        let tail = &source[start..];
        let end = tail.find(['\r', '\n']).map_or(source.len(), |i| {
            let at = start + i;
            at + if bytes[at] == b'\r' && bytes.get(at + 1) == Some(&b'\n') {
                2
            } else {
                1
            }
        });
        pos = end;
        Some((start, end))
    })
}

pub fn with_endings(source: &str) -> impl Iterator<Item = &str> {
    with_endings_spans(source).map(|(start, end)| &source[start..end])
}

/// Reapply container indentation only after accounting for its physical
/// size. The first line can start in a fragment that already has a prefix.
pub(crate) fn prefixed(
    text: &str,
    prefix: &str,
    prefix_first: bool,
    budget: usize,
) -> notarium_core::DomainResult<String> {
    let count = if prefix.is_empty() {
        0
    } else {
        with_endings(text)
            .count()
            .saturating_sub(usize::from(!prefix_first))
    };
    let bytes = text
        .len()
        .saturating_add(count.saturating_mul(prefix.len()));
    if bytes > budget {
        return Err(notarium_core::DomainError::validation(
            notarium_core::error::ValidationReason::InvalidRange,
        ));
    }
    if count == 0 {
        return Ok(text.to_owned());
    }
    let mut result = String::with_capacity(bytes);
    for (index, line) in with_endings(text).enumerate() {
        if index != 0 || prefix_first {
            result.push_str(prefix);
        }
        result.push_str(line);
    }
    Ok(result)
}
