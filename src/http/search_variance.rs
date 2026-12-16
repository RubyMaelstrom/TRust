//! HTML speculation rules' expects_no_vary_search. Parse the hint as a
//! dictionary (RFC 9651 §4.2.2), then apply "Parse a URL variation config"
//! and "Parse a key" in draft-ietf-httpbis-no-vary-search (c52de428fd).
//! This describes an expectation, never permission for cache reuse.
use sfv::{BareItem, Dictionary, ListEntry, Parser};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SearchVariance {
    /// An absent key-order member preserves query key order.
    pub vary_on_key_order: bool,
    /// An except list names the only keys that vary. A params list
    /// names the keys that can be ignored instead.
    pub vary_only: bool,
    pub keys: Vec<String>,
}

impl Default for SearchVariance {
    fn default() -> Self {
        Self {
            vary_on_key_order: true,
            vary_only: false,
            keys: Vec::new(),
        }
    }
}

impl SearchVariance {
    pub fn parse(hint: &str) -> Self {
        Self::parse_dictionary(hint).unwrap_or_default()
    }

    fn parse_dictionary(hint: &str) -> Option<Self> {
        let dictionary: Dictionary = Parser::new(hint).parse().ok()?;
        let vary_on_key_order = match dictionary.get("key-order") {
            None => true,
            Some(ListEntry::Item(item)) => !item.bare_item.as_boolean()?,
            _ => return None,
        };
        let (vary_only, values) = match (dictionary.get("params"), dictionary.get("except")) {
            (None, None) => {
                return Some(Self {
                    vary_on_key_order,
                    ..Self::default()
                });
            }
            (Some(ListEntry::InnerList(values)), None) => (false, values),
            (None, Some(ListEntry::InnerList(values))) => (true, values),
            _ => return None,
        };
        let mut keys = Vec::with_capacity(values.items.len());
        for item in &values.items {
            let BareItem::String(text) = &item.bare_item else {
                return None;
            };
            // Treat each key as a single byte sequence. '&' and '=' have
            // no special meaning here. UTF-8 decode without stripping BOM.
            let bytes = text.as_str().replace('+', " ");
            keys.push(
                percent_encoding::percent_decode_str(&bytes)
                    .decode_utf8_lossy()
                    .into_owned(),
            );
        }
        Some(Self {
            vary_on_key_order,
            vary_only,
            keys,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::SearchVariance;

    #[test]
    fn speculation_hint_decodes_keys_after_structured_field_parsing() {
        let value = SearchVariance::parse(
            r#"params=("old"), key-order;v=2, params=("a+b%2Bc" "%C3%A9";ok "x=y&z" "%EF%BB%BF" "%FF")"#,
        );
        assert!(!value.vary_on_key_order && !value.vary_only);
        assert_eq!(value.keys, ["a b+c", "é", "x=y&z", "\u{feff}", "\u{fffd}"]);
        let value = SearchVariance::parse("unknown=token, except=()");
        assert!(value.vary_on_key_order && value.vary_only && value.keys.is_empty());
        assert_eq!(
            SearchVariance::parse("key-order=?0"),
            SearchVariance::default()
        );
    }

    #[test]
    fn speculation_hint_invalid_members_restore_all_defaults() {
        for hint in [
            "params",
            "key-order, params=token",
            "key-order, except=(not-a-string)",
            "params=(), except=()",
            "key-order=1",
            r#"params=("bad\q")"#,
            "key-order,",
            "key-order, params=(\"é\")",
        ] {
            assert_eq!(
                SearchVariance::parse(hint),
                SearchVariance::default(),
                "{hint}"
            );
        }
    }
}
