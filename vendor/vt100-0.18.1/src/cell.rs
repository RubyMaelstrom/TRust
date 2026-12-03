use alloc::{borrow::ToOwned, boxed::Box};
use unicode_width::UnicodeWidthChar as _;

// Keep ordinary terminal text inline.
const CONTENT_BYTES: usize = 22;

const IS_WIDE: u8 = 0b1000_0000;
const IS_WIDE_CONTINUATION: u8 = 0b0100_0000;
const LEN_BITS: u8 = 0b0001_1111;

/// Represents a single terminal cell.
#[derive(Clone, Debug, Eq)]
pub struct Cell {
    contents: [u8; CONTENT_BYTES],
    len: u8,
    attrs: crate::attrs::Attrs,
    overflow: Option<Box<str>>,
}

impl PartialEq<Self> for Cell {
    fn eq(&self, other: &Self) -> bool {
        if self.len != other.len {
            return false;
        }
        if self.attrs != other.attrs {
            return false;
        }
        self.contents() == other.contents()
    }
}

impl Cell {
    pub(crate) const DEFAULT: Self = Self::new();

    pub(crate) const fn new() -> Self {
        Self {
            contents: [0; CONTENT_BYTES],
            len: 0,
            attrs: crate::attrs::Attrs::new(),
            overflow: None,
        }
    }

    fn len(&self) -> usize {
        usize::from(self.len & LEN_BITS)
    }

    pub(crate) fn set(&mut self, c: char, a: crate::attrs::Attrs) {
        self.len = 0;
        self.overflow = None;
        c.encode_utf8(&mut self.contents);
        self.len = c.len_utf8() as u8;
        // if we're setting a single character, we can just look at that one
        // character to determine the cell width
        self.set_wide(c.width().unwrap_or(1) > 1);
        self.attrs = a;
    }

    pub(crate) fn append(&mut self, c: char) {
        let mut contents = self.contents().to_owned();
        if contents.is_empty() {
            contents.push(' ');
        }
        contents.push(c);
        self.set_contents(&contents, self.is_wide());
    }

    /// An extended grapheme can exceed the former 22-byte inline capacity.
    /// Keep common cells inline; bound pathological combining sequences.
    pub(crate) fn set_contents(&mut self, contents: &str, wide: bool) {
        if contents.len() > 256 {
            return;
        }
        self.len = 0;
        if contents.len() <= CONTENT_BYTES {
            self.contents[..contents.len()].copy_from_slice(contents.as_bytes());
            self.len = contents.len() as u8;
            self.overflow = None;
        } else {
            self.len = 1;
            self.overflow = Some(contents.into());
        }
        self.set_wide(wide);
    }

    pub(crate) fn clear(&mut self, attrs: crate::attrs::Attrs) {
        self.len = 0;
        self.attrs = attrs;
        self.overflow = None;
    }

    /// Returns the text contents of the cell.
    ///
    /// Can include multiple unicode characters if combining characters are
    /// used, including the characters of an extended grapheme cluster.
    // Since contents has been constructed by appending chars encoded as UTF-8 it will be valid UTF-8
    #[allow(clippy::missing_panics_doc)]
    #[must_use]
    pub fn contents(&self) -> &str {
        if let Some(contents) = &self.overflow {
            return contents;
        }
        core::str::from_utf8(&self.contents[..self.len()]).unwrap()
    }

    /// Returns whether the cell contains any text data.
    #[must_use]
    pub fn has_contents(&self) -> bool {
        self.len() > 0
    }

    /// Returns whether the text data in the cell represents a wide character.
    #[must_use]
    pub fn is_wide(&self) -> bool {
        self.len & IS_WIDE != 0
    }

    /// Returns whether the cell contains the second half of a wide character
    /// (in other words, whether the previous cell in the row contains a wide
    /// character)
    #[must_use]
    pub fn is_wide_continuation(&self) -> bool {
        self.len & IS_WIDE_CONTINUATION != 0
    }

    fn set_wide(&mut self, wide: bool) {
        if wide {
            self.len |= IS_WIDE;
        } else {
            self.len &= !IS_WIDE;
        }
    }

    pub(crate) fn set_wide_continuation(&mut self, wide: bool) {
        if wide {
            self.len |= IS_WIDE_CONTINUATION;
        } else {
            self.len &= !IS_WIDE_CONTINUATION;
        }
    }

    pub(crate) fn attrs(&self) -> &crate::attrs::Attrs {
        &self.attrs
    }

    /// Returns the foreground color of the cell.
    #[must_use]
    pub fn fgcolor(&self) -> crate::Color {
        self.attrs.fgcolor
    }

    /// Returns the background color of the cell.
    #[must_use]
    pub fn bgcolor(&self) -> crate::Color {
        self.attrs.bgcolor
    }

    /// Returns whether the cell should be rendered with the bold text
    /// attribute.
    #[must_use]
    pub fn bold(&self) -> bool {
        self.attrs.bold()
    }

    /// Returns whether the cell should be rendered with the dim text
    /// attribute.
    #[must_use]
    pub fn dim(&self) -> bool {
        self.attrs.dim()
    }

    /// Returns whether the cell should be rendered with the italic text
    /// attribute.
    #[must_use]
    pub fn italic(&self) -> bool {
        self.attrs.italic()
    }

    /// Returns whether the cell should be rendered with the underlined text
    /// attribute.
    #[must_use]
    pub fn underline(&self) -> bool {
        self.attrs.underline()
    }

    /// ECMA-48 SGR 5/6: blinking text.
    pub fn blink(&self) -> bool {
        self.attrs.blink()
    }
    /// ECMA-48 SGR 6: rapidly blinking text.
    pub fn rapid_blink(&self) -> bool {
        self.attrs.rapid_blink()
    }
    /// ECMA-48 SGR 21: doubly underlined text.
    pub fn double_underline(&self) -> bool {
        self.attrs.double_underline()
    }
    /// ECMA-48 SGR 8: concealed text; the underlying contents are retained.
    pub fn conceal(&self) -> bool {
        self.attrs.conceal()
    }
    /// ECMA-48 SGR 9: crossed-out text.
    pub fn strike(&self) -> bool {
        self.attrs.strike()
    }

    /// Returns whether the cell should be rendered with the inverse text
    /// attribute.
    #[must_use]
    pub fn inverse(&self) -> bool {
        self.attrs.inverse()
    }
}
