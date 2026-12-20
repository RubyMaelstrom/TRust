//! The protocol-agnostic document model the browser view renders.
//!
//! Gopher menus, gopher text files, and gemtext all parse into a `Doc`:
//! a flat list of styled lines, some carrying links. The gopherus-style
//! navigation, wrapping, and history code operate on this model only and
//! never need to know which protocol produced it.

use std::fmt;

use crate::gemini::GeminiUrl;
use crate::gopher::GopherUrl;

/// A followable (or at least displayable) link target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    Gopher(GopherUrl),
    Gemini(GeminiUrl),
    /// HTTP(S) or local `file:` document/resource URLs. Both use the shared
    /// HTML, MIME, image, and download pipeline after transport dispatch.
    Http(url::Url),
    /// finger:// or whois:// one-shot queries.
    OneShot(crate::oneshot::OneShotUrl),
    /// RFC 2229 DEFINE/MATCH queries and dictionary discovery.
    Dict(crate::dict::Target),
    /// A VT terminal connection. This remains a cell protocol even though
    /// HTML layout is pixel-native.
    Telnet {
        host: String,
        port: u16,
        tls: bool,
    },
    /// An HTML form control: indices into the document's `forms`.
    Form {
        form: usize,
        field: usize,
    },
    /// A clickable element on a living JS page: the arena NodeId to
    /// dispatch a click to, plus the original href (empty for buttons)
    /// for the status hint and navigation fallback.
    JsClick {
        node: usize,
        href: String,
    },
    /// A media representation (a `<video>`/`<audio>` element): following it
    /// hands this URL to mpv. For an inline-playable element it is the direct
    /// media file; for an MSE/blob stream with no `src`/`<source>` (Twitch,
    /// YouTube, any modern player) it is the PAGE URL, which yt-dlp resolves.
    /// The terminal can't play video, so this representation IS the "play in
    /// mpv" affordance shown where the video would be.
    Media(url::Url),
    /// A scheme we don't speak (mailto, irc, ...) — shown, not followed.
    External(String),
}

impl Link {
    pub(crate) fn retained_memory(&self) -> (usize, bool) {
        match self {
            Link::Gopher(url) => (
                url.host
                    .capacity()
                    .saturating_add(url.selector.capacity())
                    .saturating_add(url.query.as_ref().map_or(0, Vec::capacity))
                    .saturating_add(url.gopher_plus.as_ref().map_or(0, Vec::capacity))
                    .saturating_add(url.ask.as_ref().map_or(0, crate::gopher::AskData::len)),
                false,
            ),
            Link::Gemini(url) => (
                url.host.capacity().saturating_add(url.path.capacity()),
                false,
            ),
            Link::Http(url) | Link::Media(url) => (url.as_str().len(), !url.as_str().is_empty()),
            Link::OneShot(url) => (
                url.host.capacity().saturating_add(url.query.capacity()),
                false,
            ),
            Link::Dict(url) => (
                url.host.capacity()
                    + url.word.capacity()
                    + url.database.capacity()
                    + url.strategy.capacity(),
                false,
            ),
            Link::Telnet { host, .. } => (host.capacity(), false),
            Link::JsClick { href, .. } => (href.capacity(), false),
            Link::External(url) => (url.capacity(), false),
            Link::Form { .. } => (0, false),
        }
    }
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Link::Gopher(url) => url.fmt(f),
            Link::Gemini(url) => url.fmt(f),
            Link::Http(url) => url.fmt(f),
            Link::OneShot(url) => url.fmt(f),
            Link::Dict(url) => url.fmt(f),
            Link::Telnet { host, port, tls } => write!(
                f,
                "{}://{}:{port}",
                if *tls { "telnets" } else { "telnet" },
                if host.contains(':') && !host.starts_with('[') {
                    format!("[{host}]")
                } else {
                    host.clone()
                }
            ),
            Link::Form { .. } => f.write_str("form control"),
            Link::JsClick { href, .. } if !href.is_empty() => f.write_str(href),
            Link::JsClick { .. } => f.write_str("page script"),
            Link::Media(url) => write!(f, "▶ {url}"),
            Link::External(url) => f.write_str(url),
        }
    }
}

/// How an HTML form submits: HTML #attr-fs-method's states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormMethod {
    Get,
    Post,
    /// The form closes its nearest ancestor `dialog` and never navigates.
    Dialog,
}

impl FormMethod {
    /// HTML #attr-fs-method: an enumerated attribute (ASCII
    /// case-insensitive) whose missing and invalid value default is GET.
    pub fn from_attribute(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some(value) if value.eq_ignore_ascii_case("post") => Self::Post,
            Some(value) if value.eq_ignore_ascii_case("dialog") => Self::Dialog,
            _ => Self::Get,
        }
    }
}

/// HTML #attr-fs-enctype: an enumerated attribute whose missing and
/// invalid value default is `application/x-www-form-urlencoded`.
pub fn form_enctype(value: Option<&str>) -> String {
    value
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| matches!(value.as_str(), "multipart/form-data" | "text/plain"))
        .unwrap_or_else(|| String::from(crate::js::FORM_URLENCODED))
}

/// HTML #concept-submit-button and #attributes-for-form-submission: a
/// submit button's `formaction`, `formenctype`, `formmethod`,
/// `formnovalidate` and `formtarget` attributes, which override its form
/// owner's `action`, `enctype`, `method`, `novalidate` and `target` when it
/// is the submitter (`None` where the attribute is absent).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubmitButton {
    /// The encoding-parsed `formaction`: `Some(None)` when it failed to
    /// parse, which makes a submission from this button do nothing.
    pub action: Option<Option<url::Url>>,
    pub enctype: Option<String>,
    pub method: Option<FormMethod>,
    pub no_validate: bool,
    pub target: Option<String>,
    /// HTML #concept-fe-optional-value: the `value` attribute, which a
    /// dialog-method submission returns.
    pub optional_value: Option<String>,
    /// An `input` in the Image Button state: as the submitter it
    /// contributes its selected coordinate, (0, 0) when activated without a
    /// pointing device (#concept-input-type-image-coordinate).
    pub image: bool,
}

/// HTML #the-select-element: a select's list of options as a frontend's
/// drop-down box or list box presents them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectControl {
    /// The live page renders and handles the base-appearance option
    /// boxes. A native picker here would intercept the same gesture.
    pub custom_picker: bool,
    /// HTML #attr-select-multiple.
    pub multiple: bool,
    /// HTML #concept-select-size: the display size.
    pub size: usize,
    /// HTML #concept-fe-disabled: a disabled select is not mutable.
    pub disabled: bool,
    pub options: Vec<SelectOption>,
}

/// One option of a select's list of options (HTML #the-option-element).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectOption {
    /// HTML #concept-option-label.
    pub label: String,
    /// HTML #concept-option-value.
    pub value: String,
    /// HTML #concept-option-disabled.
    pub disabled: bool,
    /// HTML #concept-option-selectedness.
    pub selected: bool,
    /// Initial selectedness after the parser has settled the option list.
    pub initially_selected: bool,
    /// The label of the optgroup holding the option (#the-optgroup-element).
    pub group: Option<String>,
    /// The option's node in the living page.
    pub live_node: Option<usize>,
}

impl SelectControl {
    /// HTML #concept-select-pick for a single select, or #concept-select-toggle
    /// for a multiple one, applied to this model of the options: `None` when
    /// the user may not change that option.
    pub fn pick(&mut self, index: usize) -> Option<()> {
        if self.disabled || self.options.get(index)?.disabled {
            return None;
        }
        if self.multiple {
            let option = &mut self.options[index];
            option.selected = !option.selected;
        } else {
            for (i, option) in self.options.iter_mut().enumerate() {
                option.selected = i == index;
            }
        }
        Some(())
    }

    /// The first selected option (HTML #dom-select-selectedindex).
    pub fn selected_index(&self) -> Option<usize> {
        self.options.iter().position(|option| option.selected)
    }

    fn selected_option(&self) -> Option<&SelectOption> {
        self.options.iter().find(|option| option.selected)
    }

    /// HTML #dom-select-value: the first selected option's value, or empty.
    pub(crate) fn value(&self) -> &str {
        self.selected_option().map_or("", |option| &option.value)
    }

    /// HTML #concept-option-label. Assistive technology needs the
    /// displayed labels, including multiple choices and static edits.
    pub fn selected_labels(&self, value: &str) -> String {
        let mut labels = String::new();
        for (_, option) in self.selected_options(value) {
            if !labels.is_empty() {
                labels.push(' ');
            }
            labels.push_str(&option.label);
        }
        labels
    }

    pub(crate) fn selected_options(
        &self,
        value: &str,
    ) -> impl Iterator<Item = (usize, &SelectOption)> {
        // Older callers of the static single-select model edit its value
        // directly. Treat a changed scalar as the HTML value setter.
        let override_index =
            (!self.multiple && value != self.value()).then(|| self.option_index_by_value(value));
        self.options
            .iter()
            .enumerate()
            .filter(move |(index, option)| {
                override_index.map_or(option.selected, |chosen| chosen == Some(*index))
            })
    }

    fn option_index_by_value(&self, value: &str) -> Option<usize> {
        self.options.iter().position(|option| option.value == value)
    }

    /// A script-disabled page is re-parsed for layout. Restore selectedness
    /// by option identity because several options can share one value.
    pub(crate) fn restore_static_selection(&mut self, old: &Self, old_value: &str) {
        if self.multiple != old.multiple
            || self.size != old.size
            || self.disabled != old.disabled
            || self.options.len() != old.options.len()
            || self.options.iter().zip(&old.options).any(|(new, old)| {
                new.label != old.label
                    || new.value != old.value
                    || new.group != old.group
                    || new.disabled != old.disabled
                    || new.live_node != old.live_node
            })
        {
            return;
        }
        if old_value != old.value() {
            // The terminal menu edits the scalar value. HTML #dom-select-value
            // selects the first matching option when setting that value.
            let index = self.option_index_by_value(old_value);
            for (i, option) in self.options.iter_mut().enumerate() {
                option.selected = index == Some(i);
            }
        } else {
            for (new, old) in self.options.iter_mut().zip(&old.options) {
                new.selected = old.selected;
            }
        }
    }
}

/// What a submission from one submitter does (HTML #form-submission-algorithm).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Submission {
    pub method: FormMethod,
    /// The parsed action URL.
    pub action: url::Url,
    pub enctype: String,
    /// HTML #get-an-element's-target given the form owner and `formtarget`.
    pub target: String,
    /// HTML #concept-fs-novalidate.
    pub no_validate: bool,
    /// The result a dialog-method submission closes its dialog with.
    pub dialog_result: Option<String>,
}

/// What sort of control a form field is, and how Enter acts on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldKind {
    /// text/search/email/... — edited through the input prompt.
    Text,
    /// Date, month, week, time, local date and time, or a color well.
    Picker,
    /// Numeric input; edited like a single-line text control and rendered
    /// with the user agent's spinbox affordance when graphical.
    Number,
    /// Numeric input presented as a slider (HTML #range-state-(type=range)).
    Range(RangeControl),
    /// Edited like Text but the value renders masked.
    Password,
    /// Submitted but never rendered.
    Hidden,
    Textarea,
    /// Enter toggles.
    Checkbox,
    /// Enter picks it within its name group.
    Radio,
    /// (label, value) options; Enter cycles through them.
    Select(Vec<(String, String)>),
    /// Enter submits the form.
    Submit,
    /// Script/native button with no automatic submit behavior.
    Button,
    /// Restores controls to their markup defaults.
    Reset,
    /// A File Upload control (HTML #file-upload-state): activation shows the
    /// file picker. `label` summarizes the selected files.
    File(FileControl),
}

/// The current authored constraints of a range control. The `value` attribute
/// supplies the step base when min is absent, independently of the live value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RangeControl {
    min: Option<String>,
    max: Option<String>,
    step: Option<String>,
    value_base: Option<String>,
}

/// A native slider action. Fractional drags may update repeatedly before the
/// interaction commits. Keyboard stepping uses HTML's focus-update rules.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RangeEdit {
    SetFraction(f64),
    SetValue(f64),
    Step(i32),
    SetEndpoint { high: bool },
    CancelDrag { serial: u32 },
}

impl RangeEdit {
    /// The primary-axis arrows track the orientation and direction of the
    /// slider. The perpendicular arrows also perform a single step.
    pub fn for_key(key: &str, vertical: bool, reversed: bool) -> Option<Self> {
        let right = if !vertical && reversed { -1 } else { 1 };
        let up = if vertical && !reversed { -1 } else { 1 };
        Some(match key {
            "ArrowLeft" => Self::Step(-right),
            "ArrowRight" => Self::Step(right),
            "ArrowUp" => Self::Step(up),
            "ArrowDown" => Self::Step(-up),
            "PageUp" => Self::Step(10),
            "PageDown" => Self::Step(-10),
            "Home" => Self::SetEndpoint { high: false },
            "End" => Self::SetEndpoint { high: true },
            _ => return None,
        })
    }
}

impl RangeControl {
    pub(crate) fn new(
        min: Option<&str>,
        max: Option<&str>,
        step: Option<&str>,
        value_base: Option<&str>,
    ) -> Self {
        Self {
            min: min.map(str::to_owned),
            max: max.map(str::to_owned),
            step: step.map(str::to_owned),
            value_base: value_base.map(str::to_owned),
        }
    }

    fn constraints(&self) -> crate::input::NumericInput {
        crate::input::NumericInput::new(
            crate::input::NumericType::Range,
            self.min.as_deref(),
            self.max.as_deref(),
            self.step.as_deref(),
            self.value_base.as_deref(),
        )
    }

    pub fn min(&self) -> f64 {
        self.constraints().min.unwrap()
    }

    pub fn max(&self) -> f64 {
        self.constraints().max.unwrap()
    }

    pub fn fraction(&self, value: &str) -> f64 {
        let constraints = self.constraints();
        let min = constraints.min.unwrap();
        let max = constraints.max.unwrap();
        if max <= min {
            return 0.0;
        }
        let value = constraints.kind.parse(value).unwrap_or(min).clamp(min, max);
        Self::unit_fraction(value, min, max)
    }

    pub(crate) fn unit_fraction(value: f64, min: f64, max: f64) -> f64 {
        if max <= min {
            return 0.;
        }
        let width = max - min;
        if width.is_finite() {
            (value - min) / width
        } else {
            (value * 0.5 - min * 0.5) / (max * 0.5 - min * 0.5)
        }
    }

    pub(crate) fn sanitize(&self, value: &str) -> String {
        self.constraints().sanitize(value)
    }

    pub fn edited_value(&self, current: &str, edit: RangeEdit) -> Option<String> {
        self.constraints().edit_range(current, edit)
    }
}

/// A File Upload control's picker hints and, for a page without a live script
/// realm (`set js off`), the files the frontend's picker selected for it. A
/// live page keeps its selection in the page realm instead.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileControl {
    /// HTML #attr-input-accept.
    pub accept: String,
    pub multiple: bool,
    /// File and Directory Entries API `webkitdirectory`.
    pub directory: bool,
    pub files: Vec<crate::file_select::SelectedFile>,
}

/// Numeric constraints copied from a `type=number` control's attributes.
/// Form submission still carries the value as the control's string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NumberConstraints {
    pub min: Option<String>,
    pub max: Option<String>,
    /// `None` means the HTML default step (1); `step_any` represents
    /// `step=any`.
    pub step: Option<String>,
    pub step_any: bool,
    /// Content attribute, not the live edited value (HTML step base).
    pub value_base: Option<String>,
    pub mutable: bool,
    pub spin_buttons: bool,
    /// Incomplete user text is visible, while the submitted value is empty.
    pub editing: Option<String>,
}

impl NumberConstraints {
    /// Apply the numeric input stepping direction and bounds for a native
    /// spinbox default action.
    pub fn stepped_value(&self, current: &str, direction: i8) -> Option<String> {
        if direction == 0 || !self.mutable {
            return None;
        }
        crate::input::NumericInput::new(
            crate::input::NumericType::Number,
            self.min.as_deref(),
            self.max.as_deref(),
            if self.step_any {
                Some("any")
            } else {
                self.step.as_deref()
            },
            self.value_base.as_deref(),
        )
        .stepped(current, direction < 0, 1)
        .ok()
        .flatten()
        .filter(|v| v != current)
    }
}

/// One control in an HTML form, in document order.
/// HTML text-control selection, in UTF-16 code units. Negative direction is
/// backward, positive is forward, and zero is the platform's "none" direction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub struct ControlSelection {
    pub start: u32,
    pub end: u32,
    pub direction: i8,
}

/// A text editor displays the Unicode form of internationalized domain
/// labels. The form's value and submitted entry remain ASCII domains.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmailControl {
    pub multiple: bool,
    display: Option<String>,
}

impl EmailControl {
    pub(crate) fn new(value: &str, multiple: bool) -> Self {
        Self {
            multiple,
            display: crate::input::email_display(value, multiple),
        }
    }
}

/// HTML #checkbox-state-(type=checkbox). Presentation is independent
/// of the checkedness used by activation, validation and submission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CheckboxAppearance {
    #[default]
    Plain,
    Mixed,
    Switch,
}

/// Extra HTML entry-list state needed by a control without a live DOM.
/// Kept off the ordinary field allocation. Auto direction follows the
/// current editor value, including edits made after extraction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldEntry {
    pub hard_wrap: Option<std::num::NonZeroU32>,
    pub dirname: Option<DirectionEntry>,
    pub in_datalist: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectionEntry {
    pub name: String,
    /// None indicates an explicit dir=auto on the control.
    pub fixed_rtl: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub value: String,
    /// Checkbox / radio state.
    pub checked: bool,
    pub checkbox_appearance: CheckboxAppearance,
    /// Markup state restored by the HTML reset algorithm.
    pub default_value: String,
    pub default_checked: bool,
    /// Placeholder text (editable fields) or button label (submits).
    pub label: String,
    pub kind: FieldKind,
    pub number: Option<NumberConstraints>,
    pub email: Option<Box<EmailControl>>,
    pub selection: Option<ControlSelection>,
    /// Original DOM node id inside the living page actor, when this
    /// field came from a live JS render.
    pub live_node: Option<usize>,
    /// Whether readonly applies to this control in its current state.
    pub read_only: bool,
    /// Whether the static editor has changed the value since reset.
    pub user_edited: bool,
    pub entry: Option<Box<FieldEntry>>,
    /// A submit button's form submission attributes.
    pub submit: Option<Box<SubmitButton>>,
    /// Input-specific constraints and shared datalist suggestions, if any.
    pub picker: Option<std::sync::Arc<crate::input_picker::Definition>>,
    /// A select's options.
    pub select: Option<Box<SelectControl>>,
    /// HTML #concept-fe-disabled: a disabled control is not submitted.
    pub disabled: bool,
}

impl Field {
    pub fn editing_value(&self) -> &str {
        if let Some(display) = self.email.as_ref().and_then(|c| c.display.as_deref()) {
            return display;
        }
        self.number
            .as_ref()
            .and_then(|n| n.editing.as_deref())
            .unwrap_or(&self.value)
    }

    pub fn set_editing_value(&mut self, value: String) {
        if self.disabled || self.read_only {
            return;
        }
        self.user_edited |= self.editing_value() != value;
        if let Some(email) = &mut self.email {
            self.value = crate::input::sanitize_address(
                "email",
                &value.replace(['\n', '\r'], ""),
                email.multiple,
            );
            email.display = crate::input::email_display(&self.value, email.multiple);
            return;
        }
        if let Some(number) = &mut self.number {
            if !number.mutable {
                return;
            }
            if !value.is_empty() && !crate::input::valid_number(&value) {
                number.editing = Some(value);
                self.value.clear();
                return;
            }
            number.editing = None;
        }
        self.value = value;
    }
    /// HTML #attr-input-placeholder and #attr-textarea-placeholder: an
    /// editable field presents its placeholder hint, carried in `label`,
    /// while its value is empty.
    pub fn shows_placeholder(&self) -> bool {
        matches!(
            self.kind,
            FieldKind::Text | FieldKind::Number | FieldKind::Password | FieldKind::Textarea
        ) && self.editing_value().is_empty()
            && !self.label.is_empty()
    }

    fn select_label<'a>(&'a self, options: &'a [(String, String)]) -> &'a str {
        if let Some(select) = &self.select {
            return select
                .selected_options(&self.value)
                .next()
                .map_or("", |(_, option)| &option.label);
        }
        options
            .iter()
            .find(|(_, value)| *value == self.value)
            .map_or(self.value.as_str(), |(label, _)| label.as_str())
    }

    /// Text painted by a graphical user agent inside the control.
    ///
    /// HTML leaves the exact native-control appearance to the user agent, but
    /// the control's value/placeholder/label is its visual content.  Terminal
    /// delimiters such as `[` and `]` are deliberately absent here: they are
    /// an adaptation for a character-cell frontend, not DOM text and therefore
    /// must not participate in CSS layout or graphical paint.
    pub fn visual_label(&self) -> String {
        match &self.kind {
            FieldKind::Hidden | FieldKind::Range(_) => String::new(),
            FieldKind::Submit | FieldKind::Button | FieldKind::Reset => {
                if self.label.is_empty() {
                    match self.kind {
                        FieldKind::Reset => String::from("Reset"),
                        FieldKind::Button => String::from("Button"),
                        _ => String::from("Submit"),
                    }
                } else {
                    self.label.clone()
                }
            }
            // HTML Rendering §15.5.10: checkbox/radio widgets contain the
            // control itself, with no implicit label. An authored <label>
            // remains ordinary DOM content and is laid out separately.
            // HTML Rendering #the-input-element-as-a-file-upload-control: a
            // button to open the picker and the selected files' names.
            FieldKind::File(_) => format!("{FILE_BUTTON_LABEL} {}", self.label),
            FieldKind::Checkbox => match self.checkbox_appearance {
                CheckboxAppearance::Switch => String::new(),
                CheckboxAppearance::Mixed => String::from("⊟"),
                CheckboxAppearance::Plain => (if self.checked { "☑" } else { "☐" }).to_string(),
            },
            FieldKind::Radio => (if self.checked { "◉" } else { "○" }).to_string(),
            FieldKind::Select(options) => self.select_label(options).to_string(),
            FieldKind::Password if self.value.is_empty() => self.label.clone(),
            FieldKind::Password => "•".repeat(self.value.chars().count()),
            FieldKind::Picker | FieldKind::Text | FieldKind::Number | FieldKind::Textarea => {
                if !self.editing_value().is_empty() {
                    self.editing_value().to_string()
                } else {
                    self.label.clone()
                }
            }
        }
    }

    /// The widget row the browser shows for this control. Editable and
    /// select widgets lead with the value/placeholder (like a real browser),
    /// not the form field's `name` — the `name` is internal, redundant with
    /// the visible `<label>` we render, and verbose enough (e.g.
    /// `search[category_id]`) to push a row of fields onto separate lines.
    /// It survives only as a last-resort identifier when nothing else names
    /// the control.
    pub fn row_label(&self) -> String {
        let name = if self.name.is_empty() {
            self.label.as_str()
        } else {
            self.name.as_str()
        };
        match &self.kind {
            FieldKind::Hidden => String::new(),
            FieldKind::Submit | FieldKind::Button | FieldKind::Reset => {
                let label = if self.label.is_empty() {
                    match self.kind {
                        FieldKind::Reset => "Reset",
                        FieldKind::Button => "Button",
                        _ => "Submit",
                    }
                } else {
                    self.label.as_str()
                };
                format!("[ {label} ]")
            }
            FieldKind::File(_) => format!("[ {FILE_BUTTON_LABEL} ] {}", self.label),
            FieldKind::Checkbox => {
                // The name is this control's visible label here.
                let state = match self.checkbox_appearance {
                    CheckboxAppearance::Switch => {
                        if self.checked {
                            "on "
                        } else {
                            "off"
                        }
                    }
                    CheckboxAppearance::Mixed => "-",
                    CheckboxAppearance::Plain => {
                        if self.checked {
                            "x"
                        } else {
                            " "
                        }
                    }
                };
                format!("[{state}] {name}")
            }
            FieldKind::Radio => {
                let shown = if self.value.is_empty() {
                    name
                } else {
                    self.value.as_str()
                };
                format!("({}) {shown}", if self.checked { "*" } else { " " })
            }
            FieldKind::Select(options) => format!("[{} ▾]", self.select_label(options)),
            FieldKind::Range(_) => format!("[{}]", self.value),
            FieldKind::Password if self.value.is_empty() => format!("[{name}]"),
            FieldKind::Password => format!("[{}]", "•".repeat(self.value.chars().count())),
            FieldKind::Picker | FieldKind::Text | FieldKind::Number | FieldKind::Textarea => {
                // Value, else the placeholder (carried in `label`), else name.
                let shown = if !self.editing_value().is_empty() {
                    self.editing_value()
                } else if !self.label.is_empty() {
                    self.label.as_str()
                } else {
                    name
                };
                format!("[{shown}]")
            }
        }
    }
}

/// The label of a File Upload control's picker button.
pub const FILE_BUTTON_LABEL: &str = "Browse…";

/// The text a File Upload control shows for its selected files' names.
pub fn file_selection_summary(names: &[String]) -> String {
    match names {
        [] => String::from("No file selected."),
        [name] => name.clone(),
        names => format!("{} files selected.", names.len()),
    }
}

/// A parsed HTML form: where it goes and what it carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Form {
    pub method: FormMethod,
    /// The encoding-parsed action URL: the document's URL when the
    /// `action` attribute is absent or empty.
    pub action: url::Url,
    /// The `action` attribute failed to parse, so a submission that uses
    /// it does nothing (HTML #form-submission-algorithm).
    pub action_failed: bool,
    /// HTML #concept-fs-enctype: `application/x-www-form-urlencoded`,
    /// `multipart/form-data` or `text/plain`.
    pub enctype: String,
    /// HTML #get-an-element's-target with a null target: the `target`
    /// attribute, else the first `base` element's.
    pub target: String,
    /// HTML #attr-fs-novalidate.
    pub no_validate: bool,
    /// The form's nearest ancestor `dialog` element (an arena node id of the
    /// static presentation, which re-parses the same document identically).
    pub dialog: Option<usize>,
    /// A dialog-method submission closed that dialog (HTML #close-the-dialog
    /// removes its `open` attribute); re-parses keep it closed.
    pub dialog_closed: bool,
    pub fields: Vec<Field>,
    /// Original `<form>` DOM node id inside the living page actor.
    pub live_node: Option<usize>,
    /// HTML #picking-an-encoding-for-the-form: the output encoding its
    /// submission uses (accept-charset, else the document's encoding).
    pub encoding: &'static encoding_rs::Encoding,
}

/// HTML #convert-to-a-list-of-name-value-pairs: preserve an owned
/// wrapped value when there are no line breaks to normalize.
fn normalized_entry(text: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    match text {
        Cow::Borrowed(s) => crate::form_encoding::normalize_newlines(s),
        Cow::Owned(ref s) if s.contains(['\r', '\n']) => {
            Cow::Owned(crate::form_encoding::normalize_newlines(s).into_owned())
        }
        other => other,
    }
}

/// One entry of a static form's entry list (HTML #constructing-the-form-data-set).
enum EntryValue<'a> {
    Text(std::borrow::Cow<'a, str>),
    /// A selected file, or `None` for the empty File an empty control submits.
    File(Option<&'a crate::file_select::SelectedFile>),
}

impl<'a> EntryValue<'a> {
    fn into_text(self) -> std::borrow::Cow<'a, str> {
        match self {
            Self::Text(text) => text,
            Self::File(file) => file.map_or("", |file| file.name.as_str()).into(),
        }
    }
}

impl Form {
    /// HTML #concept-form-reset for a presentation with no page actor.
    /// Extraction recorded the initial state after each input's value
    /// sanitization, radio grouping and select selectedness setting.
    pub fn reset_static(&mut self) {
        for field in &mut self.fields {
            field.user_edited = false;
            field.value.clone_from(&field.default_value);
            field.checked = field.default_checked;
            if let Some(number) = &mut field.number {
                number.editing = None;
            }
            if let Some(email) = &mut field.email {
                email.display = crate::input::email_display(&field.value, email.multiple);
            }
            if let Some(select) = &mut field.select {
                for option in &mut select.options {
                    option.selected = option.initially_selected;
                }
            }
            if let FieldKind::File(control) = &mut field.kind {
                control.files.clear();
                field.label = file_selection_summary(&[]);
            }
            if let Some(selection) = &mut field.selection {
                let len =
                    u32::try_from(crate::dom::engine_code_units(&field.value)).unwrap_or(u32::MAX);
                selection.end = selection.end.min(len);
                selection.start = selection.start.min(selection.end);
            }
        }
    }

    /// HTML #form-submission-algorithm: the submitter's method, action,
    /// enctype, target and no-validate state (#concept-fs-method,
    /// #concept-fs-action, #concept-fs-enctype, #concept-fs-novalidate), a
    /// submit button's form* attributes overriding the form's own; `None`
    /// when the action URL failed to parse, so nothing is submitted.
    /// `submitter` is the submit control's field index (`None` is the form
    /// itself, as `requestSubmit()` without a submitter).
    pub fn submission(&self, submitter: Option<usize>) -> Option<Submission> {
        let button = submitter
            .and_then(|index| self.fields.get(index))
            .and_then(|field| field.submit.as_deref());
        let action = match button.and_then(|button| button.action.clone()) {
            Some(action) => action?,
            None if self.action_failed => return None,
            None => self.action.clone(),
        };
        let method = button
            .and_then(|button| button.method)
            .unwrap_or(self.method);
        Some(Submission {
            method,
            action,
            enctype: button
                .and_then(|button| button.enctype.clone())
                .unwrap_or_else(|| self.enctype.clone()),
            // HTML #get-an-element's-target: formtarget, else the form's;
            // a target holding an ASCII tab or newline and "<" is "_blank".
            target: {
                let target = button
                    .and_then(|button| button.target.clone())
                    .unwrap_or_else(|| self.target.clone());
                if target.contains(['\t', '\n', '\r']) && target.contains('<') {
                    String::from("_blank")
                } else {
                    target
                }
            },
            no_validate: button.is_some_and(|button| button.no_validate) || self.no_validate,
            // HTML #form-submission-algorithm's dialog steps: an Image
            // Button's selected coordinate, else a submit button's optional
            // value.
            dialog_result: button.and_then(|button| {
                if button.image {
                    Some(String::from("0,0"))
                } else {
                    button.optional_value.clone()
                }
            }),
        })
    }

    /// HTML #constructing-the-form-data-set over the painted controls,
    /// skipping disabled controls and descendants of a datalist.
    /// `submitter` is the index of the submit control that fired
    /// (`None` is `requestSubmit()` without a submitter).
    fn entry_list(
        &self,
        submitter: Option<usize>,
    ) -> Vec<(std::borrow::Cow<'_, str>, EntryValue<'_>)> {
        let mut entries = Vec::with_capacity(self.fields.len());
        for (i, field) in self.fields.iter().enumerate() {
            let entry = field.entry.as_deref();
            if field.disabled || entry.is_some_and(|e| e.in_datalist) {
                continue;
            }
            // HTML #constructing-the-form-data-set: an Image Button
            // submitter appends its selected coordinate as name.x and
            // name.y (or x and y without a name), (0, 0) without a pointing
            // device; it contributes nothing otherwise.
            if field.submit.as_ref().is_some_and(|button| button.image) {
                if Some(i) == submitter {
                    let (x, y) = if field.name.is_empty() {
                        (String::from("x"), String::from("y"))
                    } else {
                        let name = crate::dom::display_text(&field.name);
                        (format!("{name}.x"), format!("{name}.y"))
                    };
                    entries.push((x.into(), EntryValue::Text("0".into())));
                    entries.push((y.into(), EntryValue::Text("0".into())));
                }
                continue;
            }
            if field.name.is_empty() {
                continue;
            }
            let name = crate::dom::display_text(&field.name);
            let value = match &field.kind {
                FieldKind::Submit if Some(i) != submitter => continue,
                FieldKind::Button | FieldKind::Reset => continue,
                FieldKind::Checkbox | FieldKind::Radio if !field.checked => continue,
                // An empty selection submits one empty File.
                FieldKind::File(control) => {
                    if control.files.is_empty() {
                        entries.push((name, EntryValue::File(None)));
                    } else {
                        for file in &control.files {
                            entries.push((name.clone(), EntryValue::File(Some(file))));
                        }
                    }
                    continue;
                }
                FieldKind::Select(_) if field.select.is_some() => {
                    let select = field.select.as_deref().expect("checked");
                    for (_, option) in select
                        .selected_options(&field.value)
                        .filter(|(_, option)| !option.disabled)
                    {
                        entries.push((
                            name.clone(),
                            EntryValue::Text(crate::dom::display_text(&option.value)),
                        ));
                    }
                    continue;
                }
                FieldKind::Hidden if name.eq_ignore_ascii_case("_charset_") => {
                    self.encoding.name().into()
                }
                FieldKind::Textarea => {
                    let api = crate::form_encoding::textarea_api_value(field.value.as_str().into());
                    let columns = entry.and_then(|e| e.hard_wrap);
                    match api {
                        std::borrow::Cow::Borrowed(api) => {
                            crate::form_encoding::textarea_entry(api, columns)
                        }
                        std::borrow::Cow::Owned(api) => {
                            crate::form_encoding::textarea_entry(&api, columns)
                                .into_owned()
                                .into()
                        }
                    }
                }
                // Checkbox/radio input_value supplies "on" only for an
                // absent value attribute. An explicit empty value stays empty.
                _ => crate::dom::display_text(&field.value),
            };
            entries.push((name, EntryValue::Text(value)));
            if let Some(dir) = entry.and_then(|entry| entry.dirname.as_ref()) {
                let rtl = dir.fixed_rtl.unwrap_or_else(|| {
                    crate::dom::text_node_directionality(&field.value).unwrap_or(false)
                });
                let direction = if rtl { "rtl" } else { "ltr" };
                entries.push((
                    crate::dom::display_text(&dir.name),
                    EntryValue::Text(direction.into()),
                ));
            }
        }
        entries
    }

    /// Serialize the successful fields urlencoded in the form's encoding (URL
    /// #concept-urlencoded-serializer). Names and values first normalize
    /// newlines to CRLF and a file entry becomes its name (HTML
    /// #convert-to-a-list-of-name-value-pairs). `submitter` is the index of
    /// the submit control that fired; `None` is the HTML `requestSubmit()`
    /// no-argument case, where no submit button contributes a name/value pair.
    pub fn encode(&self, submitter: Option<usize>) -> String {
        let normalized = self
            .entry_list(submitter)
            .into_iter()
            .map(|(name, value)| (normalized_entry(name), normalized_entry(value.into_text())));
        crate::form_encoding::urlencoded_serialize(normalized, self.encoding)
    }

    /// HTML #submit-body: the entity body of a POST submission and its MIME
    /// type, encoded as the form's enctype selects — urlencoded, the
    /// `text/plain` encoding algorithm, or the `multipart/form-data` encoding
    /// algorithm (RFC 7578), which reads each selected file now and fails
    /// when one changed since it was selected (File API #snapshot-state) or
    /// the body would exceed the request body limit.
    pub fn entity_body(&self, submitter: Option<usize>) -> Result<(String, Vec<u8>), String> {
        let enctype = self
            .submission(submitter)
            .map_or_else(|| self.enctype.clone(), |submission| submission.enctype);
        match enctype.as_str() {
            "multipart/form-data" => self.multipart_body(submitter),
            // HTML #text/plain-encoding-algorithm, encoded in the form's
            // encoding (numeric character references for the unencodable).
            "text/plain" => {
                let mut body = String::new();
                for (name, value) in self.entry_list(submitter) {
                    let value = value.into_text();
                    body.push_str(&crate::form_encoding::normalize_newlines(&name));
                    body.push('=');
                    body.push_str(&crate::form_encoding::normalize_newlines(&value));
                    body.push_str("\r\n");
                }
                let body = crate::form_encoding::encode_html(&body, self.encoding).into_owned();
                Ok((String::from("text/plain"), body))
            }
            _ => Ok((
                String::from(crate::js::FORM_URLENCODED),
                self.encode(submitter).into_bytes(),
            )),
        }
    }

    fn multipart_body(&self, submitter: Option<usize>) -> Result<(String, Vec<u8>), String> {
        let mut random = [0u8; 8];
        let _ = getrandom::fill(&mut random);
        let boundary = format!(
            "----TRustFormBoundary{}",
            random
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        let escape = |text: &str| {
            text.replace('\r', "%0D")
                .replace('\n', "%0A")
                .replace('"', "%22")
        };
        let mut body = Vec::new();
        // HTML #multipart/form-data-encoding-algorithm: names, string values
        // and filenames are encoded in the form's encoding.
        let encoded =
            |text: &str| crate::form_encoding::encode_html(text, self.encoding).into_owned();
        for (name, value) in self.entry_list(submitter) {
            let name = escape(&crate::form_encoding::normalize_newlines(&name));
            body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            match value {
                EntryValue::Text(text) => {
                    body.extend_from_slice(b"Content-Disposition: form-data; name=\"");
                    body.extend_from_slice(&encoded(&name));
                    body.extend_from_slice(b"\"\r\n\r\n");
                    body.extend_from_slice(&encoded(&crate::form_encoding::normalize_newlines(
                        &text,
                    )));
                }
                EntryValue::File(file) => {
                    let (filename, mime) =
                        file.map_or(("", ""), |file| (file.name.as_str(), file.mime.as_str()));
                    let mime = if mime.is_empty() {
                        "application/octet-stream"
                    } else {
                        mime
                    };
                    body.extend_from_slice(b"Content-Disposition: form-data; name=\"");
                    body.extend_from_slice(&encoded(&name));
                    body.extend_from_slice(b"\"; filename=\"");
                    body.extend_from_slice(&encoded(&escape(filename)));
                    body.extend_from_slice(
                        format!("\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes(),
                    );
                    if let Some(file) = file {
                        let bytes = file.read().map_err(|error| error.message().to_string())?;
                        if (body.len() + bytes.len()) as u64 > crate::file_select::MAX_READ_BYTES {
                            return Err(format!(
                                "the upload is larger than the {} MiB request limit",
                                crate::file_select::MAX_READ_BYTES / (1024 * 1024)
                            ));
                        }
                        body.extend_from_slice(&bytes);
                    }
                }
            }
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        Ok((format!("multipart/form-data; boundary={boundary}"), body))
    }
}

/// Styling class of a document line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A recognized field in a human-readable registration record.
    Field,
    /// Lines added/removed in an explicitly requested reply comparison.
    Added,
    Removed,
    /// Plain document text (gopher text files, gemtext paragraphs).
    Text,
    /// Gopher menu info lines.
    Info,
    /// Gopher error items (type 3).
    Error,
    /// Gopher menu link (type 1).
    Dir,
    /// Gopher text-file link (type 0).
    Document,
    /// Gopher search link (type 7).
    Search,
    /// Any other link: binary gopher items, `h` items, foreign schemes.
    OtherLink,
    /// Gemtext `=>` link line.
    GemLink,
    /// Gemtext heading, level 1-3.
    Heading(u8),
    /// Gemtext `* ` list item.
    List,
    /// Gemtext `> ` quote.
    Quote,
    /// Gemtext preformatted block content (never wrapped).
    Pre,
}

/// One display line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocLine {
    pub kind: Kind,
    pub text: String,
    pub link: Option<Link>,
}

/// A parsed, wrapped document plus everything needed to re-parse it
/// (terminal resize re-wraps; encoding switches re-decode).
/// Doc-carried handle to the page's blob byte mirror (`js::BlobMap`).
/// Equality is Arc IDENTITY — re-parses of the same live page share one map,
/// which is all the Doc's derived `PartialEq` needs.
#[derive(Clone, Debug)]
pub struct BlobsHandle(pub crate::js::BlobMap);

impl PartialEq for BlobsHandle {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for BlobsHandle {}

/// One `loading=lazy` image retained by the presentation adapter until its
/// paint rectangle approaches the viewport. Coordinates remain CSS pixels;
/// terminal rows are converted at the scheduling boundary exactly once.
#[derive(Clone, Debug, PartialEq)]
pub struct DeferredImage {
    pub source: String,
    pub rect: crate::render::CssRect,
    /// Fixed/top-layer images are viewport-relative and therefore eligible
    /// regardless of the document scroll position.
    pub fixed: bool,
}

// Layout sanitizes every CSS rectangle to finite coordinates, so the derived
// equality is reflexive for values admitted to this presentation contract.
impl Eq for DeferredImage {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Doc {
    /// The URL this document was fetched from.
    pub url: Link,
    pub lines: Vec<DocLine>,
    /// Finger view controls and one previous reply for manual comparison.
    pub finger: Option<crate::finger::View>,
    pub gopher: Option<crate::gopher::View>,
    pub gemini: Option<crate::gemini::View>,
    /// Per-server WHOIS bytes, view controls, and one successful comparison.
    pub whois: Option<crate::whois::Page>,
    /// RDAP registration record and original JSON, independent of HTTP layout.
    pub rdap: Option<crate::rdap::Page>,
    /// DICT definitions, source selection and original reply bytes.
    pub dict: Option<crate::dict::Page>,
    /// The body bytes as fetched.
    pub raw: Vec<u8>,
    /// Width `lines` was wrapped to.
    pub wrapped_to: usize,
    /// Whether `lines` was decoded as CP437 (gopher only).
    pub cp437: bool,
    /// The gemini response meta (media type), needed to re-parse.
    pub meta: Option<String>,
    /// HTML forms on the page; `Link::Form` rows index into this. Field
    /// values are live state — re-parses must seed from it.
    pub forms: Vec<Form>,
    /// HTTP-mode 2D layout: rows of positioned items. Empty for gopher/
    /// gemini/oneshot (which use the line model and gopherus nav) and for
    /// HTTP `text/*`; populated for HTML, where the browser renders and
    /// navigates these instead of `lines`.
    pub rows: Vec<crate::layout2::Row>,
    /// Plain text from showing captions, subtitles and descriptions.
    /// The terminal's transcript view leaves the media link in place.
    pub media_transcript: Option<Box<str>>,
    /// Absolute http(s) URLs of every `<img>` on the page (HTML only), in
    /// document order. This is the complete resource-retention set, not the
    /// initial fetch list: `loading=lazy` images remain here so cache sweeping
    /// and a later viewport intersection cannot lose them.
    pub image_urls: Vec<String>,
    /// Images whose HTML lazy-loading state is eager. The app starts only this
    /// set at document commit; missing/invalid `loading` values are eager per
    /// HTML's lazy-loading attribute definition.
    pub eager_image_urls: Vec<String>,
    pub cookie_restricted_images: std::collections::HashSet<String>,
    /// Paint-space placements of deferred images. The terminal frontend uses
    /// these retained CSS-pixel rectangles to resume a lazy image when it is in
    /// or approaching the viewport, without fetching an off-screen catalog at
    /// initial page load.
    pub deferred_images: Vec<DeferredImage>,
    pub svg_images: crate::dom::FrozenSvgImages,
    /// The page's `blob:` URL byte mirror (see `js::BlobMap`), set by the app
    /// from the JS response. The image pipeline decodes `<img src="blob:…">`
    /// from it (a client-generated image — Steam's login QR); it rides the Doc
    /// into history so a frozen page's blob images still render on back.
    pub blobs: Option<BlobsHandle>,
    /// The Document environment outlives an idle JavaScript actor.
    pub service_client: Option<crate::js::DocumentClient>,
    /// The Document's policy container referrer policy (HTML #policy-containers,
    /// #meta-referrer), for the navigations the frontend starts from it. The
    /// default policy for documents of other protocols.
    pub referrer_policy: crate::referrer_policy::ReferrerPolicy,
    /// Horizontally-scrollable strips (carousels) in `rows`, with their
    /// scroll offset. Empty except for HTML pages that have one.
    pub carousels: Vec<crate::layout2::Carousel>,
    /// `position:fixed` boxes captured into the PINNED overlay layer, in
    /// viewport coordinates. The renderer draws these on top of the scrolling
    /// `rows` window at a fixed screen position (the document scrolls beneath
    /// them). Empty except for HTML pages with a pinned fixed box (a sidebar/
    /// header rail — Mastodon). See `crate::layout2::FixedItem`.
    pub fixed: Vec<crate::layout2::FixedItem>,
    /// Vertical inner-scroll viewports (`overflow-y:auto|scroll` regions) in
    /// `rows`. Each reserves blank rows in `rows` and holds its content in its
    /// own buffer (the view windows it). Empty except for HTML pages with one.
    pub regions: Vec<crate::layout2::Region>,
    /// The CLIP box `(live_node, client_h_rows, client_w_cells)` of EVERY
    /// definite-height `overflow-y:auto|scroll` box — whether it overflowed into
    /// a `Region` or its content currently fits (no region). The app pushes these
    /// to the live engine as each element's `clientHeight`/`clientWidth` (Phase 3
    /// inner scroll) so a chat's `atBottom` is correct from the first message,
    /// before its content overflows into a region. Empty except for HTML pages.
    pub scroll_clips: Vec<(usize, u16, u16)>,
    /// Independent-formatting-context boundaries that lay their content INLINE in
    /// `rows` (NOT in a region/carousel buffer) — the cache for incremental
    /// layout's general subtree splice (incremental-layout contract §14). A live
    /// `Patched{node}` whose boundary is here re-lays ONLY that subtree and
    /// splices it back into `rows` (Tier 1 in-place / Tier 2 shift), leaving the
    /// rest of the document untouched. Captured on every full HTTP render of a
    /// live page; empty otherwise.
    pub boundaries: Vec<crate::layout2::BoundaryBox>,
    /// Layout-DOM node → live actor node of its nearest enclosing hover host
    /// (the serializer's `data-trust-hover` markers, resolved at parse time —
    /// the parsed DOM doesn't survive layout, so hover targets must be mapped
    /// while it's alive). The app's hover hit-test reads an item's `node`
    /// here to learn which actor node should hear the pointer. Empty except
    /// for live HTML pages with hover listeners.
    pub hover_ids: std::collections::HashMap<crate::dom::NodeId, usize>,
    /// Fragment scroll targets: element `id` (and `<a name>`) → the FIRST
    /// `rows` index that element's box occupies, captured at parse time (the
    /// layout DOM doesn't survive into `Doc`). The app scrolls here when a
    /// `#fragment` link / URL / live hash-change targets that anchor — HTML's
    /// "scroll to the fragment". Empty for line-model docs (gopher/gemini/text).
    pub anchor_rows: std::collections::HashMap<String, usize>,
    /// HTML content revealable by in-page Find. Empty on non-HTML pages.
    pub find_content: crate::layout2::FindContent,
    /// Alpha-composited image overlap groups (layout2 architecture P8): a
    /// synthetic `x-trust-composite:` image URL → the ordered layers the app's
    /// encode pass alpha-composites into that box's single protocol. A composite
    /// `Item` in `rows`/region buffers carries the synthetic URL as its `image`;
    /// the app looks its layers up here to encode. Recomputed on every layout
    /// (never carried across re-parses, unlike `blobs`). Empty except for HTML
    /// pages with genuinely-transparent image overlaps.
    pub composites: std::collections::HashMap<String, Vec<crate::layout2::CompositeLayer>>,
}

impl Doc {
    /// Continuation rows activate their logical menu item, with one keyboard stop.
    pub fn link_owner(&self, row: usize) -> usize {
        self.gopher
            .as_ref()
            .and_then(|v| v.owners.get(row))
            .or_else(|| self.gemini.as_ref().and_then(|v| v.owners.get(row)))
            .copied()
            .unwrap_or(row)
    }
    pub fn line_link(&self, row: usize) -> Option<&Link> {
        self.lines
            .get(self.link_owner(row))
            .and_then(|line| line.link.as_ref())
    }

    pub fn registration_section(&self) -> Option<crate::registration::Section> {
        self.whois
            .as_ref()
            .map(|page| page.section)
            .or_else(|| self.rdap.as_ref().map(|page| page.section))
    }

    pub fn text_view(&self) -> Option<&crate::text_reply::View> {
        self.dict.as_ref().map(|page| &page.view).or_else(|| {
            self.whois
                .as_ref()
                .map(|page| &page.view)
                .or_else(|| self.rdap.as_ref().map(|page| &page.view))
                .or_else(|| self.finger.as_ref().map(|view| &view.controls))
                .or_else(|| self.gopher.as_ref().map(|view| &view.controls))
                .or_else(|| self.gemini.as_ref().map(|view| &view.controls))
        })
    }

    pub fn text_view_mut(&mut self) -> Option<&mut crate::text_reply::View> {
        if let Some(view) = &mut self.gemini {
            Some(&mut view.controls)
        } else if let Some(view) = &mut self.gopher {
            Some(&mut view.controls)
        } else if let Some(page) = &mut self.dict {
            Some(&mut page.view)
        } else if let Some(page) = &mut self.whois {
            Some(&mut page.view)
        } else if let Some(page) = &mut self.rdap {
            Some(&mut page.view)
        } else {
            self.finger.as_mut().map(|view| &mut view.controls)
        }
    }

    pub fn rerender_reply(&mut self, width: usize) {
        if let Some(view) = self.gemini.take() {
            *self = crate::gemini::render(
                self.url.clone(),
                self.meta.as_deref().unwrap_or("text/gemini"),
                &self.raw,
                width,
                view,
            );
        } else if let Some(view) = self.gopher.take() {
            if let Link::Gopher(url) = &self.url {
                let reply = crate::text_reply::Reply {
                    body: std::mem::take(&mut self.raw),
                    finished: !view.controls.loading,
                    notice: view.controls.notice.clone(),
                };
                *self = crate::gopher::render(url, crate::gopher::Page { reply, view }, width);
            }
        } else if let Some(page) = self.dict.take() {
            *self = crate::dict::render(page, width);
        } else if let Some(page) = self.rdap.take() {
            *self = crate::rdap::render(page, width);
        } else if let Some(page) = self.whois.take() {
            if let Link::OneShot(url) = &self.url {
                *self = crate::whois::render(url, page, width);
            }
        } else {
            crate::finger::rerender(self, width);
        }
    }

    /// A line-model document (gopher / gemini / oneshot / plain text): only
    /// `lines` is populated; the 2D-layout artifacts (`rows`, `image_urls`,
    /// `carousels`, `fixed`, `regions`, `scroll_clips`, `boundaries`) and
    /// `forms` all start empty. Protocol parsers build through this so a new
    /// HTTP/layout field defaults HERE, never in them — those parsers are meant
    /// to stay simple and never change for an HTTP-only feature.
    pub fn from_lines(
        url: Link,
        lines: Vec<DocLine>,
        raw: Vec<u8>,
        wrapped_to: usize,
        cp437: bool,
        meta: Option<String>,
    ) -> Doc {
        Doc {
            url,
            lines,
            finger: None,
            gopher: None,
            gemini: None,
            whois: None,
            rdap: None,
            dict: None,
            raw,
            wrapped_to,
            cp437,
            meta,
            forms: Vec::new(),
            rows: Vec::new(),
            image_urls: Vec::new(),
            eager_image_urls: Vec::new(),
            media_transcript: None,
            cookie_restricted_images: Default::default(),
            deferred_images: Vec::new(),
            svg_images: Default::default(),
            blobs: None,
            service_client: None,
            referrer_policy: Default::default(),
            carousels: Vec::new(),
            fixed: Vec::new(),
            regions: Vec::new(),
            scroll_clips: Vec::new(),
            boundaries: Vec::new(),
            hover_ids: std::collections::HashMap::new(),
            find_content: Default::default(),
            anchor_rows: std::collections::HashMap::new(),
            composites: std::collections::HashMap::new(),
        }
    }

    /// Whether this document uses the HTTP 2D layout (rows of items)
    /// rather than the gopher/gemini line model.
    pub fn laid_out(&self) -> bool {
        !self.rows.is_empty()
    }

    /// The page's PRINCIPAL scroll region, if any — the one a locked viewport
    /// delegates the document scroll to (`Dom::is_principal_scroller`). Its
    /// content lives in a region buffer rather than `rows`, so the terminal
    /// presents it as "the page": the main scrollbar reflects it and the
    /// page-level scroll gestures drive it. Always top-level (a nested scroller
    /// is never principal).
    pub fn principal_region(&self) -> Option<&crate::layout2::Region> {
        self.regions.iter().find(|r| r.principal)
    }

    /// Mutable access to the principal scroll region (for a page-level scroll
    /// gesture that moves it).
    pub fn principal_region_mut(&mut self) -> Option<&mut crate::layout2::Region> {
        self.regions.iter_mut().find(|r| r.principal)
    }

    /// The vertical extent for scrolling: layout rows when laid out, else
    /// document lines.
    pub fn extent(&self) -> usize {
        if self.laid_out() {
            self.rows.len()
        } else {
            self.lines.len()
        }
    }
}

/// Wrap a plain-text body (gemini `text/*`, web `text/plain`) into
/// document lines.
pub fn wrap_plain(text: &str, width: usize) -> Vec<DocLine> {
    let mut out = Vec::new();
    for line in text.lines() {
        push_wrapped(
            &mut out,
            Kind::Text,
            line.trim_end().to_string(),
            None,
            width,
        );
    }
    out
}

/// Push a display line, word-wrapping it to `width`. Continuation rows
/// keep the kind (for styling) but never the link, so only an item's
/// first row is selectable.
pub fn push_wrapped(
    out: &mut Vec<DocLine>,
    kind: Kind,
    text: String,
    link: Option<Link>,
    width: usize,
) {
    if unicode_width::UnicodeWidthStr::width(text.as_str()) <= width {
        out.push(DocLine { kind, text, link });
        return;
    }
    let mut link = link;
    for piece in textwrap::wrap(&text, width) {
        out.push(DocLine {
            kind,
            text: piece.into_owned(),
            link: link.take(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_shortcut_measures_terminal_cells_instead_of_scalar_count() {
        let mut lines = Vec::new();
        push_wrapped(&mut lines, Kind::Text, "界".repeat(8), None, 10);
        assert_eq!(lines.len(), 2);
        assert!(
            lines
                .iter()
                .all(|line| unicode_width::UnicodeWidthStr::width(line.text.as_str()) <= 10)
        );
    }

    fn field(name: &str, value: &str, kind: FieldKind) -> Field {
        Field {
            name: name.into(),
            value: value.into(),
            checked: false,
            checkbox_appearance: CheckboxAppearance::Plain,
            entry: None,
            read_only: false,
            user_edited: false,
            default_value: value.into(),
            default_checked: false,
            label: String::new(),
            kind,
            number: None,
            selection: None,
            live_node: None,
            submit: None,
            email: None,
            picker: None,
            select: None,
            disabled: false,
        }
    }

    #[test]
    fn select_controls_pick_toggle_and_submit_their_selected_options() {
        // HTML #concept-select-pick, #concept-select-toggle and
        // #constructing-the-form-data-set: a single select keeps one selected
        // option, a multiple one toggles each; disabled options and a
        // disabled select do not change; each selected, enabled option of a
        // multiple select is an entry.
        let option = |value: &str, disabled: bool, selected: bool| SelectOption {
            label: value.to_uppercase(),
            value: value.into(),
            disabled,
            selected,
            initially_selected: selected,
            group: None,
            live_node: None,
        };
        let mut single = SelectControl {
            custom_picker: false,
            multiple: false,
            size: 1,
            disabled: false,
            options: vec![
                option("a", false, true),
                option("b", false, false),
                option("c", true, false),
            ],
        };
        assert_eq!(single.pick(1), Some(()));
        assert_eq!(single.selected_index(), Some(1));
        assert!(!single.options[0].selected);
        assert_eq!(single.pick(2), None);
        let mut multiple = SelectControl {
            custom_picker: false,
            multiple: true,
            size: 4,
            disabled: false,
            options: vec![
                option("a", false, true),
                option("b", false, false),
                option("c", true, true),
            ],
        };
        assert_eq!(multiple.pick(1), Some(()));
        assert_eq!(multiple.pick(0), Some(()));
        assert_eq!(
            multiple
                .options
                .iter()
                .map(|o| o.selected)
                .collect::<Vec<_>>(),
            [false, true, true]
        );
        let mut field = field("pick", "", FieldKind::Select(Vec::new()));
        field.select = Some(Box::new(multiple.clone()));
        let form = Form {
            method: FormMethod::Get,
            action: url::Url::parse("https://example.com/").unwrap(),
            action_failed: false,
            target: String::new(),
            no_validate: false,
            dialog: None,
            dialog_closed: false,
            enctype: String::from(crate::js::FORM_URLENCODED),
            fields: vec![field],
            live_node: None,
            encoding: encoding_rs::UTF_8,
        };
        assert_eq!(form.encode(None), "pick=b");
        multiple.disabled = true;
        assert_eq!(multiple.pick(0), None);
    }

    #[test]
    fn encodes_form_submissions() {
        let mut form = Form {
            method: FormMethod::Post,
            action: url::Url::parse("https://example.com/chat").unwrap(),
            action_failed: false,
            target: String::new(),
            no_validate: false,
            dialog: None,
            dialog_closed: false,
            enctype: String::from(crate::js::FORM_URLENCODED),
            fields: vec![
                field("session", "cafe123", FieldKind::Hidden),
                field("msg", "hello there & good night", FieldKind::Text),
                field("box", "on", FieldKind::Checkbox),
                field("pick", "b", FieldKind::Radio),
                field("", "anonymous", FieldKind::Text), // nameless: skipped
                field("go", "Send", FieldKind::Submit),
                field("alt", "Other", FieldKind::Submit),
            ],
            live_node: None,
            encoding: encoding_rs::UTF_8,
        };
        // Unchecked boxes stay home; only the pressed submit is sent;
        // spaces and ampersands urlencode.
        assert_eq!(
            form.encode(Some(5)),
            "session=cafe123&msg=hello+there+%26+good+night&go=Send"
        );
        form.fields[2].checked = true;
        form.fields[3].checked = true;
        assert_eq!(
            form.encode(Some(6)),
            "session=cafe123&msg=hello+there+%26+good+night&box=on&pick=b&alt=Other"
        );
        assert_eq!(
            form.encode(None),
            "session=cafe123&msg=hello+there+%26+good+night&box=on&pick=b",
            "requestSubmit() without a submitter excludes every submit button"
        );
    }

    #[test]
    fn static_forms_encode_their_enctype_entity_bodies() {
        // HTML #submit-body with #multipart/form-data-encoding-algorithm
        // (RFC 7578; names and filenames escape CR, LF and `"`), the
        // text/plain encoding algorithm and urlencoded file names; File API
        // #snapshot-state for the chosen file.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a\"b.txt");
        std::fs::write(&path, b"one\ntwo").unwrap();
        let chosen = crate::file_select::SelectedFile::from_path(&path, String::new()).unwrap();
        let file_field = |name: &str, files| {
            field(
                name,
                "",
                FieldKind::File(FileControl {
                    files,
                    ..FileControl::default()
                }),
            )
        };
        let mut form = Form {
            method: FormMethod::Post,
            action: url::Url::parse("https://example.com/up").unwrap(),
            action_failed: false,
            target: String::new(),
            no_validate: false,
            dialog: None,
            dialog_closed: false,
            enctype: String::from("multipart/form-data"),
            fields: vec![
                field("no\nte", "x\ny", FieldKind::Text),
                file_field("up", vec![chosen]),
                file_field("none", Vec::new()),
                field("go", "Send", FieldKind::Submit),
            ],
            live_node: None,
            encoding: encoding_rs::UTF_8,
        };
        let (content_type, body) = form.entity_body(Some(3)).unwrap();
        let boundary = content_type
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap();
        assert_eq!(
            String::from_utf8(body).unwrap(),
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"no%0D%0Ate\"\r\n\r\nx\r\ny\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"up\"; filename=\"a%22b.txt\"\r\n\
                 Content-Type: text/plain\r\n\r\none\ntwo\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"none\"; filename=\"\"\r\n\
                 Content-Type: application/octet-stream\r\n\r\n\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"go\"\r\n\r\nSend\r\n\
                 --{boundary}--\r\n"
            )
        );
        form.enctype = String::from("text/plain");
        assert_eq!(
            form.entity_body(None).unwrap(),
            (
                String::from("text/plain"),
                b"no\r\nte=x\r\ny\r\nup=a\"b.txt\r\nnone=\r\n".to_vec()
            )
        );
        assert_eq!(form.encode(None), "no%0D%0Ate=x%0D%0Ay&up=a%22b.txt&none=");
        std::fs::write(&path, b"changed contents").unwrap();
        form.enctype = String::from("multipart/form-data");
        assert!(
            form.entity_body(None)
                .unwrap_err()
                .contains("changed after it was selected")
        );
    }

    #[test]
    fn encodes_form_submissions_in_the_form_encoding() {
        // HTML #picking-an-encoding-for-the-form and URL
        // #concept-urlencoded-serializer: legacy encodings, numeric character
        // references for unencodable code points, CRLF-normalized newlines.
        let form = Form {
            method: FormMethod::Get,
            action: url::Url::parse("https://example.com/q").unwrap(),
            action_failed: false,
            target: String::new(),
            no_validate: false,
            dialog: None,
            dialog_closed: false,
            fields: vec![
                field("q", "caf\u{e9} \u{3042}", FieldKind::Text),
                field("t", "a\nb\rc", FieldKind::Textarea),
            ],
            live_node: None,
            enctype: String::from(crate::js::FORM_URLENCODED),
            encoding: encoding_rs::WINDOWS_1252,
        };
        assert_eq!(
            form.encode(None),
            "q=caf%E9+%26%2312354%3B&t=a%0D%0Ab%0D%0Ac"
        );
        let shift_jis = Form {
            encoding: encoding_rs::SHIFT_JIS,
            ..form
        };
        assert_eq!(
            shift_jis.encode(None),
            "q=caf%26%23233%3B+%82%A0&t=a%0D%0Ab%0D%0Ac"
        );
    }

    #[test]
    fn number_constraints_follow_step_and_bounds() {
        let constraints = NumberConstraints {
            min: Some(String::from("0")),
            max: Some(String::from("5")),
            step: Some(String::from("0.5")),
            step_any: false,
            value_base: None,
            mutable: true,
            spin_buttons: true,
            editing: None,
        };
        assert_eq!(constraints.stepped_value("", 1).as_deref(), Some("0.5"));
        assert_eq!(constraints.stepped_value("0.25", 1).as_deref(), Some("0.5"));
        assert_eq!(constraints.stepped_value("0.25", -1).as_deref(), Some("0"));
        assert_eq!(constraints.stepped_value("5", 1), None);
    }

    #[test]
    fn renders_field_widgets() {
        assert_eq!(
            field("msg", "", FieldKind::Text).row_label(),
            "[msg]",
            "empty value, no placeholder falls back to the name"
        );
        let mut f = field("pw", "secret", FieldKind::Password);
        assert_eq!(f.row_label(), "[••••••]");
        f = field("box", "", FieldKind::Checkbox);
        assert_eq!(f.row_label(), "[ ] box");
        f.checked = true;
        assert_eq!(f.row_label(), "[x] box");
    }
}
