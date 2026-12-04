//! Process-wide installed-font discovery and browser font policy.
//!
//! CSS Fonts 4 §5 leaves the installed-font set to the user agent, while
//! requiring ordered matching, all localized family names, Unicode Default
//! Caseless Matching, configurable generic families, and character fallback.
//! On Linux and FreeBSD, Fontconfig is the platform convention for expressing
//! those user choices, but the Fontconfig library is not part of the CSS
//! contract. This module reads the relevant XML configuration as bounded input,
//! discovers font files with ordinary Rust filesystem APIs, and configures the
//! pure-Rust Fontique and fontdb consumers from one immutable catalog.
//!
//! The catalog is initialized once. Fontique metadata is cloned into each
//! thread-local Parley context while font bytes remain path-backed and lazy.
//! SVG receives the same path set and generic-family choices, preventing HTML
//! and SVG text from silently selecting different host fonts.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicU64, Ordering},
};

use fontdb::{Database, Family, ID, Query, Source};
use parley::FontContext;
use parley::fontique::{
    Blob, Collection, CollectionOptions, FallbackKey, FamilyId, FontInfoOverride, GenericFamily,
    Language, Script, ScriptExt as _, SourceCache, UnicodeRangeSet,
};
use roxmltree::{Document, Node, ParsingOptions};
use unicode_casefold::UnicodeCaseFold as _;

mod demand;
mod display;
mod faces;
pub(crate) use demand::{
    FontCandidate, FontDemands, FontKey, FontRegistration, FontRequest, FontSelection,
};
#[allow(unused_imports)]
pub(crate) use faces::FontDisplay;
pub(crate) use faces::{FaceDescriptors, FaceRendering, local_face};

const MAX_CONFIG_FILES: usize = 1_024;
const MAX_CONFIG_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CONFIG_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const MAX_CONFIG_NODES: u32 = 262_144;
const MAX_CONFIG_RULES: usize = 65_536;
const MAX_FONT_DIRECTORIES: usize = 4_096;
const MAX_FONT_FILES: usize = 32_768;
const MAX_FONT_DIRECTORY_DEPTH: usize = 32;
const MAX_FONT_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FAMILY_EXPANSIONS: usize = 2_048;

const EMERGENCY_FONTS: &[EmbeddedFont] = &[
    EmbeddedFont(include_bytes!("../assets/fonts/dejavu/DejaVuSans.ttf")),
    EmbeddedFont(include_bytes!("../assets/fonts/dejavu/DejaVuSerif.ttf")),
    EmbeddedFont(include_bytes!("../assets/fonts/dejavu/DejaVuSansMono.ttf")),
];

#[derive(Clone, Copy)]
struct EmbeddedFont(&'static [u8]);

impl AsRef<[u8]> for EmbeddedFont {
    fn as_ref(&self) -> &[u8] {
        self.0
    }
}

static CATALOG: OnceLock<Catalog> = OnceLock::new();
static SVG_CATALOG: OnceLock<SvgCatalog> = OnceLock::new();
static PAGE_FONT_EPOCH: AtomicU64 = AtomicU64::new(0);
static NEXT_FONT_SET: AtomicU64 = AtomicU64::new(1);
static FONT_SOURCES: OnceLock<SourceCache> = OnceLock::new();
/// The face renderings (`FaceRendering`) of the foreground page's installed
/// downloadable faces, by font resource id; `PAGE_HAS_RENDERINGS` lets
/// shaping skip the lookup for the common page that has none.
static PAGE_RENDERINGS: Mutex<Option<Renderings>> = Mutex::new(None);

/// Face renderings by font resource id.
type Renderings = Arc<HashMap<u64, Arc<FaceRendering>>>;
static PAGE_HAS_RENDERINGS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn font_source_cache() -> SourceCache {
    // Font environments choose faces independently, but installed faces keep
    // the same immutable resource while retained glyph runs still use them.
    // Fontique's shared backing holds weak blobs, so this does not pin font
    // bytes after every context and rendered snapshot has released them.
    FONT_SOURCES.get_or_init(SourceCache::new_shared).clone()
}

/// Immutable CSS font environment retained by layout snapshots. A child
/// document starts from installed fonts, never the embedding document's web
/// fonts (CSS Fonts 4 #font-face-rule). Identity also separates shaping caches.
pub struct FontSet {
    id: u64,
    collection: Collection,
    /// The same downloadable faces for inline SVG text (`None` when the set
    /// adds nothing to the installed fonts).
    svg: Option<Arc<SvgFontEnvironment>>,
    /// The per-face shaping settings of the set's downloadable faces, by
    /// font resource id.
    renderings: Arc<HashMap<u64, Arc<FaceRendering>>>,
    selection: Option<Arc<FontSelection>>,
    /// Canvas uses every loaded font, even after CSS's display deadline.
    /// HTML #canvastextdrawingstyles also paints pending fallback normally.
    canvas: Option<Arc<FontSet>>,
}

impl std::fmt::Debug for FontSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FontSet").field("id", &self.id).finish()
    }
}

impl PartialEq for FontSet {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl FontSet {
    pub(crate) fn new(
        fonts: Vec<PageFont>,
        parent: Option<&Arc<Self>>,
        foreground: bool,
    ) -> Arc<Self> {
        let (mut collection, mut svg_faces, inherited_renderings) = if let Some(parent) = parent {
            (
                parent.collection.clone(),
                parent
                    .svg
                    .as_ref()
                    .map_or_else(Vec::new, |svg| svg.faces.clone()),
                parent.renderings.clone(),
            )
        } else if foreground {
            (
                font_context().collection,
                page_svg_faces(),
                page_renderings(),
            )
        } else {
            (
                catalog().base_text_collection.clone(),
                Vec::new(),
                Arc::default(),
            )
        };
        let mut renderings: Option<HashMap<u64, Arc<FaceRendering>>> = None;
        let mut declared = HashSet::new();
        for font in fonts {
            // CSS Shadow 1 #shadow-names: a local @font-face family hides
            // the same tree-scoped name in ancestor trees. Clear it once per
            // local family, retaining all of this scope's declared faces.
            let folded = font.family.trim().case_fold().collect::<String>();
            if declared.insert(folded.clone()) {
                svg_faces.retain(|face| fold(&face.family) != folded);
                if let Some(family_id) = collection.family_id(&font.family)
                    && let Some(family) = collection.family(family_id)
                {
                    for inherited in family.fonts() {
                        collection.unregister_font(
                            family_id,
                            inherited.width(),
                            inherited.style(),
                            inherited.weight(),
                        );
                    }
                }
            }
            let bytes = Arc::new(font.bytes);
            let blob = Blob::new(bytes.clone());
            if let Some(rendering) = font.descriptors.rendering() {
                renderings
                    .get_or_insert_with(|| (*inherited_renderings).clone())
                    .insert(blob.id(), Arc::new(rendering));
            }
            collection.register_fonts(
                blob,
                Some(FontInfoOverride {
                    family_name: Some(&font.family),
                    descriptors: font.descriptors.matching(),
                    unicode_range: font.unicode_range.as_ref(),
                    composite: true,
                    ..FontInfoOverride::default()
                }),
            );
            svg_faces.push(SvgPageFace {
                family: font.family.trim().to_string(),
                bytes,
            });
        }
        // A scope that declares nothing shares its parent's SVG environment.
        let svg = if declared.is_empty() && parent.is_some() {
            parent.and_then(|parent| parent.svg.clone())
        } else if declared.is_empty() && foreground {
            current_page_svg_environment()
        } else {
            SvgFontEnvironment::register(svg_faces)
        };
        Arc::new(Self {
            id: NEXT_FONT_SET.fetch_add(1, Ordering::Relaxed),
            collection,
            svg,
            renderings: renderings.map_or(inherited_renderings, Arc::new),
            selection: parent.and_then(|parent| parent.selection.clone()),
            canvas: None,
        })
    }

    pub(crate) fn with_candidates(
        fonts: Vec<PageFont>,
        parent: Option<&Arc<Self>>,
        candidates: Vec<FontCandidate>,
        demands: Arc<FontDemands>,
    ) -> Arc<Self> {
        Self::for_context(fonts, parent, candidates, demands, false)
    }

    pub(crate) fn with_canvas(
        mut self: Arc<Self>,
        fonts: Vec<PageFont>,
        parent: Option<&Arc<Self>>,
        candidates: Vec<FontCandidate>,
        demands: Arc<FontDemands>,
    ) -> Arc<Self> {
        let parent = parent.map(|parent| parent.for_canvas());
        let canvas = Self::for_context(fonts, parent.as_ref(), candidates, demands, true);
        Arc::get_mut(&mut self)
            .expect("new font environment")
            .canvas = Some(canvas);
        self
    }

    pub(crate) fn for_canvas(self: &Arc<Self>) -> Arc<Self> {
        self.canvas.as_ref().unwrap_or(self).clone()
    }

    fn for_context(
        fonts: Vec<PageFont>,
        parent: Option<&Arc<Self>>,
        candidates: Vec<FontCandidate>,
        demands: Arc<FontDemands>,
        canvas: bool,
    ) -> Arc<Self> {
        let families: HashSet<_> = candidates
            .iter()
            .map(|source| fold(&source.face.family))
            .collect();
        let loaded: HashSet<_> = fonts.iter().map(|font| fold(&font.family)).collect();
        let unloaded: Vec<_> = candidates
            .iter()
            .filter(|source| !loaded.contains(&fold(&source.face.family)))
            .map(|source| source.face.family.clone())
            .collect();
        let mut sources = parent
            .and_then(|parent| parent.selection.as_ref())
            .map(|parent| {
                parent
                    .sources
                    .iter()
                    .filter(|source| !families.contains(&fold(&source.face.family)))
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        sources.extend(candidates);
        let mut set = Self::new(fonts, parent, false);
        let selection = FontSelection::for_context(sources, demands, canvas);
        let inner = Arc::get_mut(&mut set).expect("new font environment");
        for family in &unloaded {
            if let Some(id) = inner.collection.family_id(family)
                && let Some(family) = inner.collection.family(id)
            {
                for font in family.fonts() {
                    inner
                        .collection
                        .unregister_font(id, font.width(), font.style(), font.weight());
                }
            }
        }
        let mut svg_faces = inner
            .svg
            .as_ref()
            .map_or_else(Vec::new, |svg| svg.faces.clone());
        svg_faces.retain(|face| {
            !unloaded
                .iter()
                .any(|family| fold(family) == fold(&face.family))
        });
        inner.svg = SvgFontEnvironment::register_with_selection(svg_faces, Some(selection.clone()));
        inner.selection = Some(selection);
        set
    }

    pub(crate) fn request_fonts(
        &self,
        text: &str,
        style: &crate::text::TextStyle,
    ) -> Vec<std::ops::Range<usize>> {
        if let Some(selection) = &self.selection {
            return selection.request(
                text,
                &style.family,
                style.font_width(),
                style.font_style(),
                style.weight,
            );
        }
        Vec::new()
    }

    pub(crate) fn display_revision(&self) -> u64 {
        self.selection
            .as_ref()
            .map_or(0, |selection| selection.demands.revision())
    }

    /// The inline-SVG font environment matching this set's text fonts, as the
    /// token `svg_document_font_options` accepts (0: installed fonts only).
    pub(crate) fn svg_font_environment(&self) -> u64 {
        self.svg.as_ref().map_or(0, |svg| svg.id)
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn context(&self) -> FontContext {
        FontContext {
            collection: self.collection.clone(),
            source_cache: font_source_cache(),
        }
    }
}

struct Catalog {
    alias_candidates: HashMap<String, Vec<String>>,
    paths: Vec<PathBuf>,
    embedded_fallback: bool,
    base_text_collection: Collection,
    text_collection: Mutex<Collection>,
    /// Default-caseless font name to the exact spelling stored by Fontique.
    installed_names: HashMap<String, String>,
    generic_names: HashMap<GenericFamily, Vec<String>>,
    family_expansions: Mutex<ExpansionCache>,
}

/// One already-fetched `@font-face` resource. The CSS descriptor's family
/// name intentionally overrides the font file's internal name (CSS Fonts 4
/// §4.1 permits authors to assign an arbitrary family to a face).
#[derive(Clone, Default, PartialEq)]
pub(crate) struct PageFont {
    pub family: String,
    pub bytes: Vec<u8>,
    /// The rule's other descriptors (CSS Fonts 4 #font-prop-desc).
    pub descriptors: FaceDescriptors,
    pub(crate) unicode_range: Option<UnicodeRangeSet>,
}

impl PageFont {
    /// Decode a fetched CSS font resource into the SFNT container expected by
    /// Fontique. WOFF 1.0 and WOFF2 are transport containers, not formats that
    /// OpenType consumers are required to parse directly.
    pub(crate) fn from_web_resource(family: String, bytes: Vec<u8>) -> Option<Self> {
        let bytes = match bytes.get(..4)? {
            b"wOFF" => wuff::decompress_woff1(&bytes).ok()?,
            b"wOF2" => wuff::decompress_woff2(&bytes).ok()?,
            // TrueType, CFF OpenType, Apple TrueType, and collections are
            // already SFNT containers. Reject legacy EOT and arbitrary data
            // so CSS Fonts can continue with the next `src` item.
            [0, 1, 0, 0] | b"OTTO" | b"true" | b"ttcf" => bytes,
            _ => return None,
        };
        Some(Self {
            family,
            bytes,
            ..Self::default()
        })
    }

    /// #local-font-fallback: the installed face named `name`.
    pub(crate) fn from_local(family: String, name: &str) -> Option<Self> {
        Some(Self {
            family,
            bytes: local_face(name)?,
            ..Self::default()
        })
    }

    /// CSS Fonts 4 #font-face-src-loading: "font container formats that can
    /// contain more than one font must load one and only one of the fonts
    /// for a given @font-face rule. Fragment identifiers are used to indicate
    /// which font to load; these use the PostScript name of the font", and a
    /// face "unless its PostScript name exactly matches the fragment
    /// identifier" must not be used. Without a fragment, the first face.
    pub(crate) fn select_face(mut self, fragment: Option<&str>) -> Option<Self> {
        if self.bytes.get(..4) != Some(b"ttcf") {
            return Some(self);
        }
        let index = match fragment.filter(|fragment| !fragment.is_empty()) {
            None => 0,
            Some(fragment) => {
                let fragment = percent_decode(fragment)?;
                (0..ttf_parser::fonts_in_collection(&self.bytes)?).find(|&index| {
                    ttf_parser::Face::parse(&self.bytes, index)
                        .ok()
                        .is_some_and(|face| {
                            face.names().into_iter().any(|name| {
                                name.name_id == ttf_parser::name_id::POST_SCRIPT_NAME
                                    && name.to_string().as_deref() == Some(fragment.as_str())
                            })
                        })
                })?
            }
        };
        self.bytes = faces::collection_face(&self.bytes, index)?;
        Some(self)
    }

    /// Apply the rule's descriptors. CSS Fonts 5 #font-metrics-override-desc
    /// replaces the face's ascent, descent and line gap in its tables, so
    /// every consumer (layout, canvas and SVG text) reads the overrides.
    pub(crate) fn with_descriptors(mut self, mut descriptors: FaceDescriptors) -> Self {
        // CSS Fonts 4 #font-named-instance: the instance's variation values
        // apply before the face's font-variation-settings (steps 5 and 6).
        if let Some(name) = &descriptors.named_instance
            && let Some(mut coords) = faces::named_instance_coords(&self.bytes, name)
        {
            coords.append(&mut descriptors.variations);
            descriptors.variations = coords;
        }
        if (descriptors.ascent_override.is_some()
            || descriptors.descent_override.is_some()
            || descriptors.line_gap_override.is_some())
            && let Some(bytes) = faces::override_metrics(
                &self.bytes,
                descriptors.ascent_override,
                descriptors.descent_override,
                descriptors.line_gap_override,
            )
        {
            self.bytes = bytes;
        }
        self.descriptors = descriptors;
        self
    }

    /// CSS Fonts 4 #unicode-range-desc: a face is used only for the code
    /// points in its `unicode-range`, even where it has glyphs for others
    /// (an emoji font's blank digits). Fontique also uses the descriptor to
    /// pick the first available face for metrics, independent of its cmap.
    /// Keep the restricted cmap for consumers such as SVG that read the
    /// font bytes directly. An empty list covers all of Unicode.
    pub(crate) fn restrict_to(mut self, ranges: &[(u32, u32)]) -> Self {
        self.unicode_range = (!ranges.is_empty())
            .then(|| UnicodeRangeSet::new(ranges.iter().map(|&(start, end)| start..=end)));
        if !ranges.is_empty()
            && let Some(bytes) = restrict_cmap(&self.bytes, ranges)
        {
            self.bytes = bytes;
        }
        self
    }
}

/// Rebuild an SFNT font with a `cmap` mapping only the code points within
/// `ranges`: one format 12 subtable for the Unicode platforms, plus the
/// font's format 14 variation sequences when present. Other tables are kept.
fn restrict_cmap(font: &[u8], ranges: &[(u32, u32)]) -> Option<Vec<u8>> {
    let be16 = |at: usize| {
        font.get(at..at + 2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
    };
    let be32 = |at: usize| {
        font.get(at..at + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    if font.get(..4)? == b"ttcf" {
        return None;
    }
    let face = ttf_parser::Face::parse(font, 0).ok()?;
    let cmap = face.tables().cmap?;
    let mut map = std::collections::BTreeMap::new();
    for subtable in cmap.subtables {
        if !subtable.is_unicode()
            || matches!(
                subtable.format,
                ttf_parser::cmap::Format::UnicodeVariationSequences(_)
            )
        {
            continue;
        }
        subtable.codepoints(|code_point| {
            if ranges
                .iter()
                .any(|&(start, end)| (start..=end).contains(&code_point))
                && let Some(glyph) = subtable.glyph_index(code_point)
                && glyph.0 != 0
            {
                map.entry(code_point).or_insert(glyph.0);
            }
        });
    }
    let tables = usize::from(be16(4)?);
    let record = |index: usize| 12 + 16 * index;
    let cmap_index =
        (0..tables).find(|&index| font.get(record(index)..record(index) + 4) == Some(b"cmap"))?;
    let cmap_at = be32(record(cmap_index) + 8)? as usize;
    // The format 14 subtable, copied as is.
    let variations = (0..usize::from(be16(cmap_at + 2)?)).find_map(|index| {
        let at = cmap_at + 4 + 8 * index;
        (be16(at)? == 0 && be16(at + 2)? == 5).then_some(())?;
        let subtable = cmap_at + be32(at + 4)? as usize;
        (be16(subtable)? == 14).then_some(())?;
        font.get(subtable..subtable + be32(subtable + 2)? as usize)
    });
    // Sequential map groups: consecutive code points to consecutive glyphs.
    let mut groups: Vec<(u32, u32, u32)> = Vec::new();
    for (&code_point, &glyph) in &map {
        let glyph = u32::from(glyph);
        match groups.last_mut() {
            Some((start, end, start_glyph))
                if *end + 1 == code_point && *start_glyph + (code_point - *start) == glyph =>
            {
                *end = code_point;
            }
            _ => groups.push((code_point, code_point, glyph)),
        }
    }
    let mut format12 = Vec::with_capacity(16 + 12 * groups.len());
    format12.extend_from_slice(&12u16.to_be_bytes());
    format12.extend_from_slice(&0u16.to_be_bytes());
    format12.extend_from_slice(&((16 + 12 * groups.len()) as u32).to_be_bytes());
    format12.extend_from_slice(&0u32.to_be_bytes());
    format12.extend_from_slice(&(groups.len() as u32).to_be_bytes());
    for (start, end, glyph) in &groups {
        for value in [start, end, glyph] {
            format12.extend_from_slice(&value.to_be_bytes());
        }
    }
    let records: Vec<(u16, u16, bool)> = if variations.is_some() {
        vec![(0, 4, false), (0, 5, true), (3, 10, false)]
    } else {
        vec![(0, 4, false), (3, 10, false)]
    };
    let header = 4 + 8 * records.len();
    let mut table = Vec::new();
    table.extend_from_slice(&0u16.to_be_bytes());
    table.extend_from_slice(&(records.len() as u16).to_be_bytes());
    for (platform, encoding, is_variations) in &records {
        let offset = if *is_variations {
            header + format12.len()
        } else {
            header
        };
        table.extend_from_slice(&platform.to_be_bytes());
        table.extend_from_slice(&encoding.to_be_bytes());
        table.extend_from_slice(&(offset as u32).to_be_bytes());
    }
    table.extend_from_slice(&format12);
    if let Some(variations) = variations {
        table.extend_from_slice(variations);
    }
    // Reassemble the font: the same table records, data 4-byte aligned.
    let mut out = font.get(..record(tables))?.to_vec();
    for index in 0..tables {
        let at = record(index);
        let data = if index == cmap_index {
            &table[..]
        } else {
            let offset = be32(at + 8)? as usize;
            font.get(offset..offset + be32(at + 12)? as usize)?
        };
        let offset = out.len() as u32;
        let checksum = sfnt_checksum(data);
        out[at + 4..at + 8].copy_from_slice(&checksum.to_be_bytes());
        out[at + 8..at + 12].copy_from_slice(&offset.to_be_bytes());
        out[at + 12..at + 16].copy_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    Some(out)
}

/// The OpenType table checksum: the sum of its big-endian 32-bit words.
fn sfnt_checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0u32, |sum, chunk| {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

struct SvgCatalog {
    db: Arc<Database>,
    fallback_families: Vec<String>,
}

/// The font source of a specified `font-family` list, keyed by its text.
/// `None` records that the list needs no change.
#[derive(Default)]
struct ExpansionCache {
    values: HashMap<String, Option<String>>,
    order: VecDeque<String>,
}

#[derive(Clone, Debug, Default)]
struct FontConfig {
    directories: Vec<PathBuf>,
    aliases: Vec<AliasRule>,
    locale_preferences: Vec<LocalePreference>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AliasRule {
    family: String,
    prefer: Vec<String>,
    accept: Vec<String>,
    default: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct LocalePreference {
    language: String,
    families: Vec<String>,
}

#[derive(Clone, Copy)]
enum ConfigPathKind {
    Directory,
    Include,
}

/// Constructs a Parley context from the process-wide immutable metadata.
///
/// Windows and Apple platforms retain Fontique's native system APIs. Linux and
/// FreeBSD use the pure-Rust catalog because the vendored Fontique backend is
/// deliberately compiled without its Fontconfig FFI.
pub(crate) fn font_context() -> FontContext {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        let collection = catalog()
            .text_collection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        FontContext {
            collection,
            source_cache: font_source_cache(),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        FontContext::new()
    }
}

/// Replace the downloadable-font set for the foreground document. CSS Fonts 4
/// §4.1 scopes downloaded faces to documents; TRust has exactly one live
/// foreground page, so rebuilding from the immutable installed-font catalog on
/// navigation both enforces that scope and bounds retained font bytes.
pub(crate) fn install_page_fonts(fonts: Vec<PageFont>) {
    #[cfg(test)]
    let _inputs = crate::layout2::global_layout_input_change();
    // One shared byte buffer per face serves both the HTML text collection
    // and inline SVG text, which is document text as well (CSS Fonts 4
    // #font-face-rule: the rules define fonts "for use within the documents
    // that contain these rules").
    let (faces, metadata): (Vec<_>, Vec<_>) = fonts
        .into_iter()
        .filter(|font| !font.family.trim().is_empty() && !font.bytes.is_empty())
        .map(|font| {
            (
                SvgPageFace {
                    family: font.family.trim().to_string(),
                    bytes: Arc::new(font.bytes),
                },
                (font.descriptors, font.unicode_range),
            )
        })
        .unzip();
    let mut renderings = HashMap::new();
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        let catalog = catalog();
        let mut collection = catalog.base_text_collection.clone();
        for (face, (descriptors, unicode_range)) in faces.iter().zip(&metadata) {
            let blob = Blob::new(face.bytes.clone());
            if let Some(rendering) = descriptors.rendering() {
                renderings.insert(blob.id(), Arc::new(rendering));
            }
            collection.register_fonts(
                blob,
                Some(FontInfoOverride {
                    family_name: Some(&face.family),
                    descriptors: descriptors.matching(),
                    unicode_range: unicode_range.as_ref(),
                    composite: true,
                    ..FontInfoOverride::default()
                }),
            );
        }
        *catalog
            .text_collection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = collection;
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    let _ = &metadata;
    PAGE_HAS_RENDERINGS.store(!renderings.is_empty(), Ordering::Release);
    *PAGE_RENDERINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(renderings));
    *PAGE_SVG_FONTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        (faces.clone(), SvgFontEnvironment::register(faces));
    PAGE_FONT_EPOCH.fetch_add(1, Ordering::Release);
}

/// A URL fragment's percent-decoded text.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(byte) = text
                .get(index + 1..index + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn page_renderings() -> Arc<HashMap<u64, Arc<FaceRendering>>> {
    PAGE_RENDERINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .unwrap_or_default()
}

/// Whether text shaped in `set` (`None`: the foreground page's installed
/// fonts) can meet a face with its own shaping settings.
pub(crate) fn has_face_renderings(set: Option<&Arc<FontSet>>) -> bool {
    match set {
        Some(set) => !set.renderings.is_empty(),
        None => PAGE_HAS_RENDERINGS.load(Ordering::Acquire),
    }
}

/// The shaping settings of the face with font resource `id` in `set`.
pub(crate) fn face_rendering(set: Option<&Arc<FontSet>>, id: u64) -> Option<Arc<FaceRendering>> {
    match set {
        Some(set) => set.renderings.get(&id).cloned(),
        None => page_renderings().get(&id).cloned(),
    }
}

/// One downloadable face as inline SVG text sees it: the `@font-face`
/// family name (CSS Fonts 4 §4.1 lets it override the file's own name) and
/// the decoded SFNT bytes, shared with the HTML text collection.
#[derive(Clone)]
pub(crate) struct SvgPageFace {
    family: String,
    bytes: Arc<Vec<u8>>,
}

impl PartialEq for SvgPageFace {
    fn eq(&self, other: &Self) -> bool {
        self.family == other.family
            && (Arc::ptr_eq(&self.bytes, &other.bytes) || self.bytes == other.bytes)
    }
}

/// The downloadable faces visible to one tree scope's inline SVG text, with
/// a fontdb index built on first use. Inline SVG is part of its document, so
/// it uses the same `@font-face` rules as the surrounding HTML text. SVG used
/// as an image is a separate document and never receives one of these (SVG
/// Integration #referencing-modes; CSS Fonts 4 #font-face-rule: "Downloaded
/// fonts are only available to documents that reference them").
pub(crate) struct SvgFontEnvironment {
    id: u64,
    faces: Vec<SvgPageFace>,
    fonts: OnceLock<SvgDocumentFonts>,
    selection: Option<Arc<FontSelection>>,
}

struct SvgDocumentFonts {
    db: Arc<Database>,
    /// Case-folded CSS family name to the private family each face was
    /// registered under.
    families: Arc<HashMap<String, String>>,
}

/// The foreground document's own `@font-face` faces and their environment.
static PAGE_SVG_FONTS: Mutex<(Vec<SvgPageFace>, Option<Arc<SvgFontEnvironment>>)> =
    Mutex::new((Vec::new(), None));
static NEXT_SVG_FONT_ENVIRONMENT: AtomicU64 = AtomicU64::new(1);
/// Environments by token. Weak entries follow their font sets; the recent
/// strong list keeps a navigated-away page's environment available while its
/// retained presentation may still re-rasterize inline SVG at a new size.
static SVG_FONT_ENVIRONMENTS: Mutex<SvgFontEnvironments> = Mutex::new(SvgFontEnvironments {
    by_id: None,
    recent: VecDeque::new(),
});
const RECENT_SVG_FONT_ENVIRONMENTS: usize = 8;
const MAX_SVG_FONT_ENVIRONMENT_ENTRIES: usize = 256;

struct SvgFontEnvironments {
    by_id: Option<HashMap<u64, std::sync::Weak<SvgFontEnvironment>>>,
    recent: VecDeque<Arc<SvgFontEnvironment>>,
}

impl SvgFontEnvironment {
    fn register(faces: Vec<SvgPageFace>) -> Option<Arc<Self>> {
        Self::register_with_selection(faces, None)
    }

    fn register_with_selection(
        faces: Vec<SvgPageFace>,
        selection: Option<Arc<FontSelection>>,
    ) -> Option<Arc<Self>> {
        if faces.is_empty()
            && selection
                .as_ref()
                .is_none_or(|selection| selection.sources.is_empty())
        {
            return None;
        }
        let mut registry = SVG_FONT_ENVIRONMENTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Font sets are rebuilt with every style index. Reusing an identical
        // environment keeps its token, and so every inline SVG image source,
        // stable when the faces did not change.
        if let Some(index) = registry.recent.iter().position(|environment| {
            environment.faces == faces
                && match (&environment.selection, &selection) {
                    (None, None) => true,
                    (Some(a), Some(b)) => a.same_as(b),
                    _ => false,
                }
        }) {
            let environment = registry.recent.remove(index)?;
            registry.recent.push_back(environment.clone());
            return Some(environment);
        }
        let environment = Arc::new(Self {
            id: NEXT_SVG_FONT_ENVIRONMENT.fetch_add(1, Ordering::Relaxed),
            faces,
            fonts: OnceLock::new(),
            selection,
        });
        let by_id = registry.by_id.get_or_insert_with(HashMap::new);
        if by_id.len() >= MAX_SVG_FONT_ENVIRONMENT_ENTRIES {
            by_id.retain(|_, environment| environment.strong_count() > 0);
        }
        by_id.insert(environment.id, Arc::downgrade(&environment));
        registry.recent.push_back(environment.clone());
        while registry.recent.len() > RECENT_SVG_FONT_ENVIRONMENTS {
            registry.recent.pop_front();
        }
        Some(environment)
    }

    fn lookup(id: u64) -> Option<Arc<Self>> {
        SVG_FONT_ENVIRONMENTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_id
            .as_ref()?
            .get(&id)?
            .upgrade()
    }

    /// Installed SVG faces plus this environment's downloadable faces. Each
    /// CSS family receives a private fontdb family name, so a web font
    /// shadows an installed family of the same name as CSS Fonts 4 §5
    /// requires, and an installed face can never answer for the web font.
    fn fonts(&self) -> &SvgDocumentFonts {
        self.fonts.get_or_init(|| {
            let mut db = (*svg_fontdb()).clone();
            let mut families = HashMap::new();
            for face in &self.faces {
                let next = families.len();
                let family = families
                    .entry(fold(&face.family))
                    .or_insert_with(|| format!("\u{1}trust-page-font-{}-{next}", self.id))
                    .clone();
                for id in db.load_font_source(Source::Binary(face.bytes.clone())) {
                    let Some(mut info) = db.face(id).cloned() else {
                        continue;
                    };
                    db.remove_face(id);
                    info.families = vec![(family.clone(), fontdb::Language::English_UnitedStates)];
                    db.push_face_info(info);
                }
            }
            SvgDocumentFonts {
                db: Arc::new(db),
                families: Arc::new(families),
            }
        })
    }
}

fn page_svg_faces() -> Vec<SvgPageFace> {
    PAGE_SVG_FONTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .0
        .clone()
}

fn current_page_svg_environment() -> Option<Arc<SvgFontEnvironment>> {
    PAGE_SVG_FONTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .1
        .clone()
}

/// The foreground document's inline-SVG font environment token, used where
/// a tree scope has no font set of its own (0: installed fonts only).
pub(crate) fn page_svg_font_environment() -> u64 {
    current_page_svg_environment().map_or(0, |environment| environment.id)
}

/// The font database and resolver for one inline-SVG decode. An unknown or
/// expired token falls back to the installed fonts that SVG used as an image
/// always receives; it never borrows another document's faces.
pub(crate) fn svg_document_font_options(
    environment: u64,
) -> (Arc<Database>, resvg::usvg::FontResolver<'static>) {
    let Some(environment) = (environment != 0)
        .then(|| SvgFontEnvironment::lookup(environment))
        .flatten()
    else {
        return (svg_fontdb(), svg_font_resolver());
    };
    let fonts = environment.fonts();
    let mut resolver = svg_font_resolver_with(Some(fonts.families.clone()));
    if let Some(selection) = environment.selection.clone() {
        resolver.font_use = Some(Box::new(move |font, text| {
            selection.request_svg(font, text)
        }));
    }
    (fonts.db.clone(), resolver)
}

pub(crate) fn page_font_epoch() -> u64 {
    PAGE_FONT_EPOCH.load(Ordering::Acquire)
}

/// The family list for a cluster that requests emoji presentation. CSS Fonts
/// 4 #font-variant-emoji-prop says the presentation is expected to affect
/// font fallback, and that a UA may disregard fonts without color tables for
/// an emoji-style request. Such a cluster therefore tries the list's color
/// families, then the generic `emoji` family, and only then the whole list
/// (whose text faces keep any sequence no color face supports).
pub(crate) fn emoji_family_source(family: &str, context: &mut FontContext) -> String {
    let source = css_family_source(family);
    let mut stack = String::new();
    for raw in split_css_families(&source) {
        let generic = !is_quoted_css_family(raw)
            && decode_css_family(raw)
                .and_then(|name| GenericFamily::parse(&name.to_ascii_lowercase()))
                .is_some();
        if generic {
            continue;
        }
        if let Some(name) = decode_css_family(raw)
            && family_has_color_tables(context, &name)
        {
            stack.push_str(raw.trim());
            stack.push_str(", ");
        }
    }
    stack.push_str("emoji, ");
    stack.push_str(&source);
    stack
}

/// Whether a family's faces carry color glyph tables (OpenType COLR, CBDT,
/// SVG or Apple's sbix).
fn family_has_color_tables(context: &mut FontContext, name: &str) -> bool {
    let Some(family) = context
        .collection
        .family_id(name)
        .and_then(|id| context.collection.family(id))
    else {
        return false;
    };
    family.fonts().iter().any(|font| {
        font.load(Some(&mut context.source_cache))
            .is_some_and(|blob| {
                skrifa::FontRef::from_index(blob.as_ref(), font.index()).is_ok_and(|face| {
                    [b"COLR", b"CBDT", b"SVG ", b"sbix"]
                        .iter()
                        .any(|tag| face.table_data(skrifa::Tag::new(tag)).is_some())
                })
            })
    })
}

/// Applies installed aliases to a CSS family list without changing its
/// computed value. This is only needed on platforms using our catalog; native
/// Fontique backends perform platform aliases internally.
pub(crate) fn css_family_source(family: &str) -> Cow<'_, str> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        catalog_family_source(family, catalog())
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        add_default_generic(family)
    }
}

/// The source depends only on the list's text and the catalog, which never
/// changes after it is built. Text layout asks once per run, so memoize every
/// list, including those that need no change: expanding one case-folds each
/// of its family names.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn catalog_family_source<'a>(family: &'a str, catalog: &Catalog) -> Cow<'a, str> {
    {
        if let Some(hit) = catalog
            .family_expansions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values
            .get(family)
        {
            return hit
                .as_ref()
                .map_or(Cow::Borrowed(family), |source| Cow::Owned(source.clone()));
        }
        let source = expand_css_family_source(family, catalog);
        let mut cache = catalog
            .family_expansions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cache.values.contains_key(family) {
            while cache.values.len() >= MAX_FAMILY_EXPANSIONS {
                let Some(oldest) = cache.order.pop_front() else {
                    break;
                };
                cache.values.remove(&oldest);
            }
            cache.order.push_back(family.to_string());
            cache.values.insert(
                family.to_string(),
                (source != family).then(|| source.clone().into_owned()),
            );
        }
        source
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn expand_css_family_source<'a>(family: &'a str, catalog: &Catalog) -> Cow<'a, str> {
    let with_fallback = add_default_generic(family);
    let trimmed = with_fallback.trim();
    if !is_quoted_css_family(trimmed)
        && let Some(generic) = GenericFamily::parse(&trimmed.to_ascii_lowercase())
    {
        let canonical = generic.to_string();
        return if trimmed == canonical {
            with_fallback
        } else {
            Cow::Owned(canonical)
        };
    }
    let expanded = expand_css_family_list(&with_fallback, catalog);
    if expanded == with_fallback.as_ref() {
        with_fallback
    } else {
        Cow::Owned(expanded)
    }
}

pub(crate) fn svg_fontdb() -> Arc<Database> {
    svg_catalog().db.clone()
}

/// The SVG resolver uses the catalog's caseless aliases and ordered generic
/// families. usvg's stock resolver delegates to fontdb's case-sensitive name
/// comparison and therefore does not satisfy CSS Fonts 4 §5.1 by itself.
pub(crate) fn svg_font_resolver() -> resvg::usvg::FontResolver<'static> {
    svg_font_resolver_with(None)
}

fn svg_font_resolver_with(
    page_families: Option<Arc<HashMap<String, String>>>,
) -> resvg::usvg::FontResolver<'static> {
    let materialized = Arc::new(Mutex::new(HashMap::new()));
    let select_materialized = materialized.clone();
    resvg::usvg::FontResolver {
        text_transform: Some(Box::new(crate::text::transform::svg_transform)),
        font_use: None,
        select_font: Box::new(move |font, db| {
            select_svg_font(font, db, page_families.as_deref())
                .and_then(|id| materialize_svg_face(db, id, &select_materialized))
        }),
        select_fallback: Box::new(move |c, excluded, db| {
            select_svg_fallback(c, excluded, db, &materialized)
        }),
    }
}

fn catalog() -> &'static Catalog {
    CATALOG.get_or_init(Catalog::build)
}

fn svg_catalog() -> &'static SvgCatalog {
    SVG_CATALOG.get_or_init(SvgCatalog::build)
}

impl Catalog {
    fn build() -> Self {
        let config = load_platform_config();
        let paths = discover_font_paths(&config.directories);
        let alias_candidates = index_aliases(&config);
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        collection.load_fonts_from_paths(&paths);

        let mut installed_names = collect_collection_names(&mut collection);
        let mut generic_names =
            resolve_generic_names(&alias_candidates, &installed_names, None, None);
        if mandatory_generics_missing(&generic_names) {
            let (proportional, monospace) = collection_fallback_names(&mut collection);
            generic_names = resolve_generic_names(
                &alias_candidates,
                &installed_names,
                proportional.as_deref(),
                monospace.as_deref(),
            );
        }
        let embedded_fallback = mandatory_generics_missing(&generic_names);
        if embedded_fallback {
            for font in EMERGENCY_FONTS {
                collection.register_fonts(Blob::new(Arc::new(*font)), None);
            }
            installed_names = collect_collection_names(&mut collection);
            generic_names = resolve_generic_names(&alias_candidates, &installed_names, None, None);
        }

        for generic in GenericFamily::all() {
            let ids = generic_names
                .get(generic)
                .into_iter()
                .flatten()
                .filter_map(|name| collection.family_id(name))
                .collect::<Vec<_>>();
            collection.set_generic_families(*generic, ids.into_iter());
        }
        configure_fallbacks(&mut collection, &config);

        Self {
            alias_candidates,
            paths,
            embedded_fallback,
            base_text_collection: collection.clone(),
            text_collection: Mutex::new(collection),
            installed_names,
            generic_names,
            family_expansions: Mutex::new(ExpansionCache::default()),
        }
    }
}

impl SvgCatalog {
    fn build() -> Self {
        // SVG text is optional and relatively uncommon. Keep its independent
        // fontdb metadata index off the HTML startup path while deriving it
        // from the same immutable path set and policy as Parley.
        let catalog = catalog();
        let mut db = Database::new();
        for path in &catalog.paths {
            let _ = db.load_font_file(path);
        }
        if catalog.embedded_fallback {
            for font in EMERGENCY_FONTS {
                db.load_font_source(Source::Binary(Arc::new(*font)));
            }
        }
        set_svg_generics(&mut db, &catalog.generic_names);
        let fallback_families = svg_fallback_families(&db, &catalog.generic_names);
        Self {
            db: Arc::new(db),
            fallback_families,
        }
    }
}

fn collect_collection_names(collection: &mut Collection) -> HashMap<String, String> {
    collection
        .family_names()
        .map(|name| (fold(name), name.to_string()))
        .collect()
}

fn collection_fallback_names(collection: &mut Collection) -> (Option<String>, Option<String>) {
    let mut names = collection
        .family_names()
        .map(str::to_string)
        .collect::<Vec<_>>();
    names.sort_by_cached_key(|name| fold(name));
    let mut proportional = None;
    let mut monospace = None;
    for name in names {
        let Some(id) = collection.family_id(&name) else {
            continue;
        };
        let Some(family) = collection.family(id) else {
            continue;
        };
        let Some(font) = family.default_font() else {
            continue;
        };
        if font.is_monospaced() {
            monospace.get_or_insert(name);
        } else {
            proportional.get_or_insert(name);
        }
        if proportional.is_some() && monospace.is_some() {
            break;
        }
    }
    (proportional, monospace)
}

#[cfg(test)]
fn collect_installed_names(db: &Database) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for face in db.faces() {
        for (name, _) in &face.families {
            names.entry(fold(name)).or_insert_with(|| name.clone());
        }
    }
    names
}

fn mandatory_generics_missing(generics: &HashMap<GenericFamily, Vec<String>>) -> bool {
    [
        GenericFamily::Serif,
        GenericFamily::SansSerif,
        GenericFamily::Monospace,
    ]
    .into_iter()
    .any(|generic| generics.get(&generic).is_none_or(Vec::is_empty))
}

fn configure_fallbacks(collection: &mut Collection, config: &FontConfig) {
    let family_names = collection
        .family_names()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let mut named_families = family_names
        .into_iter()
        .filter_map(|name| collection.family_id(&name).map(|id| (name, id)))
        .collect::<Vec<_>>();
    named_families.sort_by_cached_key(|(name, _)| fold(name));
    named_families.dedup_by_key(|(_, id)| *id);

    let generic_order = [
        GenericFamily::SansSerif,
        GenericFamily::Serif,
        GenericFamily::Monospace,
        GenericFamily::SystemUi,
        GenericFamily::Emoji,
        GenericFamily::Math,
        GenericFamily::Cursive,
        GenericFamily::Fantasy,
    ]
    .into_iter()
    .flat_map(|generic| collection.generic_families(generic).collect::<Vec<_>>())
    .collect::<Vec<_>>();

    let mut ordered_ids = Vec::new();
    let mut seen = HashSet::new();
    for id in generic_order
        .into_iter()
        .chain(named_families.iter().map(|(_, id)| *id))
    {
        if seen.insert(id) {
            ordered_ids.push(id);
        }
    }

    let coverage = family_script_coverage(collection, &ordered_ids);
    let mut script_families = HashMap::new();
    for (script, _) in Script::all_samples() {
        let mut families = ordered_ids
            .iter()
            .filter_map(|id| {
                let score = coverage.get(id)?.get(script).copied()?;
                (score != 0).then_some((*id, score))
            })
            .collect::<Vec<_>>();
        // Preserve configured order among equally capable families, while a
        // face covering more of the representative cluster wins.
        families.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
        let families = families.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
        collection.set_fallbacks(*script, families.iter().copied());
        script_families.insert(*script, families);
    }

    for preference in &config.locale_preferences {
        let Ok(language) = Language::parse(&preference.language) else {
            continue;
        };
        let ids = preference
            .families
            .iter()
            .filter_map(|name| collection.family_id(name))
            .collect::<Vec<_>>();
        if ids.is_empty() {
            continue;
        }
        for (script, _) in Script::all_samples() {
            let key = FallbackKey::new(*script, Some(&language));
            if key.is_tracked() {
                let mut seen = HashSet::new();
                let families = ids
                    .iter()
                    .copied()
                    .chain(script_families.get(script).into_iter().flatten().copied())
                    .filter(|id| seen.insert(*id))
                    .collect::<Vec<_>>();
                collection.set_fallbacks(key, families.into_iter());
            }
        }
    }
}

fn family_script_coverage(
    collection: &mut Collection,
    family_ids: &[FamilyId],
) -> HashMap<FamilyId, HashMap<Script, u8>> {
    let mut result = HashMap::new();
    for id in family_ids {
        let Some(family) = collection.family(*id) else {
            continue;
        };
        let mut scores = HashMap::<Script, u8>::new();
        for font in family.fonts() {
            for (script, _) in Script::all_samples() {
                let score = font.script_coverage(*script);
                scores
                    .entry(*script)
                    .and_modify(|current| *current = (*current).max(score))
                    .or_insert(score);
            }
        }
        result.insert(*id, scores);
    }
    result
}

fn select_svg_font(
    font: &resvg::usvg::Font,
    db: &mut Arc<Database>,
    page_families: Option<&HashMap<String, String>>,
) -> Option<ID> {
    let catalog = catalog();
    let mut names = Vec::<String>::new();
    for family in font.families() {
        // CSS Fonts 4 #font-face-rule: the document's @font-face fonts "are
        // considered before other available fonts", and a web font shadows
        // an installed family of the same name.
        if let svgtypes::FontFamily::Named(name) = family
            && let Some(private) = page_families.and_then(|families| families.get(&fold(name)))
        {
            names.push(private.clone());
            continue;
        }
        match family {
            svgtypes::FontFamily::Serif => {
                append_generic_names(&mut names, catalog, GenericFamily::Serif)
            }
            svgtypes::FontFamily::SansSerif => {
                append_generic_names(&mut names, catalog, GenericFamily::SansSerif)
            }
            svgtypes::FontFamily::Cursive => {
                append_generic_names(&mut names, catalog, GenericFamily::Cursive)
            }
            svgtypes::FontFamily::Fantasy => {
                append_generic_names(&mut names, catalog, GenericFamily::Fantasy)
            }
            svgtypes::FontFamily::Monospace => {
                append_generic_names(&mut names, catalog, GenericFamily::Monospace)
            }
            svgtypes::FontFamily::Named(name) => append_resolved_name(&mut names, name, catalog, 0),
        }
    }
    append_generic_names(&mut names, catalog, GenericFamily::Serif);
    dedup_folded(&mut names);

    let families = names
        .iter()
        .map(|name| Family::Name(name.as_str()))
        .collect::<Vec<_>>();
    let style = match font.style() {
        resvg::usvg::FontStyle::Normal => fontdb::Style::Normal,
        resvg::usvg::FontStyle::Italic => fontdb::Style::Italic,
        resvg::usvg::FontStyle::Oblique => fontdb::Style::Oblique,
    };
    let stretch = match font.stretch() {
        resvg::usvg::FontStretch::UltraCondensed => fontdb::Stretch::UltraCondensed,
        resvg::usvg::FontStretch::ExtraCondensed => fontdb::Stretch::ExtraCondensed,
        resvg::usvg::FontStretch::Condensed => fontdb::Stretch::Condensed,
        resvg::usvg::FontStretch::SemiCondensed => fontdb::Stretch::SemiCondensed,
        resvg::usvg::FontStretch::Normal => fontdb::Stretch::Normal,
        resvg::usvg::FontStretch::SemiExpanded => fontdb::Stretch::SemiExpanded,
        resvg::usvg::FontStretch::Expanded => fontdb::Stretch::Expanded,
        resvg::usvg::FontStretch::ExtraExpanded => fontdb::Stretch::ExtraExpanded,
        resvg::usvg::FontStretch::UltraExpanded => fontdb::Stretch::UltraExpanded,
    };
    db.query(&Query {
        families: &families,
        weight: fontdb::Weight(font.weight()),
        stretch,
        style,
    })
}

fn select_svg_fallback(
    c: char,
    excluded: &[ID],
    db: &mut Arc<Database>,
    materialized: &Mutex<HashMap<ID, ID>>,
) -> Option<ID> {
    let catalog = catalog();
    let preferred_generic = if is_probable_emoji(c) {
        Some(GenericFamily::Emoji)
    } else {
        None
    };

    let mut families = Vec::new();
    if let Some(generic) = preferred_generic {
        families.extend(
            catalog
                .generic_names
                .get(&generic)
                .into_iter()
                .flatten()
                .cloned(),
        );
    }
    families.extend(svg_catalog().fallback_families.iter().cloned());
    dedup_folded(&mut families);

    let base = excluded
        .first()
        .and_then(|id| db.face(*id))
        .map(|face| (face.style, face.stretch, face.weight, face.monospaced));
    for family in families {
        let mut ids = face_ids_for_name(db, &family);
        ids.sort_by_key(|id| {
            db.face(*id)
                .map(|face| svg_face_distance(face, base))
                .unwrap_or((u8::MAX, u8::MAX, u16::MAX, u8::MAX))
        });
        for id in ids {
            let check_id = materialized
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&id)
                .copied()
                .unwrap_or(id);
            if excluded.contains(&check_id) || !face_has_char(db, check_id, c) {
                continue;
            }
            return materialize_svg_face(db, id, materialized);
        }
    }
    None
}

fn svg_face_distance(
    face: &fontdb::FaceInfo,
    base: Option<(fontdb::Style, fontdb::Stretch, fontdb::Weight, bool)>,
) -> (u8, u8, u16, u8) {
    let Some((style, stretch, weight, monospaced)) = base else {
        return (0, 0, 0, 0);
    };
    (
        style_distance(style, face.style),
        stretch_rank(stretch).abs_diff(stretch_rank(face.stretch)),
        weight.0.abs_diff(face.weight.0),
        u8::from(monospaced != face.monospaced),
    )
}

fn style_distance(requested: fontdb::Style, candidate: fontdb::Style) -> u8 {
    use fontdb::Style::{Italic, Normal, Oblique};
    match (requested, candidate) {
        (a, b) if a == b => 0,
        (Italic, Oblique) | (Oblique, Italic) | (Normal, Oblique) => 1,
        _ => 2,
    }
}

fn stretch_rank(stretch: fontdb::Stretch) -> u8 {
    use fontdb::Stretch::*;
    match stretch {
        UltraCondensed => 1,
        ExtraCondensed => 2,
        Condensed => 3,
        SemiCondensed => 4,
        Normal => 5,
        SemiExpanded => 6,
        Expanded => 7,
        ExtraExpanded => 8,
        UltraExpanded => 9,
    }
}

fn materialize_svg_face(
    db: &mut Arc<Database>,
    id: ID,
    materialized: &Mutex<HashMap<ID, ID>>,
) -> Option<ID> {
    if let Some(id) = materialized
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&id)
        .copied()
    {
        return Some(id);
    }
    let face = db.face(id)?;
    let (path, index) = match &face.source {
        Source::Binary(_) => return Some(id),
        Source::File(path) => (path.clone(), face.index),
        #[allow(unreachable_patterns)]
        _ => return Some(id),
    };
    if fs::metadata(&path).is_ok_and(|metadata| metadata.len() > MAX_FONT_FILE_BYTES) {
        return None;
    }
    let data = fs::read(path).ok()?;
    let ids = Arc::make_mut(db).load_font_source(Source::Binary(Arc::new(data)));
    let loaded = *ids.get(index as usize)?;
    materialized
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(id, loaded);
    Some(loaded)
}

fn face_has_char(db: &Database, id: ID, c: char) -> bool {
    if let Some(face) = db.face(id)
        && let Source::File(path) = &face.source
        && fs::metadata(path).is_ok_and(|metadata| metadata.len() > MAX_FONT_FILE_BYTES)
    {
        return false;
    }
    db.with_face_data(id, |font_data, face_index| {
        ttf_parser::Face::parse(font_data, face_index)
            .ok()
            .and_then(|face| face.glyph_index(c))
            .is_some()
    })
    .unwrap_or(false)
}

fn append_generic_names(names: &mut Vec<String>, catalog: &Catalog, generic: GenericFamily) {
    names.extend(
        catalog
            .generic_names
            .get(&generic)
            .into_iter()
            .flatten()
            .cloned(),
    );
}

fn face_ids_for_name(db: &Database, name: &str) -> Vec<ID> {
    db.faces()
        .filter(|face| face.families.iter().any(|(family, _)| family == name))
        .map(|face| face.id)
        .collect()
}

fn is_probable_emoji(c: char) -> bool {
    matches!(c as u32, 0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0xFE0F)
}

fn resolve_generic_names(
    aliases: &HashMap<String, Vec<String>>,
    installed: &HashMap<String, String>,
    proportional_fallback: Option<&str>,
    monospace_fallback: Option<&str>,
) -> HashMap<GenericFamily, Vec<String>> {
    let mut result = HashMap::new();
    for generic in GenericFamily::all() {
        let mut names = Vec::new();
        expand_config_name(
            &generic.to_string(),
            aliases,
            installed,
            &mut names,
            &mut HashSet::new(),
            0,
        );
        append_builtin_generic_candidates(
            *generic,
            installed,
            proportional_fallback,
            monospace_fallback,
            &mut names,
        );
        dedup_folded(&mut names);
        result.insert(*generic, names);
    }

    inherit_generic(&mut result, GenericFamily::UiSerif, GenericFamily::Serif);
    inherit_generic(
        &mut result,
        GenericFamily::UiMonospace,
        GenericFamily::Monospace,
    );
    inherit_generic(
        &mut result,
        GenericFamily::UiRounded,
        GenericFamily::SystemUi,
    );
    inherit_generic(&mut result, GenericFamily::FangSong, GenericFamily::Serif);
    result
}

fn inherit_generic(
    map: &mut HashMap<GenericFamily, Vec<String>>,
    target: GenericFamily,
    source: GenericFamily,
) {
    if map.get(&target).is_none_or(Vec::is_empty) {
        let inherited = map.get(&source).cloned().unwrap_or_default();
        map.insert(target, inherited);
    }
}

fn expand_config_name(
    name: &str,
    aliases: &HashMap<String, Vec<String>>,
    installed: &HashMap<String, String>,
    output: &mut Vec<String>,
    visiting: &mut HashSet<String>,
    depth: usize,
) {
    if depth > 32 {
        return;
    }
    let key = fold(name);
    if let Some(exact) = installed.get(&key) {
        output.push(exact.clone());
        return;
    }
    if !visiting.insert(key.clone()) {
        return;
    }
    for candidate in aliases.get(&key).into_iter().flatten() {
        expand_config_name(candidate, aliases, installed, output, visiting, depth + 1);
    }
    // Keep this node marked for the rest of the resolution pass. Fontconfig
    // alias graphs often converge and can contain cycles; traversing a shared
    // branch again cannot add a new installed family and may otherwise make a
    // small graph exponentially expensive.
}

fn index_aliases(config: &FontConfig) -> HashMap<String, Vec<String>> {
    let mut index = HashMap::<String, Vec<String>>::new();
    for alias in &config.aliases {
        index.entry(fold(&alias.family)).or_default().extend(
            alias
                .prefer
                .iter()
                .chain(&alias.accept)
                .chain(&alias.default)
                .cloned(),
        );
    }
    index
}

fn append_builtin_generic_candidates(
    generic: GenericFamily,
    installed: &HashMap<String, String>,
    proportional_fallback: Option<&str>,
    monospace_fallback: Option<&str>,
    output: &mut Vec<String>,
) {
    // CSS Fonts 4 #ui-sans-serif-def: use a sans-serif UI face where the
    // platform provides one. Unlike system-ui, this generic can be empty.
    const SANS_SERIF_UI_FACES: &[&str] = &["Adwaita Sans", "Cantarell", "Noto Sans UI", "Segoe UI"];
    let mut append = |candidates: &[&str]| {
        output.extend(
            candidates
                .iter()
                .filter_map(|name| installed.get(&fold(name)).cloned()),
        );
    };
    let candidates: &[&str] = match generic {
        GenericFamily::Serif | GenericFamily::UiSerif => &[
            "Noto Serif",
            "DejaVu Serif",
            "Liberation Serif",
            "Times New Roman",
        ],
        GenericFamily::SansSerif => &["Noto Sans", "DejaVu Sans", "Liberation Sans", "Arial"],
        GenericFamily::UiSansSerif => SANS_SERIF_UI_FACES,
        GenericFamily::Monospace | GenericFamily::UiMonospace => &[
            "Noto Sans Mono",
            "DejaVu Sans Mono",
            "Liberation Mono",
            "Courier New",
        ],
        GenericFamily::SystemUi | GenericFamily::UiRounded => {
            append(SANS_SERIF_UI_FACES);
            &["Noto Sans", "DejaVu Sans"]
        }
        GenericFamily::Emoji => &[
            "Noto Color Emoji",
            "Apple Color Emoji",
            "Segoe UI Emoji",
            "Noto Emoji",
        ],
        GenericFamily::Math => &[
            "STIX Two Math",
            "Cambria Math",
            "Latin Modern Math",
            "DejaVu Math TeX Gyre",
        ],
        GenericFamily::Cursive => &["Comic Sans MS", "Apple Chancery", "URW Chancery L"],
        GenericFamily::Fantasy => &["Impact", "Papyrus"],
        GenericFamily::FangSong => &["FangSong", "STFangsong"],
    };
    append(candidates);

    if output.is_empty() {
        let fallback = match generic {
            GenericFamily::Monospace | GenericFamily::UiMonospace => monospace_fallback,
            GenericFamily::UiSansSerif => None,
            _ => proportional_fallback,
        };
        if let Some(name) = fallback {
            output.push(name.to_string());
        }
    }
}

fn set_svg_generics(db: &mut Database, generics: &HashMap<GenericFamily, Vec<String>>) {
    let first = |generic| {
        generics
            .get(&generic)
            .and_then(|families| families.first())
            .cloned()
    };
    if let Some(name) = first(GenericFamily::Serif) {
        db.set_serif_family(name);
    }
    if let Some(name) = first(GenericFamily::SansSerif) {
        db.set_sans_serif_family(name);
    }
    if let Some(name) = first(GenericFamily::Monospace) {
        db.set_monospace_family(name);
    }
    if let Some(name) = first(GenericFamily::Cursive) {
        db.set_cursive_family(name);
    }
    if let Some(name) = first(GenericFamily::Fantasy) {
        db.set_fantasy_family(name);
    }
}

fn svg_fallback_families(
    db: &Database,
    generics: &HashMap<GenericFamily, Vec<String>>,
) -> Vec<String> {
    let mut families = Vec::new();
    for generic in [
        GenericFamily::SansSerif,
        GenericFamily::Serif,
        GenericFamily::Monospace,
        GenericFamily::SystemUi,
        GenericFamily::Emoji,
        GenericFamily::Math,
    ] {
        families.extend(generics.get(&generic).into_iter().flatten().cloned());
    }
    for face in db.faces() {
        if let Some((name, _)) = face.families.first() {
            families.push(name.clone());
        }
    }
    dedup_folded(&mut families);
    families
}

fn expand_css_family_list(input: &str, catalog: &Catalog) -> String {
    let parsed = split_css_families(input);
    let mut output = Vec::new();
    let mut changed = false;
    for raw in parsed {
        let Some(name) = decode_css_family(raw) else {
            output.push(raw.trim().to_string());
            continue;
        };
        let key = fold(&name);
        let quoted = is_quoted_css_family(raw);
        let generic = GenericFamily::parse(&name.to_ascii_lowercase());
        if !quoted && let Some(generic) = generic {
            let canonical = generic.to_string();
            changed |= raw.trim() != canonical;
            output.push(canonical);
            continue;
        }
        if catalog.installed_names.contains_key(&key) || (quoted && generic.is_some()) {
            if raw.contains('\\') {
                output.push(quote_css_family(&name));
                changed = true;
            } else {
                output.push(raw.trim().to_string());
            }
            continue;
        }
        let mut expanded = Vec::new();
        append_resolved_name(&mut expanded, &name, catalog, 0);
        if expanded.is_empty() {
            if raw.contains('\\') {
                output.push(quote_css_family(&name));
                changed = true;
            } else {
                output.push(raw.trim().to_string());
            }
        } else {
            changed = true;
            output.extend(expanded.into_iter().map(|name| quote_css_family(&name)));
        }
    }
    if changed {
        output.join(", ")
    } else {
        input.to_string()
    }
}

fn append_resolved_name(output: &mut Vec<String>, name: &str, catalog: &Catalog, depth: usize) {
    append_resolved_name_inner(output, name, catalog, &mut HashSet::new(), depth);
    dedup_folded(output);
}

fn append_resolved_name_inner(
    output: &mut Vec<String>,
    name: &str,
    catalog: &Catalog,
    visited: &mut HashSet<String>,
    depth: usize,
) {
    if depth > 32 {
        return;
    }
    let key = fold(name);
    if let Some(exact) = catalog.installed_names.get(&key) {
        output.push(exact.clone());
        return;
    }
    if !visited.insert(key.clone()) {
        return;
    }
    for candidate in catalog.alias_candidates.get(&key).into_iter().flatten() {
        // A fontconfig default to a generic family (`Comic Sans MS` →
        // cursive) names a category, not a substitute. CSS Fonts 4
        // #font-style-matching skips an unavailable family, and the list's
        // own generic serves at its own position.
        if GenericFamily::parse(&candidate.to_ascii_lowercase()).is_none() {
            append_resolved_name_inner(output, candidate, catalog, visited, depth + 1);
        }
    }
}

fn add_default_generic(family: &str) -> Cow<'_, str> {
    if family.trim().is_empty() {
        Cow::Borrowed("sans-serif")
    } else if split_css_families(family).into_iter().any(|candidate| {
        !is_quoted_css_family(candidate)
            && decode_css_family(candidate)
                .and_then(|name| GenericFamily::parse(&name.to_ascii_lowercase()))
                .is_some()
    }) {
        Cow::Borrowed(family)
    } else {
        // CSS Fonts 4 #font-style-matching leaves installed-font fallback
        // to the UA. Use the same serif fallback as SVG when an authored
        // list contains only named families.
        Cow::Owned(format!("{family}, serif"))
    }
}

fn is_quoted_css_family(raw: &str) -> bool {
    matches!(raw.trim_start().chars().next(), Some('"' | '\''))
}

fn split_css_families(input: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(current) = quote {
            if ch == current {
                quote = None;
            }
            continue;
        }
        if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if ch == ',' {
            result.push(&input[start..index]);
            start = index + ch.len_utf8();
        }
    }
    result.push(&input[start..]);
    result
}

fn decode_css_family(raw: &str) -> Option<String> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    let inner = match (value.as_bytes().first(), value.as_bytes().last()) {
        (Some(b'\''), Some(b'\'')) | (Some(b'"'), Some(b'"')) if value.len() >= 2 => {
            &value[1..value.len() - 1]
        }
        _ => value,
    };
    Some(decode_css_escapes(inner))
}

fn decode_css_escapes(value: &str) -> String {
    let mut output = String::new();
    let mut chars = value.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        if ch != '\\' {
            output.push(ch);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6 {
            let Some((_, next)) = chars.peek().copied() else {
                break;
            };
            if next.is_ascii_hexdigit() {
                chars.next();
                hex.push(next);
            } else {
                break;
            }
        }
        if !hex.is_empty() {
            if chars
                .peek()
                .is_some_and(|(_, next)| next.is_ascii_whitespace())
            {
                chars.next();
            }
            let codepoint = u32::from_str_radix(&hex, 16).ok();
            output.push(codepoint.and_then(char::from_u32).unwrap_or('\u{FFFD}'));
        } else if let Some((_, next)) = chars.next()
            && !matches!(next, '\n' | '\r' | '\u{000C}')
        {
            output.push(next);
        }
    }
    output
}

fn quote_css_family(name: &str) -> String {
    let mut output = String::with_capacity(name.len() + 2);
    output.push('"');
    for ch in name.chars() {
        if matches!(ch, '"' | '\\') {
            output.push('\\');
        }
        output.push(ch);
    }
    output.push('"');
    output
}

fn dedup_folded(values: &mut Vec<String>) {
    let mut seen = HashSet::new();
    values.retain(|value| seen.insert(fold(value)));
}

fn fold(value: &str) -> String {
    value.case_fold().collect()
}

fn load_platform_config() -> FontConfig {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        let mut loader = ConfigLoader::new();
        if let Some(root) = root_config_path() {
            loader.load(&root);
        }
        loader.config
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    {
        FontConfig {
            directories: default_font_directories(),
            ..FontConfig::default()
        }
    }
}

struct ConfigLoader {
    config: FontConfig,
    seen: HashSet<PathBuf>,
    sysroot: Option<PathBuf>,
    total_bytes: u64,
}

impl ConfigLoader {
    fn new() -> Self {
        Self {
            config: FontConfig::default(),
            seen: HashSet::new(),
            sysroot: std::env::var_os("FONTCONFIG_SYSROOT")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            total_bytes: 0,
        }
    }

    fn load(&mut self, path: &Path) {
        if self.seen.len() >= MAX_CONFIG_FILES {
            return;
        }
        let rooted = self.apply_sysroot(path);
        let Ok(canonical) = fs::canonicalize(&rooted) else {
            return;
        };
        if !self.seen.insert(canonical.clone()) {
            return;
        }
        let Ok(metadata) = fs::metadata(&canonical) else {
            return;
        };
        if metadata.len() > MAX_CONFIG_FILE_BYTES
            || self.total_bytes.saturating_add(metadata.len()) > MAX_CONFIG_TOTAL_BYTES
        {
            return;
        }
        self.total_bytes += metadata.len();
        let Ok(xml) = fs::read_to_string(&canonical) else {
            return;
        };
        let Ok(document) = Document::parse_with_options(
            &xml,
            ParsingOptions {
                allow_dtd: true,
                nodes_limit: MAX_CONFIG_NODES,
                ..ParsingOptions::default()
            },
        ) else {
            return;
        };
        let root = document.root_element();
        if root.tag_name().name() != "fontconfig" {
            return;
        }
        for node in root.children().filter(Node::is_element) {
            match node.tag_name().name() {
                "dir" => {
                    if let Some(path) =
                        self.resolve_path(node, &canonical, ConfigPathKind::Directory)
                        && self.config.directories.len() < MAX_FONT_DIRECTORIES
                    {
                        self.config.directories.push(path);
                    }
                }
                "reset-dirs" => self.config.directories.clear(),
                "include" => {
                    if let Some(path) = self.resolve_path(node, &canonical, ConfigPathKind::Include)
                    {
                        self.load_include(&path);
                    }
                }
                "alias" => {
                    if self.config.aliases.len() < MAX_CONFIG_RULES
                        && let Some(alias) = parse_alias(node)
                    {
                        self.config.aliases.push(alias);
                    }
                }
                "match"
                    if self.config.aliases.len() < MAX_CONFIG_RULES
                        || self.config.locale_preferences.len() < MAX_CONFIG_RULES =>
                {
                    parse_pattern_match(
                        node,
                        &mut self.config.aliases,
                        &mut self.config.locale_preferences,
                    );
                    self.config.aliases.truncate(MAX_CONFIG_RULES);
                    self.config.locale_preferences.truncate(MAX_CONFIG_RULES);
                }
                _ => {}
            }
        }
    }

    fn load_include(&mut self, path: &Path) {
        let rooted = self.apply_sysroot(path);
        let Ok(metadata) = fs::metadata(&rooted) else {
            return;
        };
        if metadata.is_file() {
            self.load(&rooted);
            return;
        }
        if !metadata.is_dir() {
            return;
        }
        let Ok(entries) = fs::read_dir(rooted) else {
            return;
        };
        let mut paths = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
                name.as_bytes().first().is_some_and(u8::is_ascii_digit) && name.ends_with(".conf")
            })
            .collect::<Vec<_>>();
        paths.sort();
        for path in paths {
            self.load(&path);
        }
    }

    fn resolve_path(
        &self,
        node: Node<'_, '_>,
        config_file: &Path,
        kind: ConfigPathKind,
    ) -> Option<PathBuf> {
        let value = node.text()?.trim();
        if value.is_empty() {
            return None;
        }
        let expanded = expand_tilde(Path::new(value));
        if expanded.is_absolute() {
            return Some(self.apply_sysroot(&expanded));
        }
        let prefix = node.attribute("prefix").unwrap_or("default");
        let path = match prefix {
            "xdg" => xdg_home(kind)?.join(expanded),
            "relative" => config_file.parent()?.join(expanded),
            "cwd" => std::env::current_dir().ok()?.join(expanded),
            _ => match kind {
                // Fontconfig's default for <dir> is cwd; includes are config
                // names and resolve relative to the including file/FONTCONFIG_PATH.
                ConfigPathKind::Directory => std::env::current_dir().ok()?.join(expanded),
                ConfigPathKind::Include => config_file.parent()?.join(expanded),
            },
        };
        Some(self.apply_sysroot(&path))
    }

    fn apply_sysroot(&self, path: &Path) -> PathBuf {
        let Some(sysroot) = &self.sysroot else {
            return path.to_path_buf();
        };
        if path.starts_with(sysroot) {
            return path.to_path_buf();
        }
        if let Ok(relative) = path.strip_prefix(Path::new("/")) {
            sysroot.join(relative)
        } else {
            sysroot.join(path)
        }
    }
}

fn root_config_path() -> Option<PathBuf> {
    let file = std::env::var_os("FONTCONFIG_FILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("fonts.conf"));
    if file.is_absolute() {
        return Some(file);
    }
    let paths = std::env::var_os("FONTCONFIG_PATH")
        .filter(|value| !value.is_empty())
        .map(|value| std::env::split_paths(&value).collect::<Vec<_>>())
        .unwrap_or_else(|| {
            vec![if cfg!(target_os = "freebsd") {
                PathBuf::from("/usr/local/etc/fonts")
            } else {
                PathBuf::from("/etc/fonts")
            }]
        });
    paths
        .iter()
        .map(|directory| directory.join(&file))
        .find(|path| path.is_file())
        .or_else(|| paths.first().map(|directory| directory.join(file)))
}

fn parse_alias(node: Node<'_, '_>) -> Option<AliasRule> {
    let family = child_text(node, "family")?;
    let group = |name| {
        node.children()
            .find(|child| child.is_element() && child.tag_name().name() == name)
            .map(family_children)
            .unwrap_or_default()
    };
    Some(AliasRule {
        family,
        prefer: group("prefer"),
        accept: group("accept"),
        default: group("default"),
    })
}

fn parse_pattern_match(
    node: Node<'_, '_>,
    aliases: &mut Vec<AliasRule>,
    locales: &mut Vec<LocalePreference>,
) {
    if !matches!(node.attribute("target"), None | Some("pattern")) {
        return;
    }
    let tests = node
        .children()
        .filter(|child| child.is_element() && child.tag_name().name() == "test")
        .collect::<Vec<_>>();
    if tests.is_empty()
        || tests.iter().any(|test| {
            !comparison_is_equality(*test)
                || !matches!(test.attribute("name"), Some("family" | "lang"))
        })
    {
        return;
    }

    let mut tested_families = Vec::new();
    let mut tested_languages = Vec::new();
    let mut edited_families = Vec::new();
    for child in node.children().filter(Node::is_element) {
        match (child.tag_name().name(), child.attribute("name")) {
            ("test", Some("family")) if comparison_is_equality(child) => {
                tested_families.extend(expression_strings(child));
            }
            ("test", Some("lang")) if comparison_is_equality(child) => {
                tested_languages.extend(expression_strings(child));
            }
            ("edit", Some("family"))
                if !matches!(child.attribute("mode"), Some("delete" | "delete_all")) =>
            {
                edited_families.extend(expression_strings(child));
            }
            _ => {}
        }
    }
    if edited_families.is_empty() {
        return;
    }
    // A conditional family+language rewrite cannot be represented as either
    // an unconditional alias or a script fallback preference. Ignore it
    // rather than broadening the condition and changing unrelated text.
    match (tested_families.is_empty(), tested_languages.is_empty()) {
        (false, true) => {
            for family in tested_families {
                aliases.push(AliasRule {
                    family,
                    prefer: edited_families.clone(),
                    ..AliasRule::default()
                });
            }
        }
        (true, false) => {
            for language in tested_languages {
                locales.push(LocalePreference {
                    language,
                    families: edited_families.clone(),
                });
            }
        }
        _ => {}
    }
}

fn comparison_is_equality(node: Node<'_, '_>) -> bool {
    matches!(node.attribute("compare"), None | Some("eq"))
}

fn expression_strings(node: Node<'_, '_>) -> Vec<String> {
    node.descendants()
        .filter(|child| child.is_element() && child.tag_name().name() == "string")
        .filter_map(|child| child.text().map(str::trim))
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

fn child_text(node: Node<'_, '_>, name: &str) -> Option<String> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name() == name)?
        .text()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn family_children(node: Node<'_, '_>) -> Vec<String> {
    node.children()
        .filter(|child| child.is_element() && child.tag_name().name() == "family")
        .filter_map(|child| child.text())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

fn xdg_home(kind: ConfigPathKind) -> Option<PathBuf> {
    let (variable, suffix) = match kind {
        ConfigPathKind::Directory => ("XDG_DATA_HOME", ".local/share"),
        ConfigPathKind::Include => ("XDG_CONFIG_HOME", ".config"),
    };
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(suffix)))
}

fn expand_tilde(path: &Path) -> PathBuf {
    if path == Path::new("~") {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| path.to_path_buf());
    }
    if let Ok(relative) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(relative);
    }
    path.to_path_buf()
}

fn discover_font_paths(configured: &[PathBuf]) -> Vec<PathBuf> {
    let directories = if configured.is_empty() {
        default_font_directories()
    } else {
        configured.to_vec()
    };
    let mut paths = Vec::new();
    let mut seen_directories = HashSet::new();
    let mut seen_files = HashSet::new();
    for directory in directories {
        scan_font_path(
            &directory,
            0,
            &mut seen_directories,
            &mut seen_files,
            &mut paths,
        );
        if paths.len() >= MAX_FONT_FILES {
            break;
        }
    }
    paths.sort();
    paths
}

fn scan_font_path(
    path: &Path,
    depth: usize,
    seen_directories: &mut HashSet<PathBuf>,
    seen_files: &mut HashSet<PathBuf>,
    output: &mut Vec<PathBuf>,
) {
    if depth > MAX_FONT_DIRECTORY_DEPTH
        || seen_directories.len() >= MAX_FONT_DIRECTORIES
        || output.len() >= MAX_FONT_FILES
    {
        return;
    }
    let Ok(metadata) = fs::metadata(path) else {
        return;
    };
    if metadata.is_file() {
        if metadata.len() <= MAX_FONT_FILE_BYTES && is_supported_font(path) {
            let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            if seen_files.insert(canonical.clone()) {
                output.push(canonical);
            }
        }
        return;
    }
    if !metadata.is_dir() {
        return;
    }
    let Ok(canonical) = fs::canonicalize(path) else {
        return;
    };
    if !seen_directories.insert(canonical.clone()) {
        return;
    }
    let Ok(entries) = fs::read_dir(canonical) else {
        return;
    };
    let mut children = entries
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    children.sort();
    for child in children {
        scan_font_path(&child, depth + 1, seen_directories, seen_files, output);
        if output.len() >= MAX_FONT_FILES {
            break;
        }
    }
}

fn is_supported_font(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "ttf" | "otf" | "ttc" | "otc"
            )
        })
}

fn default_font_directories() -> Vec<PathBuf> {
    let mut directories = Vec::new();
    #[cfg(target_os = "windows")]
    {
        if let Some(root) = std::env::var_os("SYSTEMROOT") {
            directories.push(PathBuf::from(root).join("Fonts"));
        } else {
            directories.push(PathBuf::from(r"C:\Windows\Fonts"));
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            let profile = PathBuf::from(profile);
            directories.push(profile.join(r"AppData\Local\Microsoft\Windows\Fonts"));
            directories.push(profile.join(r"AppData\Roaming\Microsoft\Windows\Fonts"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        directories.extend([
            PathBuf::from("/System/Library/Fonts"),
            PathBuf::from("/Library/Fonts"),
            PathBuf::from("/Network/Library/Fonts"),
        ]);
        if let Some(home) = std::env::var_os("HOME") {
            directories.push(PathBuf::from(home).join("Library/Fonts"));
        }
    }
    #[cfg(target_os = "freebsd")]
    directories.extend([
        PathBuf::from("/usr/local/share/fonts"),
        PathBuf::from("/usr/share/fonts"),
    ]);
    #[cfg(all(unix, not(any(target_os = "macos", target_os = "freebsd"))))]
    directories.extend([
        PathBuf::from("/usr/share/fonts"),
        PathBuf::from("/usr/local/share/fonts"),
    ]);
    #[cfg(target_os = "redox")]
    directories.push(PathBuf::from("/ui/fonts"));
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        directories.push(home.join(".local/share/fonts"));
        directories.push(home.join(".fonts"));
    }
    directories
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_range_limits_a_web_fonts_character_map() {
        // CSS Fonts 4 #unicode-range-desc: a face serves only the code
        // points in its range. Danbooru declares Twemoji for emoji ranges;
        // used for every character, its blank digit glyphs hid the numbers.
        let sans = include_bytes!("../assets/fonts/dejavu/DejaVuSans.ttf");
        let font = PageFont::from_web_resource("Emoji".into(), sans.to_vec())
            .unwrap()
            .restrict_to(&[(0x41, 0x5A), (0x2603, 0x2603)]);
        let face = ttf_parser::Face::parse(&font.bytes, 0).unwrap();
        assert!(face.glyph_index('A').is_some());
        assert!(face.glyph_index('Z').is_some());
        assert!(face.glyph_index('\u{2603}').is_some());
        assert!(face.glyph_index('a').is_none());
        assert!(face.glyph_index('1').is_none());
        // Glyph outlines and metrics are untouched.
        let a = face.glyph_index('A').unwrap();
        assert!(face.glyph_bounding_box(a).is_some());
        assert!(face.glyph_hor_advance(a).is_some_and(|advance| advance > 0));
        // No range keeps the whole map.
        let all = PageFont::from_web_resource("All".into(), sans.to_vec())
            .unwrap()
            .restrict_to(&[]);
        let face = ttf_parser::Face::parse(&all.bytes, 0).unwrap();
        assert!(face.glyph_index('1').is_some());
    }

    #[test]
    fn line_height_units_normal_face_needs_space_in_range_but_no_glyph() {
        let source = include_bytes!("../assets/fonts/dejavu/DejaVuSerif.ttf");
        let letters_only = restrict_cmap(source, &[(0x41, 0x5a)]).unwrap();
        let face = ttf_parser::Face::parse(&letters_only, 0).unwrap();
        assert!(face.glyph_index(' ').is_none());
        let primary = PageFont {
            family: "Letters Only".into(),
            bytes: letters_only,
            ..Default::default()
        }
        .with_descriptors(FaceDescriptors {
            ascent_override: Some(1.2),
            descent_override: Some(0.3),
            line_gap_override: Some(0.0),
            ..Default::default()
        });
        let style = crate::text::TextStyle {
            family: "Letters Only, sans-serif".into(),
            font_set: Some(FontSet::new(vec![primary], None, false)),
            size: 20.0,
            ..Default::default()
        };
        let normal = crate::text::first_available_line_height(&style);
        assert!((normal - 30.0).abs() < 0.02, "{normal}");
    }

    #[test]
    fn strut_uses_first_face_whose_unicode_range_includes_space() {
        let data = include_bytes!("../assets/fonts/dejavu/DejaVuSerif.ttf");
        let tall = PageFont::from_web_resource("Letters Only".into(), data.to_vec())
            .unwrap()
            .restrict_to(&[(0x41, 0x5a)])
            .with_descriptors(FaceDescriptors {
                ascent_override: Some(2.0),
                descent_override: Some(1.0),
                line_gap_override: Some(0.0),
                ..Default::default()
            });
        let matching = PageFont::from_web_resource("Includes Space".into(), data.to_vec())
            .unwrap()
            .with_descriptors(FaceDescriptors {
                ascent_override: Some(0.8),
                descent_override: Some(0.2),
                line_gap_override: Some(0.0),
                ..Default::default()
            });
        let style = crate::text::TextStyle {
            family: "Letters Only, Includes Space".into(),
            font_set: Some(FontSet::new(vec![tall, matching], None, false)),
            size: 20.0,
            css_line_metrics: true,
            ..Default::default()
        };
        let normal = crate::text::first_available_line_height(&style);
        let shaped = crate::text::shape(" ", &style);
        assert!((normal - 20.0).abs() < 0.02, "{normal}");
        assert!((shaped.line_height - normal).abs() < 0.02, "{shaped:?}");
    }

    #[test]
    fn composite_css_font_queries_and_shaping_use_every_matching_subset() {
        use parley::fontique::{Attributes, FontWeight, QueryStatus};
        let make = |file: &[u8], range| {
            PageFont::from_web_resource("Composite".into(), file.to_vec())
                .unwrap()
                .restrict_to(&[range])
        };
        let sans = include_bytes!("../assets/fonts/dejavu/DejaVuSans.ttf");
        let serif = include_bytes!("../assets/fonts/dejavu/DejaVuSerif.ttf");
        let mut bold = make(sans, (0x41, 0x5a));
        bold.descriptors.apply("font-weight", "700");
        let fonts = FontSet::new(
            vec![
                make(sans, (0x41, 0x41)),
                make(sans, (0x42, 0x42)),
                make(sans, (0x43, 0x43)),
                make(serif, (0x41, 0x41)),
                bold,
            ],
            None,
            false,
        );
        let mut collection = fonts.collection.clone();
        let mut cache = font_source_cache();
        let mut query = collection.query(&mut cache);
        query.set_families(["Composite"]);
        let mut found = Vec::new();
        query.matches_with(|font| {
            found.push((font.family.1, font.blob.id()));
            QueryStatus::Continue
        });
        assert_eq!(found.iter().map(|f| f.0).collect::<Vec<_>>(), [3, 2, 1, 0]);
        // Changing the request invalidates the cached composite selection.
        query.set_attributes(Attributes {
            weight: FontWeight::new(700.),
            ..Attributes::default()
        });
        let mut bold = Vec::new();
        query.matches_with(|font| {
            bold.push(font.family.1);
            QueryStatus::Continue
        });
        assert_eq!(bold, [4]);
        drop(query);
        let shaped = crate::text::shape(
            "ABC",
            &crate::text::TextStyle {
                family: "Composite".into(),
                font_set: Some(fonts),
                ..crate::text::TextStyle::default()
            },
        );
        assert_eq!(
            shaped
                .runs
                .iter()
                .map(|run| run.font.resource_id())
                .collect::<Vec<_>>(),
            [found[0].1, found[2].1, found[1].1],
            "A uses the last overlapping rule, B and C use their own subsets"
        );
        assert!(
            shaped
                .runs
                .iter()
                .all(|run| run.glyphs.iter().all(|glyph| glyph.id != 0))
        );
    }

    /// Font sets are rebuilt with each style index. Unchanged downloadable
    /// faces keep their inline-SVG environment token, so inline SVG image
    /// sources (and their rasters) survive the rebuild; changed faces do not.
    #[test]
    fn rebuilt_font_sets_keep_an_unchanged_inline_svg_environment() {
        let sans = include_bytes!("../assets/fonts/dejavu/DejaVuSans.ttf");
        let face = |family: &str| PageFont {
            family: family.into(),
            bytes: sans.to_vec(),
            ..Default::default()
        };
        let first = FontSet::new(vec![face("Stable Inline Face")], None, false);
        let rebuilt = FontSet::new(vec![face("Stable Inline Face")], None, false);
        assert_ne!(first.id(), rebuilt.id());
        assert_ne!(first.svg_font_environment(), 0);
        assert_eq!(first.svg_font_environment(), rebuilt.svg_font_environment());
        let changed = FontSet::new(vec![face("Changed Inline Face")], None, false);
        assert_ne!(first.svg_font_environment(), changed.svg_font_environment());
        // A child document without faces of its own has none for SVG either.
        assert_eq!(
            FontSet::new(Vec::new(), None, false).svg_font_environment(),
            0
        );
    }

    #[test]
    fn web_font_resource_rejects_unsupported_container_and_keeps_sfnt() {
        assert!(PageFont::from_web_resource("Legacy".into(), b"LP\0\0EOT".to_vec()).is_none());
        let sfnt = [b"OTTO".as_slice(), b"payload"].concat();
        let font = PageFont::from_web_resource("Site".into(), sfnt.clone()).unwrap();
        assert_eq!(font.family, "Site");
        assert_eq!(font.bytes, sfnt);
    }

    #[test]
    fn css_family_split_preserves_commas_inside_strings() {
        assert_eq!(
            split_css_families(r#""A, B", C\,D, sans-serif"#),
            vec![r#""A, B""#, r#" C\,D"#, " sans-serif"]
        );
    }

    #[test]
    fn css_escapes_decode_without_normalizing_names() {
        assert_eq!(
            decode_css_family(r#""Stra\DF e""#).as_deref(),
            Some("Straße")
        );
        assert_eq!(fold("Straße"), fold("STRASSE"));
    }

    #[test]
    fn quoted_generic_keyword_remains_a_named_family() {
        assert_eq!(add_default_generic(r#""serif""#), r#""serif", serif"#);
    }

    #[test]
    fn aliases_and_pattern_substitutions_are_collected_in_document_order() {
        let xml = r#"
            <fontconfig>
              <alias><family>sans-serif</family><prefer>
                <family>First Sans</family><family>Second Sans</family>
              </prefer></alias>
              <match target="pattern">
                <test name="family"><string>sans</string></test>
                <edit name="family" mode="assign"><string>sans-serif</string></edit>
              </match>
              <match>
                <test name="lang"><string>ja</string></test>
                <edit name="family" mode="prepend"><string>Japanese UI</string></edit>
              </match>
            </fontconfig>
        "#;
        let doc = Document::parse(xml).unwrap();
        let mut aliases = Vec::new();
        let mut locales = Vec::new();
        for node in doc.root_element().children().filter(Node::is_element) {
            match node.tag_name().name() {
                "alias" => aliases.push(parse_alias(node).unwrap()),
                "match" => parse_pattern_match(node, &mut aliases, &mut locales),
                _ => {}
            }
        }
        assert_eq!(aliases[0].prefer, ["First Sans", "Second Sans"]);
        assert_eq!(aliases[1].family, "sans");
        assert_eq!(aliases[1].prefer, ["sans-serif"]);
        assert_eq!(locales[0].language, "ja");
        assert_eq!(locales[0].families, ["Japanese UI"]);
    }

    #[test]
    fn conditional_pattern_rules_are_never_broadened() {
        let xml = r#"
            <fontconfig><match>
              <test name="family"><string>sans-serif</string></test>
              <test name="lang"><string>ja</string></test>
              <edit name="family" mode="prepend"><string>Japanese Sans</string></edit>
            </match></fontconfig>
        "#;
        let doc = Document::parse(xml).unwrap();
        let mut aliases = Vec::new();
        let mut locales = Vec::new();
        parse_pattern_match(
            doc.root_element().first_element_child().unwrap(),
            &mut aliases,
            &mut locales,
        );
        assert!(aliases.is_empty());
        assert!(locales.is_empty());
    }

    #[test]
    fn alias_graph_resolution_is_cycle_safe_and_deduplicated() {
        let config = FontConfig {
            aliases: vec![
                AliasRule {
                    family: "sans-serif".into(),
                    prefer: vec!["branch-a".into(), "branch-b".into()],
                    ..AliasRule::default()
                },
                AliasRule {
                    family: "branch-a".into(),
                    prefer: vec!["installed".into(), "branch-b".into()],
                    ..AliasRule::default()
                },
                AliasRule {
                    family: "branch-b".into(),
                    prefer: vec!["branch-a".into(), "installed".into()],
                    ..AliasRule::default()
                },
            ],
            ..FontConfig::default()
        };
        let installed = HashMap::from([(fold("Installed"), "Installed".to_string())]);
        let aliases = index_aliases(&config);
        let mut output = Vec::new();
        expand_config_name(
            "sans-serif",
            &aliases,
            &installed,
            &mut output,
            &mut HashSet::new(),
            0,
        );
        dedup_folded(&mut output);
        assert_eq!(output, ["Installed"]);
    }

    #[test]
    fn a_missing_family_takes_substitutes_but_not_its_generic_default() {
        // CSS Fonts 4 #font-style-matching walks the list in order: an
        // unavailable family whose fontconfig default is a generic family
        // is skipped, not replaced by a family literally named "cursive".
        let collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        let catalog = Catalog {
            alias_candidates: HashMap::from([
                ("comic sans ms".to_string(), vec!["cursive".to_string()]),
                ("arial".to_string(), vec!["Liberation Sans".to_string()]),
            ]),
            paths: Vec::new(),
            embedded_fallback: false,
            text_collection: Mutex::new(collection.clone()),
            base_text_collection: collection,
            installed_names: HashMap::from([(
                fold("Liberation Sans"),
                "Liberation Sans".to_string(),
            )]),
            generic_names: HashMap::new(),
            family_expansions: Mutex::default(),
        };
        assert_eq!(
            expand_css_family_list(r#""Comic Sans MS", "Comic Sans", cursive"#, &catalog),
            r#""Comic Sans MS", "Comic Sans", cursive"#
        );
        assert_eq!(
            expand_css_family_list("Arial, serif", &catalog),
            r#""Liberation Sans", serif"#
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn family_sources_are_memoized_whether_or_not_they_change() {
        let collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        let catalog = Catalog {
            alias_candidates: HashMap::from([(
                "arial".to_string(),
                vec!["Liberation Sans".to_string()],
            )]),
            paths: Vec::new(),
            embedded_fallback: false,
            text_collection: Mutex::new(collection.clone()),
            base_text_collection: collection,
            installed_names: HashMap::from([(
                fold("Liberation Sans"),
                "Liberation Sans".to_string(),
            )]),
            generic_names: HashMap::new(),
            family_expansions: Mutex::default(),
        };
        let cases = [
            ("\"Liberation Sans\", serif", "\"Liberation Sans\", serif"),
            ("Arial, serif", "\"Liberation Sans\", serif"),
            ("Liberation Sans", "Liberation Sans, serif"),
            (" Serif ", "serif"),
            ("monospace", "monospace"),
        ];
        for _ in 0..2 {
            for (family, expected) in cases {
                assert_eq!(
                    catalog_family_source(family, &catalog),
                    expected,
                    "{family}"
                );
            }
        }
        let cache = catalog.family_expansions.lock().unwrap();
        assert_eq!(cache.values.len(), cases.len());
        assert_eq!(cache.values["\"Liberation Sans\", serif"], None);
        assert_eq!(cache.values["monospace"], None);
        assert_eq!(
            cache.values["Arial, serif"].as_deref(),
            Some("\"Liberation Sans\", serif")
        );
    }

    #[test]
    fn ui_sans_serif_selects_a_platform_ui_family_when_available() {
        // CSS Fonts 4 #ui-sans-serif-def: the UI generic can have its own
        // platform mapping, and its absence should leave later families usable.
        let mut installed = ["DejaVu Sans", "Cantarell", "Custom UI"]
            .into_iter()
            .map(|name| (fold(name), name.to_owned()))
            .collect::<HashMap<_, _>>();
        let defaults = resolve_generic_names(&HashMap::new(), &installed, None, None);
        assert_eq!(defaults[&GenericFamily::UiSansSerif], ["Cantarell"]);
        assert_eq!(defaults[&GenericFamily::SansSerif], ["DejaVu Sans"]);
        assert_eq!(defaults[&GenericFamily::SystemUi][0], "Cantarell");

        let aliases = HashMap::from([("ui-sans-serif".to_owned(), vec!["Custom UI".to_owned()])]);
        let configured = resolve_generic_names(&aliases, &installed, None, None);
        assert_eq!(
            configured[&GenericFamily::UiSansSerif],
            ["Custom UI", "Cantarell"]
        );

        installed.remove(&fold("Cantarell"));
        let without_ui =
            resolve_generic_names(&HashMap::new(), &installed, Some("DejaVu Sans"), None);
        assert!(without_ui[&GenericFamily::UiSansSerif].is_empty());
        assert_eq!(without_ui[&GenericFamily::SansSerif], ["DejaVu Sans"]);
    }

    #[test]
    fn embedded_fonts_satisfy_all_mandatory_css_generics() {
        let mut db = Database::new();
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        for font in EMERGENCY_FONTS {
            db.load_font_source(Source::Binary(Arc::new(*font)));
            collection.register_fonts(Blob::new(Arc::new(*font)), None);
        }
        let names = collect_installed_names(&db);
        for name in names.values() {
            assert!(collection.family_id(name).is_some());
        }
        let ids = collection
            .family_names()
            .map(str::to_string)
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|name| collection.family_id(&name))
            .collect::<HashSet<_>>();
        let latin = Script::from_bytes(*b"Latn");
        let mut fontique_monospace = false;
        let mut fontique_proportional = false;
        let mut fontique_latin = false;
        for id in ids {
            let family = collection.family(id).unwrap();
            for font in family.fonts() {
                fontique_monospace |= font.is_monospaced();
                fontique_proportional |= !font.is_monospaced();
                fontique_latin |= font.script_coverage(latin) != 0;
            }
        }
        let generics = resolve_generic_names(&HashMap::new(), &names, None, None);
        assert!(!mandatory_generics_missing(&generics));
        assert!(fontique_monospace && fontique_proportional && fontique_latin);
        assert!(db.faces().any(|face| face.monospaced));
        assert!(db.faces().any(|face| !face.monospaced));
    }

    #[test]
    fn discovery_is_deterministic_and_deduplicates_overlapping_roots() {
        let roots = default_font_directories();
        let once = discover_font_paths(&roots);
        let mut repeated = roots.clone();
        repeated.extend(roots);
        let twice = discover_font_paths(&repeated);
        assert_eq!(once, twice);
        assert!(once.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn process_catalog_has_mandatory_css_generics() {
        let catalog = catalog();
        for generic in [
            GenericFamily::Serif,
            GenericFamily::SansSerif,
            GenericFamily::Monospace,
        ] {
            assert!(
                catalog
                    .generic_names
                    .get(&generic)
                    .is_some_and(|names| !names.is_empty()),
                "{generic} must resolve when installed fonts exist"
            );
        }
    }

    #[test]
    fn configured_text_collection_shapes_common_scripts() {
        let mut context = font_context();
        for family in [
            GenericFamily::Serif,
            GenericFamily::SansSerif,
            GenericFamily::Monospace,
        ] {
            assert!(context.collection.generic_families(family).next().is_some());
        }
        for name in catalog().installed_names.values() {
            assert!(
                context.collection.family_id(name).is_some(),
                "localized/collection family name {name:?} must be shared by HTML and SVG"
            );
        }
    }

    #[test]
    fn svg_and_text_catalogs_use_the_same_file_set() {
        let catalog = catalog();
        let svg_paths = svg_catalog()
            .db
            .faces()
            .filter_map(|face| match &face.source {
                Source::File(path) => Some(path.clone()),
                Source::Binary(_) => None,
            })
            .collect::<HashSet<_>>();
        assert_eq!(
            svg_paths,
            catalog.paths.iter().cloned().collect::<HashSet<_>>()
        );
    }
}
