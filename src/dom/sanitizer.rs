//! HTML "HTML sanitization" and "Tree construction" (WHATWG HTML c4aab9ee,
//! source 129454–132140 and 147573–147923). The parser sees every token, even
//! for a suppressed element. The insertion target, not the input, changes.
//! Ordinary navigation and legacy markup setters allocate no sanitizer state.

use super::{Attribute, Dom, FxHashMap, NodeData, NodeId, QualName};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::sync::{Arc, OnceLock};

const HTML: &str = "http://www.w3.org/1999/xhtml";
const MATH: &str = "http://www.w3.org/1998/Math/MathML";
const SVG: &str = "http://www.w3.org/2000/svg";
const XLINK: &str = "http://www.w3.org/1999/xlink";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Name {
    name: String,
    namespace: Option<String>,
}

fn compare(a: &str, b: &str) -> Ordering {
    // The HTML comparator uses code unit order. All built-in names are ASCII.
    if a.is_ascii() || b.is_ascii() {
        a.cmp(b)
    } else {
        a.encode_utf16().cmp(b.encode_utf16())
    }
}

impl Name {
    fn new(ns: &str, name: &str) -> Self {
        Self {
            name: name.into(),
            namespace: (!ns.is_empty()).then(|| ns.to_owned()),
        }
    }

    fn cmp_parts(&self, ns: &str, local: &str) -> Ordering {
        compare(self.namespace.as_deref().unwrap_or_default(), ns)
            .then_with(|| compare(&self.name, local))
    }

    fn cmp_name(&self, other: &Self) -> Ordering {
        self.cmp_parts(other.namespace.as_deref().unwrap_or_default(), &other.name)
    }

    fn data(&self) -> bool {
        self.namespace.is_none() && self.name.starts_with("data-")
    }

    fn non_replaceable(&self) -> bool {
        matches!(
            (self.namespace.as_deref(), self.name.as_str()),
            (Some(HTML), "html") | (Some(SVG), "svg") | (Some(MATH), "math")
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Element {
    #[serde(flatten)]
    key: Name,
    #[serde(skip_serializing_if = "Option::is_none")]
    attributes: Option<Vec<Name>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remove_attributes: Option<Vec<Name>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Instruction {
    target: String,
}

/// Canonical lists are kept sorted. Validation and matching use the same
/// namespace/local-name comparisons, independent of any page prototypes.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Config {
    #[serde(skip_serializing_if = "Option::is_none")]
    attributes: Option<Vec<Name>>,
    comments: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_attributes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    elements: Option<Vec<Element>>,
    #[serde(rename = "javascriptURLs")]
    javascript_urls: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    processing_instructions: Option<Vec<Instruction>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remove_attributes: Option<Vec<Name>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remove_elements: Option<Vec<Name>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remove_processing_instructions: Option<Vec<Instruction>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replace_with_children_elements: Option<Vec<Name>>,
}

fn attributes(list: &str) -> Vec<Name> {
    list.split_ascii_whitespace()
        .map(|name| Name::new("", name))
        .collect()
}

fn defaults() -> &'static Arc<Config> {
    static DEFAULT: OnceLock<Arc<Config>> = OnceLock::new();
    DEFAULT.get_or_init(|| {
        let mut elements = Vec::new();
        // The individual HTML element definitions mark the default category.
        // Foreign content and global attributes are in "Sanitization constants".
        for (ns, entries) in [
            (HTML, HTML_ELEMENTS),
            (MATH, MATH_ELEMENTS),
            (SVG, SVG_ELEMENTS),
        ] {
            for &(tags, attrs) in entries {
                for name in tags.split_ascii_whitespace() {
                    elements.push(Element {
                        key: Name::new(ns, name),
                        attributes: Some(attributes(attrs)),
                        remove_attributes: None,
                    });
                }
            }
        }
        let mut config = Config {
            elements: Some(elements),
            attributes: Some(attributes(GLOBAL_ATTRIBUTES)),
            data_attributes: Some(false),
            processing_instructions: Some(Vec::new()),
            ..Config::default()
        };
        assert!(config.canonicalize());
        Arc::new(config)
    })
}

const HTML_ELEMENTS: &[(&str,&str)] = &[
    ("html head title body article section nav aside h1 h2 h3 h4 h5 h6 hgroup header footer address
      p hr pre ul menu dl dt dd figure figcaption main search div em strong small s cite q dfn abbr
      ruby rt rp code var samp kbd sub sup i b u mark bdi bdo span br wbr table caption tbody thead tfoot tr", ""),
    ("blockquote", "cite"),
    ("ol", "reversed start type"),
    ("li data", "value"),
    ("a", "href hreflang type"),
    ("time", "datetime"),
    ("ins del", "cite datetime"),
    ("colgroup col", "span"),
    ("td", "colspan headers rowspan"),
    ("th", "abbr colspan headers rowspan scope"),
];

const MATH_ELEMENTS: &[(&str, &str)] = &[
    (
        "math merror mfrac mi mmultiscripts mn mphantom mprescripts mroot mrow ms msqrt mstyle msub
      msubsup msup mtable mtext mtr semantics",
        "",
    ),
    ("a", "href hreflang type"),
    (
        "mo",
        "fence form largeop lspace maxsize minsize movablelimits rspace separator stretchy symmetric",
    ),
    ("mover", "accent"),
    ("mpadded", "depth height lspace voffset width"),
    ("mspace", "depth height width"),
    ("mtd", "columnspan rowspan"),
    ("munder", "accentunder"),
    ("munderover", "accent accentunder"),
];

const SVG_ELEMENTS: &[(&str, &str)] = &[
    ("defs desc g metadata title", ""),
    ("a", "href hreflang type"),
    ("circle", "cx cy pathLength r"),
    ("ellipse", "cx cy pathLength rx ry"),
    ("foreignObject", "height width x y"),
    ("line", "pathLength x1 x2 y1 y2"),
    (
        "marker",
        "markerHeight markerUnits markerWidth orient preserveAspectRatio refX refY viewBox",
    ),
    ("path", "d pathLength"),
    ("polygon polyline", "pathLength points"),
    ("rect", "height pathLength rx ry width x y"),
    ("svg", "height preserveAspectRatio viewBox width x y"),
    ("text tspan", "dx dy lengthAdjust rotate textLength x y"),
    (
        "textPath",
        "lengthAdjust method path side spacing startOffset textLength",
    ),
];

const GLOBAL_ATTRIBUTES: &str = "dir lang title alignment-baseline baseline-shift clip-path clip-rule
    color color-interpolation cursor direction display displaystyle dominant-baseline fill fill-opacity
    fill-rule font-family font-size font-size-adjust font-stretch font-style font-variant font-weight
    letter-spacing marker-end marker-mid marker-start mathbackground mathcolor mathsize opacity
    paint-order pointer-events scriptlevel shape-rendering stop-color stop-opacity stroke stroke-dasharray
    stroke-dashoffset stroke-linecap stroke-linejoin stroke-miterlimit stroke-opacity stroke-width
    text-anchor text-decoration text-overflow text-rendering transform transform-origin unicode-bidi
    vector-effect visibility white-space word-spacing writing-mode";

fn sorted_names(list: &mut Option<Vec<Name>>) -> bool {
    if let Some(list) = list {
        list.sort_unstable_by(Name::cmp_name);
        return !list.windows(2).any(|pair| pair[0] == pair[1]);
    }
    true
}

fn has(list: &Option<Vec<Name>>, key: &Name) -> bool {
    list.as_ref()
        .is_some_and(|items| items.binary_search_by(|a| a.cmp_name(key)).is_ok())
}

fn remove(list: &mut Option<Vec<Name>>, key: &Name) -> bool {
    let Some(list) = list else { return false };
    if let Ok(i) = list.binary_search_by(|a| a.cmp_name(key)) {
        list.remove(i);
        return true;
    }
    false
}

fn add(list: &mut Vec<Name>, key: Name) {
    if let Err(i) = list.binary_search_by(|a| a.cmp_name(&key)) {
        list.insert(i, key);
    }
}

impl Config {
    // HTML #html-sanitization, "Configuration invariants". The Web IDL
    // conversions supply defaults and canonicalize empty namespaces to null.
    fn canonicalize(&mut self) -> bool {
        if self.elements.is_some() == self.remove_elements.is_some()
            || self.attributes.is_some() == self.remove_attributes.is_some()
            || self.processing_instructions.is_some()
                == self.remove_processing_instructions.is_some()
            || self.data_attributes.is_some() != self.attributes.is_some()
            || !sorted_names(&mut self.attributes)
            || !sorted_names(&mut self.remove_attributes)
            || !sorted_names(&mut self.remove_elements)
            || !sorted_names(&mut self.replace_with_children_elements)
        {
            return false;
        }

        let instructions = self
            .processing_instructions
            .as_mut()
            .or(self.remove_processing_instructions.as_mut())
            .unwrap();
        instructions.sort_unstable_by(|a, b| compare(&a.target, &b.target));
        if instructions.windows(2).any(|pair| pair[0] == pair[1]) {
            return false;
        }
        if self
            .replace_with_children_elements
            .iter()
            .flatten()
            .any(|key| key.non_replaceable() || has(&self.remove_elements, key))
        {
            return false;
        }
        let data = self.data_attributes == Some(true);
        if data && self.attributes.iter().flatten().any(Name::data) {
            return false;
        }
        if let Some(elements) = &mut self.elements {
            elements.sort_unstable_by(|a, b| a.key.cmp_name(&b.key));
            if elements.windows(2).any(|pair| pair[0].key == pair[1].key) {
                return false;
            }
            for element in elements {
                if has(&self.replace_with_children_elements, &element.key)
                    || !sorted_names(&mut element.attributes)
                    || !sorted_names(&mut element.remove_attributes)
                {
                    return false;
                }
                if self.attributes.is_some() {
                    if element
                        .attributes
                        .iter()
                        .flatten()
                        .any(|a| has(&self.attributes, a) || (data && a.data()))
                        || element
                            .remove_attributes
                            .iter()
                            .flatten()
                            .any(|a| !has(&self.attributes, a))
                    {
                        return false;
                    }
                } else if (element.attributes.is_some() && element.remove_attributes.is_some())
                    || element
                        .attributes
                        .iter()
                        .chain(&element.remove_attributes)
                        .flatten()
                        .any(|a| has(&self.remove_attributes, a))
                {
                    return false;
                }
            }
        }
        true
    }

    fn remove_element(&mut self, key: Name) {
        remove(&mut self.replace_with_children_elements, &key);
        if let Some(elements) = &mut self.elements {
            elements.retain(|e| e.key != key);
        } else if let Some(deny) = &mut self.remove_elements {
            add(deny, key);
        }
    }

    fn allow_element(&mut self, mut element: Element) {
        let Some(elements) = &mut self.elements else {
            if element.attributes.is_none()
                && element.remove_attributes.as_ref().is_none_or(Vec::is_empty)
            {
                remove(&mut self.replace_with_children_elements, &element.key);
                remove(&mut self.remove_elements, &element.key);
            }
            return;
        };
        remove(&mut self.replace_with_children_elements, &element.key);
        for attrs in [&mut element.attributes, &mut element.remove_attributes]
            .into_iter()
            .flatten()
        {
            attrs.sort_unstable_by(Name::cmp_name);
            attrs.dedup();
        }
        if self.attributes.is_some() {
            if let Some(attrs) = &mut element.attributes {
                attrs.retain(|a| {
                    !has(&self.attributes, a) && !(self.data_attributes == Some(true) && a.data())
                });
            }
            if let Some(attrs) = &mut element.remove_attributes {
                attrs.retain(|a| has(&self.attributes, a));
            }
        } else if let Some(attrs) = &mut element.attributes {
            attrs.retain(|a| {
                !has(&self.remove_attributes, a) && !has(&element.remove_attributes, a)
            });
            element.remove_attributes = None;
        } else if let Some(attrs) = &mut element.remove_attributes {
            attrs.retain(|a| !has(&self.remove_attributes, a));
        }
        match elements.binary_search_by(|e| e.key.cmp_name(&element.key)) {
            Ok(i) => elements[i] = element,
            Err(i) => elements.insert(i, element),
        }
    }

    fn remove_attribute(&mut self, key: Name) {
        if let Some(attrs) = &mut self.remove_attributes {
            add(attrs, key.clone());
        } else {
            remove(&mut self.attributes, &key);
        }
        for element in self.elements.iter_mut().flatten() {
            remove(&mut element.attributes, &key);
            remove(&mut element.remove_attributes, &key);
        }
    }

    fn allow_attribute(&mut self, key: Name) {
        if let Some(attrs) = &mut self.attributes {
            if self.data_attributes == Some(true) && key.data()
                || attrs.binary_search_by(|a| a.cmp_name(&key)).is_ok()
            {
                return;
            }
            for element in self.elements.iter_mut().flatten() {
                remove(&mut element.attributes, &key);
            }
            add(attrs, key);
        } else {
            remove(&mut self.remove_attributes, &key);
        }
    }

    fn remove_unsafe(&mut self, handlers: &str) {
        // The host supplies its actual event-handler content attribute names.
        for local in ["base", "embed", "frame", "iframe", "object", "script"] {
            self.remove_element(Name::new(HTML, local));
        }
        self.remove_element(Name::new(SVG, "script"));
        self.remove_element(Name::new(SVG, "use"));
        for handler in handlers.split_ascii_whitespace() {
            self.remove_attribute(Name::new("", &format!("on{handler}")));
        }
        self.javascript_urls = false;
    }

    fn modify(&mut self, method: &str, arg: &str, handlers: &str) -> Option<()> {
        match method {
            "allowElement" => self.allow_element(serde_json::from_str(arg).ok()?),
            "removeElement" => self.remove_element(serde_json::from_str(arg).ok()?),
            "replaceElementWithChildren" => {
                let key: Name = serde_json::from_str(arg).ok()?;
                if !key.non_replaceable() {
                    if let Some(elements) = &mut self.elements {
                        elements.retain(|e| e.key != key);
                    }
                    remove(&mut self.remove_elements, &key);
                    add(
                        self.replace_with_children_elements
                            .get_or_insert_with(Vec::new),
                        key,
                    );
                }
            }
            "allowAttribute" => self.allow_attribute(serde_json::from_str(arg).ok()?),
            "removeAttribute" => self.remove_attribute(serde_json::from_str(arg).ok()?),
            "allowProcessingInstruction" | "removeProcessingInstruction" => {
                let pi: Instruction = serde_json::from_str(arg).ok()?;
                let allow = self.processing_instructions.is_some();
                let list = self
                    .processing_instructions
                    .as_mut()
                    .or(self.remove_processing_instructions.as_mut())?;
                let insert = allow == (method == "allowProcessingInstruction");
                match list.binary_search_by(|p| compare(&p.target, &pi.target)) {
                    Ok(i) if !insert => {
                        list.remove(i);
                    }
                    Err(i) if insert => list.insert(i, pi),
                    _ => {}
                }
            }
            "setComments" => self.comments = arg == "true",
            "setJavascriptURLs" => self.javascript_urls = arg == "true",
            "setDataAttributes" => {
                if let Some(attrs) = &mut self.attributes {
                    let allow = arg == "true";
                    self.data_attributes = Some(allow);
                    if allow {
                        attrs.retain(|a| !a.data());
                        for e in self.elements.iter_mut().flatten() {
                            if let Some(local) = &mut e.attributes {
                                local.retain(|a| !a.data());
                            }
                        }
                    }
                }
            }
            "removeUnsafe" => self.remove_unsafe(handlers),
            "configure" => {}
            _ => return None,
        }
        Some(())
    }

    /// The binding stores a canonical private snapshot, never a reference to
    /// an author dictionary. A comparison of two snapshots also gives the
    /// boolean result of a modifying operation.
    pub(crate) fn update(input: &str, method: &str, arg: &str, handlers: &str) -> Option<String> {
        let mut config = if input == "default" {
            defaults().as_ref().clone()
        } else {
            let mut config: Self = serde_json::from_str(input).ok()?;
            if !config.canonicalize() {
                return None;
            }
            config
        };
        config.modify(method, arg, handlers)?;
        serde_json::to_string(&config).ok()
    }

    pub(crate) fn from_snapshot(input: &str) -> Option<Arc<Self>> {
        if input == "default" {
            return Some(Arc::clone(defaults()));
        }
        serde_json::from_str(input).ok().map(Arc::new)
    }

    fn rule(&self, name: &QualName) -> Option<&Element> {
        let elements = self.elements.as_ref()?;
        elements
            .binary_search_by(|e| e.key.cmp_parts(&name.ns, &name.local))
            .ok()
            .map(|index| &elements[index])
    }

    fn action(&self, name: &QualName) -> Action {
        if contains(&self.replace_with_children_elements, name) {
            return Action::Replace;
        }
        if (self.elements.is_some() && self.rule(name).is_none())
            || contains(&self.remove_elements, name)
        {
            return Action::Remove;
        }
        Action::Keep
    }

    fn filter_attributes(&self, tag: &QualName, attrs: &mut Vec<Attribute>) {
        if attrs.is_empty() {
            return;
        }
        let element = self.rule(tag);
        attrs.retain(|attr| {
            let name = &attr.name;
            if element.is_some_and(|e| contains(&e.remove_attributes, name)) {
                return false;
            }
            if self.attributes.is_some() {
                if !(contains(&self.attributes, name)
                    || element.is_some_and(|e| contains(&e.attributes, name))
                    || (self.data_attributes == Some(true)
                        && name.ns.is_empty()
                        && name.local.starts_with("data-")))
                {
                    return false;
                }
            } else if contains(&self.remove_attributes, name)
                || element.is_some_and(|e| e.attributes.is_some() && !contains(&e.attributes, name))
            {
                return false;
            }
            self.javascript_urls || allows_url(tag, attr)
        });
    }
}

fn contains(names: &Option<Vec<Name>>, name: &QualName) -> bool {
    names.as_ref().is_some_and(|list| {
        list.binary_search_by(|n| n.cmp_parts(&name.ns, &name.local))
            .is_ok()
    })
}

// HTML #html-sanitization, built-in navigating and animating URL lists.
// In particular, compare adjusted SVG local names, not tokenizer spelling.
fn allows_url(tag: &QualName, attr: &Attribute) -> bool {
    let key = (&*tag.ns, &*tag.local, &*attr.name.ns, &*attr.name.local);
    match key {
        (HTML, "a" | "area", "", "href")
        | (HTML, "button" | "input", "", "formaction")
        | (HTML, "form", "", "action")
        | (SVG, "a", "" | XLINK, "href")
        | (MATH, _, "" | XLINK, "href") => {
            !url::Url::parse(&attr.value).is_ok_and(|url| url.scheme() == "javascript")
        }
        (SVG, "animate" | "animateTransform" | "set", "", "attributeName") => {
            !matches!(&*attr.value, "href" | "xlink:href")
        }
        _ => true,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Keep,
    Remove,
    Replace,
}

/// Private parser state. Dropped elements remain on html5ever's stack but
/// never enter the result. A redirection remembers a foster-parent reference
/// child as well as the parent. Text at either side still coalesces.
pub(super) struct ParserFilter {
    config: Arc<Config>,
    fragment: bool,
    redirects: std::cell::RefCell<FxHashMap<NodeId, (NodeId, Option<NodeId>)>>,
}

impl ParserFilter {
    pub(super) fn new(config: Arc<Config>, fragment: bool) -> Box<Self> {
        Box::new(Self {
            config,
            fragment,
            redirects: Default::default(),
        })
    }

    pub(super) fn filter_attributes(&self, tag: &QualName, attrs: &mut Vec<Attribute>) {
        self.config.filter_attributes(tag, attrs);
    }

    pub(super) fn action(&self, dom: &Dom, id: NodeId) -> Action {
        match &dom.nodes[id].data {
            NodeData::Element { name, .. } => self.config.action(name),
            NodeData::Comment(_) if !self.config.comments => Action::Remove,
            NodeData::ProcessingInstruction { target, .. } => {
                let allow = &self.config.processing_instructions;
                let list = allow
                    .as_ref()
                    .or(self.config.remove_processing_instructions.as_ref());
                let listed = list.is_some_and(|list| {
                    list.binary_search_by(|pi| compare(&pi.target, target))
                        .is_ok()
                });
                if allow.is_some() == listed {
                    Action::Keep
                } else {
                    Action::Remove
                }
            }
            _ => Action::Keep,
        }
    }

    // H 150617–150780. When reconstructing formatting elements, the sink
    // first sees an insertion into a detached element. If that element is
    // later replaced too, follow the pending redirect to its final location.
    pub(super) fn adjusted(
        &self,
        parent: NodeId,
        reference: Option<NodeId>,
    ) -> Option<(NodeId, Option<NodeId>)> {
        let redirects = self.redirects.borrow();
        let mut location = (parent, reference);
        for _ in 0..=redirects.len() {
            let Some(next) = redirects.get(&location.0) else {
                return Some(location);
            };
            location = *next;
        }
        None
    }

    pub(super) fn redirect(&self, node: NodeId, parent: NodeId, reference: Option<NodeId>) {
        self.redirects
            .borrow_mut()
            .insert(node, (parent, reference));
    }

    pub(super) fn trace(&self, trace: &mut dyn FnMut(NodeId)) {
        for (&node, &(parent, reference)) in self.redirects.borrow().iter() {
            trace(node);
            trace(parent);
            if let Some(before) = reference {
                trace(before);
            }
        }
    }

    pub(super) fn retarget(&self, element: NodeId, below: &[NodeId]) {
        let Some(location) = self.adjusted(element, None) else {
            return;
        };
        let mut redirects = self.redirects.borrow_mut();
        for id in below {
            let Some(target) = redirects.get_mut(id) else {
                break;
            };
            *target = location;
        }
    }

    pub(super) fn insert(
        &self,
        dom: &mut Dom,
        parent: NodeId,
        reference: Option<NodeId>,
        child: super::NodeOrText<NodeId>,
    ) {
        use super::NodeOrText::{AppendNode, AppendText};
        let Some((parent, reference)) = self.adjusted(parent, reference) else {
            return;
        };
        if reference.is_some_and(|r| dom.nodes[r].parent != Some(parent)) {
            return;
        }
        match child {
            AppendNode(id) => {
                // The synthetic html root of a fragment supplies its insertion
                // location. It isn't an element in the parsed input.
                if !(self.fragment && parent == dom.document() && dom.tag_name(id) == Some("html"))
                {
                    match self.action(dom, id) {
                        Action::Remove => return,
                        Action::Replace => {
                            self.redirect(id, parent, reference);
                            // Adoption agency reconstruction can populate a
                            // detached formatting element before placing it.
                            while let Some(c) = dom.nodes[id].first_child {
                                dom.parser_detach(c);
                                self.insert(dom, parent, reference, AppendNode(c));
                            }
                            return;
                        }
                        Action::Keep => {}
                    }
                }
                if let Some(before) = reference {
                    dom.parser_insert_before(parent, id, before);
                } else {
                    dom.parser_append(parent, id);
                }
            }
            AppendText(t) => {
                if let Some(before) = reference {
                    dom.parser_insert_text_before(before, &t);
                } else {
                    dom.parser_append_text(parent, &t);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use html5ever::tendril::{StrTendril, TendrilSink};

    #[test]
    fn sanitizer_processing_instructions_preserve_target_data_and_eof_rules() {
        let html = "<body><?note a?b?><?_x-3?><?XmL data?><?a:b?><?9bad><?unterminated";
        let expected = "<html><head></head><body><?note a?b?><?_x-3 ?><!--?XmL data?--><!--?a:b?--><!--?9bad--></body></html>";
        for cut in 0..=html.len() {
            let sink = super::super::Sink {
                current_line: Default::default(),
                patches: Default::default(),
                integration_points: Default::default(),
                dom: std::cell::RefCell::new(Dom::new()),
                allow_declarative_shadow_roots: false,
                live_effects: None,
                filter: None,
            };
            let mut parser = html5ever::parse_document(sink, Default::default());
            parser.process(StrTendril::from(&html[..cut]));
            parser.process(StrTendril::from(&html[cut..]));
            let doc = parser.finish().into_inner();
            assert_eq!(doc.serialize_js(doc.document()), expected, "split at {cut}");
        }
    }

    #[test]
    fn sanitizer_default_configuration_is_stable_and_filters_foreign_namespaces() {
        let config = defaults();
        let original = serde_json::to_string(config.as_ref()).unwrap();
        assert_eq!(
            Config::update(&original, "removeUnsafe", "", "click load").unwrap(),
            original
        );
        let doc = Dom::parse_html_document_from(
            "<body><b title='a' class='x'>x</b><?note x?><svg><circle cx='3' z='2'/></svg><math><mi>x</mi></math>",
            true,
            false,
            None,
            Some(config.clone()),
        );
        assert_eq!(
            doc.serialize_js(doc.document()),
            r#"<html><head></head><body><b title="a">x</b><svg><circle cx="3"></circle></svg><math><mi>x</mi></math></body></html>"#
        );
    }
}
