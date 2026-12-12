use notarium_core::{
    DomainError, DomainResult,
    error::ValidationReason,
    value::{ExactNumber, YamlValue},
};
use saphyr::{Scalar, ScalarStyle, Yaml, YamlLoader};
use saphyr_parser::{Event, Parser, Span, SpannedEventReceiver};
use std::collections::BTreeMap;

pub(crate) const MAX_YAML_BYTES: usize = 1024 * 1024;
const MAX_YAML_DEPTH: usize = 64;

struct Receiver<'a> {
    loader: YamlLoader<'a, Yaml<'a>>,
    anchors: bool,
    documents: usize,
    multi_doc: bool,
    depth: usize,
    too_deep: bool,
}
impl<'a> SpannedEventReceiver<'a> for Receiver<'a> {
    fn on_event(&mut self, event: Event<'a>, span: Span) {
        if self.too_deep || self.multi_doc {
            return;
        }
        match &event {
            Event::DocumentStart(_) => {
                self.documents += 1;
                if self.documents > 1 {
                    self.multi_doc = true;
                    return;
                }
            }
            Event::MappingStart(..) | Event::SequenceStart(..) => self.depth += 1,
            Event::MappingEnd | Event::SequenceEnd => self.depth = self.depth.saturating_sub(1),
            _ => {}
        }
        // Stop building the tree before nested allocation/drop can exhaust the
        // stack. A check during conversion alone would leave a deep tree to drop.
        if self.depth > MAX_YAML_DEPTH {
            self.too_deep = true;
            return;
        }
        let saw_anchor = match &event {
            Event::Alias(_) => true,
            Event::Scalar(_, _, id, _)
            | Event::SequenceStart(id, _)
            | Event::MappingStart(id, _) => *id != 0,
            _ => false,
        };
        if saw_anchor && !self.anchors {
            self.anchors = true;
            // Drop any partially built document / anchor_map immediately so
            // nested anchored collections cannot amplify memory while draining
            // remaining syntax/depth checks.
            self.loader = YamlLoader::default();
            return;
        }
        if self.anchors {
            return;
        }
        self.loader.on_event(event, span);
    }
}
pub fn parse(source: &str) -> DomainResult<YamlValue> {
    if source.len() > MAX_YAML_BYTES {
        return Err(invalid());
    }
    let mut receiver = Receiver {
        loader: YamlLoader::default(),
        anchors: false,
        documents: 0,
        multi_doc: false,
        depth: 0,
        too_deep: false,
    };
    receiver.loader.early_parse(false);
    receiver.loader.alias_limit(0);
    let mut parser = Parser::new_from_str(source);
    while let Some(item) = parser.next_event() {
        let (event, span) = item.map_err(|_| invalid())?;
        receiver.on_event(event, span);
        if receiver.too_deep || receiver.multi_doc {
            return Err(invalid());
        }
    }
    if receiver.too_deep || receiver.multi_doc {
        return Err(invalid());
    }
    if receiver.anchors {
        return Err(DomainError::validation(ValidationReason::FmNotWritable));
    }
    if receiver.loader.error().is_some() {
        return Err(DomainError::validation(ValidationReason::DuplicateKey));
    }
    let docs = receiver.loader.into_documents();
    if docs.is_empty() {
        return Ok(YamlValue::Null);
    }
    if docs.len() != 1 {
        return Err(invalid());
    }
    convert(&docs[0], 0)
}
fn invalid() -> DomainError {
    DomainError::validation(ValidationReason::InvalidYaml)
}

/// Read root class evidence from semantic events even when unrelated duplicate
/// keys or anchors prevent a writable mapping. Concrete editing support must not
/// decide whether protected content may enter ordinary extraction.
pub(crate) fn class_declaration(source: &str) -> DomainResult<Option<YamlValue>> {
    if source.len() > MAX_YAML_BYTES {
        return Err(DomainError::validation(ValidationReason::AmbiguousClass));
    }
    #[derive(Default)]
    struct ClassReceiver {
        depth: usize,
        documents: usize,
        root_mapping: bool,
        key: Option<String>,
        value: Option<YamlValue>,
        seen: bool,
        ambiguous: bool,
    }
    impl ClassReceiver {
        fn on_event(&mut self, event: Event<'_>) {
            match event {
                Event::DocumentStart(_) => {
                    self.documents += 1;
                    if self.documents > 1 {
                        self.ambiguous = true;
                    }
                }
                Event::MappingStart(..) | Event::SequenceStart(..) => {
                    if self.depth == 0 {
                        self.ambiguous |=
                            self.root_mapping || !matches!(event, Event::MappingStart(..));
                        self.root_mapping = true;
                    } else if self.depth == 1 {
                        // A complex key could declare a class we cannot identify;
                        // a class value must be scalar. Other nested values are opaque.
                        self.ambiguous |= self
                            .key
                            .as_deref()
                            .is_none_or(|key| key == "class" || key == "<<");
                        self.key = None;
                    }
                    self.depth += 1;
                    if self.depth > MAX_YAML_DEPTH {
                        self.ambiguous = true;
                    }
                }
                Event::MappingEnd | Event::SequenceEnd => self.depth = self.depth.saturating_sub(1),
                Event::Scalar(..) | Event::Alias(_) if self.depth == 0 => {
                    self.ambiguous = true;
                }
                Event::Scalar(text, style, anchor, tag) if self.depth == 1 => {
                    let scalar = Scalar::parse_from_cow_and_metadata(text, style, tag.as_ref())
                        .and_then(|s| scalar_value(&s).ok());
                    if let Some(key) = self.key.take() {
                        if key == "class" {
                            self.ambiguous |=
                                self.seen || anchor != 0 || tag.is_some() || scalar.is_none();
                            self.seen = true;
                            self.value = scalar;
                        }
                        self.ambiguous |= key == "<<";
                    } else if let Some(YamlValue::String(key)) = scalar {
                        self.ambiguous |= anchor != 0 || tag.is_some();
                        self.key = Some(key);
                    } else {
                        self.ambiguous = true;
                    }
                }
                Event::Alias(_) if self.depth == 1 => {
                    self.ambiguous |= self
                        .key
                        .as_deref()
                        .is_none_or(|key| key == "class" || key == "<<");
                    self.key = None;
                }
                _ => {}
            }
        }
    }
    let mut receiver = ClassReceiver::default();
    let mut parser = Parser::new_from_str(source);
    while let Some(item) = parser.next_event() {
        let Ok((event, _)) = item else {
            return Err(DomainError::validation(ValidationReason::AmbiguousClass));
        };
        receiver.on_event(event);
        if receiver.ambiguous {
            return Err(DomainError::validation(ValidationReason::AmbiguousClass));
        }
    }
    // Empty and comment-only streams produce no document, just as in parse().
    if receiver.documents == 0 {
        return Ok(None);
    }
    if receiver.ambiguous || !receiver.root_mapping || receiver.key.is_some() {
        return Err(DomainError::validation(ValidationReason::AmbiguousClass));
    }
    Ok(receiver.value)
}

/// Best-effort top-level string scalar recovery using the iterative YAML 1.2
/// event stream (`saphyr-parser`). Streams events from the first YAML document
/// until EOF, document end, or the first syntax error, returning `Some(value)`
/// only when `target_key` appears unambiguously as a top-level string scalar
/// key/value pair in a root mapping without anchors, tags, aliases, or merges.
pub(crate) fn recover_top_level_string(source: &str, target_key: &str) -> Option<String> {
    if source.len() > MAX_YAML_BYTES {
        return None;
    }
    let mut parser = Parser::new_from_str(source);
    let mut depth: usize = 0;
    let mut documents: usize = 0;
    let mut root_mapping = false;
    let mut expect_value = false;
    let mut current_key_is_target = false;
    let mut seen_target = false;
    let mut value: Option<String> = None;

    while let Some(item) = parser.next_event() {
        let Ok((event, _)) = item else {
            break;
        };
        match event {
            Event::StreamStart | Event::Nothing => {}
            Event::DocumentStart(_) => {
                documents += 1;
                if documents > 1 {
                    break;
                }
            }
            Event::DocumentEnd | Event::StreamEnd => break,
            Event::MappingStart(..) | Event::SequenceStart(..) => {
                if depth == 0 {
                    if root_mapping || !matches!(event, Event::MappingStart(..)) {
                        return None;
                    }
                    root_mapping = true;
                } else if depth == 1 {
                    if !expect_value || current_key_is_target {
                        return None;
                    }
                    expect_value = false;
                    current_key_is_target = false;
                }
                depth += 1;
                if depth > MAX_YAML_DEPTH {
                    return None;
                }
            }
            Event::MappingEnd | Event::SequenceEnd => {
                depth = depth.saturating_sub(1);
            }
            Event::Scalar(text, style, anchor, tag) => {
                if depth == 0 {
                    return None;
                }
                if depth == 1 {
                    if !expect_value && (text == "<<" || tag.is_some()) {
                        return None;
                    }
                    let scalar = Scalar::parse_from_cow_and_metadata(text, style, tag.as_ref())
                        .and_then(|s| scalar_value(&s).ok());
                    if expect_value {
                        expect_value = false;
                        if current_key_is_target {
                            if seen_target || anchor != 0 || tag.is_some() {
                                return None;
                            }
                            seen_target = true;
                            match scalar {
                                Some(YamlValue::String(text)) => value = Some(text),
                                _ => return None,
                            }
                        }
                        current_key_is_target = false;
                    } else {
                        expect_value = true;
                        match scalar {
                            Some(YamlValue::String(key)) if key == target_key => {
                                if seen_target || anchor != 0 || tag.is_some() {
                                    return None;
                                }
                                current_key_is_target = true;
                            }
                            Some(YamlValue::String(key)) if key == "<<" => return None,
                            _ => current_key_is_target = false,
                        }
                    }
                }
            }
            Event::Alias(_) => {
                if depth == 0 {
                    return None;
                }
                if depth == 1 {
                    if !expect_value || current_key_is_target {
                        return None;
                    }
                    expect_value = false;
                    current_key_is_target = false;
                }
            }
        }
    }
    value
}
fn convert(node: &Yaml<'_>, depth: usize) -> DomainResult<YamlValue> {
    if depth > 64 {
        return Err(invalid());
    }
    match node {
        Yaml::Representation(text, style, tag) => {
            if *style == ScalarStyle::Plain && tag.is_none() {
                if let Ok(n) = text.parse::<i64>() {
                    return Ok(YamlValue::Number(n.into()));
                }
                if let Ok(n) = text.parse::<u64>() {
                    return Ok(YamlValue::Number(n.into()));
                }
            }
            let scalar = Scalar::parse_from_cow_and_metadata(text.clone(), *style, tag.as_ref())
                .ok_or_else(invalid)?;
            scalar_value(&scalar)
        }
        Yaml::Value(value) => scalar_value(value),
        Yaml::Sequence(items) => Ok(YamlValue::Sequence(
            items
                .iter()
                .map(|v| convert(v, depth + 1))
                .collect::<DomainResult<_>>()?,
        )),
        Yaml::Mapping(items) => {
            let mut values = BTreeMap::new();
            for (key, value) in items {
                let YamlValue::String(key) = convert(key, depth + 1)? else {
                    return Err(invalid());
                };
                if key == "__proto__" {
                    return Err(DomainError::validation(ValidationReason::ForbiddenKey));
                }
                if values.insert(key, convert(value, depth + 1)?).is_some() {
                    return Err(DomainError::validation(ValidationReason::DuplicateKey));
                }
            }
            Ok(YamlValue::Mapping(values))
        }
        _ => Err(invalid()),
    }
}
fn scalar_value(value: &Scalar<'_>) -> DomainResult<YamlValue> {
    Ok(match value {
        Scalar::Null => YamlValue::Null,
        Scalar::Boolean(v) => YamlValue::Bool(*v),
        Scalar::Integer(v) => YamlValue::Number((*v).into()),
        Scalar::FloatingPoint(v) => YamlValue::Number(ExactNumber::from_f64(v.0)?),
        Scalar::String(v) => YamlValue::String(v.to_string()),
    })
}
pub fn encode(value: &YamlValue, original: Option<&str>, flow: bool) -> DomainResult<String> {
    value.validate_keys()?;
    if let YamlValue::String(text) = value
        && let Some(original) = original
    {
        if original.starts_with('\'') && !text.contains(['\r', '\n']) {
            return Ok(format!("'{}'", text.replace('\'', "''")));
        }
        if !original.starts_with('"')
            && !text.contains(['\r', '\n'])
            && (!flow || !text.contains([',', '[', ']', '{', '}']))
            && parse(text).as_ref() == Ok(value)
        {
            return Ok(text.clone());
        }
    }
    fn json(value: &YamlValue) -> serde_json::Value {
        match value {
            YamlValue::Null => serde_json::Value::Null,
            YamlValue::Bool(v) => (*v).into(),
            YamlValue::String(v) => v.clone().into(),
            YamlValue::Number(v) => serde_json::Value::Number(v.as_json().clone()),
            YamlValue::Sequence(items) => items.iter().map(json).collect(),
            YamlValue::Mapping(items) => {
                serde_json::Value::Object(items.iter().map(|(k, v)| (k.clone(), json(v))).collect())
            }
        }
    }
    serde_json::to_string(&json(value)).map_err(|_| invalid())
}

#[cfg(test)]
mod parser_hardening_tests {
    use super::*;

    #[test]
    fn nested_anchored_sequences_fail_fast_without_loader_amplification() {
        // 60 nested anchored sequences wrapping 20,000 items stays well below
        // MAX_YAML_BYTES (1 MiB) and MAX_YAML_DEPTH (64), yet would amplify
        // into hundreds of MB if `YamlLoader::anchor_map` kept cloning nodes.
        let mut yaml = String::from("a: ");
        for i in 1..=60 {
            yaml.push_str(&format!("&a{i} ["));
        }
        for i in 0..20_000 {
            if i > 0 {
                yaml.push(',');
            }
            yaml.push('x');
        }
        for _ in 1..=60 {
            yaml.push(']');
        }
        assert!(yaml.len() < MAX_YAML_BYTES);
        assert_eq!(
            parse(&yaml).unwrap_err(),
            DomainError::validation(ValidationReason::FmNotWritable)
        );
    }

    #[test]
    fn multidoc_streams_and_cross_doc_aliases_and_merge_tags_fail_closed() {
        let cross_doc_alias = "&a \"foo\"\n... # doc 1 end\ntitle: *a\n";
        assert_eq!(
            parse(cross_doc_alias).unwrap_err(),
            DomainError::validation(ValidationReason::InvalidYaml)
        );
        assert_eq!(
            class_declaration(cross_doc_alias).unwrap_err(),
            DomainError::validation(ValidationReason::AmbiguousClass)
        );

        let two_docs = "\"first doc\"\n... # doc 1 end\ntitle: second\n";
        assert_eq!(
            parse(two_docs).unwrap_err(),
            DomainError::validation(ValidationReason::InvalidYaml)
        );
        assert_eq!(
            class_declaration(two_docs).unwrap_err(),
            DomainError::validation(ValidationReason::AmbiguousClass)
        );

        let tagged_merge = "!!merge <<: *base\nid: 0123456789ab\n";
        assert_eq!(recover_top_level_string(tagged_merge, "id"), None);

        let second_doc_id = "title: first\n---\nid: 0123456789ab\n";
        assert_eq!(recover_top_level_string(second_doc_id, "id"), None);
    }
}
