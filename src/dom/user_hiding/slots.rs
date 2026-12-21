//! User hiding rules that depend on one element's attributes. Match the
//! whole compound or skip it. A generic CSS selector such as [href^=...]
//! addresses the *literal* attribute, not a resolved or case-folded URL.
//! Selectors 4 #structure, #attribute-selectors and #child-combinators, HTML #case-sensitivity-of-selectors.

use super::*;

/// A list may contain hundreds of href prefixes. Separate attribute names
/// and type selectors first, so matching a normal link needs one binary
/// search per applicable group, without allocating a lowercase URL.
#[derive(Default)]
pub(super) struct Slots(FxHashMap<String, Vec<Group>>);

struct Group {
    tag: Option<String>,
    prefixes: Vec<String>,
    other: Vec<Box<[Condition]>>,
}

enum Condition {
    Attribute(AttrSel),
    Class(String),
    Id(String),
}

impl Condition {
    fn name(&self) -> &str {
        match self {
            Self::Class(_) => "class",
            Self::Id(_) => "id",
            Self::Attribute(a) => &a.name,
        }
    }

    fn matches(&self, view: StyleView<'_>, id: NodeId) -> bool {
        match self {
            Self::Class(want) => view.nodes.null_attr(id, "class").is_some_and(|got| {
                attr_op_matches(AttrOp::Includes, got, want, view.in_quirks_mode(id))
            }),
            Self::Id(want) => view.nodes.null_attr(id, "id").is_some_and(|got| {
                attr_op_matches(AttrOp::Exact, got, want, view.in_quirks_mode(id))
            }),
            Self::Attribute(a) => {
                let html =
                    (a.source_name.is_some() || a.html_insensitive) && html_document(view, id);
                a.matches(view.nodes, id, html)
            }
        }
    }

    fn retained_bytes(&self) -> usize {
        match self {
            Self::Class(s) | Self::Id(s) => s.capacity(),
            Self::Attribute(a) => {
                a.name.capacity()
                    + a.value.as_ref().map_or(0, String::capacity)
                    + a.source_name.as_ref().map_or(0, |s| s.len())
            }
        }
    }
}

// Only HTML-namespace elements reach this module. In XML the original
// spelling of both element and attribute names still matters.
fn html_document(view: StyleView<'_>, id: NodeId) -> bool {
    !view
        .state
        .document_content_types
        .get(&view.nodes.owner_document(id))
        .is_some_and(|ty| crate::js::is_xml_mime_type(ty))
}

fn type_matches(view: StyleView<'_>, id: NodeId, tag: &str, want: Option<&str>) -> bool {
    want.is_none_or(|s| s == tag || s.eq_ignore_ascii_case(tag) && html_document(view, id))
}

/// Use the style engine's CSS token and attribute parsers. This restricted
/// grammar has no states, pseudo-elements, sibling or ancestor queries.
/// Reject an entire unsupported selector, including all valid conditions
/// before any unsupported part. No page-supplied selector is parsed here.
fn parse(text: &str) -> Option<(Option<String>, Vec<Condition>)> {
    let mut chars = text.chars().peekable();
    let tag = match chars.peek()? {
        '#' | '.' | '[' => None,
        '*' => {
            chars.next();
            None
        }
        _ => Some(take_selector_ident(&mut chars)?),
    };
    let mut fields = Vec::new();
    while let Some(c) = chars.next() {
        let field = match c {
            '.' => Condition::Class(take_selector_ident(&mut chars)?),
            '#' => Condition::Id(take_selector_ident(&mut chars)?),
            '[' => {
                let a = parse_attribute_selector(&mut chars, &SelectorNamespaces::default())?;
                if !matches!(a.namespace, SelectorNamespace::Null) {
                    return None;
                }
                Condition::Attribute(a)
            }
            _ => return None,
        };
        fields.push(field);
    }
    (!fields.is_empty()).then_some((tag, fields))
}

impl Slots {
    pub(super) fn observes_style(&self) -> bool {
        self.0.contains_key("style")
            || self.0.values().flatten().any(|group| {
                group
                    .other
                    .iter()
                    .any(|fields| fields.iter().any(|test| test.name() == "style"))
            })
    }

    pub(super) fn add(&mut self, text: &str) -> bool {
        let Some((tag, mut fields)) = parse(text) else {
            return false;
        };
        let groups = self.0.entry(fields[0].name().to_owned()).or_default();
        let group = match groups.iter().position(|g| g.tag == tag) {
            Some(pos) => &mut groups[pos],
            None => {
                groups.push(Group {
                    tag,
                    prefixes: Vec::new(),
                    other: Vec::new(),
                });
                groups.last_mut().unwrap()
            }
        };
        // Only independent, case-sensitive prefix checks may be merged.
        // Never discard the second half of [href^=...][href*=...].
        if let [Condition::Attribute(a)] = fields.as_mut_slice()
            && a.op == AttrOp::Prefix
            && a.source_name.is_none()
            && a.case != AttributeCase::Insensitive
            && (!a.html_insensitive || a.case == AttributeCase::Sensitive)
            && let Some(prefix) = a.value.take()
        {
            if !prefix.is_empty() {
                group.prefixes.push(prefix);
            }
        } else {
            group.other.push(fields.into_boxed_slice());
        }
        true
    }

    pub(super) fn finish(&mut self) {
        for group in self.0.values_mut().flatten() {
            // For example, "ab" covers "abc" and "abd". Removing covered
            // entries makes the predecessor of the actual value the sole
            // possible prefix, even for a value such as "abz".
            group.prefixes.sort_unstable();
            group
                .prefixes
                .dedup_by(|later, earlier| later.starts_with(earlier.as_str()));
        }
    }

    pub(super) fn matches(
        &self,
        view: StyleView<'_>,
        id: NodeId,
        tag: &str,
        attr: &str,
        value: &str,
    ) -> bool {
        let Some(groups) = tag_bucket(&self.0, attr) else {
            return false;
        };
        groups.iter().any(|group| {
            if !type_matches(view, id, tag, group.tag.as_deref()) {
                return false;
            }
            if !group.prefixes.is_empty() {
                let pos = group.prefixes.partition_point(|p| p.as_str() <= value);
                if pos > 0
                    && value.starts_with(&group.prefixes[pos - 1])
                    && !attr.bytes().any(|byte| byte.is_ascii_uppercase())
                {
                    return true;
                }
            }
            group
                .other
                .iter()
                .any(|fields| fields.iter().all(|test| test.matches(view, id)))
        })
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.0.capacity() * size_of::<(String, Vec<Group>)>()
            + self
                .0
                .iter()
                .map(|(name, groups)| {
                    name.capacity()
                        + groups.capacity() * size_of::<Group>()
                        + groups
                            .iter()
                            .map(|group| {
                                group.tag.as_ref().map_or(0, String::capacity)
                                    + group.prefixes.capacity() * size_of::<String>()
                                    + group.prefixes.iter().map(String::capacity).sum::<usize>()
                                    + group.other.capacity() * size_of::<Box<[Condition]>>()
                                    + group
                                        .other
                                        .iter()
                                        .map(|fields| {
                                            size_of_val(fields.as_ref())
                                                + fields
                                                    .iter()
                                                    .map(Condition::retained_bytes)
                                                    .sum::<usize>()
                                        })
                                        .sum::<usize>()
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}

/// The generic ID/class lookup normally returns one name. For a rare
/// compound, check the actual predicate instead of assuming its first
/// class or ID suffices. Leave relational forms to a separately keyed rule.
pub(super) fn generic_matches(text: &str, view: StyleView<'_>, id: NodeId) -> bool {
    if text.strip_prefix(['.', '#']).is_some_and(identifier) {
        return true;
    }
    parse(text).is_some_and(|(tag, fields)| {
        tag.is_none() && fields.iter().all(|test| test.matches(view, id))
    })
}
