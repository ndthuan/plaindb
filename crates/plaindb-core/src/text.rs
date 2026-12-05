use std::borrow::Cow;
use std::collections::BTreeSet;

use serde_json::Value;

use crate::codec::Doc;
use crate::query::elements;
use crate::scan::SYSTEM_FIELDS;
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfc_quick};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextFields {
    All,
    Named(Vec<Vec<String>>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextRule {
    pub fields: TextFields,
    pub fold: bool,
}

pub fn tokens(text: &str) -> Vec<String> {
    let composed = match is_nfc_quick(text.chars()) {
        IsNormalized::Yes => Cow::Borrowed(text),
        _ => Cow::Owned(text.nfc().collect()),
    };
    composed.unicode_words().map(str::to_lowercase).collect()
}

pub fn without_marks(token: &str) -> String {
    token
        .nfd()
        .filter(|letter| !is_combining_mark(*letter))
        .map(|letter| if letter == 'đ' { 'd' } else { letter })
        .collect()
}

impl TextRule {
    pub fn tokens(&self, text: &str) -> Vec<String> {
        let found = tokens(text);
        if self.fold {
            found.iter().map(|token| without_marks(token)).collect()
        } else {
            found
        }
    }

    fn collect(&self, value: &Value, into_objects: bool, out: &mut BTreeSet<String>) {
        match value {
            Value::String(text) => out.extend(self.tokens(text)),
            Value::Array(items) => {
                for item in items {
                    self.collect(item, into_objects, out);
                }
            }
            Value::Object(map) if into_objects => {
                for item in map.values() {
                    self.collect(item, into_objects, out);
                }
            }
            _ => {}
        }
    }
}

pub fn doc_tokens(doc: &Doc, rule: &TextRule) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    match &rule.fields {
        TextFields::All => {
            for (key, value) in doc {
                if !SYSTEM_FIELDS.contains(&key.as_str()) {
                    rule.collect(value, true, &mut out);
                }
            }
        }
        TextFields::Named(paths) => {
            for path in paths {
                for value in elements(doc, path) {
                    rule.collect(value, false, &mut out);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{tokens, without_marks};

    #[test]
    fn tokens_split_on_words_and_lowercase_without_folding() {
        assert_eq!(
            tokens("The quick, brown-fox!"),
            ["the", "quick", "brown", "fox"]
        );
        assert_eq!(tokens("Hà Nội"), ["hà", "nội"]);
        assert_ne!(tokens("Hà Nội"), tokens("Ha Noi"));
        assert!(tokens("... ,,, !").is_empty());
    }

    #[test]
    fn decomposed_and_composed_text_give_the_same_tokens() {
        assert_eq!(tokens("Ha\u{300} No\u{302}\u{323}i"), tokens("Hà Nội"));
        assert_eq!(tokens("Ha\u{300} No\u{302}\u{323}i"), ["hà", "nội"]);
    }

    #[test]
    fn folding_drops_marks_and_keeps_the_letters() {
        assert_eq!(without_marks("nội"), "noi");
        assert_eq!(without_marks("đường"), "duong");
        assert_eq!(without_marks("café"), "cafe");
        assert_eq!(without_marks("plain"), "plain");
        assert_eq!(without_marks("東京"), "東京");
    }
}
