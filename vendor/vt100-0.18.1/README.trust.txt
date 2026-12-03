TRust owned VT engine fork, based on vt100 0.18.1 (MIT).
Upstream revision: fb0f54ec7222f4805f33cd3ca530229e0a0fe6ad.

Both frontends consume this engine through src/terminal.rs. Engine defects
are fixed here, not worked around in an individual painter. The original
license and authorship are retained. Conformance regressions live in TRust's
src/terminal.rs and src/terminal_view.rs so both adapters exercise the fork.

Scope: streaming terminal queries at the parser dispatch point; safe wide
cells and resizing; DEC character sets, wrap/tab/cursor modes; ECMA-48
rendition; bounded Unicode grapheme clusters. TRust's presentation adapters
render the same cells and use the same input-mode state.

References: ECMA-48 fifth edition (1991), especially 8.3.35 DSR, 8.3.63 HVP,
8.3.117 SGR; xterm control sequences, Patch 413 (2026-12-01); Unicode UAX 29
extended grapheme clusters. Focused TRust tests accompany each extension.

The 0.18.1 rebase keeps primary-screen reflow, fixed cell coordinates on
alternate screens, and the scrollback cell budget. The upstream on_scroll
callback runs when reflow evicts retained rows. The String/fmt::Write
formatting APIs include the additional ECMA-48 rendition attributes. The
vt100 std feature keeps vte's bounded OSC buffer for remote data.
