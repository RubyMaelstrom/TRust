//! WHATWG DOM #interface-processinginstruction and XML Stylesheet §3.
//! The same all-or-nothing parser supplies PI attribute accessors and
//! HTML #find-markers. No XML document or external entity lookup is needed.

use ::xml::common::{is_name_char, is_name_start_char, is_whitespace_char, is_xml10_char};
use rustc_hash::FxHashSet;
use std::borrow::Cow;

fn reference(body: &str) -> Option<char> {
    let (digits, radix) = match body {
        "amp" => return Some('&'),
        "lt" => return Some('<'),
        "gt" => return Some('>'),
        "quot" => return Some('"'),
        "apos" => return Some('\''),
        _ if body.starts_with("#x") => (&body[2..], 16),
        _ => (body.strip_prefix('#')?, 10),
    };
    if digits.starts_with('+') {
        return None;
    }
    char::from_u32(u32::from_str_radix(digits, radix).ok()?).filter(|&c| is_xml10_char(c))
}

fn value(raw: &str) -> Option<Cow<'_, str>> {
    if raw.contains('<') {
        return None;
    }
    let Some((prefix, tail)) = raw.split_once('&') else {
        return Some(Cow::Borrowed(raw));
    };
    let mut out = String::with_capacity(raw.len());
    out.push_str(prefix);
    for part in tail.split('&') {
        let (body, rest) = part.split_once(';')?;
        let scalar = reference(body)?;
        if let Some(pair) = super::reference_pair(scalar) {
            out.extend(pair);
        } else {
            out.push(scalar);
        }
        out.push_str(rest);
    }
    Some(Cow::Owned(out))
}

type Attributes<'a> = Vec<(&'a str, Cow<'a, str>)>;

fn parse(mut s: &str) -> Option<Attributes<'_>> {
    let mut names = FxHashSet::default();
    let mut attrs = Vec::new();
    s = s.trim_start_matches(is_whitespace_char);
    while !s.is_empty() {
        if !is_name_start_char(s.chars().next()?) {
            return None;
        }
        let rest = s.trim_start_matches(is_name_char);
        let name = &s[..s.len() - rest.len()];
        if !names.insert(name) {
            return None;
        }
        let quoted = rest
            .trim_start_matches(is_whitespace_char)
            .strip_prefix('=')?
            .trim_start_matches(is_whitespace_char);
        let delimiter = quoted.chars().next()?;
        if !matches!(delimiter, '\'' | '"') {
            return None;
        }
        let (raw, rest) = quoted[1..].split_once(delimiter)?;
        attrs.push((name, value(raw)?));
        s = rest.trim_start_matches(is_whitespace_char);
        if !s.is_empty() && rest.len() == s.len() {
            return None;
        }
    }
    Some(attrs)
}

pub(crate) fn attributes(data: &str) -> Attributes<'_> {
    parse(data).unwrap_or_default()
}

/// W3C XML Stylesheet §4 and CSSOM #prolog. The pseudo-attributes
/// are case sensitive and an error rejects the whole list.
#[derive(Default)]
pub(crate) struct Instruction<'a> {
    pub href: Cow<'a, str>,
    pub title: Cow<'a, str>,
    pub media: Cow<'a, str>,
    pub alternate: bool,
    pub encoding: Option<&'static encoding_rs::Encoding>,
}

impl super::Dom {
    pub(crate) fn is_style_pi(&self, id: super::NodeId) -> bool {
        matches!(self.nodes.get(id).map(|node| &node.data),
            Some(super::NodeData::ProcessingInstruction {target, ..}) if target == "xml-stylesheet")
    }

    /// CSSOM #prolog is a constraint on DOM position, including documents
    /// built and rearranged with DOM methods. A doctype's internal subset
    /// never contributes a child of the Document.
    pub(crate) fn is_prolog_pi(&self, id: super::NodeId) -> bool {
        self.is_style_pi(id)
            && self.nodes[id].parent.is_some_and(|doc| {
                matches!(self.nodes[doc].data, super::NodeData::Document)
                    && self
                        .child_iter(doc)
                        .take_while(|&n| n != id)
                        .all(|n| self.tag_name(n).is_none())
            })
    }

    pub(crate) fn style_instruction(&self, id: super::NodeId) -> Option<Instruction<'_>> {
        if !self.is_prolog_pi(id) {
            return None;
        }
        let super::NodeData::ProcessingInstruction { data, .. } = &self.nodes[id].data else {
            return None;
        };
        let mut pi = Instruction::default();
        let mut href = None;
        for (name, value) in parse(data)? {
            match name {
                "href" => href = Some(value),
                "alternate" => pi.alternate = value == "yes",
                "title" => pi.title = value,
                "media" => pi.media = value,
                "charset" => pi.encoding = encoding_rs::Encoding::for_label(value.as_bytes()),
                "type"
                    if !value
                        .split(';')
                        .next()?
                        .trim_ascii()
                        .eq_ignore_ascii_case("text/css") =>
                {
                    return None;
                }
                _ => {}
            }
        }
        pi.href = href?;
        (!pi.alternate || !pi.title.is_empty()).then_some(pi)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processing_instruction_attributes_parse_once_and_reject_the_whole_malformed_list() {
        let attrs = attributes("  name = 'a&amp;&apos;&#x1f642;'\tΩ:π=\"&#13;\n\" ");
        assert_eq!(attrs.len(), 2);
        assert_eq!(attrs[0], ("name", Cow::Borrowed("a&'🙂")));
        assert_eq!(attrs[1], ("Ω:π", Cow::Borrowed("\r\n")));
        for data in [
            "a='1' a='2'",
            "a='1'b='2'",
            "a='1' b",
            "a='1' 9='2'",
            "a='1' b='<'",
            "a='&#0;'",
            "a='&#xFFFF;'",
            "a='&#xD800;'",
            "a='&#x+31;'",
            "a='&nbsp;'",
        ] {
            assert!(attributes(data).is_empty(), "{data}");
        }
    }
}
