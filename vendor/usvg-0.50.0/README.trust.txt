TRust's owned usvg 0.50.0 fork
============================

Base: the unmodified crates.io usvg 0.50.0 package (MIT OR Apache-2.0),
checksum bdb896f04730b97805bbc3191fc57e4bf03face0f14577dd42e783c4d8c98802.
The original license files and upstream README are preserved.

Options::retain_text_clusters (default false) retains optional
Span::positioned_clusters for browser SVG DOM geometry queries. Each record
has the source chunk and logical UTF-8 cluster range before bidi reordering,
the formatted advance, and the full glyph-cell rectangle with its positioned
transform. These values come from the shaping/layout pipeline; consumers do
not reconstruct cluster positions from neighboring glyphs or font guesses.
Whitespace-only Text nodes remain available when this option is enabled even
when flattening yields no outlines. Ordinary SVG image rendering keeps the
option disabled and does not allocate the retained vectors.

SVG 2 text.html#__svg__SVGTextContentElement__getExtentOfChar and
coords.html#TermFullGlyphCell require character geometry from these cells.
The horizontal cell excludes added letter/word spacing. Sideways vertical
text rotates that cell; upright vertical cells are one EM wide with the
font's vertical advance as height, or one EM high when no vertical metrics
exist. Vertical advances are shaped once per font/configuration per chunk,
including variable-font settings and automatic optical sizing. Upright cells
follow the writing direction separately from the glyph-outline orientation.

TRust maps the logical ranges to addressable UTF-16 units and applies the
tight rectangle bounds in src/dom/svg_geometry.rs. Focused browser tests are
in src/svg_text_extent_tests.rs and src/fixtures/svg_text_extent.mjs.

FontResolver::text_transform lets TRust apply CSS Text case conversions
across spans and map the shaped glyphs back to their original source offsets.
FontResolver::font_use requests downloadable faces for the shaped text and
omits glyph ink during the CSS Fonts block period while preserving layout.

The 0.50.0 port uses upstream's shared font instance for the supplementary
vertical shaping pass, so it uses the same variation and optical-sizing
settings as the primary shaping pass.

Consulted SVG 2 snapshot 83c016c9dc186bb3cf727966a12f2b6ca31332cc,
/big/web-standards/repositories/w3c/svgwg/master/{text,coords}.bs, CSSWG
snapshot 5e83e63e7561e02f24fdccf30b08ebd222eb794c, and OpenType 1.9.1:
https://www.w3.org/TR/SVG2/text.html#__svg__SVGTextContentElement__getExtentOfChar
https://www.w3.org/TR/SVG2/coords.html#TermFullGlyphCell
https://www.w3.org/TR/SVG2/text.html#TermAddressableCharacter
https://www.w3.org/TR/css-text-3/#text-transform-property
https://www.w3.org/TR/css-fonts-4/#font-display-timeline
https://learn.microsoft.com/en-us/typography/opentype/spec/vmtx
https://learn.microsoft.com/en-us/typography/opentype/spec/vvar
