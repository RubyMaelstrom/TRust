//! HTML-AAM element mappings and WAI-ARIA #conflict_resolution_presentation_none.
//! Resolve role tokens in order, skipping unknown and abstract roles.
use super::{Dom, Field, FieldKind, NodeId, Role, aria_bool};

pub(super) fn explicit_role(dom: &Dom, id: NodeId) -> Option<Role> {
    dom.attr(id, "role")?
        .split_ascii_whitespace()
        .find_map(|word| {
            Some(match word.to_ascii_lowercase().as_str() {
                "document" => Role::Document,
                "generic" => Role::Generic,
                "none" | "presentation" => Role::Presentation,
                "heading" => Role::Heading,
                "paragraph" => Role::Paragraph,
                "link" => Role::Link,
                "button" => Role::Button,
                "textbox" => Role::TextInput,
                "spinbutton" => Role::SpinButton,
                "slider" => Role::Slider,
                "searchbox" => Role::SearchInput,
                "checkbox" => Role::Checkbox,
                "switch" => Role::Switch,
                "radio" => Role::Radio,
                "combobox" => Role::Select,
                "listbox" => Role::ListBox,
                "option" => Role::Option,
                "img" | "image" => Role::Image,
                "list" => Role::List,
                "listitem" => Role::ListItem,
                "table" => Role::Table,
                "grid" => Role::Grid,
                "gridcell" => Role::GridCell,
                "row" => Role::Row,
                "rowgroup" => Role::RowGroup,
                "cell" => Role::Cell,
                "rowheader" => Role::RowHeader,
                "columnheader" => Role::ColumnHeader,
                "navigation" => Role::Navigation,
                "main" => Role::Main,
                "complementary" => Role::Complementary,
                "region" => Role::Region,
                "search" => Role::Search,
                "banner" => Role::Banner,
                "contentinfo" => Role::ContentInfo,
                "sectionheader" => Role::SectionHeader,
                "sectionfooter" => Role::SectionFooter,
                "form" => Role::Form,
                "article" => Role::Article,
                "dialog" => Role::Dialog,
                "alertdialog" => Role::AlertDialog,
                "progressbar" => Role::ProgressBar,
                "meter" => Role::Meter,
                "group" => Role::Group,
                "status" => Role::Status,
                "alert" => Role::Alert,
                "log" => Role::Log,
                "figure" => Role::Figure,
                "caption" => Role::Caption,
                "menu" => Role::Menu,
                "menubar" => Role::MenuBar,
                "menuitem" => Role::MenuItem,
                "menuitemcheckbox" => Role::MenuItemCheckbox,
                "menuitemradio" => Role::MenuItemRadio,
                "radiogroup" => Role::RadioGroup,
                "scrollbar" => Role::ScrollBar,
                "separator" => Role::Separator,
                "tab" => Role::Tab,
                "tablist" => Role::TabList,
                "tabpanel" => Role::TabPanel,
                "toolbar" => Role::Toolbar,
                "tooltip" => Role::Tooltip,
                "tree" => Role::Tree,
                "treeitem" => Role::TreeItem,
                "treegrid" => Role::TreeGrid,
                "math" => Role::Math,
                "definition" => Role::Definition,
                "term" => Role::Term,
                "note" => Role::Note,
                "code" => Role::Code,
                "strong" => Role::Strong,
                "emphasis" => Role::Emphasis,
                "blockquote" => Role::Blockquote,
                "time" => Role::Time,
                "insertion" => Role::Insertion,
                "deletion" => Role::Deletion,
                "application" => Role::Application,
                "feed" => Role::Feed,
                "timer" => Role::Timer,
                _ => return None,
            })
        })
}

impl Role {
    pub(super) fn prohibits_name(self) -> bool {
        use Role::*;
        matches!(
            self,
            Generic
                | Presentation
                | Paragraph
                | Caption
                | Code
                | Strong
                | Emphasis
                | Insertion
                | Deletion
                | Time
        )
    }

    pub(super) fn allows_name_from_content(self) -> bool {
        use Role::*;
        matches!(
            self,
            Heading
                | Link
                | Button
                | Checkbox
                | Switch
                | Radio
                | Summary
                | Tab
                | Option
                | TreeItem
                | MenuItem
                | MenuItemCheckbox
                | MenuItemRadio
                | ColumnHeader
                | RowHeader
                | Cell
                | GridCell
                | Tooltip
        )
    }

    pub(super) fn presentational_children(self) -> bool {
        use Role::*;
        matches!(
            self,
            Button
                | Checkbox
                | Image
                | MenuItemCheckbox
                | MenuItemRadio
                | Meter
                | Option
                | ProgressBar
                | Radio
                | ScrollBar
                | Separator
                | Slider
                | Switch
                | Tab
        )
    }

    pub(super) fn activatable(self) -> bool {
        use Role::*;
        matches!(
            self,
            Link | Button
                | Summary
                | Checkbox
                | Switch
                | Radio
                | Select
                | ListBox
                | Option
                | MenuItem
                | MenuItemCheckbox
                | MenuItemRadio
                | TreeItem
                | Tab
                | TextInput
                | SearchInput
                | SpinButton
                | PasswordInput
                | Textarea
        )
    }

    pub(super) fn takes_text(self) -> bool {
        matches!(
            self,
            Self::TextInput | Self::SearchInput | Self::Textarea | Self::PasswordInput
        )
    }

    pub(super) fn native(
        dom: &Dom,
        id: NodeId,
        field: Option<&Field>,
        header: Role,
        section: bool,
        main: bool,
    ) -> Self {
        use Role::*;
        let tag = dom.tag_name(id).unwrap_or("");
        if !dom.is_html_element(id) {
            return match (tag, dom.namespace_uri(id)) {
                ("svg", Some("http://www.w3.org/2000/svg")) => Image,
                ("a", _) if dom.attr(id, "href").is_some() => Link,
                ("math", Some("http://www.w3.org/1998/Math/MathML")) => Math,
                _ => Generic,
            };
        }
        match tag {
            "a" | "area" if dom.attr(id, "href").is_some() => Link,
            "input" => match dom.input_type(id).as_str() {
                "hidden" => Generic,
                "password" => PasswordInput,
                "range" => Slider,
                "number" => SpinButton,
                "checkbox" if dom.attr(id, "switch").is_some() => Switch,
                "checkbox" => Checkbox,
                "radio" => Radio,
                "image" | "button" | "file" | "submit" | "reset" => Button,
                "email" | "search" | "text" | "tel" | "url" if dom.attr(id, "list").is_some() => {
                    Select
                }
                "search" => SearchInput,
                _ => TextInput,
            },
            "button" => Button,
            "textarea" => Textarea,
            "select"
                if dom.attr(id, "multiple").is_some()
                    || dom.attr(id, "size").is_some_and(|s| {
                        s.trim_ascii().parse::<usize>().is_ok_and(|size| size > 1)
                    }) =>
            {
                ListBox
            }
            "select" => Select,
            "option" => Option,
            "output" => Status,
            "meter" => Meter,
            "progress" => ProgressBar,
            "img"
                if dom
                    .attr(id, "alt")
                    .is_some_and(|t| t.trim_ascii().is_empty()) =>
            {
                Presentation
            }
            "img" => Image,
            "canvas" => Canvas,
            "dialog" => Dialog,
            "details" => Details,
            "summary" if dom.is_details_summary(id) => Summary,
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => Heading,
            "main" => Main,
            "nav" => Navigation,
            "article" => Article,
            "form" => Form,
            "aside" => Complementary,
            "search" => Search,
            "section" => Region,
            "header" if !section && !main => Banner,
            "footer" if !section && !main => ContentInfo,
            "header" => SectionHeader,
            "footer" => SectionFooter,
            "fieldset" | "address" | "optgroup" | "hgroup" => Group,
            "ul" | "ol" | "menu" => List,
            "li" => ListItem,
            "dl" => DescriptionList,
            "dt" => Term,
            "dd" => Definition,
            "p" => Paragraph,
            "table" => Table,
            "tr" => Row,
            "thead" | "tbody" | "tfoot" => RowGroup,
            "th" => header,
            "td" => Cell,
            "figure" => Figure,
            "caption" | "figcaption" => Caption,
            "hr" => Separator,
            "code" => Code,
            "time" => Time,
            "strong" => Strong,
            "em" => Emphasis,
            "blockquote" => Blockquote,
            "ins" => Insertion,
            "del" => Deletion,
            "iframe" | "frame" => Frame,
            "audio" => Audio,
            "video" => Video,
            "object" | "embed" if dom.is_child_viewport(id) => Frame,
            "object" | "embed" if dom.embedded_image(id).is_some() => Image,
            "object" | "embed" => EmbeddedObject,
            _ if field.is_some_and(|f| matches!(f.kind, FieldKind::Textarea)) => Textarea,
            _ => Generic,
        }
    }

    pub(super) fn checked(
        self,
        dom: &Dom,
        id: NodeId,
        field: Option<&Field>,
    ) -> (Option<bool>, bool) {
        use Role::*;
        if matches!(
            self,
            Checkbox | Radio | Switch | MenuItemCheckbox | MenuItemRadio
        ) {
            if dom.tag_name(id) == Some("input")
                && matches!(dom.input_type(id).as_str(), "checkbox" | "radio")
            {
                // HTML #concept-input-indeterminate: only non-switch
                // checkboxes may expose mixed, even with an explicit role.
                let mixed = matches!(self, Checkbox | MenuItemCheckbox)
                    && dom.indeterminate(id)
                    && dom.input_type(id) == "checkbox"
                    && dom.attr(id, "switch").is_none();
                return (
                    Some(field.map_or_else(|| dom.checkedness(id), |f| f.checked)),
                    mixed,
                );
            }
            return (
                Some(aria_bool(dom, id, "aria-checked").unwrap_or(false)),
                matches!(self, Checkbox | MenuItemCheckbox)
                    && dom
                        .attr(id, "aria-checked")
                        .is_some_and(|s| s.eq_ignore_ascii_case("mixed")),
            );
        }
        if self == Button
            && let Some(value) = dom.attr(id, "aria-pressed")
        {
            return (
                aria_bool(dom, id, "aria-pressed"),
                value.eq_ignore_ascii_case("mixed"),
            );
        }
        (None, false)
    }
}

pub(super) fn global_aria(dom: &Dom, id: NodeId) -> bool {
    const GLOBALS: &[&str] = &[
        "aria-atomic",
        "aria-braillelabel",
        "aria-brailleroledescription",
        "aria-busy",
        "aria-controls",
        "aria-current",
        "aria-describedby",
        "aria-description",
        "aria-details",
        "aria-disabled",
        "aria-errormessage",
        "aria-flowto",
        "aria-haspopup",
        "aria-hidden",
        "aria-invalid",
        "aria-keyshortcuts",
        "aria-label",
        "aria-labelledby",
        "aria-live",
        "aria-owns",
        "aria-relevant",
        "aria-roledescription",
    ];
    match &dom.node(id).data {
        super::NodeData::Element { attrs, .. } => attrs
            .iter()
            .any(|a| a.name.ns.is_empty() && GLOBALS.contains(&a.name.local.as_ref())),
        _ => false,
    }
}
