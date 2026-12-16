//! HTML #parsing-xhtml-documents, XML 1.0 §§2.8, 4.1–4.6.
//!
//! Give both XML readers the same local external subset. A single
//! reference scan shares HTML's immutable table and avoids installing
//! 2,125 declarations for every short DOMParser input. Neither reader
//! gets a network resolver. The XML readers still validate the document
//! and perform attribute normalization and internal entity expansion.

use std::borrow::Cow;
use std::collections::HashSet;
use xml::reader::{ParserConfig, XmlEvent};

const PUBLIC_IDS: [&str; 11] = [
    "-//W3C//DTD XHTML 1.0 Transitional//EN",
    "-//W3C//DTD XHTML 1.1//EN",
    "-//W3C//DTD XHTML 1.0 Strict//EN",
    "-//W3C//DTD XHTML 1.0 Frameset//EN",
    "-//W3C//DTD XHTML Basic 1.0//EN",
    "-//W3C//DTD XHTML 1.1 plus MathML 2.0//EN",
    "-//W3C//DTD XHTML 1.1 plus MathML 2.0 plus SVG 1.1//EN",
    "-//W3C//DTD MathML 2.0//EN",
    "-//WAPFORUM//DTD XHTML Mobile 1.0//EN",
    "-//WAPFORUM//DTD XHTML Mobile 1.1//EN",
    "-//WAPFORUM//DTD XHTML Mobile 1.2//EN",
];

/// Ask the event reader about the actual DOCTYPE, never a substring
/// of a comment, PI, attribute or text. The byte cursor is just after
/// the closing '>', independently of newlines and quoted delimiters.
fn prolog(source: &str, config: &ParserConfig) -> Option<usize> {
    let mut reader = config.clone().create_reader(source.as_bytes());
    loop {
        match reader.next().ok()? {
            XmlEvent::Doctype { .. } => {
                let ids = reader.doctype_ids()?;
                let id = ids.public_id()?;
                // XML [75] normalizes public identifier whitespace for
                // matching. Preserve the spelling in the DocumentType.
                if !PUBLIC_IDS.contains(&id)
                    && !PUBLIC_IDS
                        .iter()
                        .any(|known| id.split_ascii_whitespace().eq(known.split(' ')))
                {
                    return None;
                }
                let end = source.len() - reader.source().len();
                return source.get(..end)?.ends_with('>').then_some(end);
            }
            // XML §4.1 WFC Entity Declared excludes declarations
            // supplied only by the external subset in standalone XML.
            XmlEvent::StartDocument {
                standalone: Some(true),
                ..
            } => return None,
            XmlEvent::StartDocument { .. }
            | XmlEvent::Comment(_)
            | XmlEvent::ProcessingInstruction { .. }
            | XmlEvent::Whitespace(_) => (),
            _ => return None,
        }
    }
}

fn quoted(s: &str) -> Option<(&str, &str)> {
    let delimiter = s.as_bytes().first().copied()?;
    if !matches!(delimiter, b'\'' | b'"') {
        return None;
    }
    s[1..].split_once(delimiter as char)
}

/// Entity names declared in the internal subset are bound first. Only
/// internal general entity values can themselves use a named reference.
/// Do not treat a quoted system identifier as replacement text.
#[derive(Default)]
struct Internal<'a> {
    names: HashSet<&'a str>,
    values: Vec<&'a str>,
}

fn declarations(mut input: &str) -> Option<Internal<'_>> {
    let mut result = Internal::default();
    while let Some(index) = input.find(['<', '\'', '"']) {
        input = &input[index..];
        if let Some(rest) = input.strip_prefix("<!--") {
            input = rest.split_once("-->")?.1;
        } else if let Some(rest) = input.strip_prefix("<?") {
            input = rest.split_once("?>")?.1;
        } else if let Some(rest) = input.strip_prefix("<!ENTITY") {
            let decl = rest.trim_start_matches(xml::common::is_whitespace_char);
            let (name, tail) = decl.split_once(xml::common::is_whitespace_char)?;
            if name != "%" {
                result.names.insert(name);
                if let Some((value, rest)) =
                    quoted(tail.trim_start_matches(xml::common::is_whitespace_char))
                {
                    result.values.push(value);
                    input = rest;
                    continue;
                }
            }
            input = tail;
        } else if input.starts_with('<') {
            input = &input[1..];
        } else {
            input = quoted(input)?.1;
        }
    }
    Some(result)
}

struct Expansion<'a> {
    source: &'a str,
    copied: usize,
    result: String,
}

impl<'a> Expansion<'a> {
    /// Ranges are disjoint and visited in document order. Entity text is
    /// escaped once so the replacement can never introduce XML markup or
    /// recursively recognize an ampersand. XML's predefined names and all
    /// numeric, incomplete and unknown references stay with the readers.
    fn expand(&mut self, part: &'a str, internal: &Internal<'_>) {
        let mut tail = part;
        while let Some((_, rest)) = tail.split_once('&') {
            tail = rest;
            let len = rest.bytes().take_while(u8::is_ascii_alphanumeric).count();
            if len == 0 || rest.as_bytes().get(len) != Some(&b';') {
                continue;
            }
            let name = &rest[..len];
            if matches!(name, "lt" | "gt" | "amp" | "apos" | "quot")
                || internal.names.contains(name)
            {
                continue;
            }
            let Some(&(first, second)) = html5ever::data::NAMED_ENTITIES.get(&rest[..=len]) else {
                continue;
            };
            if first == 0 {
                continue;
            }
            let pos = self
                .source
                .substr_range(rest)
                .expect("reference in source")
                .start
                - 1;
            if self.copied == 0 {
                self.result.reserve(self.source.len());
            }
            self.result.push_str(&self.source[self.copied..pos]);
            for value in [first, second] {
                if value == 0 {
                    break;
                }
                let ch = char::from_u32(value).expect("HTML character reference table");
                match ch {
                    '&' => self.result.push_str("&amp;"),
                    '<' => self.result.push_str("&lt;"),
                    '>' => self.result.push_str("&gt;"),
                    '"' => self.result.push_str("&quot;"),
                    '\'' => self.result.push_str("&apos;"),
                    '%' => self.result.push_str("&#37;"),
                    _ => self.result.push(ch),
                }
            }
            tail = &rest[len + 1..];
            self.copied = pos + len + 2;
        }
    }

    fn document(&mut self, mut body: &'a str, internal: &Internal<'_>) -> Option<()> {
        while let Some((text, rest)) = body.split_once('<') {
            self.expand(text, internal);
            if let Some(rest) = rest.strip_prefix("!--") {
                body = rest.split_once("-->")?.1;
            } else if let Some(rest) = rest.strip_prefix("![CDATA[") {
                body = rest.split_once("]]>")?.1;
            } else if let Some(rest) = rest.strip_prefix('?') {
                body = rest.split_once("?>")?.1;
            } else {
                // Preserve start/end tag syntax verbatim outside quoted
                // values. Neither whitespace nor punctuation can become a
                // delimiter by way of an entity in a malformed name.
                body = rest;
                loop {
                    let i = body.find(['>', '\'', '"'])?;
                    if body.as_bytes()[i] == b'>' {
                        body = &body[i + 1..];
                        break;
                    }
                    let (value, tail) = quoted(&body[i..])?;
                    self.expand(value, internal);
                    body = tail;
                }
            }
        }
        self.expand(body, internal);
        Some(())
    }
}

pub(super) fn with_local_subset<'a>(source: &'a str, config: &ParserConfig) -> Cow<'a, str> {
    if !source.contains('&') || !source.contains("<!DOCTYPE") {
        return Cow::Borrowed(source);
    }
    let Some(end) = prolog(source, config) else {
        return Cow::Borrowed(source);
    };
    let mut expansion = Expansion {
        source,
        copied: 0,
        result: String::new(),
    };
    let internal = if source[..end - 1]
        .trim_end_matches(xml::common::is_whitespace_char)
        .ends_with(']')
    {
        let Some(internal) = declarations(&source[..end]) else {
            return Cow::Borrowed(source);
        };
        internal
    } else {
        Internal::default()
    };
    for value in &internal.values {
        expansion.expand(value, &internal);
    }
    if expansion.document(&source[end..], &internal).is_none() || expansion.copied == 0 {
        return Cow::Borrowed(source);
    }
    expansion.result.push_str(&source[expansion.copied..]);
    Cow::Owned(expansion.result)
}
