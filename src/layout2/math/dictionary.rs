//! MathML Core #operator-dictionary (W3C, source 66256baa0e71).
//! Numeric ranges from tables/operator-dictionary-compact.html and
//! inline-axis-operators.txt. Keep Form in the key so the same symbol
//! may have different spacing, stretch and limit rules in different uses.

use super::operator::Form;

pub(super) fn category(text: &str, form: Form) -> Option<u8> {
    let mut chars = text.chars();
    let first = chars.next()?;
    let key = match (chars.next(), chars.next()) {
        (None, None) if matches!(first, '\u{320}'..='\u{3ff}') => return None,
        (None, None) => first as u32,
        (Some('\u{338}' | '\u{20d2}'), None) if first.len_utf16() == 1 => first as u32,
        (Some(_), None) if text.is_ascii() => match text {
            "!!" => 0x320,
            "!=" => 0x321,
            "&&" => 0x322,
            "**" => 0x323,
            "*=" => 0x324,
            "++" => 0x325,
            "+=" => 0x326,
            "--" => 0x327,
            "-=" => 0x328,
            "->" => 0x329,
            "//" => 0x32a,
            "/=" => 0x32b,
            ":=" => 0x32c,
            "<=" => 0x32d,
            "<>" => 0x32e,
            "==" => 0x32f,
            ">=" => 0x330,
            "||" => 0x331,
            _ => return None,
        },
        _ => return None,
    };
    Some(match (form, key) {
        (Form::Infix, 0x7c | 0x223c) => b'0', // ForceDefault
        (Form::Postfix, 0x1eef0 | 0x1eef1) => b'I',
        (
            Form::Infix,
            0x2190..=0x2195
            | 0x219a..=0x21ae
            | 0x21b0..=0x21b5
            | 0x21b9
            | 0x21bc..=0x21d5
            | 0x21da..=0x21f0
            | 0x21f3..=0x21ff
            | 0x2794
            | 0x2799
            | 0x279b..=0x27a1
            | 0x27a5..=0x27a6
            | 0x27a8..=0x27af
            | 0x27b1
            | 0x27b3
            | 0x27b5
            | 0x27b8
            | 0x27ba..=0x27be
            | 0x27f0..=0x27f1
            | 0x27f4..=0x27ff
            | 0x2900..=0x2920
            | 0x2934..=0x2937
            | 0x2942..=0x2975
            | 0x297c..=0x297f
            | 0x2b04..=0x2b07
            | 0x2b0c..=0x2b11
            | 0x2b30..=0x2b3e
            | 0x2b40..=0x2b4c
            | 0x2b60..=0x2b65
            | 0x2b6a..=0x2b6d
            | 0x2b70..=0x2b73
            | 0x2b7a..=0x2b7d
            | 0x2b80..=0x2b87
            | 0x2b95
            | 0x2ba0..=0x2baf
            | 0x2bb8,
        ) => b'A',
        (
            Form::Infix,
            0x2b
            | 0x2d
            | 0xb1
            | 0xf7
            | 0x322
            | 0x2044
            | 0x2212..=0x2216
            | 0x2227..=0x222a
            | 0x2236
            | 0x2238
            | 0x228c..=0x228e
            | 0x2293..=0x2296
            | 0x2298
            | 0x229d..=0x229f
            | 0x22bb..=0x22bd
            | 0x22ce..=0x22cf
            | 0x22d2..=0x22d3
            | 0x2795..=0x2797
            | 0x29b8
            | 0x29bc
            | 0x29c4..=0x29c5
            | 0x29f5..=0x29fb
            | 0x2a1f..=0x2a2e
            | 0x2a38..=0x2a3a
            | 0x2a3e
            | 0x2a40..=0x2a4f
            | 0x2a51..=0x2a63
            | 0x2adb
            | 0x2af6
            | 0x2afb
            | 0x2afd,
        ) => b'B',
        (
            Form::Infix,
            0x25
            | 0x2a
            | 0x2e
            | 0x3f..=0x40
            | 0x5e
            | 0xb7
            | 0xd7
            | 0x323
            | 0x32e
            | 0x2022
            | 0x2043
            | 0x2217..=0x2219
            | 0x2240
            | 0x2297
            | 0x2299..=0x229b
            | 0x22a0..=0x22a1
            | 0x22ba
            | 0x22c4..=0x22c7
            | 0x22c9..=0x22cc
            | 0x2305..=0x2306
            | 0x27cb
            | 0x27cd
            | 0x29c6..=0x29c8
            | 0x29d4..=0x29d7
            | 0x29e2
            | 0x2a1d..=0x2a1e
            | 0x2a2f..=0x2a37
            | 0x2a3b..=0x2a3d
            | 0x2a3f
            | 0x2a50
            | 0x2a64..=0x2a65
            | 0x2adc..=0x2add
            | 0x2afe,
        ) => b'C',
        (
            Form::Prefix,
            0x21
            | 0x2b
            | 0x2d
            | 0xac
            | 0xb1
            | 0x331
            | 0x2018
            | 0x201c
            | 0x2200..=0x2201
            | 0x2203..=0x2204
            | 0x2207
            | 0x2212..=0x2213
            | 0x221f..=0x2222
            | 0x2234..=0x2235
            | 0x223c
            | 0x22be..=0x22bf
            | 0x2310
            | 0x2319
            | 0x2795..=0x2796
            | 0x27c0
            | 0x299b..=0x29af
            | 0x2aec..=0x2aed,
        ) => b'D',
        (
            Form::Postfix,
            0x21..=0x22
            | 0x25..=0x27
            | 0x60
            | 0xa8
            | 0xb0
            | 0xb2..=0xb4
            | 0xb8..=0xb9
            | 0x2ca..=0x2cb
            | 0x2d8..=0x2da
            | 0x2dd
            | 0x311
            | 0x320
            | 0x325
            | 0x327
            | 0x331
            | 0x2019..=0x201b
            | 0x201d..=0x201f
            | 0x2032..=0x2037
            | 0x2057
            | 0x20db..=0x20dc
            | 0x23cd,
        ) => b'E',
        (
            Form::Prefix,
            0x28 | 0x5b | 0x7b | 0x7c | 0x2016 | 0x2308 | 0x230a | 0x2329 | 0x2772 | 0x27e6
            | 0x27e8 | 0x27ea | 0x27ec | 0x27ee | 0x2980 | 0x2983 | 0x2985 | 0x2987 | 0x2989
            | 0x298b | 0x298d | 0x298f | 0x2991 | 0x2993 | 0x2995 | 0x2997 | 0x2999 | 0x29d8
            | 0x29da | 0x29fc,
        ) => b'F',
        (
            Form::Postfix,
            0x29 | 0x5d | 0x7c | 0x7d | 0x2016 | 0x2309 | 0x230b | 0x232a | 0x2773 | 0x27e7
            | 0x27e9 | 0x27eb | 0x27ed | 0x27ef | 0x2980 | 0x2984 | 0x2986 | 0x2988 | 0x298a
            | 0x298c | 0x298e | 0x2990 | 0x2992 | 0x2994 | 0x2996 | 0x2998 | 0x2999 | 0x29d9
            | 0x29db | 0x29fd,
        ) => b'G',
        (Form::Prefix, 0x222b..=0x2233 | 0x2a0b..=0x2a1c) => b'H',
        (
            Form::Postfix,
            0x5e..=0x5f
            | 0x7e
            | 0xaf
            | 0x2c6..=0x2c7
            | 0x2c9
            | 0x2cd
            | 0x2dc
            | 0x2f7
            | 0x302
            | 0x203e
            | 0x2322..=0x2323
            | 0x23b4..=0x23b5
            | 0x23dc..=0x23e1,
        ) => b'I',
        (
            Form::Prefix,
            0x220f..=0x2211 | 0x22c0..=0x22c3 | 0x2a00..=0x2a0a | 0x2a1d..=0x2a1e | 0x2afc | 0x2aff,
        ) => b'J',
        (Form::Infix, 0x2f | 0x5c | 0x5f | 0x2061..=0x2064 | 0x2206) => b'K',
        (Form::Prefix, 0x2145..=0x2146 | 0x2202 | 0x221a..=0x221c) => b'L',
        (Form::Infix, 0x2c | 0x3a | 0x3b) => b'M',
        _ => return None,
    })
}

pub(super) fn inline_stretch(c: char) -> bool {
    matches!(c as u32,
   0x3d|0x5e..=0x5f|0x7e|0xaf|0x2c6..=0x2c7|0x2c9|0x2cd|0x2dc|0x2f7|0x302|0x332|0x203e|0x20d0..=0x20d1|0x20d6..=0x20d7|0x20e1|0x2190|0x2192|0x2194|0x2198..=0x219e|0x21a0|0x21a2..=0x21a4|0x21a6|0x21a9..=0x21ae|0x21b4|0x21b9|0x21bc..=0x21bd|0x21c0..=0x21c1|0x21c4|0x21c6..=0x21c7|0x21c9|0x21cb..=0x21d0|0x21d2|0x21d4|0x21da..=0x21dd|0x21e0|0x21e2|0x21e4..=0x21e6|0x21e8|0x21f0|0x21f4|0x21f6..=0x21ff|0x2322..=0x2323|0x23b4..=0x23b5|0x23dc..=0x23e1|0x2500|0x2794|0x2799|0x279b..=0x27a1|0x27a5..=0x27a6|0x27a8..=0x27af|0x27b1|0x27b3|0x27b5|0x27b8|0x27ba..=0x27be|0x27f4..=0x27ff|0x2900..=0x2907|0x290c..=0x2911|0x2914..=0x2920|0x2942..=0x2948|0x294a..=0x294b|0x294e|0x2950|0x2952..=0x2953|0x2956..=0x2957|0x295a..=0x295b|0x295e..=0x295f|0x2962|0x2964|0x2966..=0x296d|0x2970..=0x2975|0x297c..=0x297d|0x2b04..=0x2b05|0x2b0c|0x2b30..=0x2b3e|0x2b40..=0x2b4c|0x2b60|0x2b62|0x2b64|0x2b6a|0x2b6c|0x2b70|0x2b72|0x2b7a|0x2b7c|0x2b80|0x2b82|0x2b84|0x2b86|0x2b95|0xfe35..=0xfe38|0x1eef0..=0x1eef1)
}

/// MathML Core #unicode-based-glyph-assemblies, in bottom/left order.
/// The bit mask indicates the positions that may be repeated.
pub(super) fn assembly(c: char, inline: bool) -> Option<(&'static str, u8)> {
    Some(match (c, inline) {
        ('(', false) => ("⎝⎜⎛", 2),
        (')', false) => ("⎠⎟⎞", 2),
        ('=', true) => ("==", 2),
        ('[', false) => ("⎣⎢⎡", 2),
        (']', false) => ("⎦⎥⎤", 2),
        ('_', true) => ("__", 2),
        ('{', false) => ("⎩⎪⎨⎪⎧", 10),
        ('|', false) => ("||", 2),
        ('}', false) => ("⎭⎪⎬⎪⎫", 10),
        ('¯', true) => ("¯¯", 2),
        ('‖', false) => ("‖‖", 2),
        ('‾', true) => ("‾‾", 2),
        ('←', true) => ("←⎯⎯", 2),
        ('↑', false) => ("⏐⏐↑", 2),
        ('→', true) => ("⎯⎯→", 2),
        ('↓', false) => ("↓⏐⏐", 2),
        ('↔', true) => ("←⎯→", 2),
        ('↕', false) => ("↓⏐↑", 2),
        ('↤', true) => ("←⎯⊣", 2),
        ('↦', true) => ("⊢⎯→", 2),
        ('↼', true) => ("↼⎯⎯", 2),
        ('↽', true) => ("↽⎯⎯", 2),
        ('⇀', true) => ("⎯⎯⇀", 2),
        ('⇁', true) => ("⎯⎯⇁", 2),
        ('∣', false) => ("∣∣", 2),
        ('∥', false) => ("∥∥", 2),
        ('⌈', false) => ("⎢⎢⎡", 2),
        ('⌉', false) => ("⎥⎥⎤", 2),
        ('⌊', false) => ("⎣⎢", 2),
        ('⌋', false) => ("⎦⎥", 2),
        ('⎰', false) => ("⎭⎪⎧", 2),
        ('⎱', false) => ("⎩⎪⎫", 2),
        ('⟵', true) => ("←⎯⎯", 2),
        ('⟶', true) => ("⎯⎯→", 2),
        ('⟷', true) => ("←⎯→", 2),
        ('⥎', true) => ("↼⎯⇀", 2),
        ('⥐', true) => ("↽⎯⇁", 2),
        ('⥚', true) => ("↼⎯⊣", 2),
        ('⥛', true) => ("⊢⎯⇀", 2),
        ('⥞', true) => ("↽⎯⊣", 2),
        ('⥟', true) => ("⊢⎯⇁", 2),
        _ => return None,
    })
}
