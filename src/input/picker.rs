//! Value pickers for HTML inputs and suggestions. HTML c4aab9ee
//! #show-the-picker,-if-applicable, #concept-input-list and
//! #common-input-element-events. The draft stays in browser UI until an
//! explicit commit. Every frontend uses the same constraints and actions.

use super::{
    DAY, NumericInput, NumericType, civil_from_days, days_from_civil, format_time, valid_number,
};
use crate::dom::{Dom, NodeId, color_well};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use unicode_casefold::UnicodeCaseFold as _;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub node: NodeId,
    pub value: String,
    pub label: String,
    pub disabled: bool,
    pub selected: bool,
    search: String,
}

impl Suggestion {
    fn from_option(dom: &Dom, node: NodeId, select: bool) -> Option<Self> {
        let disabled = dom.option_is_disabled(node);
        if disabled && !select {
            return None;
        }
        let (label, value) = dom.option_label_value(node);
        if value.is_empty() && !select {
            return None;
        }
        let search = if label == value {
            folded(&value)
        } else {
            folded(&format!("{label}\n{value}"))
        };
        Some(Self {
            node,
            label,
            value,
            search,
            disabled,
            selected: select && dom.option_selectedness(node),
        })
    }
}

fn folded(text: &str) -> String {
    icu_normalizer::ComposingNormalizer::new_nfkc()
        .normalize(text)
        .as_ref()
        .case_fold()
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Definition {
    pub input_type: String,
    pub mutable: bool,
    pub multiple: bool,
    pub suggestions: Arc<[Suggestion]>,
    min: Option<String>,
    max: Option<String>,
    step: Option<String>,
    base: Option<String>,
    alpha: bool,
    space: color_well::ColorSpace,
}

/// Collect once per form extraction. Repeated list references share both
/// options and their search keys. Ordinary inputs do no catalogue work.
#[derive(Default)]
pub(crate) struct Catalog {
    ids: FxHashMap<NodeId, FxHashMap<String, NodeId>>,
    lists: FxHashMap<NodeId, Arc<[Suggestion]>>,
}

impl Catalog {
    fn list(&mut self, dom: &Dom, id: NodeId) -> Option<Arc<[Suggestion]>> {
        let name = dom.attr(id, "list")?;
        if name.is_empty() {
            return None;
        }
        let root = dom.tree_scope(id);
        // The first element with this id decides, even if a different
        // element bearing the same id is the datalist.
        let ids = self.ids.entry(root).or_insert_with(|| {
            let mut ids = FxHashMap::default();
            for node in dom.descendants(root) {
                if let Some(key) = dom.attr(node, "id") {
                    ids.entry(key.to_owned()).or_insert(node);
                }
            }
            ids
        });
        let &list = ids.get(name)?;
        if dom.tag_name(list) != Some("datalist") || !dom.is_html_element(list) {
            return None;
        }
        Some(
            self.lists
                .entry(list)
                .or_insert_with(|| {
                    dom.descendants(list)
                        .filter(|&n| dom.tag_name(n) == Some("option") && dom.is_html_element(n))
                        .filter_map(|n| Suggestion::from_option(dom, n, false))
                        .collect()
                })
                .clone(),
        )
    }

    pub(crate) fn definition(&mut self, dom: &Dom, id: NodeId) -> Option<Arc<Definition>> {
        if dom.tag_name(id) != Some("input") {
            return None;
        }
        let ty = dom.input_type(id);
        let needs_list = match ty.as_str() {
            "date" | "month" | "week" | "time" | "datetime-local" | "color" => false,
            "text" | "search" | "url" | "tel" | "email" | "number" | "range" => true,
            _ => return None,
        };
        let list = self.list(dom, id);
        if needs_list && list.is_none() {
            return None;
        }
        let attr = |name| dom.attr(id, name).map(str::to_owned);
        Some(Arc::new(Definition {
            mutable: dom.input_mutable(id),
            multiple: ty == "email" && dom.attr(id, "multiple").is_some(),
            input_type: ty,
            suggestions: list.unwrap_or_default(),
            min: attr("min"),
            max: attr("max"),
            step: attr("step"),
            base: attr("value"),
            alpha: dom.attr(id, "alpha").is_some(),
            space: color_well::ColorSpace::from_attribute(dom.attr(id, "colorspace")),
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// The living input receives the choice through the page actor.
    Live(NodeId),
    /// A script-free form belongs to the current document.
    Field { form: usize, field: usize },
}

#[derive(Clone, Debug)]
pub struct Request {
    pub target: Target,
    pub definition: Arc<Definition>,
    pub value: String,
    /// UTF-16 caret offset for replacing a single address in a list.
    pub caret: Option<u32>,
}

impl Request {
    pub(crate) fn from_dom(dom: &Dom, node: NodeId) -> Option<Self> {
        if !dom.is_valid(node) || !dom.is_html_element(node) || !dom.is_connected(node) {
            return None;
        }
        let (definition, value) = if dom.tag_name(node) == Some("select") {
            let suggestions: Arc<[Suggestion]> = dom
                .select_options(node)
                .into_iter()
                .filter_map(|n| Suggestion::from_option(dom, n, true))
                .collect();
            let value = suggestions
                .iter()
                .find(|o| o.selected)
                .map(|o| o.value.clone())
                .unwrap_or_default();
            let def = Definition {
                input_type: "select".into(),
                mutable: !dom.actually_disabled(node, "select"),
                multiple: dom.attr(node, "multiple").is_some(),
                suggestions,
                min: None,
                max: None,
                step: None,
                base: None,
                alpha: false,
                space: color_well::ColorSpace::LimitedSrgb,
            };
            (Arc::new(def), value)
        } else {
            (
                Catalog::default().definition(dom, node)?,
                dom.input_value(node),
            )
        };
        if !definition.mutable {
            return None;
        }
        Some(Self {
            target: Target::Live(node),
            definition,
            value,
            caret: dom.control_selection(node).map(|s| s.end),
        })
    }

    /// Re-read a live picker at commit, because page tasks can mutate
    /// input constraints, replace options or remove a control while open.
    pub(crate) fn accepts(&self, choice: &Choice) -> bool {
        let def = &self.definition;
        if !def.mutable {
            return false;
        }
        match choice {
            Choice::Input {
                input_type,
                value,
                suggestion,
            } => {
                input_type != "select"
                    && input_type == &def.input_type
                    && def.normalize(value).as_ref() == Some(value)
                    && suggestion.as_ref().is_none_or(|(id, original)| {
                        def.suggestions
                            .iter()
                            .any(|o| o.node == *id && o.value == *original && !o.disabled)
                    })
            }
            Choice::Select { option, toggle } => {
                def.input_type == "select"
                    && *toggle == def.multiple
                    && def
                        .suggestions
                        .iter()
                        .any(|o| o.node == *option && !o.disabled)
            }
        }
    }

    pub fn from_field(control: &crate::doc::Field, form: usize, field: usize) -> Option<Self> {
        let definition = control.picker.clone()?;
        if control.disabled || !definition.mutable {
            return None;
        }
        Some(Self {
            target: Target::Field { form, field },
            definition,
            value: control.value.clone(),
            caret: control.selection.map(|s| s.end),
        })
    }
}

impl Definition {
    pub fn specialized(&self) -> bool {
        matches!(
            self.input_type.as_str(),
            "date" | "month" | "week" | "time" | "datetime-local" | "color"
        )
    }
    pub fn is_color(&self) -> bool {
        self.input_type == "color"
    }
    fn numeric(&self) -> Option<NumericInput> {
        Some(NumericInput::new(
            NumericType::from_type(&self.input_type)?,
            self.min.as_deref(),
            self.max.as_deref(),
            self.step.as_deref(),
            self.base.as_deref(),
        ))
    }
    fn normalize(&self, text: &str) -> Option<String> {
        if self.is_color() {
            return color_well::choice(text, self.alpha, self.space);
        }
        if text.is_empty() {
            return (self.input_type != "range").then(String::new);
        }
        if let Some(config) = self.numeric() {
            if matches!(config.kind, NumericType::Number | NumericType::Range)
                && !valid_number(text)
            {
                return None;
            }
            let n = config.kind.parse(text)?;
            if config.outside(n) || config.mismatch(n) {
                return None;
            }
            return Some(config.sanitize(text));
        }
        let text = text.replace(['\n', '\r'], "");
        Some(if matches!(self.input_type.as_str(), "url" | "email") {
            super::sanitize_address(&self.input_type, &text, self.multiple)
        } else {
            text
        })
    }
    pub fn color_sample(&self, text: &str) -> Option<[u8; 4]> {
        self.is_color()
            .then(|| color_well::sample(text, self.alpha, color_well::ColorSpace::LimitedSrgb))
            .flatten()
    }
    pub fn tick_values(&self) -> impl Iterator<Item = f64> + '_ {
        let config = self.numeric();
        self.suggestions
            .iter()
            .filter(|o| valid_number(&o.value))
            .filter_map(|o| super::parse_number(&o.value))
            .filter(move |&n| config.is_some_and(|c| !c.outside(n) && !c.mismatch(n)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Input {
        input_type: String,
        value: String,
        suggestion: Option<(NodeId, String)>,
    },
    Select {
        option: NodeId,
        toggle: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Continue,
    Cancel,
    Commit(Choice),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Label,
    Edit,
    Cancel,
    Clear,
    Apply,
    Browse(i64),
    Date(i64),
    AdjustTime(i64),
    Preset(&'static str),
    Channel(usize, i16),
    Suggest(usize),
    Page(i32),
    Suggestions,
    Append,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub label: String,
    pub action: Action,
    pub enabled: bool,
    pub selected: bool,
    pub preview: Option<[u8; 4]>,
}

impl Entry {
    fn new(label: impl Into<String>, action: Action) -> Self {
        Self {
            label: label.into(),
            action,
            enabled: action != Action::Label,
            selected: false,
            preview: None,
        }
    }
    fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
    fn sample(mut self, sample: Option<[u8; 4]>) -> Self {
        self.preview = sample;
        self
    }
}

const PAGE: usize = 6;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MIN_DAY: i64 = -719162; // 0001-01-01
const MAX_DAY: i64 = 100_000_000;
const HOUR: i64 = 3_600_000;
const MINUTE: i64 = 60_000;

/// A single, browser-owned dialog. Paint and hit testing consume the same
/// rows. Refilter only on user edits, never on a frame tick.
pub struct Picker {
    pub request: Request,
    pub rows: Vec<Vec<Entry>>,
    pub focus: Action,
    draft: String,
    replace: bool,
    month: i64, // months since January 1970
    list: bool,
    matches: Vec<usize>,
    page: usize,
    append: bool,
}

impl Picker {
    pub fn new(request: Request) -> Self {
        let def = &request.definition;
        let list = !def.specialized();
        let select = def.input_type == "select";
        let draft = if select {
            String::new()
        } else {
            request.value.clone()
        };
        let mut picker = Self {
            request,
            rows: vec![],
            focus: Action::Edit,
            draft,
            replace: true,
            month: 0,
            list,
            matches: vec![],
            page: 0,
            append: false,
        };
        picker.month = picker.initial_month();
        picker.filter();
        if select
            && let Some(pos) = picker.matches.iter().position(|&i| {
                picker.def().suggestions[i].selected && !picker.def().suggestions[i].disabled
            })
        {
            picker.page = pos / PAGE;
            picker.focus = Action::Suggest(picker.matches[pos]);
        }
        picker.rebuild();
        picker
    }
    pub fn target(&self) -> Target {
        self.request.target
    }
    fn def(&self) -> &Definition {
        &self.request.definition
    }
    fn initial_month(&self) -> i64 {
        let ty = self.def().input_type.as_str();
        if !matches!(ty, "date" | "week" | "month" | "datetime-local") {
            return 0;
        }
        let config = self.def().numeric().unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0., |elapsed| elapsed.as_millis() as f64);
        let (y, m, _) = civil_from_days((now / DAY).floor() as i64);
        let current = if ty == "month" {
            ((y - 1970) * 12 + m - 1) as f64
        } else {
            now
        };
        let n = config.kind.parse(&self.draft).unwrap_or_else(|| {
            current
                .max(config.min.unwrap_or(f64::NEG_INFINITY))
                .min(config.max.unwrap_or(f64::INFINITY))
        });
        if ty == "month" {
            return n as i64;
        }
        let (y, m, _) = civil_from_days((n / DAY).floor() as i64);
        (y - 1970) * 12 + m - 1
    }

    fn address(&self) -> std::ops::Range<usize> {
        if self.append {
            return self.draft.len()..self.draft.len();
        }
        if !self.def().multiple {
            return 0..self.draft.len();
        }
        let mut offset = 0;
        let caret = self.request.caret.unwrap_or(u32::MAX);
        let pos = self
            .draft
            .char_indices()
            .find(|(_, ch)| {
                offset += ch.len_utf16() as u32;
                offset > caret
            })
            .map_or(self.draft.len(), |(n, _)| n);
        self.draft[..pos].rfind(',').map_or(0, |i| i + 1)
            ..self.draft[pos..]
                .find(',')
                .map_or(self.draft.len(), |n| pos + n)
    }
    fn filter(&mut self) {
        self.matches.clear();
        self.page = 0;
        if !self.list {
            return;
        }
        let def = &self.request.definition;
        let select = def.input_type == "select";
        let search = if self.replace && !select {
            String::new()
        } else if select {
            folded(&self.draft)
        } else {
            folded(self.draft[self.address()].trim())
        };
        for (i, item) in def.suggestions.iter().enumerate() {
            if (search.is_empty() || item.search.contains(&search))
                && (select || def.normalize(&item.value).is_some_and(|v| !v.is_empty()))
            {
                self.matches.push(i);
            }
        }
    }
    fn choose(&self, index: usize) -> Outcome {
        let Some(option) = self.def().suggestions.get(index).filter(|o| !o.disabled) else {
            return Outcome::Continue;
        };
        if self.def().input_type == "select" {
            return Outcome::Commit(Choice::Select {
                option: option.node,
                toggle: self.def().multiple,
            });
        }
        let mut value = option.value.clone();
        if self.def().multiple {
            let mut list = self.draft.clone();
            if self.append && !list.is_empty() && !list.ends_with(',') {
                list.push(',');
            }
            if self.append {
                list.push_str(&value);
            } else {
                list.replace_range(self.address(), &value);
            }
            value = list;
        }
        self.commit(&value, Some((option.node, option.value.clone())))
    }
    fn commit(&self, value: &str, suggestion: Option<(NodeId, String)>) -> Outcome {
        if self.def().input_type == "select" {
            return Outcome::Continue;
        }
        let Some(value) = self.def().normalize(value) else {
            return Outcome::Continue;
        };
        Outcome::Commit(Choice::Input {
            input_type: self.def().input_type.clone(),
            value,
            suggestion,
        })
    }
    fn clock(&self) -> i64 {
        let kind = if self.def().input_type == "datetime-local" {
            NumericType::DateTime
        } else {
            NumericType::Time
        };
        kind.parse(&self.draft)
            .or_else(|| self.def().min.as_deref().and_then(|m| kind.parse(m)))
            .unwrap_or(0.)
            .rem_euclid(DAY) as i64
    }
    /// Find a valid instant on a day. A date at either bound might permit
    /// only part of that day. Keep the typed time whenever possible.
    fn date_text(&self, day: i64, clock: i64) -> Option<String> {
        let config = self.def().numeric()?;
        let mut n = day as f64 * DAY;
        if config.kind == NumericType::Month {
            n = day as f64;
        }
        if config.kind == NumericType::Week {
            n = (day - (day + 3).rem_euclid(7)) as f64 * DAY;
        }
        if config.kind == NumericType::DateTime {
            let low = n.max(config.min.unwrap_or(n));
            let high = (n + DAY - 1.).min(config.max.unwrap_or(n + DAY - 1.));
            if low > high {
                return None;
            }
            n = (n + clock as f64).clamp(low, high);
            if let Some(step) = config.step
                && config.mismatch(n)
            {
                let near = config.quotient(n, step).round();
                let a = config.quotient(low, step).ceil();
                let b = config.quotient(high, step).floor();
                if a.is_nan() || b.is_nan() || a > b {
                    return None;
                }
                n = config.grid(near.clamp(a, b), step);
            }
        }
        let text = config.kind.format(n);
        (!text.is_empty() && !config.outside(n) && !config.mismatch(n)).then_some(text)
    }
    fn date_rows(&self, rows: &mut Vec<Vec<Entry>>) {
        let y = 1970 + self.month.div_euclid(12);
        let m = self.month.rem_euclid(12) + 1;
        let month_only = self.def().input_type == "month";
        let mut header = vec![Entry::new("−1y", Action::Browse(-12))];
        if !month_only {
            header.push(Entry::new("‹", Action::Browse(-1)));
        }
        header.push(Entry::new(
            if month_only {
                format!("{y:04}")
            } else {
                format!("{} {y:04}", MONTHS[m as usize - 1])
            },
            Action::Label,
        ));
        if !month_only {
            header.push(Entry::new("›", Action::Browse(1)));
        }
        header.push(Entry::new("+1y", Action::Browse(12)));
        rows.push(header);
        if month_only {
            for group in 0..3 {
                rows.push(
                    (group * 4..group * 4 + 4)
                        .map(|index| {
                            let n = (y - 1970) * 12 + index as i64;
                            let value = self.date_text(n, 0);
                            Entry::new(MONTHS[index], Action::Date(n))
                                .enabled(value.is_some())
                                .selected(value.as_ref() == Some(&self.draft))
                        })
                        .collect(),
                );
            }
            return;
        }
        rows.push(
            ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"]
                .map(|s| Entry::new(s, Action::Label))
                .to_vec(),
        );
        let first = days_from_civil(y, m, 1);
        let start = first - (first + 3).rem_euclid(7);
        let clock = self.clock();
        let week = self.def().input_type == "week";
        let selected = self.draft.split(['T', ' ']).next().unwrap_or("");
        for r in 0..6 {
            rows.push(
                (0..7)
                    .map(|col| {
                        let day = start + r * 7 + col;
                        let (_, month, d) = civil_from_days(day);
                        if month != m {
                            return Entry::new("", Action::Label);
                        }
                        let value = self.date_text(day, clock);
                        let picked = value.as_ref().is_some_and(|v| {
                            if week {
                                v == &self.draft
                            } else {
                                v.split('T').next() == Some(selected)
                            }
                        });
                        Entry::new(d.to_string(), Action::Date(day))
                            .enabled(value.is_some())
                            .selected(picked)
                    })
                    .collect(),
            );
        }
    }
    fn time_rows(&self, rows: &mut Vec<Vec<Entry>>) {
        let ms = self.clock();
        let parts = [
            (HOUR, format!("{:02} h", ms / HOUR)),
            (MINUTE, format!("{:02} m", ms / MINUTE % 60)),
            (1000, format!("{:02} s", ms / 1000 % 60)),
            (1, format!("{:03} ms", ms % 1000)),
        ];
        rows.push(
            parts
                .iter()
                .map(|(n, _)| Entry::new("+", Action::AdjustTime(*n)))
                .collect(),
        );
        rows.push(
            parts
                .iter()
                .map(|(_, s)| Entry::new(s, Action::Label))
                .collect(),
        );
        rows.push(
            parts
                .iter()
                .map(|(n, _)| Entry::new("−", Action::AdjustTime(-*n)))
                .collect(),
        );
        let step = self
            .def()
            .numeric()
            .and_then(|c| c.step)
            .filter(|n| n.is_finite() && n.fract() == 0. && *n >= 1. && *n < DAY)
            .map(|n| n as i64);
        if let Some(n) = step
            && ![HOUR, MINUTE, 1000, 1].contains(&n)
        {
            rows.push(vec![
                Entry::new("− step", Action::AdjustTime(-n)),
                Entry::new("+ step", Action::AdjustTime(n)),
            ]);
        }
    }
    fn color_rows(&self, rows: &mut Vec<Vec<Entry>>) {
        for palette in [
            [
                "#000000", "#555555", "#999999", "#ffffff", "#ff0000", "#ff8000",
            ],
            [
                "#ffdc00", "#008040", "#00ffff", "#0055ff", "#8030cc", "#ff0080",
            ],
        ] {
            rows.push(
                palette
                    .into_iter()
                    .map(|s| Entry::new(s, Action::Preset(s)).sample(self.def().color_sample(s)))
                    .collect(),
            );
        }
        let d = self.def();
        let channels = color_well::sample(&self.draft, d.alpha, d.space).unwrap_or([0, 0, 0, 255]);
        for (i, name) in ["Red", "Green", "Blue", "Alpha"]
            .iter()
            .enumerate()
            .take(if d.alpha { 4 } else { 3 })
        {
            rows.push(vec![
                Entry::new("−16", Action::Channel(i, -16)),
                Entry::new("−", Action::Channel(i, -1)),
                Entry::new(format!("{name} {}", channels[i]), Action::Label),
                Entry::new("+", Action::Channel(i, 1)),
                Entry::new("+16", Action::Channel(i, 16)),
            ]);
        }
    }
    fn list_rows(&self, rows: &mut Vec<Vec<Entry>>) {
        let first = self.page * PAGE;
        for &i in self.matches.iter().skip(first).take(PAGE) {
            let o = &self.def().suggestions[i];
            let text = if o.label.is_empty() || o.label == o.value {
                o.value.clone()
            } else if self.def().input_type == "select" {
                o.label.clone()
            } else {
                format!("{}  ·  {}", o.value, o.label)
            };
            rows.push(vec![
                Entry::new(text, Action::Suggest(i))
                    .enabled(!o.disabled)
                    .selected(o.selected)
                    .sample(self.def().color_sample(&o.value)),
            ]);
        }
        if self.matches.is_empty() {
            rows.push(vec![Entry::new("No matching choices", Action::Label)]);
        }
        if self.matches.len() > PAGE {
            // Keep page buttons in the same place on the final short page.
            while rows.len() < PAGE + 1 {
                rows.push(vec![Entry::new("", Action::Label)]);
            }
            rows.push(vec![
                Entry::new("‹ Back", Action::Page(-1)).enabled(first > 0),
                Entry::new(
                    format!("{} / {}", self.page + 1, self.matches.len().div_ceil(PAGE)),
                    Action::Label,
                ),
                Entry::new("Next ›", Action::Page(1)).enabled(first + PAGE < self.matches.len()),
            ]);
        }
        if self.def().multiple && self.def().input_type == "email" {
            rows.push(vec![
                Entry::new(
                    if self.append {
                        "Add new address"
                    } else {
                        "Replace address"
                    },
                    Action::Append,
                )
                .selected(self.append),
            ]);
        }
    }
    fn rebuild(&mut self) {
        let def = self.def();
        let ty = def.input_type.as_str();
        let hint = match ty {
            "month" => "YYYY-MM",
            "week" => "YYYY-Www",
            "date" => "YYYY-MM-DD",
            "datetime-local" => "YYYY-MM-DDThh:mm",
            "time" => "hh:mm",
            "color" => "CSS color",
            "select" => "Filter options",
            _ => "Type to filter suggestions",
        };
        let mut rows = Vec::new();
        let valid = def.normalize(&self.draft).is_some();
        let label = if self.draft.is_empty() {
            hint.to_string()
        } else if !valid {
            format!("!  {}", self.draft)
        } else {
            self.draft.clone()
        };
        rows.push(vec![
            Entry::new(label, Action::Edit).sample(def.color_sample(&self.draft)),
        ]);
        if self.list {
            self.list_rows(&mut rows);
        } else {
            if matches!(ty, "date" | "week" | "month" | "datetime-local") {
                self.date_rows(&mut rows);
            }
            if matches!(ty, "time" | "datetime-local") {
                self.time_rows(&mut rows);
            }
            if ty == "color" {
                let name = if def.space == color_well::ColorSpace::LimitedSrgb {
                    "sRGB"
                } else {
                    "Display P3"
                };
                rows.push(vec![Entry::new(format!("{name}  ·  0–255"), Action::Label)]);
                self.color_rows(&mut rows);
            }
        }
        if def.specialized() && !def.suggestions.is_empty() {
            rows.push(vec![Entry::new(
                if self.list {
                    "‹ Picker"
                } else {
                    "Suggestions ›"
                },
                Action::Suggestions,
            )]);
        }
        let mut actions = vec![Entry::new("Cancel", Action::Cancel)];
        if ty != "select" {
            if !matches!(ty, "color" | "range") {
                actions.push(Entry::new("Clear", Action::Clear));
            }
            actions.push(
                Entry::new(if valid { "Apply" } else { "Invalid" }, Action::Apply).enabled(valid),
            );
        }
        rows.push(actions);
        self.rows = rows;
        if !self.enabled(self.focus) {
            self.focus = Action::Edit;
        }
    }
    fn enabled(&self, a: Action) -> bool {
        self.rows
            .iter()
            .flatten()
            .any(|e| e.action == a && e.enabled)
    }
    fn change(&mut self, value: String, typing: bool) {
        self.draft = value;
        self.replace = !typing;
        if typing {
            self.focus = Action::Edit;
        }
        if !self.list
            && self
                .def()
                .numeric()
                .is_some_and(|c| c.kind.parse(&self.draft).is_some())
        {
            self.month = self.initial_month();
        }
        self.filter();
    }
    fn adjust_time(&mut self, n: i64) {
        let clock = self.clock();
        let mut value = format_time((clock + n) as f64);
        if self.def().input_type == "datetime-local" {
            let fallback = NumericType::Date.format(
                days_from_civil(
                    1970 + self.month.div_euclid(12),
                    self.month.rem_euclid(12) + 1,
                    1,
                ) as f64
                    * DAY,
            );
            let date = self
                .draft
                .split(['T', ' '])
                .next()
                .filter(|s| super::date(s).is_some())
                .unwrap_or(&fallback);
            value = format!("{date}T{value}");
        }
        self.change(value, false);
    }
    fn adjust_channel(&mut self, index: usize, n: i16) {
        let d = self.def();
        let mut channels =
            color_well::channels(&self.draft, d.alpha, d.space).unwrap_or([0., 0., 0., 1.]);
        channels[index] = ((channels[index] * 255.).round() + f32::from(n)).clamp(0., 255.) / 255.;
        let space = if d.space == color_well::ColorSpace::DisplayP3 {
            "display-p3"
        } else {
            "srgb"
        };
        let [r, g, b, a] = channels;
        let css = format!("color({space} {r} {g} {b} / {a})");
        if let Some(value) = d.normalize(&css) {
            self.change(value, false);
        }
    }
    pub fn activate(&mut self, action: Action) -> Outcome {
        if !self.enabled(action) {
            return Outcome::Continue;
        }
        self.focus = action;
        match action {
            Action::Label => {}
            Action::Cancel => return Outcome::Cancel,
            Action::Clear => return self.commit("", None),
            Action::Apply => return self.commit(&self.draft, None),
            Action::Suggest(i) => return self.choose(i),
            Action::Edit => self.replace = true,
            Action::Browse(n) => {
                self.month = (self.month + n).clamp(-1969 * 12, (275760 - 1970) * 12 + 8)
            }
            Action::Date(day) => {
                if let Some(value) = self.date_text(day, self.clock()) {
                    self.change(value, false);
                    self.focus = Action::Apply;
                }
            }
            Action::AdjustTime(n) => self.adjust_time(n),
            Action::Preset(css) => {
                if let Some(value) = self.def().normalize(css) {
                    self.change(value, false);
                }
            }
            Action::Channel(i, n) => self.adjust_channel(i, n),
            Action::Page(n) => self.page = self.page.saturating_add_signed(n as isize),
            Action::Suggestions => {
                self.list = !self.list;
                self.replace = true;
                self.filter();
                self.focus = Action::Edit;
            }
            Action::Append => {
                self.append = !self.append;
                self.filter();
            }
        }
        self.rebuild();
        Outcome::Continue
    }

    fn move_focus(&mut self, backwards: bool, vertical: bool) {
        if vertical && self.list {
            let index = match self.focus {
                Action::Suggest(i) => self.matches.iter().position(|x| *x == i),
                _ => None,
            };
            let mut range = 0..self.matches.len();
            let next = if backwards {
                range.end = index.unwrap_or(range.end);
                range
                    .rev()
                    .find(|&k| !self.def().suggestions[self.matches[k]].disabled)
            } else {
                range.start = index.map_or(0, |i| i + 1);
                range.find(|&k| !self.def().suggestions[self.matches[k]].disabled)
            };
            if let Some(k) = next {
                self.focus = Action::Suggest(self.matches[k]);
                let page = k / PAGE;
                if self.page != page {
                    self.page = page;
                    self.rebuild();
                }
            } else {
                self.focus = Action::Edit;
            }
            return;
        }
        let actions: Vec<_> = self
            .rows
            .iter()
            .flatten()
            .filter(|e| e.enabled)
            .map(|e| e.action)
            .collect();
        let pos = actions
            .iter()
            .position(|a| *a == self.focus)
            .unwrap_or_default();
        let len = actions.len();
        self.focus = actions[if backwards {
            (pos + len - 1) % len
        } else {
            (pos + 1) % len
        }];
    }

    fn date_move(&mut self, offset: i64) {
        let c = self.def().numeric().unwrap();
        let kind = c.kind;
        let current = match self.focus {
            Action::Date(day) => Some(day),
            _ => None,
        };
        let mut day = current
            .or_else(|| {
                kind.parse(&self.draft).map(|n| {
                    if kind == NumericType::Month {
                        n as i64
                    } else {
                        (n / DAY).floor() as i64
                    }
                })
            })
            .unwrap_or_else(|| {
                if kind == NumericType::Month {
                    self.month
                } else {
                    days_from_civil(
                        1970 + self.month.div_euclid(12),
                        self.month.rem_euclid(12) + 1,
                        1,
                    )
                }
            });
        // Skip disabled nearby dates. Do not linearly scan unbounded gaps.
        let clock = self.clock();
        for _ in 0..42 {
            day += if kind == NumericType::Week {
                offset.signum() * 7
            } else {
                offset
            };
            if kind == NumericType::Month {
                if !(-1969 * 12..=(1_000_000 - 1970) * 12 + 11).contains(&day) {
                    break;
                }
            } else if !(MIN_DAY..=MAX_DAY).contains(&day) {
                break;
            }
            if let Some(value) = self.date_text(day, clock) {
                self.change(value, false);
                self.focus = Action::Edit;
                self.rebuild();
                break;
            }
        }
    }

    /// Key names use the UI Events spelling in every frontend. Escape
    /// never mutates the control. Tab stays within the modal picker.
    pub fn key(&mut self, key: &str, text: Option<&str>, shift: bool) -> Outcome {
        match key {
            "Escape" => return Outcome::Cancel,
            "Enter" | " " if self.focus != Action::Edit => return self.activate(self.focus),
            "Enter" => {
                if self.list
                    && let Some(&i) = self
                        .matches
                        .iter()
                        .find(|&&i| !self.def().suggestions[i].disabled)
                    && (self.def().input_type == "select" || !self.replace)
                {
                    return self.choose(i);
                }
                return self.commit(&self.draft, None);
            }
            "PageUp" | "PageDown" => {
                let n = if key == "PageUp" { -1 } else { 1 };
                return self.activate(if self.list {
                    Action::Page(n)
                } else {
                    Action::Browse(
                        i64::from(n)
                            * if shift || self.def().input_type == "month" {
                                12
                            } else {
                                1
                            },
                    )
                });
            }
            "Tab" => self.move_focus(shift, false),
            "Home" | "End" if self.list => {
                self.focus = Action::Edit;
                self.move_focus(key == "End", true);
            }
            "ArrowDown" | "ArrowUp" | "ArrowLeft" | "ArrowRight" => {
                let vertical = matches!(key, "ArrowDown" | "ArrowUp");
                let back = matches!(key, "ArrowUp" | "ArrowLeft");
                let n = if back { -1 } else { 1 };
                let ty = self.def().input_type.as_str();
                if !self.list
                    && self.focus == Action::Edit
                    && matches!(ty, "date" | "month" | "week" | "datetime-local")
                {
                    self.date_move(
                        n * if !vertical {
                            1
                        } else if ty == "month" {
                            4
                        } else {
                            7
                        },
                    );
                } else if !self.list && self.focus == Action::Edit && ty == "time" {
                    let step = self
                        .def()
                        .numeric()
                        .and_then(|c| c.step)
                        .unwrap_or(60_000.)
                        .clamp(1., DAY) as i64;
                    self.adjust_time(if vertical { -n * step } else { n * HOUR });
                    self.rebuild();
                } else {
                    self.move_focus(back, vertical);
                }
            }
            _ => {
                let mut value = self.draft.clone();
                if key == "Backspace" {
                    value.pop();
                } else if key == "Delete" {
                    value.clear();
                } else if let Some(text) =
                    text.filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                {
                    if self.replace {
                        value.clear();
                    }
                    value.push_str(text);
                } else {
                    return Outcome::Continue;
                }
                self.change(value, true);
                self.rebuild();
            }
        }
        Outcome::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make(html: &str) -> Picker {
        let dom = Dom::parse_document(html);
        Picker::new(Request::from_dom(&dom, dom.get_by_id("i").unwrap()).unwrap())
    }
    fn chosen(outcome: Outcome) -> String {
        let Outcome::Commit(Choice::Input { value, .. }) = outcome else {
            panic!("did not commit: {outcome:?}")
        };
        value
    }
    #[test]
    fn calendar_leap_day_step_week_and_month_boundaries() {
        let mut picker =
            make("<input id=i type=date value=2024-02-27 min=2024-02-27 step=2 max=2024-02-29>");
        let leap = super::super::date("2024-02-29").unwrap();
        assert!(!picker.enabled(Action::Date(leap - 1)));
        assert!(picker.enabled(Action::Date(leap)));
        picker.key("ArrowRight", None, false);
        assert_eq!(chosen(picker.key("Enter", None, false)), "2024-02-29");
        assert_eq!(picker.request.value, "2024-02-27");
        picker.key("", Some("2023-02-29"), false);
        assert_eq!(picker.key("Enter", None, false), Outcome::Continue);
        assert_eq!(picker.key("Escape", None, false), Outcome::Cancel);
        assert_eq!(chosen(picker.activate(Action::Clear)), "");
        let mut picker = make("<input id=i type=week value=2020-W53>");
        picker.key("ArrowRight", None, false);
        assert_eq!(chosen(picker.key("Enter", None, false)), "2021-W01");
        let mut picker = make("<input id=i type=month value=1999-12>");
        picker.key("ArrowRight", None, false);
        assert_eq!(chosen(picker.key("Enter", None, false)), "2000-01");
    }
    #[test]
    fn reversed_time_and_partial_datetime_days() {
        let mut picker =
            make("<input id=i type=time value=23:59:59.750 min=22:00 max=02:00 step=0.25>");
        picker.key("ArrowUp", None, false);
        assert_eq!(chosen(picker.activate(Action::Apply)), "00:00");
        for bad in ["12:30", "00:00:01.1", "24:00"] {
            picker.key("Delete", None, false);
            picker.key("", Some(bad), false);
            assert_eq!(picker.activate(Action::Apply), Outcome::Continue);
        }
        let mut picker = make(
            "<input id=i type=datetime-local value=2026-01-01T23:00 min=2026-01-01T15:00 max=2026-01-02T10:45 step=3600>",
        );
        let day = super::super::date("2026-01-02").unwrap();
        assert!(!picker.enabled(Action::Date(day + 1)));
        picker.activate(Action::Date(day));
        assert_eq!(chosen(picker.activate(Action::Apply)), "2026-01-02T10:00");
    }
    #[test]
    fn color_channel_adjustment_keeps_p3_and_alpha() {
        let mut picker = make(
            "<input id=i type=color alpha colorspace=display-p3 value='color(display-p3 0 0.125 1 / 0.25)'>",
        );
        picker.activate(Action::Channel(0, 16));
        assert_eq!(
            chosen(picker.activate(Action::Apply)),
            "color(display-p3 0.0627451 0.125 1 / 0.25)"
        );
        picker.key("", Some("broken"), false);
        assert_eq!(picker.activate(Action::Apply), Outcome::Continue);
        let mut picker = make("<input id=i type=color>");
        picker.key("", Some("rebeccapurple"), false);
        assert_eq!(chosen(picker.key("Enter", None, false)), "#663399");
    }
    #[test]
    fn datalist_casefold_reuse_filters_and_multi_address() {
        let dom = Dom::parse_document(
            "<input list=l id=i><input list=l id=j type=email multiple value='one@test,old@test'><input id=x list=shadow><div id=shadow></div><datalist id=shadow><option>ignore</datalist><datalist id=l><option disabled value=a><option value=''>Empty<option value='new@test' label='Café Straße'><option>other</datalist>",
        );
        let mut catalog = Catalog::default();
        let def = |c: &mut Catalog, id| c.definition(&dom, dom.get_by_id(id).unwrap());
        let a = def(&mut catalog, "i").unwrap();
        let b = def(&mut catalog, "j").unwrap();
        assert!(Arc::ptr_eq(&a.suggestions, &b.suggestions));
        assert!(def(&mut catalog, "x").is_none());
        assert_eq!(a.suggestions.len(), 2);
        let mut picker = Picker::new(Request::from_dom(&dom, dom.get_by_id("i").unwrap()).unwrap());
        picker.key("", Some("cafe\u{301} STRASSE"), false);
        assert_eq!(picker.matches.len(), 1);
        assert_eq!(chosen(picker.key("Enter", None, false)), "new@test");
        let mut picker = Picker::new(Request::from_dom(&dom, dom.get_by_id("j").unwrap()).unwrap());
        assert_eq!(
            chosen(picker.activate(Action::Suggest(0))),
            "one@test,new@test"
        );
        picker.activate(Action::Append);
        assert_eq!(
            chosen(picker.activate(Action::Suggest(0))),
            "one@test,old@test,new@test"
        );
    }
    #[test]
    fn range_ticks_select_node_identity_and_readonly() {
        let picker = make(
            "<input type=range id=i min=0 max=30 step=3 list=l><datalist id=l><option>0<option>1<option>bad<option>3<option>42</datalist>",
        );
        assert_eq!(picker.def().tick_values().collect::<Vec<_>>(), vec![0., 3.]);
        let mut picker = make(
            "<select multiple id=i><optgroup disabled><option value=a>1</optgroup><option value=a>2</select>",
        );
        assert_eq!(picker.activate(Action::Suggest(0)), Outcome::Continue);
        picker.key("ArrowDown", None, false);
        let option = picker.def().suggestions[1].node;
        assert_eq!(
            picker.key("Enter", None, false),
            Outcome::Commit(Choice::Select {
                option,
                toggle: true
            })
        );
        let dom = Dom::parse_document("<input readonly type=date id=i>");
        assert!(Request::from_dom(&dom, dom.get_by_id("i").unwrap()).is_none());
    }
}
