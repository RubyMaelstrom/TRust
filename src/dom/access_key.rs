//! HTML §Access keys and §Commands. TRust assigns Alt+Shift with an ASCII
//! letter or digit. This is a stable subset of the keys the desktop and
//! terminal can both report. No assignment depends on layout or focus.
//! Resolve the command only on a matching keydown, after cancellation,
//! since a listener can change an attribute, a delegate or the entire tree.

use super::{Dom, NodeId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Click,
    FocusAndClick,
    Pick { select: NodeId, multiple: bool },
}

fn assign(value: &str) -> Option<char> {
    value.split_ascii_whitespace().find_map(|token| {
        let [key] = token.as_bytes() else {
            return None;
        };
        key.is_ascii_alphanumeric()
            .then(|| char::from(key.to_ascii_uppercase()))
    })
}

impl Dom {
    pub(crate) fn assigned_access_key(&self, node: NodeId) -> Option<char> {
        let value = self.get_attribute_ns(node, None, "accesskey")?;
        if !self.is_html_element(node) {
            return None;
        }
        assign(value)
    }

    // #a-command, #button-command, #input-command, #option-command. A
    // command chosen by a legend need not have its own access key.
    fn direct_command(&self, node: NodeId, name: &str) -> Option<Command> {
        match name {
            "a" if self.get_attribute_ns(node, None, "href").is_some() => Some(Command::Click),
            "button" => Some(Command::Click),
            "input"
                if matches!(
                    self.input_type(node).as_str(),
                    "submit" | "reset" | "image" | "button" | "radio" | "checkbox"
                ) =>
            {
                Some(Command::Click)
            }
            "option" if self.get_attribute_ns(node, None, "value") != Some("") => self
                .option_nearest_select(node)
                .map(|select| Command::Pick {
                    select,
                    multiple: self.get_attribute_ns(select, None, "multiple").is_some(),
                }),
            _ => None,
        }
    }

    fn command_for_key(&self, node: NodeId, name: &str) -> (NodeId, Command) {
        if name == "legend"
            && let Some(parent) = self.node(node).parent
            && self.is_html_element(parent)
            && self.tag_name(parent) == Some("fieldset")
        {
            for candidate in self.descendants(parent) {
                if !self.is_html_element(candidate)
                    || self.owner_document(candidate) != self.owner_document(node)
                {
                    continue;
                }
                let Some(tag) = self.tag_name(candidate) else {
                    continue;
                };
                if matches!(tag, "label" | "legend") {
                    continue;
                }
                if let Some(command) = self.direct_command(candidate, tag) {
                    return (candidate, command);
                }
                if self.assigned_access_key(candidate).is_some() {
                    return (candidate, Command::FocusAndClick);
                }
            }
        }
        (
            node,
            self.direct_command(node, name)
                .unwrap_or(Command::FocusAndClick),
        )
    }

    fn access_key_blocked(&self, node: NodeId) -> bool {
        if self.is_inert(node) {
            return true;
        }
        let mut current = Some(node);
        while let Some(id) = current {
            if matches!(self.node(id).data, super::NodeData::Document) {
                break;
            }
            if self.is_html_element(id) && self.get_attribute_ns(id, None, "hidden").is_some() {
                return true;
            }
            current = self.parent_composed(id);
        }
        false
    }

    pub(crate) fn access_command(&self, document: NodeId, key: char) -> Option<(NodeId, Command)> {
        if !key.is_ascii_alphanumeric()
            || !self.is_connected(document)
            || !matches!(self.node(document).data, super::NodeData::Document)
        {
            return None;
        }
        let key = key.to_ascii_uppercase();
        let mut result = None;
        // Resolve collisions to the first available command in the
        // focused document. A nested browsing context has its own keys.
        self.visit_html_subtree(document, true, |node, name| {
            if self.assigned_access_key(node) != Some(key) || self.access_key_blocked(node) {
                return true;
            }
            let (target, action) = self.command_for_key(node, name);
            if target != node && self.access_key_blocked(target) {
                return true;
            }
            let tag = self.tag_name(target).unwrap_or_default();
            // For an option this includes both the optgroup and
            // the owner select. Controls also inherit disabled fieldsets.
            if self.actually_disabled(target, tag) {
                return true;
            }
            result = Some((target, action));
            false
        });
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_key_commands_on_scriptless_pages_require_the_live_actor() {
        for source in [
            "<p accesskey=p tabindex=0>Focus</p>",
            "<a href=/ accesskey='a b'>Home</a>",
            "<input accesskey=f>",
        ] {
            assert!(
                crate::js::needs_live_dom(&Dom::parse_document(source), false),
                "{source}"
            );
        }
        let page = Dom::parse_document(
            "<p accesskey='x y' hidden>Hidden</p><a href=/ accesskey=x>Open</a>",
        );
        let (node, command) = page.access_command(page.document(), 'x').unwrap();
        assert_eq!(page.tag_name(node), Some("a"));
        assert_eq!(command, Command::Click);
        assert!(page.access_command(page.document(), 'y').is_none());
    }

    #[test]
    fn access_key_assignment_follows_single_code_points_in_author_order() {
        assert_eq!(assign("  ab\t⊕\nq 7"), Some('Q'));
        assert_eq!(assign("é 4 \u{c} A"), Some('4'));
        assert_eq!(assign("s 0"), Some('S'));
        assert_eq!(assign("b\u{a0}a 7"), Some('7'));
        assert_eq!(assign("a\u{b}b abc 凸"), None);
        assert_eq!(assign(""), None);
    }
}
