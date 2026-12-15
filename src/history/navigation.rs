//! The part of HTML session history that survives a change of page actor.
//! WHATWG HTML c4aab9ee4477, #session-history-entry,
//! #get-the-session-history-entries-for-the-navigation-api and
//! #initialize-the-navigation-api-entries-for-a-new-document.
//!
//! The frontend owns the joint stacks. An entry retains only serialized data,
//! never a Document, a Realm or a JavaScript handle. Steps contributed by a
//! child share their top-level slot. Nothing from another origin is included
//! in the new Window's bootstrap, even when Fetch followed a redirect.

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use url::Url;

pub(crate) type Slot = Option<Arc<Entry>>;
pub(crate) type Load = Option<Arc<Snapshot>>;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Entry {
    pub(crate) url: String,
    origin: String,
    key: String,
    id: String,
    document: String,
    policy: String,
    mode: String,
    serialized: Option<String>,
    nav_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasons: Option<String>,
}

/// A browser-internal history report. State is HTML's structured serialization
/// for storage. It is never reconstructed from the public history.state object.
#[derive(Debug, Deserialize)]
pub struct Metadata {
    entry: Entry,
    destination: Option<String>,
    state: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Push,
    Replace,
    Reload,
    Traverse(i32),
    Restore,
}

impl Mode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::Replace => "replace",
            Self::Reload => "reload",
            Self::Traverse(_) | Self::Restore => "traverse",
        }
    }
}

#[derive(Default, Debug)]
pub(crate) struct Cursor {
    pub(crate) current: Slot,
    pub(crate) pending: Load,
    proposal: Option<(String, Option<String>)>,
}

#[derive(Debug)]
pub(crate) struct Snapshot {
    mode: Mode,
    previous: Slot,
    entries: Vec<Slot>,
    position: usize,
}

fn uuid(bytes: &[u8]) -> String {
    let mut b: [u8; 16] = bytes.try_into().expect("UUID length");
    b[6] = b[6] & 15 | 0x40;
    b[8] = b[8] & 63 | 0x80;
    let x = u128::from_be_bytes(b);
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        x >> 96,
        (x >> 80) as u16,
        (x >> 64) as u16,
        (x >> 48) as u16,
        x & 0xffffffffffff
    )
}

impl Entry {
    pub(crate) fn fresh(url: &Url) -> Slot {
        let origin = url.origin().ascii_serialization();
        if origin == "null" {
            return None;
        }
        let mut random = [0u8; 48];
        getrandom::fill(&mut random).ok()?;
        Some(Arc::new(Self {
            url: url.to_string(),
            origin,
            key: uuid(&random[..16]),
            id: uuid(&random[16..32]),
            document: uuid(&random[32..]),
            policy: String::new(),
            mode: String::from("auto"),
            serialized: None,
            nav_state: None,
            reasons: None,
        }))
    }

    pub(crate) fn belongs_to(&self, other: &Slot) -> bool {
        other
            .as_ref()
            .is_some_and(|v| self.origin == v.origin && self.document == v.document)
    }
}

impl Cursor {
    pub(crate) fn observe(&mut self, update: Metadata, url: Option<&Url>) {
        // Only the current top-level Document can publish its slot. Stale
        // events from a retired actor cannot overwrite an unrelated entry.
        let Some(url) = url else { return };
        if update.entry.url != url.as_str()
            || update.entry.origin == "null"
            || update.entry.origin != url.origin().ascii_serialization()
        {
            return;
        }
        self.current = Some(Arc::new(update.entry));
        self.proposal = update.destination.map(|target| (target, update.state));
    }

    /// Take an immutable view before starting a fetch. The pending load is
    /// separate from the active entry until the response actually commits.
    pub(crate) fn prepare<T>(
        &mut self,
        mode: Mode,
        url: Option<&Url>,
        back: &[T],
        forward: &[T],
        slot: impl Fn(&T) -> &Slot,
    ) -> Load {
        self.pending = None;
        let proposal = self.proposal.take();
        let url = url?;
        let fresh = Entry::fresh(url)?;
        let previous = self.current.clone();
        let mut entries: Vec<_> = back.iter().map(|e| slot(e).clone()).collect();
        let position = match mode {
            Mode::Push => {
                if previous.is_some() || !entries.is_empty() {
                    entries.push(previous.clone());
                }
                entries.push(Some(fresh.clone()));
                entries.len() - 1
            }
            Mode::Replace | Mode::Reload | Mode::Restore | Mode::Traverse(_) => {
                let position = entries.len();
                entries.push(previous.clone());
                entries.extend(forward.iter().rev().map(|e| slot(e).clone()));
                let delta = if let Mode::Traverse(delta) = mode {
                    delta
                } else {
                    0
                };
                position
                    .checked_add_signed(delta as isize)
                    .filter(|&i| i < entries.len())?
            }
        };
        let selected = &mut entries[position];
        let mut next = match (&mode, selected.as_ref()) {
            (Mode::Replace, Some(entry)) if entry.origin == fresh.origin => {
                let mut next = fresh;
                Arc::make_mut(&mut next).key.clone_from(&entry.key);
                next
            }
            (Mode::Traverse(_) | Mode::Reload | Mode::Restore, Some(entry))
                if entry.origin == fresh.origin && entry.url == url.as_str() =>
            {
                entry.clone()
            }
            _ => fresh,
        };
        if let Some((destination, state)) = proposal
            && destination == url.as_str()
            && previous
                .as_ref()
                .is_some_and(|old| old.origin == next.origin)
            && !matches!(mode, Mode::Restore | Mode::Traverse(_))
        {
            Arc::make_mut(&mut next).nav_state = state;
        }
        *selected = Some(next);
        let snapshot = Arc::new(Snapshot {
            mode,
            previous,
            entries,
            position,
        });
        self.pending = Some(snapshot.clone());
        Some(snapshot)
    }

    pub(crate) fn complete(&mut self, url: Option<&Url>, crossed: bool) -> Slot {
        let pending = self.pending.take();
        self.proposal = None;
        let next = url.and_then(|url| {
            pending
                .as_deref()
                .and_then(|s| s.active(url, crossed))
                .or_else(|| Entry::fresh(url))
        });
        std::mem::replace(&mut self.current, next)
    }
}

impl Snapshot {
    pub(crate) fn selected(&self) -> Slot {
        self.entries[self.position].clone()
    }

    fn active(&self, url: &Url, crossed: bool) -> Slot {
        let mut selected = self.selected()?;
        if crossed || selected.origin != url.origin().ascii_serialization() {
            return None;
        }
        if selected.url != url.as_str() {
            Arc::make_mut(&mut selected).url = url.to_string();
        }
        Some(selected)
    }

    /// Include just the contiguous same-origin portion. A single null or
    /// opaque record ends the scan. Repeated entries encode child-only steps
    /// with null, avoiding duplicate copies of potentially large state.
    pub(crate) fn bootstrap(
        &self,
        url: &Url,
        origin: &url::Origin,
        crossed: bool,
    ) -> Option<String> {
        if !origin.is_tuple() || *origin != url.origin() {
            return None;
        }
        let current = self.active(url, crossed)?;
        let matching = |slot: &Slot| slot.as_ref().is_some_and(|v| v.origin == current.origin);
        let mut first = self.position;
        let mut last = first;
        while first > 0 && matching(&self.entries[first - 1]) {
            first -= 1;
        }
        while last + 1 < self.entries.len() && matching(&self.entries[last + 1]) {
            last += 1;
        }
        let mut entries = Vec::with_capacity(last - first + 1);
        let mut previous_id = None;
        for slot in &self.entries[first..=last] {
            let value = slot.as_deref()?;
            let value = if value.id == current.id {
                current.as_ref()
            } else {
                value
            };
            entries.push((previous_id != Some(&value.id)).then_some(value));
            previous_id = Some(&value.id);
        }
        let from = self
            .previous
            .as_deref()
            .filter(|entry| entry.origin == current.origin && self.mode != Mode::Restore);
        #[derive(Serialize)]
        struct Data<'a> {
            entries: Vec<Option<&'a Entry>>,
            at: usize,
            index: usize,
            length: usize,
            from: Option<&'a Entry>,
            kind: &'static str,
        }
        serde_json::to_string(&Data {
            entries,
            at: self.position - first,
            index: self.position,
            length: self.entries.len(),
            from,
            kind: self.mode.label(),
        })
        .ok()
    }
}

impl Snapshot {
    /// Serialize only a same-origin, non-redirected PageSwapEvent
    /// destination for the old Realm. A null result still fires pageswap.
    pub(crate) fn swap(&self, url: &Url, crossed: bool) -> Option<String> {
        let next = self.active(url, crossed)?;
        if self.previous.as_ref()?.origin != next.origin {
            return None;
        }
        serde_json::to_string(&(self.mode.label(), next.as_ref())).ok()
    }
}

pub(crate) fn http_url(link: &crate::doc::Link) -> Option<&Url> {
    if let crate::doc::Link::Http(url) = link {
        Some(url)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn address(path: &str) -> Url {
        Url::parse(&format!("https://example.test/{path}")).unwrap()
    }

    fn plan(
        cursor: &mut Cursor,
        mode: Mode,
        url: &Url,
        back: &[Slot],
        forward: &[Slot],
    ) -> Arc<Snapshot> {
        cursor
            .prepare(mode, Some(url), back, forward, |entry| entry)
            .unwrap()
    }

    #[test]
    fn navigation_api_redacts_other_origins_before_the_realm_exists() {
        let here = address("current");
        let away = Url::parse("https://remote.test/never").unwrap();
        let mut state = Cursor {
            current: Entry::fresh(&here),
            ..Default::default()
        };
        let hidden = Entry::fresh(&address("older-secret"));
        let back = [hidden, Entry::fresh(&away), state.current.clone()];
        let next = address("new");
        let snapshot = plan(&mut state, Mode::Push, &next, &back, &[]);
        let visible = snapshot.bootstrap(&next, &next.origin(), false).unwrap();
        assert!(!visible.contains("older-secret") && !visible.contains("remote.test"));
        assert!(visible.contains("current"));
        assert!(snapshot.bootstrap(&away, &away.origin(), false).is_none());
        assert!(snapshot.bootstrap(&next, &away.origin(), false).is_none());
        assert!(snapshot.bootstrap(&next, &next.origin(), true).is_none());
        assert!(snapshot.swap(&away, false).is_none());
        assert!(snapshot.swap(&next, true).is_none());
        let entries: serde_json::Value = serde_json::from_str(&visible).unwrap();
        assert_eq!(entries["entries"].as_array().unwrap().len(), 3);
        assert!(entries["entries"][1].is_null());
    }

    #[test]
    fn navigation_api_replacement_keys_reload_ids_and_uncommitted_requests() {
        let url = address("initial");
        let first = Entry::fresh(&url).unwrap();
        let mut state = Cursor {
            current: Some(first.clone()),
            ..Default::default()
        };
        let next = plan(&mut state, Mode::Replace, &address("replace"), &[], &[])
            .selected()
            .unwrap();
        assert_eq!(first.key, next.key);
        assert_ne!(first.id, next.id);
        assert_eq!(state.current.as_ref().unwrap().id, first.id);
        let reload = plan(&mut state, Mode::Reload, &url, &[], &[])
            .selected()
            .unwrap();
        assert_eq!(first.id, reload.id);
        let prev = Entry::fresh(&address("before")).unwrap();
        let travel = plan(
            &mut state,
            Mode::Traverse(-1),
            &address("before"),
            &[Some(prev.clone())],
            &[],
        );
        assert_eq!(travel.selected().unwrap().id, prev.id);
        let old = state.complete(Some(&address("before")), false);
        assert_eq!(old.unwrap().id, first.id);
        assert_eq!(state.current.unwrap().id, prev.id);
    }
}
