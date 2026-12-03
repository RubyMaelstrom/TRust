TRust changes to Fontique 0.14.0
==============================

Source: crates.io fontique 0.14.0. The source revision is recorded in
.cargo_vcs_info.json. The Apache-2.0 and MIT licenses are retained.

- TRust supplies its pure-Rust Linux and FreeBSD system font catalog. Expose
  fixed-pitch and script coverage metadata from discovery, sharing one source
  per font collection file and registering every scanned face once.
- CSS Fonts 4 #localized-name-matching. Register every localized family
  name and compare by Unicode Default Caseless Matching.
- CSS Fonts 4 #font-style-matching and #font-prop-desc. Match width,
  weight and style ranges from the font axes or @font-face descriptors,
  using the same matching order for CSS Font Loading before a face loads.
  Apply matched variation settings with descriptor clamping. Synthesize
  bold at weight 600 and up for a face below 600. Retain the requested
  fractional angle for synthesized obliques through Parlance.
- CSS Fonts 4 #font-style-matching steps 4–6. Visit the chosen descriptor
  group's subsets in reverse rule order, then fall back to the next family
  for missing glyphs.

CSS references use the local csswg-drafts snapshot 5e83e63e7561.
