//! SVG 2 #SpecifyingPaint and #PresentationAttributes + CSS Color 4.
//! resvg's color parser accepts legacy sRGB syntax. Lower paints to its
//! channel syntax in a *single* working space per vector image. A canvas
//! source can retain P3, while ordinary display pixels are sRGB. Never
//! interpret selectors, IDs, URLs, text content or other XML attributes as
//! colors. Work on source ranges so that XML escaping survives unchanged.

use crate::canvas::{Canvas, Format};
use cssparser::{Parser, Token};
use resvg::usvg::roxmltree::Node;
use std::ops::Range;

type Edits = Vec<(Range<usize>, String)>;

fn property(name: &str) -> bool {
    [
        "fill",
        "stroke",
        "color",
        "stop-color",
        "flood-color",
        "lighting-color",
        "solid-color",
    ]
    .iter()
    .any(|property| name.eq_ignore_ascii_case(property))
}

fn modern(text: &str) -> bool {
    text.match_indices('(').any(|(i, _)| {
        ["color", "lab", "lch", "hwb"].iter().any(|word| {
            text.get(i.saturating_sub(word.len())..i)
                .is_some_and(|s| s.eq_ignore_ascii_case(word))
        })
    })
}

#[derive(Clone, Copy)]
enum Scope {
    Rules,
    Declarations,
    Value,
}

struct Project<'a> {
    edits: &'a mut Edits,
    space: u8,
}

impl Project<'_> {
    fn paint(&mut self, range: Range<usize>, value: &str) {
        if self.space == 0 && !modern(value) {
            return;
        }
        let Some((color, _)) = Canvas::color(value) else {
            return;
        };
        let [r, g, b, a] = Format::new(self.space, false).straight_from(0, color);
        let [r, g, b] = [r, g, b].map(|c| (c * 255.).round() as u8);
        let converted = if a == 1. {
            format!("#{r:02x}{g:02x}{b:02x}")
        } else {
            format!("rgba({r},{g},{b},{a})")
        };
        self.edits.push((range, converted));
    }

    fn css(&mut self, p: &mut Parser<'_>, base: usize, scope: Scope, depth: u8) {
        if depth > 32 {
            return;
        }
        let mut in_value = matches!(scope, Scope::Value);
        let mut name = false;
        while !p.is_exhausted() {
            p.skip_whitespace();
            let start = p.position();
            let Ok(token) = p.next().cloned() else {
                break;
            };
            match token {
                Token::CurlyBracketBlock => {
                    let _ =
                        p.parse_nested_block(|child| -> Result<(), cssparser::ParseError<()>> {
                            self.css(child, base, Scope::Declarations, depth + 1);
                            Ok(())
                        });
                    name = false;
                    in_value = false;
                }
                Token::Semicolon => {
                    name = false;
                    in_value = false;
                }
                Token::Colon if matches!(scope, Scope::Declarations) => {
                    in_value = name;
                    name = false;
                }
                Token::Ident(s) if !in_value => name = property(&s),
                // CSS Values 4 #keywords are ASCII case-insensitive. The
                // renderer accepts only the historical SVG spelling. Preserve
                // the keyword so that each <use> inherits its own color (CSS
                // Color 4 #currentcolor-color and SVG 2 #UseStyleInheritance).
                Token::Ident(s) if in_value && s.eq_ignore_ascii_case("currentcolor") => {
                    if p.slice_from(start) != "currentColor" {
                        self.edits.push((
                            base + start.byte_index()..base + p.position().byte_index(),
                            "currentColor".to_owned(),
                        ));
                    }
                }
                Token::Function(ref f) if in_value && !f.eq_ignore_ascii_case("url") => {
                    let _ =
                        p.parse_nested_block(|child| -> Result<(), cssparser::ParseError<()>> {
                            while child.next().is_ok() {}
                            Ok(())
                        });
                    let end = p.position();
                    self.paint(
                        base + start.byte_index()..base + end.byte_index(),
                        p.slice_from(start),
                    );
                }
                Token::Ident(_) | Token::Hash(_) | Token::IDHash(_)
                    if in_value && self.space != 0 =>
                {
                    let end = p.position();
                    self.paint(
                        base + start.byte_index()..base + end.byte_index(),
                        p.slice_from(start),
                    );
                }
                _ => name = false,
            }
        }
    }
}

/// Return the tag for the converted pixels. Mixed raster/vector documents
/// use sRGB because the raster references are themselves decoded to sRGB.
pub(super) fn paints(text: &str, root: Node<'_, '_>, wide: bool, edits: &mut Edits) -> u8 {
    let extended = modern(text);
    if !extended
        && !text.contains('\\')
        && !text.as_bytes().windows(12).any(|word| {
            matches!(word[0], b'c' | b'C')
                && word.eq_ignore_ascii_case(b"currentcolor")
                && word != b"currentColor"
        })
    {
        return 0;
    }
    let space = if extended
        && wide
        && !root
            .descendants()
            .any(|n| matches!(n.tag_name().name(), "image" | "feImage"))
    {
        2
    } else {
        0
    };
    let mut project = Project { edits, space };
    let mut parse = |range: Range<usize>, scope| {
        let input = &text[range.clone()];
        project.css(&mut Parser::new(input), range.start, scope, 0);
    };
    for node in root.descendants().filter(Node::is_element) {
        if node
            .tag_name()
            .namespace()
            .is_some_and(|ns| ns != "http://www.w3.org/2000/svg")
        {
            continue;
        }
        for attr in node.attributes().filter(|a| a.namespace().is_none()) {
            if attr.name() == "style" {
                parse(attr.range_value(), Scope::Declarations);
            } else if property(attr.name()) {
                parse(attr.range_value(), Scope::Value);
            }
        }
        if node.tag_name().name() == "style" {
            for t in node.children().filter(Node::is_text) {
                parse(t.range(), Scope::Rules);
            }
        }
    }
    space
}

#[cfg(test)]
mod tests {
    use super::super::*;
    #[test]
    fn currentcolor_is_case_insensitive_only_in_css_paint_values() {
        let source = r##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="1">
          <style>#currentcolor { fill: cUrReNtCoLoR }</style>
          <defs><linearGradient id="CuRrEnTcOlOr"><stop stop-color="lime"/></linearGradient></defs>
          <g color="blue">
            <rect id="currentcolor" width="1" height="1"/>
            <rect x="1" width="1" height="1" fill="CURRENTCOLOR"/>
            <rect x="2" width="1" height="1" style="fill:\63 urrentcolor"/>
            <rect x="3" width="1" height="1" fill="url(#CuRrEnTcOlOr)"/>
          </g>
        </svg>"##;
        let raster = decode(source.as_bytes()).unwrap().0.into_rgba8();
        for x in 0..3 {
            assert_eq!(raster.get_pixel(x, 0).0, [0, 0, 255, 255], "at {x}");
        }
        assert_eq!(raster.get_pixel(3, 0).0, [0, 255, 0, 255]);
    }

    #[test]
    fn svg_extended_paints_project_in_one_space_without_rewriting_selectors() {
        let bytes = br##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="1">
        <style>#red { fill: color(display-p3 0.733333 0 0) }</style>
        <rect id="red" width="1" height="1" />
        <rect x="1" width="1" height="1" fill="color(display-p3 1 0 0)" />
        <rect x="2" width="1" height="1" style="fill:red" />
        <rect x="3" width="1" height="1" style="fill:color(display-p3 0 1 0 / .5)" />
        </svg>"##;
        let (wide, space) = decode_canvas_svg(bytes).unwrap().unwrap();
        assert_eq!(space, 2);
        assert_eq!(wide.get_pixel(0, 0).0, [187, 0, 0, 255]);
        assert_eq!(wide.get_pixel(1, 0).0, [255, 0, 0, 255]);
        let [r, g, b, _] = wide.get_pixel(2, 0).0;
        assert!(r.abs_diff(234) <= 1 && g.abs_diff(51) <= 1 && b.abs_diff(35) <= 1);
        assert_eq!(wide.get_pixel(3, 0).0, [0, 255, 0, 128]);
        let screen = decode(bytes).unwrap().0.into_rgba8();
        assert!(screen.get_pixel(0, 0)[0] > 199);
        assert_eq!(screen.get_pixel(2, 0).0, [255, 0, 0, 255]);
    }
}
