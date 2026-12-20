//! HTML responsive-image source selection (`<picture>`, `srcset`, and
//! `sizes`), including `<link rel=preload as=image>` source sets.
//!
//! This follows WHATWG HTML §4.8.4.3.7–§4.8.4.3.12: build the source set in
//! picture-child order, parse candidates with the specified tokenizer,
//! resolve the source size, normalize width descriptors to pixel densities,
//! discard later duplicate densities, and make the user-agent choice from the
//! normalized set. CSS Syntax §5.4.10, CSS Values §6/§10, Media Queries §3,
//! and MIME Sniffing §4 provide the component-value, length, media-condition,
//! and supported-type definitions used by those HTML algorithms.

use url::Url;

use crate::dom::{Dom, NodeId};
use crate::layout2::Viewport;

/// One source selected for an `img` or image-preloading `link` element.
#[derive(Clone, Debug, PartialEq)]
pub struct SelectedImage {
    /// Absolute URL serialization, as exposed by `HTMLImageElement.currentSrc`.
    pub source: String,
    /// The normalized pixel density. Decoded natural dimensions are divided by
    /// this value before they participate in CSS replaced-element sizing.
    pub density: f64,
    /// HTML's "dimension attribute source": a selected `<source>` can supply
    /// the presentational `width`/`height` hints for its following `<img>`.
    pub dimension_source: NodeId,
}

#[derive(Clone, Debug)]
struct Candidate {
    url: String,
    width: Option<u32>,
    density: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DescriptorState {
    InDescriptor,
    InParens,
    AfterDescriptor,
}

/// Use the request created by the live document. Static documents
/// select on demand. A new relevant mutation calls the selector directly.
pub(crate) fn requested_or_select(
    dom: &Dom,
    img: NodeId,
    page_url: &Url,
    viewport: Viewport,
    device_pixel_ratio: f32,
) -> Option<SelectedImage> {
    if dom.image_broken(img) {
        return None;
    }
    if let Some(current) = dom.requested_image(img) {
        return Some(current.clone());
    }
    if dom.uses_live_image_requests()
        && dom.tag_name(img) == Some("img")
        && uses_srcset_or_picture(dom, img)
    {
        // HTML #updating-the-image-data: before selection, layout can
        // supply geometry for sizes=auto or a child viewport. It must
        // not start a second request using the outer viewport instead.
        return None;
    }
    select(dom, img, page_url, viewport, device_pixel_ratio)
}

/// HTML #use-srcset-or-picture. Even an empty srcset or a picture
/// without matching sources requires asynchronous source selection.
pub(crate) fn uses_srcset_or_picture(dom: &Dom, img: NodeId) -> bool {
    dom.attr(img, "srcset").is_some()
        || dom.node(img).parent.is_some_and(|parent| {
            dom.is_html_element(parent) && dom.tag_name(parent) == Some("picture")
        })
}

/// Select an image using the current viewport and device pixel ratio.
///
/// HTML #select-an-image-source (c4aab9ee4477) selects the least dense
/// candidate at or above the device density, otherwise the densest available.
pub fn select(
    dom: &Dom,
    img: NodeId,
    page_url: &Url,
    viewport: Viewport,
    device_pixel_ratio: f32,
) -> Option<SelectedImage> {
    select_for_request(dom, img, page_url, viewport, device_pixel_ratio, None)
        .ok()
        .flatten()
}

type AvailableImage<'a> = &'a mut dyn FnMut(&str) -> bool;

/// HTML #updating-the-image-data distinguishes an empty source set
/// (Ok(None)) from a selected string which fails URL parsing. Only the
/// latter must become currentSrc verbatim in the queued error task.
pub(crate) fn select_for_request(
    dom: &Dom,
    img: NodeId,
    page_url: &Url,
    viewport: Viewport,
    device_pixel_ratio: f32,
    available: Option<AvailableImage<'_>>,
) -> Result<Option<SelectedImage>, String> {
    let base = dom.resource_base_url(img, page_url);
    select_candidate(
        dom,
        img,
        &base,
        dom.node_document_encoding(img),
        viewport,
        device_pixel_ratio,
        available,
    )
}

/// The speculative parser resolves each source with the base and encoding
/// at that token, before later mock elements could change them.
pub(crate) fn select_at_base(
    dom: &Dom,
    img: NodeId,
    base: &Url,
    encoding: &'static encoding_rs::Encoding,
    viewport: Viewport,
    device_pixel_ratio: f32,
) -> Option<SelectedImage> {
    select_candidate(dom, img, base, encoding, viewport, device_pixel_ratio, None)
        .ok()
        .flatten()
}

fn select_candidate(
    dom: &Dom,
    img: NodeId,
    base: &Url,
    encoding: &'static encoding_rs::Encoding,
    viewport: Viewport,
    device_pixel_ratio: f32,
    available: Option<AvailableImage<'_>>,
) -> Result<Option<SelectedImage>, String> {
    let resolve = |raw: &str, density, dimension_source| {
        if raw.is_empty() {
            return Ok(None);
        }
        // HTML #resolve-a-url with this Document's encoding. Leave
        // whitespace processing to URL #concept-basic-url-parser.
        let text = crate::dom::display_text(raw);
        let url = crate::form_encoding::encoding_parse_url(&text, Some(base), encoding)
            .map_err(|_| raw.to_owned())?;
        Ok(Some(SelectedImage {
            source: url.into(),
            density,
            dimension_source,
        }))
    };
    // HTML #image-button-state-(type=image) has exactly one URL,
    // encoding-parsed against the owning Document when fetching starts.
    if dom.tag_name(img) == Some("input") && dom.starts_image_request(img) {
        return resolve(dom.attr(img, "src").unwrap_or_default(), 1., img);
    }
    // SVG 2 #ImageElementHrefAttribute and #processingURL-fetch.
    // SVG image has one URL, without HTML's source sets and sizes.
    if dom.tag_name(img) == Some("image") && dom.is_image_element(img) {
        return resolve(dom.image_source_attribute(img).unwrap_or_default(), 1., img);
    }
    if !matches!(dom.tag_name(img), Some("img" | "link")) {
        return Ok(None);
    }
    // HTML #create-a-source-set/#normalise-the-source-densities.
    // With only src, sizes cannot affect the single 1x candidate. Avoid
    // building a list or resolving viewport lengths on this common path.
    if dom.tag_name(img) == Some("img") && !uses_srcset_or_picture(dom, img) {
        return resolve(dom.attr(img, "src").unwrap_or_default(), 1., img);
    }
    let (candidates, dimension_source) = update_source_set(dom, img, viewport, device_pixel_ratio);
    let target = if device_pixel_ratio.is_finite() && device_pixel_ratio > 0.0 {
        f64::from(device_pixel_ratio)
    } else {
        1.0
    };
    // Select in one pass. A strict improvement is required on both
    // sides of the threshold, so ties always retain the first URL, as
    // if later duplicate densities were removed before sorting.
    let mut best = None;
    for candidate in &candidates {
        let density = candidate.density.unwrap_or(1.0);
        if best.is_none_or(|(_, previous)| {
            if previous < target {
                density > previous
            } else {
                density >= target && density < previous
            }
        }) {
            best = Some((candidate, density));
        }
    }
    let Some((candidate, density)) = best else {
        return Ok(None);
    };
    let chosen = resolve(&candidate.url, density, dimension_source)?;
    // HTML #select-an-image-source-from-a-source-set permits a denser
    // image that is already available. Keep a usable match if it needs
    // no network. Probe only a few distinct *higher* densities so long
    // source sets do not require URL parsing, client selection and cache
    // locking for every candidate. The normal selection above is exhaustive.
    const MAX_EXTRA_PROBES: usize = 8;
    if let Some(available) = available
        && candidates.len() > 1
        && let Some(normal) = chosen.as_ref()
        && (normal.source.starts_with("http:") || normal.source.starts_with("https:"))
    {
        let mut seen = [0.; MAX_EXTRA_PROBES];
        let mut count = 0;
        for alternate in &candidates {
            let higher = alternate.density.unwrap_or(1.);
            if higher <= density || seen[..count].contains(&higher) {
                continue;
            }
            if count == MAX_EXTRA_PROBES || (count == 0 && available(&normal.source)) {
                break;
            }
            seen[count] = higher;
            count += 1;
            if let Ok(Some(item)) = resolve(&alternate.url, higher, dimension_source)
                && (item.source.starts_with("data:") || available(&item.source))
            {
                return Ok(Some(item));
            }
        }
    }
    Ok(chosen)
}

/// Whether the selected URL can be consumed by TRust's image pipeline.
pub fn loadable_source(selected: &SelectedImage) -> bool {
    Url::parse(&selected.source)
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https" | "data" | "blob"))
}

/// Density-correct decoded resource dimensions for CSS natural sizing.
pub fn density_corrected_size(raw: Option<&(u32, u32)>, density: f64) -> Option<(f32, f32)> {
    let &(width, height) = raw.filter(|&&(width, height)| width > 0 && height > 0)?;
    if (width, height) == (u32::MAX, u32::MAX) {
        return Some((300.0, 150.0));
    }
    if density <= 0.0 {
        // HTML notes that 0x implies infinite natural dimensions and expects
        // user agents to impose limits. Infinite geometry poisons transforms,
        // clips, and renderer allocations, so TRust's finite safety limit is
        // the decoded resource's own dimensions (the largest box this byte
        // resource would have produced without a density descriptor).
        return Some((width as f32, height as f32));
    }
    let density = if density.is_nan() { 1.0 } else { density };
    Some((
        (f64::from(width) / density) as f32,
        (f64::from(height) / density) as f32,
    ))
}

/// HTML §4.8.4.3.9, "update the source set".
fn update_source_set(
    dom: &Dom,
    img: NodeId,
    viewport: Viewport,
    device_pixel_ratio: f32,
) -> (Vec<Candidate>, NodeId) {
    if dom.tag_name(img) == Some("img")
        && let Some(parent) = dom.node(img).parent
        && dom.is_html_element(parent)
        && dom.tag_name(parent) == Some("picture")
    {
        // Only preceding siblings of this particular img participate. Invalid
        // children and another img in the same picture are ignored.
        for child in dom.child_iter(parent) {
            if child == img {
                break;
            }
            if !dom.is_html_element(child) || dom.tag_name(child) != Some("source") {
                continue;
            }
            let Some(srcset) = dom.attr(child, "srcset") else {
                continue;
            };
            let mut candidates = parse_srcset(srcset);
            if candidates.is_empty() {
                continue;
            }
            if dom.attr(child, "media").is_some_and(|media| {
                !dom.media_matches_for_device(
                    child,
                    media,
                    (viewport.width, viewport.height),
                    (viewport.width, viewport.height),
                    device_pixel_ratio,
                )
            }) {
                continue;
            }
            // HTML deliberately parses `sizes` before checking `type`; keep
            // the source-set state transition in normative order even though
            // neither operation currently has an author-observable side
            // effect in TRust.
            let source_size = parse_sizes(dom, child, Some(img), viewport, device_pixel_ratio);
            if dom
                .attr(child, "type")
                .is_some_and(|mime| !supported_image_mime(mime))
            {
                continue;
            }
            normalize_densities(&mut candidates, source_size);
            let dimension_source =
                if dom.attr(child, "width").is_some() || dom.attr(child, "height").is_some() {
                    child
                } else {
                    img
                };
            return (candidates, dimension_source);
        }
    }

    // HTML #update-the-source-set / #create-a-source-set: link elements use
    // href/imagesrcset/imagesizes and a null img (so auto sizes cannot apply).
    let is_link = dom.tag_name(img) == Some("link");
    let default_source = dom
        .attr(img, if is_link { "href" } else { "src" })
        .unwrap_or("");
    let srcset = dom
        .attr(img, if is_link { "imagesrcset" } else { "srcset" })
        .unwrap_or("");
    let mut candidates = if srcset.is_empty() {
        Vec::new()
    } else {
        parse_srcset(srcset)
    };
    let source_size = parse_sizes(
        dom,
        img,
        (!is_link).then_some(img),
        viewport,
        device_pixel_ratio,
    );
    // The default source is appended only when there is no 1x candidate and
    // no width descriptor. This is why a width-descriptor srcset must not
    // download a giant `src` fallback.
    if !default_source.is_empty()
        && !candidates
            .iter()
            .any(|candidate| candidate.density == Some(1.0))
        && !candidates.iter().any(|candidate| candidate.width.is_some())
    {
        candidates.push(Candidate {
            url: default_source.to_string(),
            width: None,
            density: None,
        });
    }
    normalize_densities(&mut candidates, source_size);
    (candidates, img)
}

/// HTML §4.8.4.3.10, "parse a srcset attribute".
fn parse_srcset(input: &str) -> Vec<Candidate> {
    let chars: Vec<char> = input.chars().collect();
    let mut position = 0;
    let mut candidates = Vec::new();
    loop {
        while position < chars.len()
            && (chars[position].is_ascii_whitespace() || chars[position] == ',')
        {
            position += 1;
        }
        if position >= chars.len() {
            return candidates;
        }

        let start = position;
        while position < chars.len() && !chars[position].is_ascii_whitespace() {
            position += 1;
        }
        let mut url: String = chars[start..position].iter().collect();
        let mut descriptors = Vec::new();
        if url.ends_with(',') {
            while url.ends_with(',') {
                url.pop();
            }
        } else {
            while position < chars.len() && chars[position].is_ascii_whitespace() {
                position += 1;
            }
            let mut current = String::new();
            let mut state = DescriptorState::InDescriptor;
            loop {
                let c = chars.get(position).copied();
                match state {
                    DescriptorState::InDescriptor => match c {
                        Some(c) if c.is_ascii_whitespace() => {
                            if !current.is_empty() {
                                descriptors.push(std::mem::take(&mut current));
                                state = DescriptorState::AfterDescriptor;
                            }
                        }
                        Some(',') => {
                            position += 1;
                            if !current.is_empty() {
                                descriptors.push(std::mem::take(&mut current));
                            }
                            break;
                        }
                        Some('(') => {
                            current.push('(');
                            state = DescriptorState::InParens;
                        }
                        None => {
                            if !current.is_empty() {
                                descriptors.push(current);
                            }
                            break;
                        }
                        Some(c) => current.push(c),
                    },
                    DescriptorState::InParens => match c {
                        Some(')') => {
                            current.push(')');
                            state = DescriptorState::InDescriptor;
                        }
                        None => {
                            descriptors.push(current);
                            break;
                        }
                        Some(c) => current.push(c),
                    },
                    DescriptorState::AfterDescriptor => match c {
                        Some(c) if c.is_ascii_whitespace() => {}
                        None => break,
                        Some(_) => {
                            state = DescriptorState::InDescriptor;
                            continue;
                        }
                    },
                }
                position += 1;
            }
        }

        let mut width = None;
        let mut density = None;
        let mut future_h = None;
        let mut error = url.is_empty();
        for descriptor in descriptors {
            if let Some(value) = descriptor.strip_suffix('w')
                && valid_non_negative_integer(value)
            {
                if width.is_some() || density.is_some() {
                    error = true;
                }
                match value.parse::<u32>() {
                    Ok(0) | Err(_) => error = true,
                    Ok(value) => width = Some(value),
                }
            } else if let Some(value) = descriptor.strip_suffix('x')
                && valid_floating_point(value)
            {
                if width.is_some() || density.is_some() || future_h.is_some() {
                    error = true;
                }
                match value.parse::<f64>() {
                    Ok(value) if value >= 0.0 && value.is_finite() => density = Some(value),
                    _ => error = true,
                }
            } else if let Some(value) = descriptor.strip_suffix('h')
                && valid_non_negative_integer(value)
            {
                // HTML reports this descriptor as a conformance parse error,
                // but deliberately retains a candidate carrying `w` + `h`
                // for forward compatibility. Only the algorithm's separate
                // internal `error` flag decides whether to discard it.
                if future_h.is_some() || density.is_some() {
                    error = true;
                }
                match value.parse::<u32>() {
                    Ok(0) | Err(_) => error = true,
                    Ok(value) => future_h = Some(value),
                }
            } else {
                error = true;
            }
        }
        if future_h.is_some() && width.is_none() {
            error = true;
        }
        if !error {
            candidates.push(Candidate {
                url,
                width,
                density,
            });
        }
    }
}

fn valid_non_negative_integer(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// HTML's valid floating-point-number syntax (without Infinity/NaN or a
/// leading `+`, neither of which Rust's generic parser should admit here).
fn valid_floating_point(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes[0] == b'+' {
        return false;
    }
    let mut i = usize::from(bytes[0] == b'-');
    let integer_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let integer_digits = i - integer_start;
    let mut fraction_digits = 0;
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let fraction_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        fraction_digits = i - fraction_start;
        // HTML requires one or more digits after a present decimal point;
        // `1.` and `1.e2` are not valid floating-point-number strings.
        if fraction_digits == 0 {
            return false;
        }
    }
    if integer_digits == 0 && fraction_digits == 0 {
        return false;
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let exponent_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exponent_start {
            return false;
        }
    }
    i == bytes.len()
}

/// HTML §4.8.4.3.11, "parse a sizes attribute".
fn parse_sizes(
    dom: &Dom,
    element: NodeId,
    img: Option<NodeId>,
    viewport: Viewport,
    device_pixel_ratio: f32,
) -> f32 {
    use cssparser::{Delimiter, ParseError, Parser, Token};
    // HTML #update-the-source-set: an omitted sizes on source uses
    // the following img's value. An explicit empty attribute instead
    // yields an empty list, hence the 100vw fallback.
    let raw = match dom.tag_name(element) {
        Some("link") => dom.attr(element, "imagesizes"),
        Some("source") => dom
            .attr(element, "sizes")
            .or_else(|| img.and_then(|img| dom.attr(img, "sizes"))),
        _ => dom.attr(element, "sizes"),
    }
    .unwrap_or_default();
    let fallback = viewport.width.max(0.0);
    if raw.is_empty() || raw.eq_ignore_ascii_case("100vw") {
        return fallback;
    }
    if raw.eq_ignore_ascii_case("auto") {
        return img
            .and_then(|img| auto_source_size(dom, img, viewport))
            .unwrap_or(fallback);
    }
    // CSS Syntax 3 #parse-comma-separated-list-of-component-values.
    // Work on slices and stop at the first match. In particular a comma
    // inside min(), an escaped dimension, and an implicitly closed
    // function must not be split by string or whitespace scans.
    let mut input = Parser::new(raw);
    let vp = (viewport.width, viewport.height);
    while !input.is_exhausted() {
        let result: Result<Option<f32>, ParseError<()>> = input.parse_until_before(
            Delimiter::Comma,
            |p| {
                p.skip_whitespace();
                let entry = p.position();
                let mut last = None;
                while !p.is_exhausted() {
                    let start = p.position();
                    let auto = matches!(p.next()?, Token::Ident(word) if word.eq_ignore_ascii_case("auto"));
                    p.skip_whitespace();
                    last = Some((start, auto));
                }
                let Some((start, auto)) = last else { return Ok(None) };
                let condition = p.slice(entry..start);
                // A picture's source can include a media condition here.
                // Eligibility for auto still comes from the associated img.
                let size = if auto {
                    img.and_then(|img| auto_source_size(dom, img, viewport))
                } else {
                    crate::dom::source_size_length(p.slice_from(start), vp)
                };
                let Some(size) = size else { return Ok(None) };
                let matches = condition.is_empty()
                    || dom.media_condition(element, condition, vp, vp, device_pixel_ratio);
                Ok(matches.then_some(size))
            },
        );
        if let Ok(Some(size)) = result {
            return size;
        }
        if input.next().is_err() {
            break;
        }
    }
    fallback
}

/// HTML #parsing-a-sizes-attribute. The live actor records the
/// object's width when selecting a candidate and again after relayout.
/// During an initial static pass only the declared size is available.
fn auto_source_size(dom: &Dom, img: NodeId, viewport: Viewport) -> Option<f32> {
    if !allows_auto_sizes(dom, img) {
        return None;
    }
    if let Some(width) = dom.last_auto_size_width(img) {
        return width;
    }
    if let Some(width) = dom
        .attr(img, "width")
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
    {
        return Some(width);
    }
    dom.computed_value(img, "width")
        .and_then(|value| crate::layout2::image_source_size_px(dom, img, &value, viewport))
}

/// HTML's exact `allows auto-sizes` predicate. Leading whitespace is
/// significant: the value must be `auto` or start with `auto,`.
pub(crate) fn allows_auto_sizes(dom: &Dom, img: NodeId) -> bool {
    dom.attr(img, "loading")
        .is_some_and(|value| value.eq_ignore_ascii_case("lazy"))
        && dom.attr(img, "sizes").is_some_and(starts_with_auto_size)
}

/// HTML #img-contain-size uses the same syntax without the loading
/// prerequisite in #allows-auto-sizes.
pub(crate) fn starts_with_auto_size(sizes: &str) -> bool {
    sizes.eq_ignore_ascii_case("auto")
        || sizes
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("auto,"))
}

fn normalize_densities(candidates: &mut [Candidate], source_size: f32) {
    for candidate in candidates {
        if candidate.density.is_some() {
            continue;
        }
        candidate.density = Some(match candidate.width {
            Some(_) if source_size == 0.0 => f64::INFINITY,
            // Keep the ratio in double precision through intrinsic
            // sizing: rounding 200w / 350px to float first would turn a
            // 100px source into 174.99998px and expose naturalWidth 174.
            Some(width) => f64::from(width) / f64::from(source_size),
            None => 1.0,
        });
    }
}

/// HTML #update-the-source-set and MIME Sniffing #parse-a-mime-type.
/// Match the decoder registry rather than a second list of formats.
fn supported_image_mime(input: &str) -> bool {
    if input.trim_matches([' ', '\t', '\r', '\n']).is_empty() {
        // No type hint. Defer format recognition to the resource.
        return true;
    }
    crate::media::container::parse_mime_type(input).is_some_and(|mime| {
        mime.kind == "image"
            && (mime.subtype == "svg+xml" || crate::img::raster_mime_supported(&mime.essence()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preloads_select_the_same_sources_as_images() {
        // HTML #create-a-source-set: default source, duplicate densities,
        // width descriptors, sizes fallback and null-img auto handling.
        let base = Url::parse("https://example.test/path/page").unwrap();
        let viewport = Viewport {
            width: 800.,
            height: 600.,
        };
        for (href, srcset, sizes, density, expected) in [
            (
                "fallback.png",
                "selected.png 1x, large.png 2x",
                "",
                1.,
                "selected.png",
            ),
            ("fallback.png", "large.png 2x", "", 1., "fallback.png"),
            (
                "fallback.png",
                "small.png 400w, large.png 800w",
                "50vw",
                1.,
                "small.png",
            ),
            (
                "fallback.png",
                "small.png 400w, large.png 800w",
                "50vw",
                2.,
                "large.png",
            ),
            (
                "",
                "small.png 400w, large.png 800w",
                "auto, (min-width: 600px) 50vw, 100vw",
                1.,
                "small.png",
            ),
            (
                "",
                "small.png 400w, large.png 800w",
                "auto",
                1.,
                "large.png",
            ),
            ("", "first.png 1x, second.png 1x", "", 1., "first.png"),
            ("fallback.png", "invalid.png -1x", "", 1., "fallback.png"),
        ] {
            let dom = Dom::parse_document(&format!(
                "<base href='/assets/'><link id=link rel=preload as=image href='{href}' imagesrcset='{srcset}' imagesizes='{sizes}'>\
                 <img id=img src='{href}' srcset='{srcset}' sizes='{sizes}'>"
            ));
            let link = select(
                &dom,
                dom.get_by_id("link").unwrap(),
                &base,
                viewport,
                density,
            )
            .unwrap();
            let img = select(
                &dom,
                dom.get_by_id("img").unwrap(),
                &base,
                viewport,
                density,
            )
            .unwrap();
            assert_eq!(
                link.source,
                format!("https://example.test/assets/{expected}")
            );
            assert_eq!((link.source, link.density), (img.source, img.density));
        }
    }

    #[test]
    fn resource_base_selection_tracks_tree_order_mutations_and_fallbacks() {
        // HTML #document-base-url / #set-the-frozen-base-url: only the first
        // base with href participates. Warm repeated image selection before
        // every mutation, including a cached absence and changed fallback URL.
        let page = Url::parse("https://parent.test/original/page").unwrap();
        let other = Url::parse("https://other.test/new/page").unwrap();
        let mut dom = Dom::parse_document(
            "<head><base id=first target=_blank><base id=second></head>\
             <body><img id=a src=a.png><img id=b src=b.png><div id=host></div></body>",
        );
        let a = dom.get_by_id("a").unwrap();
        let b = dom.get_by_id("b").unwrap();
        let first = dom.get_by_id("first").unwrap();
        let second = dom.get_by_id("second").unwrap();
        let viewport = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let check = |dom: &Dom, page: &Url, directory: &str| {
            for _ in 0..3 {
                for (node, file) in [(a, "a.png"), (b, "b.png")] {
                    assert_eq!(
                        select(dom, node, page, viewport, 1.0).unwrap().source,
                        format!("{directory}{file}")
                    );
                }
            }
        };
        check(&dom, &page, "https://parent.test/original/");
        check(&dom, &other, "https://other.test/new/");
        dom.set_attr(second, "href", "/second/");
        check(&dom, &page, "https://parent.test/second/");
        dom.set_attr(first, "href", "/first/");
        check(&dom, &page, "https://parent.test/first/");
        dom.set_attr(first, "href", "http://[");
        check(&dom, &page, "https://parent.test/original/");
        dom.remove_attr(first, "href");
        check(&dom, &page, "https://parent.test/second/");
        dom.set_attr(first, "href", "/first/");
        let head = dom.node(first).parent.unwrap();
        dom.append(head, first);
        check(&dom, &page, "https://parent.test/second/");
        dom.detach(second);
        check(&dom, &page, "https://parent.test/first/");
        dom.detach(first);
        let shadow = dom.attach_shadow(dom.get_by_id("host").unwrap());
        dom.append(shadow, first);
        check(&dom, &page, "https://parent.test/original/");
        dom.append(head, first);
        check(&dom, &other, "https://other.test/first/");
    }

    #[test]
    fn image_selection_keeps_dynamic_frame_urls_in_the_owning_document() {
        let page = Url::parse("https://parent.test/page").unwrap();
        let mut dom = Dom::parse_document("<img id=root src='root.png'><iframe id=frame></iframe>");
        let frame = dom.get_by_id("frame").unwrap();
        dom.install_frame_document(
            frame,
            "<head><base href='/assets/'></head><body><img id=child><iframe id=nested></iframe>",
            "https://child.test/redirected/document",
        );
        let child = dom.get_by_id("child").unwrap();
        let nested = dom.get_by_id("nested").unwrap();
        dom.install_frame_document(nested, "<img id=inner>", "https://nested.test/final/");
        let inner = dom.get_by_id("inner").unwrap();
        // These assignments happen after frame installation, as with an Image
        // created by script. They must not depend on initial URL rewriting.
        dom.set_attr(child, "src", "/probe.png");
        dom.set_attr(inner, "src", "inner.png");
        let viewport = Viewport {
            width: 800.0,
            height: 600.0,
        };
        let selected = |dom: &Dom, id| select(dom, id, &page, viewport, 1.0).unwrap().source;
        assert_eq!(selected(&dom, child), "https://child.test/probe.png");
        assert_eq!(selected(&dom, inner), "https://nested.test/final/inner.png");
        assert_eq!(
            selected(&dom, dom.get_by_id("root").unwrap()),
            "https://parent.test/root.png"
        );
        dom.set_attr(child, "srcset", "small.png 1x, large.png 2x");
        assert_eq!(selected(&dom, child), "https://child.test/assets/small.png");
        let base = dom
            .descendants(frame)
            .find(|&id| dom.tag_name(id) == Some("base"))
            .unwrap();
        dom.set_attr(base, "href", "https://images.test/new/");
        assert_eq!(selected(&dom, child), "https://images.test/new/small.png");
        dom.set_attr(base, "href", "http://[");
        assert_eq!(
            selected(&dom, child),
            "https://child.test/redirected/small.png"
        );
    }

    fn dom(html: &str) -> Dom {
        Dom::parse_document(html)
    }

    fn select_at(html: &str, width: f32, dpr: f32) -> SelectedImage {
        let mut dom = dom(html);
        dom.set_viewport_px(width, 600.0);
        let img = dom
            .descendants(crate::dom::DOCUMENT)
            .find(|&id| dom.tag_name(id) == Some("img"))
            .unwrap();
        select(
            &dom,
            img,
            &Url::parse("https://example.test/path/page").unwrap(),
            Viewport::new(width, 600.0),
            dpr,
        )
        .unwrap()
    }

    #[test]
    fn single_source_preserves_non_ascii_spaces_even_with_sizes() {
        let image = select_at(
            "<img src=' \u{a0}photo\u{a0} ' sizes='(width > 1px) 50vw, 10vw'>",
            800.,
            3.,
        );
        assert_eq!(image.source, "https://example.test/path/%C2%A0photo%C2%A0");
        assert_eq!(image.density, 1.);
        let dom =
            dom("<img id=a src='a'><img id=b src='a' srcset><picture><img id=c src='a'></picture>");
        let images = dom
            .descendants(crate::dom::DOCUMENT)
            .filter(|&id| dom.tag_name(id) == Some("img"))
            .map(|id| uses_srcset_or_picture(&dom, id))
            .collect::<Vec<_>>();
        assert_eq!(images, [false, true, true]);
    }

    #[test]
    fn width_descriptors_ignore_giant_src_and_use_sizes() {
        let selected = select_at(
            r#"<img src="huge-3840.webp" srcset="small.webp 640w, medium.webp 960w, huge-3840.webp 3840w" sizes="50vw">"#,
            1000.0,
            1.0,
        );
        assert_eq!(selected.source, "https://example.test/path/small.webp");
        assert_eq!(selected.density, 1.28);
    }

    #[test]
    fn density_selection_uses_device_scale_and_first_duplicate() {
        let selected = select_at(
            r#"<img src="fallback.png" srcset="one.png, first-two.png 2x, ignored-two.png 2x, three.png 3x">"#,
            800.0,
            1.5,
        );
        assert_eq!(selected.source, "https://example.test/path/first-two.png");
        assert_eq!(selected.density, 2.0);
    }

    #[test]
    fn picture_uses_first_matching_supported_source_and_dimensions() {
        let html = r#"<picture>
            <source media="(max-width: 700px)" type="image/jxl" srcset="unsupported.jxl 1x">
            <source media="(max-width: 700px)" type="image/webp; codecs=vp8" srcset="narrow.webp 1x" width="320" height="200">
            <source srcset="wide.webp 1x">
            <img src="fallback.jpg" width="900" height="600">
        </picture>"#;
        let mut dom = dom(html);
        dom.set_viewport_px(600.0, 600.0);
        let img = dom
            .descendants(crate::dom::DOCUMENT)
            .find(|&id| dom.tag_name(id) == Some("img"))
            .unwrap();
        let selected = select(
            &dom,
            img,
            &Url::parse("https://example.test/").unwrap(),
            Viewport::new(600.0, 600.0),
            1.0,
        )
        .unwrap();
        assert_eq!(selected.source, "https://example.test/narrow.webp");
        assert_eq!(dom.tag_name(selected.dimension_source), Some("source"));
    }

    #[test]
    fn picture_prefers_a_listed_avif_source() {
        // The common progressive-enhancement order: AVIF, then WebP, then a
        // JPEG fallback. TRust decodes AVIF, so the first source wins.
        let html = r#"<picture>
            <source type="image/avif" srcset="photo.avif">
            <source type="image/webp" srcset="photo.webp">
            <img src="photo.jpg">
        </picture>"#;
        let mut dom = dom(html);
        dom.set_viewport_px(600.0, 600.0);
        let img = dom
            .descendants(crate::dom::DOCUMENT)
            .find(|&id| dom.tag_name(id) == Some("img"))
            .unwrap();
        let selected = select(
            &dom,
            img,
            &Url::parse("https://example.test/").unwrap(),
            Viewport::new(600.0, 600.0),
            1.0,
        )
        .unwrap();
        assert_eq!(selected.source, "https://example.test/photo.avif");
        assert!(supported_image_mime(" IMAGE/AVIF ; codecs=av01.0.04M.08"));
    }

    #[test]
    fn srcset_tokenizer_keeps_data_url_commas_and_drops_bad_descriptors() {
        let candidates =
            parse_srcset("data:image/svg+xml,%3Csvg%3E 1x, bad.png 1x 2x, good.png 800w");
        assert_eq!(candidates.len(), 2);
        assert!(candidates[0].url.starts_with("data:image/svg+xml,"));
        assert_eq!(candidates[1].width, Some(800));
    }

    #[test]
    fn future_compat_height_descriptor_keeps_candidate_only_with_width() {
        let candidates = parse_srcset("kept.png 800w 600h, missing-width.png 600h");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].url, "kept.png");
        assert_eq!(candidates[0].width, Some(800));
    }

    #[test]
    fn density_descriptor_uses_html_floating_point_syntax() {
        let candidates = parse_srcset("bad-dot.png 1.x, bad-exp.png 1.e2x, good.png .5x");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].url, "good.png");
        assert_eq!(candidates[0].density, Some(0.5));
    }

    #[test]
    fn unterminated_parenthesized_descriptor_is_processed_once() {
        assert!(parse_srcset("bad.png future(foo").is_empty());
    }

    #[test]
    fn omitted_picture_source_sizes_uses_lazy_img_auto_width() {
        let selected = select_at(
            r#"<picture><source srcset="small.webp 320w, large.webp 1280w"><img loading="lazy" sizes="auto" width="320" src="fallback.webp"></picture>"#,
            1200.0,
            1.0,
        );
        assert_eq!(selected.source, "https://example.test/path/small.webp");
        assert_eq!(selected.density, 1.0);
    }

    #[test]
    fn picture_sizes_applies_source_conditions_to_eligible_auto_widths() {
        for (condition, attrs, width) in [
            (
                "(width >= 800px)",
                r#"loading="lazy" sizes="auto, 1px""#,
                320.,
            ),
            ("(width <= 800px)", r#"loading="lazy" sizes="auto""#, 960.),
            ("(width >= 800px)", r#"loading="eager" sizes="auto""#, 960.),
            ("(width >= 800px)", r#"loading="lazy" sizes="1px""#, 960.),
            ("(unknown)", r#"loading="lazy" sizes="auto""#, 960.),
        ] {
            let html = format!(
                r#"<picture><source sizes="{condition} AuTo, 960px" srcset="a.png 960w"><img {attrs} width="320"></picture>"#
            );
            assert_eq!(select_at(&html, 1200., 1.).density, 960. / width, "{html}");
        }
    }

    #[test]
    fn leading_whitespace_prevents_auto_sizes_state() {
        let selected = select_at(
            r#"<img loading="lazy" sizes=" auto, 320px" width="800" srcset="small.webp 320w, large.webp 1280w">"#,
            1200.0,
            1.0,
        );
        // The first entry's `auto` is ignored; the explicit fallback wins.
        assert_eq!(selected.source, "https://example.test/path/small.webp");
    }

    #[test]
    fn sizes_uses_first_matching_condition_and_math_length() {
        let selected = select_at(
            r#"<img srcset="a.png 400w, b.png 800w, c.png 1200w" sizes="(max-width: 700px) calc(100vw - 40px), 50vw">"#,
            600.0,
            1.0,
        );
        assert_eq!(selected.source, "https://example.test/path/b.png");
        assert!((selected.density - (800.0 / 560.0)).abs() < 0.001);
    }

    #[test]
    fn density_correction_preserves_integral_widths_and_zero_source_sizes() {
        for (width, expected) in [(350, 175.), (180, 90.), (0, 0.)] {
            let html = format!(r#"<img srcset="a.png 200w" sizes="{width}px">"#);
            let selected = select_at(&html, 600., 1.);
            assert_eq!(
                density_corrected_size(Some(&(100, 50)), selected.density),
                Some((expected, expected / 2.))
            );
        }
    }

    #[test]
    fn an_available_higher_density_may_avoid_a_request_without_reconsidering_duplicates() {
        let dom = Dom::parse_document(
            r#"<img id=i srcset="match 1x, first 2x, duplicate 2x, denser 3x, last 4x">"#,
        );
        let image = dom.get_by_id("i").unwrap();
        let page = Url::parse("https://example.test/").unwrap();
        let choose = |names: &[&str]| {
            select_for_request(
                &dom,
                image,
                &page,
                Viewport::new(800., 600.),
                1.,
                Some(&mut |source| names.iter().any(|name| source.ends_with(name))),
            )
            .unwrap()
            .unwrap()
        };
        assert!(choose(&[]).source.ends_with("match"));
        assert!(choose(&["duplicate"]).source.ends_with("match"));
        assert!(choose(&["duplicate", "denser"]).source.ends_with("denser"));
        assert_eq!(choose(&["first", "denser"]).density, 2.);
        assert!(choose(&["match", "first"]).source.ends_with("match"));
    }

    #[test]
    fn large_source_sets_bound_cache_probes_but_always_consider_the_final_match() {
        let mut choices = (2..=6501).map(|n| format!("i{n} {n}x")).collect::<Vec<_>>();
        choices.push("best 1x".into());
        let dom = Dom::parse_document(&format!("<img id=i srcset='{}'>", choices.join(", ")));
        let image = dom.get_by_id("i").unwrap();
        let page = Url::parse("https://example.test/").unwrap();
        for (scale, name, expected_probes) in [(1., "best", 9), (9999., "i6501", 0)] {
            let mut probes = 0;
            let selected = select_for_request(
                &dom,
                image,
                &page,
                Viewport::new(800., 600.),
                scale,
                Some(&mut |_| {
                    probes += 1;
                    false
                }),
            )
            .unwrap()
            .unwrap();
            assert!(selected.source.ends_with(name));
            assert_eq!(probes, expected_probes);
        }
    }

    #[test]
    fn sizes_uses_component_boundaries_and_media_conditions() {
        for (value, width) in [
            (r"1\p\x", 1.),
            ("(unknown) or (width) min(120px, 25vw), 2px", 120.),
            ("not print 20px, 10px", 10.),
            ("not (future) 20px, 10px", 10.),
            ("(width >= 10em)calc(20vw - 1px)", 119.),
            ("(width: 1px) 30px, calc(10px + 5px", 15.),
            ("/* before */20px/**/, 40px", 20.),
            ("-20px, 30px", 30.),
            ("max(40px, calc(-1px / 0)), 60px", 40.),
            ("not (max-width: 0px) cover 10px 1000px, 10px", 10.),
            ("1/**/px, 30px", 30.),
            ("calc(40% + 2px), 50px", 50.),
            ("var(--x), 80px", 80.),
            ("calc(10em / 2)", 80.),
            ("(height < 120px) 20px", 600.),
        ] {
            let image = select_at(
                &format!(r#"<img sizes="{value}" srcset="a.png 600w">"#),
                600.,
                1.,
            );
            assert!(
                (image.density - 600. / width).abs() < 0.001,
                "{value}: {}",
                image.density
            );
        }
    }

    #[test]
    fn sizes_math_clamps_only_the_final_length() {
        let size = |text| crate::dom::source_size_length(text, (800., 500.));
        assert_eq!(size("-1px"), None);
        assert_eq!(size("calc(0)"), None);
        assert_eq!(size("calc(-1px / 0)"), Some(0.));
        assert_eq!(size("calc(-1px)"), Some(0.));
        assert_eq!(size("min(-100px, 1px)"), Some(0.));
        assert_eq!(size("calc(min(-100px, 1px) + 120px)"), Some(20.));
        assert_eq!(size("calc(0px / 0)"), Some(0.));
        assert_eq!(size("calc(0px - 0px)"), Some(0.));
        assert!(size("calc(1px / 0)").is_some_and(|n| n.is_finite() && n > 800.));
        assert_eq!(size("clamp(10px, -20px, 20px)"), Some(10.));
    }

    #[test]
    fn picture_sizes_fall_back_to_the_matching_image_per_sibling() {
        for (attr, file) in [
            ("", "small.ico"),
            ("sizes=''", "large.ico"),
            ("sizes='90vw'", "large.ico"),
        ] {
            let selected = select_at(
                &format!(
                    r#"<picture>
                <source type='image/unknown' srcset='unsupported'>
                <source type='IMAGE/X-ICON; foo=bar' {attr} srcset='small.ico 50w, large.ico 500w'>
                <img sizes='20px' src='fallback.png'>
            </picture>"#
                ),
                500.,
                1.,
            );
            assert!(
                selected.source.ends_with(file),
                "{attr}: {}",
                selected.source
            );
        }
        assert!(supported_image_mime("image/vnd.microsoft.icon"));
        assert!(!supported_image_mime("image /png"));
        assert!(!supported_image_mime("image/*"));
    }

    #[test]
    fn invalid_sizes_falls_back_to_100vw() {
        let selected = select_at(
            r#"<img srcset="a.png 400w, b.png 800w" sizes="(min-width: 1px) 50%">"#,
            600.0,
            1.0,
        );
        assert_eq!(selected.source, "https://example.test/path/b.png");
        assert!((selected.density - 800.0 / 600.0).abs() < 0.001);
    }
}
