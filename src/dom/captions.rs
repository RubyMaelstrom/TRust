//! CSS matching in WebVTT's independent tree of internal nodes.
//! W3C WebVTT 0648025, #obtaining-css-boxes, #css-extensions-processing-model.
//! Only originating selectors use the page tree. The cue tree has no parser,
//! browsing context, network loader or script execution environment.

use super::*;

#[derive(PartialEq, Eq)]
pub(super) struct CueSelector {
    region: bool,
    anonymous: bool,
    timed: bool,
    selector: Option<Complex>,
}

impl CueSelector {
    pub(super) fn parse(
        arg: Option<&str>,
        namespaces: &SelectorNamespaces,
        region: bool,
        anonymous: bool,
    ) -> Option<Self> {
        let mut timed = false;
        let selector = if let Some(source) = arg {
            let mut selectors = parse_selector_list_without_pseudo_elements(source, |s| {
                parse_resolved_complex(s, namespaces, false)
            })?;
            if selectors.len() != 1 {
                return None;
            }
            timed = contains_time_selector(&mut cssparser::Parser::new(source));
            selectors.pop()
        } else {
            None
        };
        Some(Self {
            region,
            anonymous,
            timed,
            selector,
        })
    }

    pub(super) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.selector.as_ref().map_or(0, Complex::retained_bytes)
    }
}

fn contains_time_selector(parser: &mut cssparser::Parser<'_>) -> bool {
    use cssparser::Token;
    let mut colon = false;
    while let Ok(token) = parser.next_including_whitespace() {
        match token {
            Token::Ident(name)
                if colon
                    && (name.eq_ignore_ascii_case("past")
                        || name.eq_ignore_ascii_case("future")) =>
            {
                return true;
            }
            Token::Function(_) => {
                if parser
                    .parse_nested_block(|p| {
                        Ok::<_, cssparser::ParseError<()>>(contains_time_selector(p))
                    })
                    .unwrap_or(false)
                {
                    return true;
                }
                colon = false;
            }
            t => colon = matches!(t, Token::Colon),
        }
    }
    false
}

/// A presentation is immutable between cue boundaries. Use flat, bounded
/// node lists across the host boundary: nesting in an authored cue must
/// not determine the host stack depth. Field order matches captionParts.
#[derive(Debug, PartialEq, serde::Deserialize)]
pub(crate) struct Part(pub u16, pub String, pub String, pub String, pub u8);

#[derive(Debug, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Region {
    pub key: u64,
    pub id: String,
    pub width: f32,
    pub lines: u32,
    pub region_anchor_x: f32,
    pub region_anchor_y: f32,
    pub viewport_anchor_x: f32,
    pub viewport_anchor_y: f32,
    pub roll_up: bool,
}

#[derive(Debug, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Cue {
    pub key: u64,
    pub id: String,
    pub region: Option<Region>,
    pub vertical: String,
    pub snap: bool,
    pub line: Option<f64>,
    pub line_align: String,
    pub position: Option<f32>,
    pub position_align: String,
    pub size: f32,
    pub align: String,
    pub nodes: Vec<Part>,
}

#[derive(Debug, PartialEq, serde::Deserialize)]
pub(crate) struct Track {
    pub ordinal: u32,
    pub language: String,
    pub styles: Vec<String>,
    pub cues: Vec<Cue>,
}

#[derive(Debug, Default, PartialEq, serde::Deserialize)]
pub(crate) struct Captions {
    pub choices: Vec<String>,
    pub selected: Option<usize>,
    pub tracks: Vec<Track>,
    pub spoken: String,
}

pub(crate) struct Rules {
    scripting: bool,
    file_start: usize,
    items: Vec<StyleRule>,
}

fn subject(rule: &StyleRule) -> Option<&CueSelector> {
    rule.selector.0.last()?.1.cue.as_deref()
}

impl Rules {
    /// Match the originating element once per paint. The same rules
    /// apply to every text track on this element, in its own tree scope.
    pub(crate) fn for_video(page: &Dom, video: NodeId) -> Self {
        let index = page.style_index();
        let scope = page.tree_scope(video);
        let items = index
            .scopes
            .get(&scope)
            .into_iter()
            .flatten()
            .filter(|rule| {
                subject(rule).is_some()
                    && page.style_view().matches_complex_subject(
                        video,
                        &rule.selector.0,
                        page.selector_context(video, None),
                        true,
                    )
                    && rule
                        .containers
                        .iter()
                        .all(|q| page.container_matches(q, video, true))
            })
            .cloned()
            .collect();
        Self {
            items,
            scripting: page.scripting_enabled_for(video),
            file_start: usize::MAX,
        }
    }

    /// WebVTT #obtaining-css-boxes. STYLE sheets follow page sheets in
    /// source order and see only the anonymous origin for this track.
    /// Parse rules directly. Do not attach stylesheets, imports, font
    /// sources or resource demands from the VTT file to the page.
    pub(crate) fn for_track(&self, track: &Track, viewport: (f32, f32), density: f32) -> Self {
        let mut items = self.items.clone();
        if track.styles.is_empty() {
            return Self {
                items,
                scripting: self.scripting,
                file_start: usize::MAX,
            };
        }
        let mut hypothetical = Dom::new();
        let root = hypothetical.create_element_ns("", None, "");
        hypothetical.append(hypothetical.document(), root);
        let file_start = items.iter().map(|r| r.order + 1).max().unwrap_or_default();
        let mut order = file_start;
        let mut layers = LayerRegistry::default();
        for sheet in &track.styles {
            let mut file_rules = Vec::new();
            parse_sheet(
                sheet,
                &mut order,
                &mut file_rules,
                &mut Default::default(),
                &mut Default::default(),
                &mut Default::default(),
                &mut Vec::new(),
                None,
                MediaEnvironment {
                    scripting: self.scripting,
                    viewport,
                    screen: viewport,
                    density,
                    quirks: false,
                },
                &mut layers,
                "",
                None,
                None,
            );
            items.extend(file_rules.into_iter().filter(|rule| {
                rule.scope.is_none()
                    && !rule.starting
                    && rule.containers.is_empty()
                    && rule.selector.0.len() == 1
                    && subject(rule).is_some_and(|s| {
                        s.anonymous
                            || hypothetical.style_view().matches_complex_subject(
                                root,
                                &rule.selector.0,
                                hypothetical.selector_context(root, None),
                                true,
                            )
                    })
            }));
        }
        Self {
            items,
            file_start,
            scripting: self.scripting,
        }
    }

    fn declarations(&self, page: &Dom, video: NodeId, target: Target<'_>) -> cssom::Declarations {
        let mut winners = FxHashMap::default();
        let order = Cell::new(0);
        for rule in &self.items {
            let Some(sel) = subject(rule) else { continue };
            if !target.matches(sel) {
                continue;
            }
            for (name, (important, value)) in &rule.decls {
                if allowed(name, sel) {
                    consider_winner(
                        &mut winners,
                        name,
                        (
                            *important,
                            true,
                            cascade_context(0, *important),
                            false,
                            rule.layer_key(*important),
                            (rule.specificity, 0),
                            rule.order,
                            0,
                        ),
                        value,
                        true,
                        &order,
                    );
                }
            }
        }
        winners
            .into_iter()
            .filter_map(|(name, w)| {
                let (key, raw) = w.resolve_with_key(|_| false)?;
                if matches!(raw, "revert" | "revert-layer") {
                    return None;
                }
                let mut value = page.resolve_vars(video, raw);
                if value.eq_ignore_ascii_case("inherit")
                    && matches!(target, Target::Node(_, _, true) | Target::Region(_))
                {
                    value = page
                        .computed_value_resolved(video, &name)
                        .unwrap_or_else(|| String::from("initial"));
                }
                if name.starts_with("background") && value.contains('(') {
                    if key.6 >= self.file_start {
                        // WebVTT #obtaining-css-boxes. A STYLE block can
                        // never initiate a remote request, even via a
                        // custom property or a nested image-set().
                        if css_image_urls(&value, page.device_pixel_ratio())
                            .iter()
                            .any(|s| !url::Url::parse(s).is_ok_and(|u| u.scheme() == "data"))
                        {
                            value = "none".into();
                        }
                    } else if let Some(base) = page.style_index().rule_bases.get(&key.6) {
                        value = serialize_css_components_at(&value, Some(base)).into_owned();
                    } else if let Some(base) = page.property_base(video) {
                        value = serialize_css_components_at(
                            &value,
                            Some(&page.resource_base_url(video, base)),
                        )
                        .into_owned();
                    }
                }
                (!value.is_empty()).then_some((name, value, false))
            })
            .collect()
    }
}

enum Target<'a> {
    Node(&'a Dom, NodeId, bool),
    Region(&'a str),
}

impl Target<'_> {
    fn matches(&self, selector: &CueSelector) -> bool {
        match self {
            Target::Region(id) => {
                selector.region
                    && selector.selector.as_ref().is_none_or(|sel| {
                        sel.0.len() == 1
                            && !id.is_empty()
                            && sel.0[0].1.id.as_deref() == Some(*id)
                            && sel.0[0].1.spec() == (1, 0, 0)
                    })
            }
            Target::Node(tree, node, root) => {
                !selector.region
                    && selector
                        .selector
                        .as_ref()
                        .map_or(*root, |s| tree.matches_complex(*node, &s.0, None))
            }
        }
    }
}

fn allowed(name: &str, selector: &CueSelector) -> bool {
    matches!(
        name,
        "color"
            | "opacity"
            | "visibility"
            | "text-shadow"
            | "outline"
            | "text-decoration"
            | "background"
    ) || name.starts_with("background-")
        || name.starts_with("outline-")
        || name.starts_with("text-decoration-")
        || (!selector.timed
            && (matches!(
                name,
                "font"
                    | "line-height"
                    | "white-space"
                    | "white-space-collapse"
                    | "text-wrap-mode"
                    | "text-combine-upright"
                    | "ruby-position"
            ) || name.starts_with("font-")))
        || (!selector.region
            && selector.selector.is_some()
            && (name.starts_with("transition-") || name.starts_with("animation-")))
}

fn put(styles: &mut cssom::Declarations, name: &str, value: &str) {
    if let Some((_, v, _)) = styles.iter_mut().find(|(k, _, _)| k == name) {
        value.clone_into(v);
    } else {
        styles.push((name.to_owned(), value.to_owned(), false));
    }
}

/// #default-classes and #applying-css-properties. Only these names
/// originate in markup. No text or annotation is ever interpreted as CSS.
fn defaults(tag: &str, classes: &str) -> cssom::Declarations {
    let mut style = Vec::new();
    match tag {
        "b" => put(&mut style, "font-weight", "bold"),
        "i" => put(&mut style, "font-style", "italic"),
        "u" => put(&mut style, "text-decoration-line", "underline"),
        "ruby" => put(&mut style, "display", "ruby"),
        "rt" => {
            put(&mut style, "display", "ruby-text");
            put(&mut style, "background-color", "rgba(0,0,0,0.8)");
        }
        _ => {}
    }
    for class in classes.split_ascii_whitespace() {
        let (name, color) = class
            .strip_prefix("bg_")
            .map_or(("color", class), |c| ("background-color", c));
        if matches!(
            color,
            "white" | "lime" | "cyan" | "red" | "yellow" | "magenta" | "blue" | "black"
        ) {
            put(&mut style, name, color);
        }
    }
    style
}

pub(crate) struct Context<'a> {
    pub page: &'a Dom,
    pub video: NodeId,
    pub width: f32,
    pub height: f32,
}

impl Context<'_> {
    pub(crate) fn region_style(&self, rules: &Rules, region: &Region) -> cssom::Declarations {
        rules.declarations(self.page, self.video, Target::Region(&region.id))
    }

    /// #obtaining-css-boxes. Keep the node tree intact for selector
    /// matching, then wrap its children in the anonymous background box.
    pub(crate) fn tree(
        &self,
        rules: &Rules,
        track: &Track,
        cue: &Cue,
        inline: f32,
        rtl: bool,
        region_style: &cssom::Declarations,
    ) -> Dom {
        let mut tree = Dom::new();
        tree.set_viewport_px(self.width, self.height);
        tree.set_device_pixel_ratio(self.page.device_pixel_ratio());
        let root = tree.create_element_ns("", None, "");
        tree.append(tree.document(), root);
        if !track.language.is_empty() {
            tree.set_attr(root, "lang", &track.language);
        }
        if !cue.id.is_empty() {
            tree.set_attr(root, "id", &cue.id);
        }
        let mut phases = FxHashMap::default();
        let mut stack = vec![root];
        let mut objects = Vec::new();
        for Part(depth, kind, classes, value, phase) in &cue.nodes {
            let depth = usize::from(*depth);
            if depth >= stack.len() || depth > 64 {
                continue;
            }
            stack.truncate(depth + 1);
            let parent = stack[depth];
            if kind == "text" {
                tree.append_text(parent, value);
                continue;
            }
            if !matches!(
                kind.as_str(),
                "b" | "i" | "u" | "ruby" | "rt" | "v" | "lang" | "c"
            ) {
                continue;
            }
            let id = tree.create_element_ns("", None, kind);
            tree.append(parent, id);
            if !classes.is_empty() {
                tree.set_attr(id, "class", classes);
            }
            match kind.as_str() {
                "v" => tree.set_attr(id, "voice", value),
                "lang" => tree.set_attr(id, "lang", value),
                _ => {}
            }
            if *phase != 0 {
                phases.insert(id, *phase);
            }
            objects.push((id, defaults(kind, classes)));
            stack.push(id);
        }
        tree.cue_phases = Some(Box::new(phases));
        let mut block = cssom::Declarations::new();
        for (k, v) in [
            ("display", "block"),
            ("color", "white"),
            ("font-family", "sans-serif"),
            ("font-size", "5vh"),
            ("text-wrap-style", "balance"),
            ("white-space", "pre-line"),
            ("overflow-wrap", "break-word"),
            ("unicode-bidi", "plaintext"),
            ("direction", if rtl { "rtl" } else { "ltr" }),
            (
                "text-align",
                match cue.align.as_str() {
                    "left" => "left",
                    "right" => "right",
                    "start" => "start",
                    "end" => "end",
                    _ => "center",
                },
            ),
        ] {
            put(&mut block, k, v);
        }
        for name in [
            "letter-spacing",
            "word-spacing",
            "font-kerning",
            "text-transform",
            "text-rendering",
            "text-shadow",
            "visibility",
        ] {
            if let Some(value) = self.page.computed_value(self.video, name) {
                put(&mut block, name, &value);
            }
        }
        for (name, value, _) in region_style {
            if !name.starts_with("background") && !name.starts_with("outline") && name != "opacity"
            {
                put(&mut block, name, value);
            }
        }
        put(&mut block, "width", &format!("{inline}px"));
        let mut background = Vec::new();
        put(&mut background, "background-color", "rgba(0,0,0,0.8)");
        for (name, value, _) in
            rules.declarations(self.page, self.video, Target::Node(&tree, root, true))
        {
            put(
                if name.starts_with("background") {
                    &mut background
                } else {
                    &mut block
                },
                &name,
                &value,
            );
        }
        for (id, base) in &mut objects {
            for (name, value, _) in
                rules.declarations(self.page, self.video, Target::Node(&tree, *id, false))
            {
                put(base, &name, &value);
            }
        }
        for (id, style) in objects {
            if !style.is_empty() {
                tree.set_cssom_inline(id, style);
            }
        }
        tree.set_cssom_inline(root, block);
        let wrapper = tree.create_element("span");
        let children = tree.children(root);
        tree.append(root, wrapper);
        for child in children {
            tree.append(wrapper, child);
        }
        tree.set_cssom_inline(wrapper, background);
        tree.set_presentation_fonts(self.page.scope_font_set(self.video));
        tree
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webvtt_file_styles_cannot_request_images_but_page_rules_keep_their_base() {
        let mut page = Dom::parse_document(
            r#"
            <!doctype html><style>
            video {--poster:url(https://example.org/tracker)}
            ::cue {background-image:url(images/tile.png)}
            </style><video id=movie></video>"#,
        );
        page.set_doc_url(Some(
            url::Url::parse("https://example.org/player/page").unwrap(),
        ));
        let video = page.get_by_id("movie").unwrap();
        let page_rules = Rules::for_video(&page, video);
        let source = |rules: &Rules| {
            rules
                .declarations(&page, video, Target::Node(&page, video, true))
                .into_iter()
                .find(|(n, _, _)| n == "background-image")
                .unwrap()
                .1
        };
        assert!(source(&page_rules).contains("https://example.org/player/images/tile.png"));
        let in_file = |image: &str| {
            source(&page_rules.for_track(
                &Track {
                    ordinal: 1,
                    language: String::new(),
                    styles: vec![format!("::cue {{background-image:{image}}}")],
                    cues: Vec::new(),
                },
                (320., 180.),
                1.,
            ))
        };
        assert_eq!(in_file("url(//example.org/image)"), "none");
        assert_eq!(in_file("var(--poster)"), "none");
        assert_eq!(
            in_file("image-set(url(image.png) 1x, url(other.png) 2x)"),
            "none"
        );
        assert!(in_file("url(data:image/png;base64,AAAA)").contains("data:image/png"));
    }

    #[test]
    fn webvtt_selectors_match_only_the_private_cue_tree_and_their_track() {
        let page = Dom::parse_document(
            r#"
          <!doctype html><style>
            video { --ink: yellow }
            ::cue { color: red; position:fixed }
            #movie::cue(v[voice='Lin'] > b.green:past) { color: var(--ink); font-size: 55px }
            #movie::cue(b[class]) { color: pink !important }
            #movie::cue(:lang(fr)) { font-style: italic }
            ::cue-region(#box) { background-color:blue }
            #second::cue { font-size: 15px }
          </style><video id=movie></video><video id=second></video><b class=green></b>"#,
        );
        let video = page.get_by_id("movie").unwrap();
        let context = Context {
            page: &page,
            video,
            width: 320.,
            height: 180.,
        };
        let track: Track = serde_json::from_str(
            r#"{"language":"fr-FR","ordinal":1,
        "styles":["::cue {color:lime} video::cue {color:pink!important}"],
        "cues":[{"key":1,"id":"test","vertical":"","snap":true,
        "lineAlign":"start","positionAlign":"auto","size":100,"align":"center",
        "nodes":[[0,"v","","Lin",0],[1,"b","green","",1],[2,"text","","<hostile>",0],
            [1,"lang","","de-Latn-DE",0],[2,"i","","",0],[3,"text","","Hallo",0]]}]}"#,
        )
        .unwrap();
        let page_rules = Rules::for_video(&page, video);
        assert_eq!(page_rules.items.len(), 5);
        assert!(
            page.query(
                page.document(),
                &SelectorList::parse("::cue(v)").unwrap(),
                false
            )
            .is_empty()
        );
        assert!(!selector_parses(":cue(b)"));
        assert!(!selector_parses("::cue(i,b)"));
        assert_eq!(
            parse_cssom_json(":cue {color:red} :cue(b){color:red}", false),
            "[]"
        );
        let rules = page_rules.for_track(&track, (320., 180.), 1.);
        let draw = |r| context.tree(r, &track, &track.cues[0], 320., false, &vec![]);
        let frame = draw(&rules);
        let root = frame.get_by_id("test").unwrap();
        assert_eq!(frame.computed_value(root, "color").as_deref(), Some("lime"));
        assert_ne!(
            frame.computed_value(root, "position").as_deref(),
            Some("fixed")
        );
        let b = frame.query(frame.document(), &SelectorList::parse("b").unwrap(), true)[0];
        assert_eq!(frame.computed_value(b, "color").as_deref(), Some("yellow"));
        assert_eq!(
            frame.computed_value(b, "font-style").as_deref(),
            Some("italic")
        );
        assert_eq!(frame.font_px(b), 9.);
        let i = frame.query(frame.document(), &SelectorList::parse("i").unwrap(), true)[0];
        assert!(frame.matches(i, &SelectorList::parse(":lang(de-DE)").unwrap()));
        assert!(!frame.matches(i, &SelectorList::parse(":lang(fr)").unwrap()));
        assert!(
            !frame
                .descendants(root)
                .any(|n| frame.tag_name(n) == Some("hostile"))
        );
        let other = draw(&page_rules);
        assert_eq!(
            other
                .computed_value(other.get_by_id("test").unwrap(), "color")
                .as_deref(),
            Some("red")
        );
        assert!(
            rules
                .declarations(&page, video, Target::Region("box"))
                .iter()
                .any(|(k, v, _)| k == "background-color" && v == "blue")
        );
        assert!(
            rules
                .declarations(&page, video, Target::Region("other"))
                .is_empty()
        );
    }
}
