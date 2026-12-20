//! The part of HTML session history that survives a change of page actor.
//! WHATWG HTML c4aab9ee4477, #session-history-entry,
//! #get-the-session-history-entries-for-the-navigation-api and
//! #initialize-the-navigation-api-entries-for-a-new-document.
//!
//! The frontend owns the joint stacks. An entry retains only serialized data,
//! never a Document, a Realm or a JavaScript handle. Steps contributed by a
//! child share their top-level slot. Nothing from another origin is included
//! in the new Window's bootstrap, even when Fetch followed a redirect.

use crate::http::opener;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use url::Url;

pub(crate) type Slot = Option<Arc<Entry>>;
pub(crate) type Load = Option<Arc<Snapshot>>;

// Unload can finish after the frontend stored the outgoing slot. The
// actor writes one serialized report, shared by all same-Document entries.
// A new Document always gets a new cell, even on reload or traversal.
type UnloadReport = Arc<UnloadState>;

#[derive(Debug, Default)]
struct UnloadState {
    reasons: OnceLock<String>,
    writers: AtomicUsize,
    finished: tokio::sync::Notify,
}

// Only a Window that actually received this bootstrap can produce an
// unload report. A static page has no writer. Discard and actor failure
// drop the writer without ever serializing an unload.
struct ReportWriter(UnloadReport);

impl Drop for ReportWriter {
    fn drop(&mut self) {
        if self.0.writers.fetch_sub(1, Ordering::Release) == 1 {
            self.0.finished.notify_waiters();
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Entry {
    pub(crate) url: String,
    // Owned by the frontend. Never serialize native settings into JS.
    #[serde(skip)]
    blank: Option<Arc<crate::http::BlankDocument>>,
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
    #[serde(skip)]
    report: Option<UnloadReport>,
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
    /// HTML #browsing-context-group. A new page actor in the same
    /// traversable retains the previous documents' agent cluster keys.
    pub(crate) agent_group: crate::agent_cluster::Group,
    pub(crate) opener: opener::Policy,
    pub(crate) initial_blank: bool,
    pub(crate) current: Slot,
    pub(crate) pending: Load,
    proposal: Option<(String, Option<String>)>,
}

#[derive(Debug)]
pub(crate) struct Snapshot {
    agent_group: crate::agent_cluster::Group,
    opener: opener::Policy,
    initial_blank: bool,
    source: bool,
    script_replacement: bool,
    selection: OnceLock<opener::Selection>,
    report: UnloadReport,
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
        Self::with_source(url, None, None)
    }

    fn with_source(
        url: &Url,
        blank: Option<Arc<crate::http::BlankDocument>>,
        report: Option<UnloadReport>,
    ) -> Slot {
        let origin = blank
            .as_ref()
            .map_or_else(|| url.origin(), |b| b.origin.clone())
            .ascii_serialization();
        if origin == "null" && blank.is_none() {
            return None;
        }
        let mut random = [0u8; 48];
        getrandom::fill(&mut random).ok()?;
        Some(Arc::new(Self {
            url: url.to_string(),
            origin,
            blank,
            key: uuid(&random[..16]),
            id: uuid(&random[16..32]),
            document: uuid(&random[32..]),
            policy: String::new(),
            mode: String::from("auto"),
            serialized: None,
            nav_state: None,
            reasons: None,
            report,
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
        let mut entry = update.entry;
        if crate::http::about_blank(url) {
            entry.blank = self.current.as_ref().and_then(|old| old.blank.clone());
        }
        let origin = entry
            .blank
            .as_ref()
            .map_or_else(|| url.origin(), |b| b.origin.clone());
        if entry.url != url.as_str()
            || !origin.is_tuple()
            || entry.origin != origin.ascii_serialization()
        {
            return;
        }
        entry.report = self
            .current
            .as_ref()
            .filter(|old| old.origin == entry.origin)
            .and_then(|old| old.report.clone());
        self.current = Some(Arc::new(entry));
        // An initial about:blank has no Navigation API entries. It
        // can start publishing them after document.open() replaces its URL.
        self.initial_blank = false;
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
        initiator: Option<&crate::http::NavigationInitiator>,
    ) -> Load {
        let blank = initiator.and_then(|source| source.blank_document.as_ref());
        self.pending = None;
        let proposal = self.proposal.take();
        let url = url?;
        let previous = self.current.clone();
        let source = if crate::http::about_blank(url) {
            let existing = match mode {
                Mode::Reload | Mode::Restore => previous.as_ref(),
                Mode::Traverse(delta) => {
                    super::entry(back, forward, delta).and_then(|v| slot(v).as_ref())
                }
                _ => None,
            };
            existing
                .and_then(|entry| entry.blank.as_ref())
                .or(blank)
                .cloned()
        } else {
            None
        };
        let report = UnloadReport::default();
        let fresh = Entry::with_source(url, source, Some(report.clone()))?;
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
            agent_group: self.agent_group.clone(),
            opener: self.opener.clone(),
            initial_blank: self.initial_blank,
            script_replacement: initiator.is_some_and(|i| i.script_document.is_some()),
            // HTML #create-navigation-params-by-fetching. An opaque
            // caller has no URL referrer even if its client URL matches.
            source: self
                .opener
                .is_source(initiator.and_then(|source| source.referrer.as_ref())),
            selection: Default::default(),
            report,
            mode,
            previous,
            entries,
            position,
        });
        self.pending = Some(snapshot.clone());
        Some(snapshot)
    }

    /// HTML #navigate-ua-inline. An inline failure has an opaque origin.
    /// Neither the requested URL's origin nor the previous group can be
    /// used for this next history slot.
    pub(crate) fn complete_error(&mut self) -> Slot {
        std::mem::take(self).current
    }

    pub(crate) fn complete(&mut self, url: Option<&Url>, crossed: bool) -> Slot {
        let pending = self.pending.take();
        if url.is_some()
            && let Some(snapshot) = pending.as_deref()
        {
            self.agent_group = snapshot.group().clone();
            self.opener = snapshot.opener().clone();
            self.initial_blank = false;
        }
        self.proposal = None;
        let next = url.and_then(|url| {
            pending
                .as_deref()
                .and_then(|s| s.committed_entry(url, crossed))
                .or_else(|| Entry::fresh(url))
        });
        std::mem::replace(&mut self.current, next)
    }
}

impl Snapshot {
    /// The receiving actor and the frontend must make the same
    /// decision. Canceled loads and no-content responses never publish
    /// a new policy or lose the active Document's group.
    #[cfg(test)]
    fn select_group(&self, response: &crate::http::Response) -> bool {
        self.select_in_group(response, false, Default::default())
    }

    pub(crate) fn select_in_group(
        &self,
        response: &crate::http::Response,
        shared: bool,
        popup: crate::http::sandbox::Sandbox,
    ) -> bool {
        if matches!(response.status, 204 | 205) {
            return false;
        }
        self.selection
            .get_or_init(|| {
                if self.script_replacement {
                    return opener::Selection::script(&self.opener, response);
                }
                let redirects = response
                    .timing
                    .as_ref()
                    .and_then(|t| t.opener_redirects.as_deref())
                    .unwrap_or_default();
                opener::Selection::new(
                    &self.opener,
                    self.initial_blank,
                    redirects,
                    opener::Policy::for_navigation(
                        response,
                        &response.referrer,
                        popup,
                        self.blank(&response.url),
                    ),
                    shared.then(|| opener::Navigation {
                        source: self.source,
                        previous: self
                            .previous
                            .as_ref()
                            .and_then(|slot| Url::parse(&slot.url).ok()),
                    }),
                )
            })
            .replacement
            .is_some()
    }

    pub(crate) fn group(&self) -> &crate::agent_cluster::Group {
        self.selection
            .get()
            .and_then(|s| s.replacement.as_ref())
            .unwrap_or(&self.agent_group)
    }

    pub(crate) fn opener(&self) -> &opener::Policy {
        self.selection.get().map_or(&self.opener, |s| &s.policy)
    }

    pub(crate) fn blank(&self, url: &Url) -> Option<&crate::http::BlankDocument> {
        let entry = self.entries[self.position].as_ref()?;
        (crate::http::about_blank(url) && entry.url == url.as_str())
            .then_some(entry.blank.as_deref())
            .flatten()
    }

    pub(crate) fn selected(&self) -> Slot {
        self.entries[self.position].clone()
    }

    fn active(&self, url: &Url, crossed: bool) -> Slot {
        let mut selected = self.selected()?;
        if crossed {
            return None;
        }
        if self.blank(url).is_some() {
            return Some(selected);
        }
        if selected.origin != url.origin().ascii_serialization() {
            return None;
        }
        if selected.url != url.as_str() {
            Arc::make_mut(&mut selected).url = url.to_string();
        }
        Some(selected)
    }

    fn committed_entry(&self, url: &Url, crossed: bool) -> Slot {
        let mut entry = self.active(url, crossed)?;
        // Keep the old entry readable by bootstrap(), whichever runs
        // first. A fresh push already owns this Document's report.
        if !entry
            .report
            .as_ref()
            .is_some_and(|r| Arc::ptr_eq(r, &self.report))
        {
            let current = Arc::make_mut(&mut entry);
            current.report = Some(self.report.clone());
            current.reasons = None;
        }
        Some(entry)
    }

    /// HTML #apply-the-history-step and #unload-a-document-and-its-descendants:
    /// a rapid return can repopulate a target while its old actor is still
    /// in pagehide or unload. Settle that Document's report before seeding
    /// the returning Window. Never stall the UI, an engine, or the network
    /// fetch, and use the same bound as retirement of an unresponsive page.
    pub(crate) async fn wait_for_unload(&self, url: &Url, crossed: bool) {
        if !matches!(self.mode, Mode::Traverse(_)) || crossed {
            return;
        }
        let Some(entry) = self.active(url, false) else {
            return;
        };
        let Some(report) = &entry.report else { return };
        if report.reasons.get().is_some()
            || report.writers.load(Ordering::Acquire) == 0
            || self
                .previous
                .as_ref()
                .and_then(|entry| entry.report.as_ref())
                .is_some_and(|active| Arc::ptr_eq(active, report))
        {
            return;
        }
        // Create the waiter before rechecking both completion paths. A
        // finish or cancellation between checks must not lose the wake.
        let finished = report.finished.notified();
        if report.reasons.get().is_none() && report.writers.load(Ordering::Acquire) != 0 {
            let _ = tokio::time::timeout(crate::js::PAGE_END_GRACE, finished).await;
        }
    }

    /// Only descriptors travel into a fresh Realm. Serialized state stays
    /// in the joint history slot until an operation needs that value. The
    /// index is private to this Window and never indexes another origin.
    pub(crate) fn bootstrap(
        &self,
        url: &Url,
        origin: &url::Origin,
        crossed: bool,
    ) -> Option<Restoration> {
        if !origin.is_tuple()
            || *origin
                != self
                    .blank(url)
                    .map_or_else(|| url.origin(), |b| b.origin.clone())
        {
            return None;
        }
        let current = self.active(url, crossed)?;
        let matching = |slot: &Slot| {
            slot.as_ref()
                .is_some_and(|value| value.origin == current.origin)
        };
        let mut first = self.position;
        let mut last = first;
        while first > 0 && matching(&self.entries[first - 1]) {
            first -= 1;
        }
        while last + 1 < self.entries.len() && matching(&self.entries[last + 1]) {
            last += 1;
        }
        let mut values = Vec::new();
        let mut entries = Vec::with_capacity(last - first + 1);
        let mut previous_id = None;
        for slot in &self.entries[first..=last] {
            let value = slot.as_ref()?;
            let value = if value.id == current.id {
                &current
            } else {
                value
            };
            let include_reasons = matches!(self.mode, Mode::Traverse(_)) && value.id == current.id;
            entries.push(
                (previous_id != Some(&value.id))
                    .then(|| Summary::new(value, &mut values, include_reasons)),
            );
            previous_id = Some(&value.id);
        }
        let from = self
            .previous
            .as_ref()
            .filter(|entry| entry.origin == current.origin && self.mode != Mode::Restore)
            .map(|entry| Summary::new(entry, &mut values, false));
        #[derive(Serialize)]
        struct Data<'a> {
            entries: Vec<Option<Summary<'a>>>,
            at: usize,
            index: usize,
            length: usize,
            from: Option<Summary<'a>>,
            kind: &'static str,
        }
        let header = serde_json::to_string(&Data {
            entries,
            at: self.position - first,
            index: self.position,
            length: self.entries.len(),
            from,
            kind: self.mode.label(),
        })
        .ok()?;
        self.report.writers.fetch_add(1, Ordering::Release);
        Some(Restoration {
            header,
            values,
            writer: ReportWriter(self.report.clone()),
        })
    }
}

pub(crate) struct Restoration {
    writer: ReportWriter,
    pub(crate) header: String,
    values: Vec<Arc<Entry>>,
}

impl Restoration {
    /// HTML #unload-a-document, after pagehide, visibilitychange and unload.
    pub(crate) fn finish_unload(&self, reasons: String) {
        if self.writer.0.reasons.set(reasons).is_ok() {
            self.writer.0.finished.notify_waiters();
        }
    }

    pub(crate) fn state(&self, index: usize, classic: bool) -> Option<&str> {
        let entry = self.values.get(index)?;
        if classic {
            entry.serialized.as_deref()
        } else {
            entry.nav_state.as_deref()
        }
    }

    pub(crate) fn allocations(&self, mut visit: impl FnMut(usize, usize)) {
        let report = |r: &UnloadReport| {
            (
                Arc::as_ptr(r) as usize,
                std::mem::size_of::<UnloadState>() + r.reasons.get().map_or(0, String::capacity),
            )
        };
        let (address, size) = report(&self.writer.0);
        visit(address, size);
        if self.header.capacity() > 0 {
            visit(self.header.as_ptr() as usize, self.header.capacity());
        }
        if self.values.capacity() > 0 {
            visit(
                self.values.as_ptr() as usize,
                self.values.capacity() * std::mem::size_of::<Arc<Entry>>(),
            );
        }
        for v in &self.values {
            if let Some(r) = &v.report {
                let (address, size) = report(r);
                visit(address, size);
            }
            visit(
                Arc::as_ptr(v) as usize,
                std::mem::size_of::<Entry>()
                    + v.url.capacity()
                    + v.origin.capacity()
                    + v.key.capacity()
                    + v.id.capacity()
                    + v.document.capacity()
                    + v.policy.capacity()
                    + v.mode.capacity()
                    + [&v.serialized, &v.nav_state, &v.reasons]
                        .into_iter()
                        .flatten()
                        .map(String::capacity)
                        .sum::<usize>(),
            );
        }
    }
}

#[derive(Serialize)]
struct Summary<'a> {
    url: &'a str,
    origin: &'a str,
    key: &'a str,
    id: &'a str,
    document: &'a str,
    policy: &'a str,
    mode: &'a str,
    state: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasons: Option<&'a str>,
}
impl<'a> Summary<'a> {
    fn new(value: &'a Arc<Entry>, values: &mut Vec<Arc<Entry>>, include_reasons: bool) -> Self {
        let state = (value.serialized.is_some() || value.nav_state.is_some()).then(|| {
            let index = values.len();
            values.push(value.clone());
            index
        });
        Self {
            url: &value.url,
            origin: &value.origin,
            key: &value.key,
            id: &value.id,
            document: &value.document,
            policy: &value.policy,
            mode: &value.mode,
            state,
            reasons: if include_reasons {
                value
                    .report
                    .as_deref()
                    .and_then(|r| r.reasons.get())
                    .or(value.reasons.as_ref())
                    .map(String::as_str)
            } else {
                None
            },
        }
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
            .prepare(mode, Some(url), back, forward, |entry| entry, None)
            .unwrap()
    }

    #[test]
    fn cross_origin_opener_policy_is_committed_only_with_the_document() {
        let url = address("page");
        let mut cursor = Cursor::default();
        let key = cursor.agent_group.obtain(url.origin(), false, false);
        assert!(!key.origin_keyed);
        let mut response = crate::http::blank_response(&url);
        response.headers.extend([
            ("Cross-Origin-Opener-Policy".into(), "same-origin".into()),
            (
                "Cross-Origin-Embedder-Policy".into(),
                "credentialless".into(),
            ),
        ]);
        let canceled = plan(&mut cursor, Mode::Push, &url, &[], &[]);
        assert!(canceled.select_group(&response));
        let ignored = plan(&mut cursor, Mode::Push, &url, &[], &[]);
        response.status = 204;
        assert!(!ignored.select_group(&response));
        assert_eq!(
            cursor.agent_group.obtain(url.origin(), false, false).id,
            key.id
        );
        let committed = plan(&mut cursor, Mode::Push, &url, &[], &[]);
        response.status = 200;
        assert!(committed.select_group(&response));
        let expected = committed.group().obtain(url.origin(), false, false);
        assert!(expected.origin_keyed);
        assert_ne!(key.id, expected.id);
        cursor.complete(Some(&url), false);
        assert_eq!(
            cursor.agent_group.obtain(url.origin(), false, false).id,
            expected.id
        );
        let reload = plan(&mut cursor, Mode::Reload, &url, &[], &[]);
        assert!(!reload.select_group(&response));
        assert_eq!(
            reload.group().obtain(url.origin(), false, false).id,
            expected.id
        );
    }

    #[test]
    fn coop_script_replacement_bypasses_fetch_selection_only_for_that_entry() {
        let url = address("script");
        let mut cursor = Cursor::default();
        let mut response = crate::http::blank_response(&url);
        response
            .headers
            .push(("Cross-Origin-Opener-Policy".into(), "same-origin".into()));
        let first = plan(&mut cursor, Mode::Push, &url, &[], &[]);
        assert!(first.select_group(&response));
        cursor.complete(Some(&url), false);
        let mut initiator = crate::http::NavigationInitiator::document(&url, Default::default());
        initiator.script_document = Some(Arc::new(crate::http::ScriptDocument {
            embedder_policy: Default::default(),
            html: "<title>script</title>".to_owned(),
            policies: vec![],
            referrer: String::new(),
        }));
        let next = cursor
            .prepare::<Slot>(Mode::Replace, Some(&url), &[], &[], |s| s, Some(&initiator))
            .unwrap();
        let synthetic = crate::http::blank_response(&url);
        assert!(!next.select_group(&synthetic));
        assert_eq!(next.opener().value, opener::Value::SameOrigin);
        cursor.complete(Some(&url), false);
        let reload = plan(&mut cursor, Mode::Reload, &url, &[], &[]);
        assert!(reload.select_group(&synthetic));
        assert_eq!(reload.opener().value, opener::Value::UnsafeNone);
    }

    #[test]
    fn about_blank_history_retains_the_source_only_for_its_own_entry() {
        let here = address("page");
        let url = crate::http::parse_about_blank("ABOUT:blank?q#part").unwrap();
        for value in [
            "about:BLANK",
            "about:srcdoc",
            "about:///blank",
            "about://user@host/blank",
            "about:blank/",
        ] {
            assert!(crate::http::parse_about_blank(value).is_none(), "{value}");
        }
        let source = Arc::new(crate::http::BlankDocument {
            origin: here.origin(),
            creation: here.clone(),
            base: address("private/").to_string(),
            policies: vec![],
            policy: Default::default(),
            source_id: 7,
            embedder_policy: Default::default(),
            source_agent: 5,
        });
        let mut cursor = Cursor::default();
        let mut initiator = crate::http::NavigationInitiator::document(&here, Default::default());
        initiator.blank_document = Some(source.clone());
        let snapshot = cursor
            .prepare::<Slot>(Mode::Replace, Some(&url), &[], &[], |s| s, Some(&initiator))
            .unwrap();
        assert!(snapshot.active(&url, true).is_none());
        assert!(!snapshot.select_group(&crate::http::blank_response(&url)));
        assert_eq!(snapshot.opener().known_origin(), Some(&source.origin));
        assert!(snapshot.bootstrap(&url, &url.origin(), false).is_none());
        let view = snapshot.bootstrap(&url, &here.origin(), false).unwrap();
        assert!(!view.header.contains("private"));
        cursor.complete(Some(&url), false);
        let reload = plan(&mut cursor, Mode::Reload, &url, &[], &[]);
        assert_eq!(reload.blank(&url).unwrap().creation, here);
        assert!(!reload.select_in_group(
            &crate::http::blank_response(&url),
            false,
            crate::http::sandbox::Sandbox::attribute(Some(""))
        ));
        assert_ne!(reload.opener().known_origin(), Some(&source.origin));
        let old = cursor.current.clone();
        let other = plan(&mut cursor, Mode::Push, &here, &[], &[]);
        assert!(other.blank(&url).is_none());
        cursor.complete(Some(&here), false);
        let restored = plan(&mut cursor, Mode::Traverse(-1), &url, &[old], &[]);
        assert_eq!(restored.blank(&url).unwrap().base, source.base);
        assert!(restored.blank(&here).is_none());
    }

    #[tokio::test]
    async fn unload_reasons_wait_for_a_retired_writer_and_wake_on_discard() {
        for finish in [false, true] {
            let mut cursor = Cursor::default();
            let url = address("page");
            let away = address("away");
            let first = plan(&mut cursor, Mode::Push, &url, &[], &[]);
            let actor = first.bootstrap(&url, &url.origin(), false).unwrap();
            cursor.complete(Some(&url), false);
            let back = [cursor.current.clone()];
            let here = plan(&mut cursor, Mode::Traverse(-1), &url, &back, &[]);
            assert!(futures::poll!(std::pin::pin!(here.wait_for_unload(&url, false))).is_ready());
            plan(&mut cursor, Mode::Push, &away, &back, &[]);
            cursor.complete(Some(&away), false);
            let history = plan(&mut cursor, Mode::Traverse(-1), &url, &back, &[]);
            assert!(futures::poll!(std::pin::pin!(history.wait_for_unload(&url, true))).is_ready());
            let mut wait = std::pin::pin!(history.wait_for_unload(&url, false));
            assert!(futures::poll!(&mut wait).is_pending());
            if finish {
                actor.finish_unload("last blocker".into());
                assert!(futures::poll!(&mut wait).is_ready());
            } else {
                drop(actor);
                assert!(futures::poll!(&mut wait).is_ready());
            }
            let ready = history.bootstrap(&url, &url.origin(), false).unwrap();
            assert_eq!(ready.header.contains("last blocker"), finish);
            assert!(
                futures::poll!(std::pin::pin!(history.wait_for_unload(&url, false))).is_ready()
            );
        }
    }

    #[test]
    fn unload_reasons_reach_only_a_same_origin_traversal_of_the_retired_document() {
        let url = address("history");
        let second = address("second");
        let mut c = Cursor::default();
        let first = plan(&mut c, Mode::Push, &url, &[], &[]);
        let actor = first.bootstrap(&url, &url.origin(), false).unwrap();
        c.complete(Some(&url), false);
        let initial = c.current.clone();
        let mut pushed = (**initial.as_ref().unwrap()).clone();
        pushed.reasons = Some("early".into());
        pushed.id = "new".into();
        pushed.report = None;
        c.observe(
            Metadata {
                entry: pushed,
                destination: None,
                state: None,
            },
            Some(&url),
        );
        let past = c.current.clone();
        let outgoing = plan(
            &mut c,
            Mode::Push,
            &second,
            std::slice::from_ref(&initial),
            &[],
        );
        c.complete(Some(&second), false);
        actor.finish_unload("late".into());
        actor.finish_unload("duplicate".into());
        let hidden = outgoing
            .bootstrap(&second, &second.origin(), false)
            .unwrap();
        assert!(!hidden.header.contains("reasons"));
        let back = [initial, past];
        let history = plan(&mut c, Mode::Traverse(-1), &url, &back, &[]);
        assert!(history.bootstrap(&url, &url.origin(), true).is_none());
        let other = c.complete(Some(&url), false);
        let restored = history.bootstrap(&url, &url.origin(), false).unwrap();
        let header: serde_json::Value = serde_json::from_str(&restored.header).unwrap();
        assert_eq!(header["entries"][1]["reasons"], "late");
        assert!(header["entries"][0].get("reasons").is_none());
        assert!(!restored.header.contains("early"));
        assert!(!restored.header.contains("duplicate"));
        restored.finish_unload("next".into());
        let reload = plan(&mut c, Mode::Reload, &url, &[], &[other]);
        assert!(
            !reload
                .bootstrap(&url, &url.origin(), false)
                .unwrap()
                .header
                .contains("reasons")
        );
        let view = plan(&mut c, Mode::Push, &second, &[], &[]);
        assert!(
            !view
                .bootstrap(&second, &second.origin(), false)
                .unwrap()
                .header
                .contains("reasons")
        );
        let retired = c.complete(Some(&second), false);
        let next = plan(&mut c, Mode::Traverse(-1), &url, &[retired], &[]);
        let header = next.bootstrap(&url, &url.origin(), false).unwrap().header;
        assert!(header.contains(r#""reasons":"next""#));
        assert!(!header.contains("late"));
    }

    #[test]
    fn navigation_api_does_not_copy_dormant_serialized_state_into_bootstrap() {
        let url = address("history");
        let mut current = Entry::fresh(&url).unwrap();
        Arc::make_mut(&mut current).nav_state = Some("x".repeat(64 * 1024));
        let mut state = Cursor {
            current: Some(current),
            ..Default::default()
        };
        let next = address("new");
        let snapshot = plan(&mut state, Mode::Push, &next, &[], &[]);
        let view = snapshot.bootstrap(&next, &next.origin(), false).unwrap();
        assert!(view.header.len() < 2048);
        assert_eq!(view.state(0, false).unwrap().len(), 65536);
        assert!(view.state(0, true).is_none());
        assert!(view.state(20, false).is_none());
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
        let visible = snapshot
            .bootstrap(&next, &next.origin(), false)
            .unwrap()
            .header;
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
