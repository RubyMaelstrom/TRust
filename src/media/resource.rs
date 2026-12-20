//! Fetching media resources: HTML #concept-media-load-resource's resource
//! fetch algorithm, with byte-range requests (Fetch #concept-request-add-range-header)
//! so that a resource can be read out of order (an MP4 movie box at its end,
//! seeking) without downloading everything first.
//!
//! [`HttpSource`] is a [`ByteSource`]: the player's control thread reads
//! from it and blocks until the bytes arrive. Downloads run on the network
//! runtime into a bounded cache of byte runs; a download pauses once it is
//! far enough ahead of the reader (HTML lets the user agent suspend a load
//! and fire `suspend`), and a read outside what is cached or coming starts a
//! new range request.

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::demux::{BeforeWait, ByteSource, InterruptRead, ReadInterrupt};

/// How far a download may run ahead of the reader before it pauses.
const READ_AHEAD: u64 = 16 << 20;
/// Cached bytes kept behind the reader (short backward seeks, re-reads).
const KEEP_BEHIND: u64 = 4 << 20;
/// A read this close ahead of an active download waits for it instead of
/// starting another request.
const WAIT_AHEAD: u64 = 512 << 10;
/// HTML #media-element-stall-timeout (3 seconds is the suggested value).
const STALL_TIMEOUT: Duration = Duration::from_secs(3);

/// Network activity the media element reports as events (HTML
/// #concept-media-load-resource): `progress` while bytes arrive (about every
/// 350 ms), `suspend` when the download pauses, `stalled` when bytes stop
/// arriving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkEvent {
    Progress,
    Suspend,
    Stalled,
    /// The whole resource has been fetched.
    Complete,
}

pub type NetworkEvents = Arc<dyn Fn(NetworkEvent) + Send + Sync>;

struct Download {
    id: u64,
    /// The next byte this download will deliver.
    next: u64,
    cancel: Arc<crate::http::BodyFlow>,
}

#[derive(Default)]
struct State {
    // Position changes wake a read even if this range never responds.
    repositioned: u64,
    /// Cached runs of bytes keyed by their start offset; never overlapping.
    runs: BTreeMap<u64, Vec<u8>>,
    cached: u64,
    length: Option<u64>,
    /// The server honoured a range request (HTTP 206).
    ranges: Option<bool>,
    /// HTML #verify-a-media-response tracks the origins contributing
    /// partial responses independently of the cumulative response taint.
    range_origin: RangeOrigin,
    download: Option<Download>,
    error: Option<String>,
    /// The reader's latest position, for read-ahead and eviction.
    position: u64,
    last_data: Option<Instant>,
    last_progress: Option<Instant>,
    suspended: bool,
    complete: bool,
}

#[derive(Default)]
enum RangeOrigin {
    #[default]
    None,
    One(url::Origin),
    Multiple,
}

impl RangeOrigin {
    /// A network Response always has a URL after Fetch #main-fetch.
    /// Only CORS-same-origin responses can cross a range-origin boundary.
    fn accept(&mut self, origin: &url::Origin, opaque: bool) -> bool {
        match self {
            Self::None => *self = Self::One(origin.clone()),
            Self::One(previous) if previous == origin => {}
            _ if opaque => return false,
            _ => *self = Self::Multiple,
        }
        true
    }
}

struct Shared {
    state: Mutex<State>,
    arrived: Condvar,
    resume: tokio::sync::Notify,
    aborted: AtomicBool,
    next_id: AtomicU64,
    /// Shared with the frame and audio consumers, including after
    /// metadata is available. Unknown and opaque both block readback.
    opaque: Arc<AtomicBool>,
    /// Final response origins for the diagnostic API.
    origins: Mutex<Vec<url::Origin>>,
}

/// The origins that answered a media resource's requests.
#[derive(Clone)]
pub struct ResponseOrigins(Arc<Shared>);

impl ResponseOrigins {
    pub fn get(&self) -> Vec<url::Origin> {
        self.0
            .origins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// An HTTP(S) media resource.
pub struct HttpSource {
    shared: Arc<Shared>,
    request: crate::http::Request,
    runtime: tokio::runtime::Handle,
    events: NetworkEvents,
    on_wait: Option<BeforeWait>,
}

/// Interrupts a source's blocked reads from another thread (seeking,
/// teardown).
#[derive(Clone)]
pub struct AbortHandle(Arc<Shared>);

impl AbortHandle {
    pub fn abort(&self) {
        self.0.aborted.store(true, Ordering::Release);
        let state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(download) = &state.download {
            download.cancel.cancel();
        }
        drop(state);
        self.0.arrived.notify_all();
        self.0.resume.notify_waiters();
    }
}

impl HttpSource {
    /// `request` is the potential-CORS request the element prepared
    /// (destination "audio"/"video", its referrer and credentials); each
    /// range request is a copy with a `Range` header.
    pub(crate) fn new(
        request: crate::http::Request,
        runtime: tokio::runtime::Handle,
        events: NetworkEvents,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::default(),
                arrived: Condvar::new(),
                resume: tokio::sync::Notify::new(),
                aborted: AtomicBool::new(false),
                next_id: AtomicU64::new(1),
                origins: Mutex::new(Vec::new()),
                opaque: Arc::new(AtomicBool::new(true)),
            }),
            request,
            runtime,
            events,
            on_wait: None,
        }
    }

    pub fn abort_handle(&self) -> AbortHandle {
        AbortHandle(self.shared.clone())
    }

    pub(crate) fn response_taint(&self) -> Arc<AtomicBool> {
        self.shared.opaque.clone()
    }

    pub fn response_origins(&self) -> ResponseOrigins {
        ResponseOrigins(self.shared.clone())
    }

    /// Whether the server honoured a range request; `None` before the
    /// first response.
    pub fn ranges_supported(&self) -> Option<bool> {
        self.lock().ranges
    }

    /// Whether every byte of the resource has been fetched.
    pub fn complete(&self) -> bool {
        self.lock().complete
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start a range request at `offset`, replacing any running download.
    fn start(&self, state: &mut State, offset: u64) {
        if let Some(old) = state.download.take() {
            old.cancel.cancel();
        }
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel = crate::http::BodyFlow::new();
        state.download = Some(Download {
            id,
            next: offset,
            cancel: cancel.clone(),
        });
        state.error = None;
        state.suspended = false;
        let mut request = self.request.clone();
        request
            .headers
            .retain(|(name, _)| !name.eq_ignore_ascii_case("range"));
        // HTML #concept-media-load-resource: "add a range header" for the
        // byte range needed; `bytes=0-` from the start asks whether the
        // server supports ranges at all, as Chrome and Firefox do.
        request
            .headers
            .push((String::from("Range"), format!("bytes={offset}-")));
        let shared = self.shared.clone();
        let events = self.events.clone();
        self.runtime.spawn(async move {
            download(shared, request, id, offset, cancel, events).await;
        });
    }

    /// Copy cached bytes at `offset` into `buf`; how many.
    fn copy_cached(state: &State, offset: u64, buf: &mut [u8]) -> usize {
        let Some((&start, run)) = state.runs.range(..=offset).next_back() else {
            return 0;
        };
        let end = start + run.len() as u64;
        if offset >= end {
            return 0;
        }
        let from = (offset - start) as usize;
        let count = buf.len().min(run.len() - from);
        buf[..count].copy_from_slice(&run[from..from + count]);
        count
    }
}

/// One range request's transfer into the cache.
async fn download(
    shared: Arc<Shared>,
    request: crate::http::Request,
    id: u64,
    offset: u64,
    cancel: Arc<crate::http::BodyFlow>,
    events: NetworkEvents,
) {
    let fail = |message: String| {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.download.as_ref().is_some_and(|d| d.id == id) {
            state.error = Some(message);
            state.download = None;
        }
        drop(state);
        shared.arrived.notify_all();
    };
    // A stalled response can be replaced before even its headers arrive.
    // Use Fetch's cancellation notification for all three wait points.
    let (mut response, body) = tokio::select! {
        biased;
        () = cancel.cancelled() => return,
        response = crate::http::fetch_script_streaming(&request) => match response {
            Ok(result) => result,
            Err(error) => return fail(error.message),
        },
    };
    // HTML #concept-media-load-resource uses the unsafe response's
    // bytes and headers. Only Fetch's filtered result, before unwrapping,
    // knows whether any no-CORS redirect crossed the client origin.
    let opaque = response.is_opaque();
    response.unfilter();
    let origin = response.url.origin();
    let mut skip;
    let length;
    let mut next = offset;
    let mut end = u64::MAX;
    let ranged;
    match response.status {
        206 => {
            // HTML #verify-a-media-response validates the first field,
            // not equality with the request. RFC 9110 §§14.4,15.3.7.1:
            // place only the returned interval at its actual position.
            let range = response
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-range"));
            let Some((start, limit, total)) =
                range.and_then(|(_, value)| parse_content_range(value))
            else {
                return fail(String::from("invalid Content-Range"));
            };
            if response
                .content_type
                .split(';')
                .next()
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("multipart/byteranges"))
            {
                return fail(String::from("expected a single byte range"));
            }
            end = limit;
            skip = offset.saturating_sub(start).min(end - start);
            next = start + skip;
            length = total;
            ranged = true;
        }
        200 => {
            // The server ignored the range: the body starts at 0.
            skip = offset;
            length = crate::http::header_list_get(&response.headers, "content-length")
                .and_then(|value| value.trim().parse::<u64>().ok());
            ranged = false;
        }
        status => return fail(format!("HTTP status {status}")),
    }
    {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.download.as_ref().is_some_and(|d| d.id == id) {
            return;
        }
        if ranged && !state.range_origin.accept(&origin, opaque) {
            drop(state);
            return fail(String::from(
                "media range response crossed origins without CORS",
            ));
        }
        // Publish before a single byte can reach a decoder. A later
        // same-origin range cannot undo an earlier opaque response.
        if state.ranges.is_none() || opaque {
            shared.opaque.store(opaque, Ordering::Release);
        }
        {
            let mut origins = shared.origins.lock().unwrap_or_else(|e| e.into_inner());
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
        if length.is_some() {
            state.length = length;
        }
        if state.ranges.is_none() || ranged {
            state.ranges = Some(ranged);
        }
    }
    // When a server returns a later portion of the representation
    // the reader may need a separate request for the missing prefix.
    if next > offset {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(download) = state.download.as_mut().filter(|d| d.id == id) {
            download.next = next;
        }
        drop(state);
        shared.arrived.notify_all();
    }
    let mut body = match body {
        Some(body) => body,
        None => {
            // The whole body arrived with the header section.
            let bytes = range_piece(&response.body, &mut skip, end - next);
            store(&shared, id, next, bytes, &events);
            finish(&shared, id, next + bytes.len() as u64, &events);
            return;
        }
    };
    loop {
        // Pause while far enough ahead of the reader. Register before
        // looking at the position so a concurrent read cannot be lost.
        loop {
            let resumed = shared.resume.notified();
            let (ahead, current) = {
                let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    next.saturating_sub(state.position) > READ_AHEAD,
                    state.download.as_ref().is_some_and(|d| d.id == id),
                )
            };
            if !current || cancel.is_cancelled() || shared.aborted.load(Ordering::Acquire) {
                return;
            }
            if !ahead {
                break;
            }
            let newly = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                !std::mem::replace(&mut state.suspended, true)
            };
            if newly {
                events(NetworkEvent::Suspend);
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                () = resumed => {}
            }
        }
        shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .suspended = false;
        let piece = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            piece = body.next() => piece,
        };
        match piece {
            Ok(Some(bytes)) => {
                let bytes = range_piece(&bytes, &mut skip, end - next);
                if !bytes.is_empty() {
                    store(&shared, id, next, bytes, &events);
                    next += bytes.len() as u64;
                }
                if next == end {
                    finish(&shared, id, next, &events);
                    return;
                }
            }
            Ok(None) => {
                finish(&shared, id, next, &events);
                return;
            }
            Err(error) => {
                // The per-response size cap or a dropped connection: the
                // reader restarts from where it is if it needs more.
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.download.as_ref().is_some_and(|d| d.id == id) {
                    if state.length.is_some_and(|len| next >= len) {
                        drop(state);
                        finish(&shared, id, next, &events);
                        return;
                    }
                    state.download = None;
                    if next == offset {
                        state.error = Some(error);
                    }
                }
                drop(state);
                shared.arrived.notify_all();
                return;
            }
        }
    }
}

/// A partial response can include a prefix before the desired offset.
/// Slice without moving the remainder, even for 64-bit media positions
/// on a 32-bit host. No bytes beyond the declared interval enter cache.
fn range_piece<'a>(bytes: &'a [u8], skip: &mut u64, remaining: u64) -> &'a [u8] {
    let prefix = (*skip).min(bytes.len() as u64);
    *skip -= prefix;
    let bytes = &bytes[prefix as usize..];
    &bytes[..remaining.min(bytes.len() as u64) as usize]
}

/// Append bytes delivered by download `id` at `offset`.
fn store(shared: &Shared, id: u64, offset: u64, bytes: &[u8], events: &NetworkEvents) {
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    if !state.download.as_ref().is_some_and(|d| d.id == id) {
        return;
    }
    insert(&mut state, offset, bytes);
    if let Some(download) = state.download.as_mut() {
        download.next = offset + bytes.len() as u64;
    }
    let now = Instant::now();
    state.last_data = Some(now);
    let progress = state
        .last_progress
        .is_none_or(|last| now.duration_since(last) >= Duration::from_millis(350));
    if progress {
        state.last_progress = Some(now);
    }
    evict(&mut state);
    drop(state);
    shared.arrived.notify_all();
    if progress {
        events(NetworkEvent::Progress);
    }
}

fn finish(shared: &Shared, id: u64, end: u64, events: &NetworkEvents) {
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    if !state.download.as_ref().is_some_and(|d| d.id == id) {
        return;
    }
    state.download = None;
    if state.length.is_none() && state.ranges == Some(false) {
        state.length = Some(end);
    }
    let complete = state.length.is_some_and(|len| covered(&state, 0, len));
    state.complete = complete;
    drop(state);
    shared.arrived.notify_all();
    events(NetworkEvent::Progress);
    if complete {
        events(NetworkEvent::Complete);
    }
}

/// Whether the cache holds every byte of `start..end`.
fn covered(state: &State, start: u64, end: u64) -> bool {
    let mut at = start;
    for (&run_start, run) in state.runs.range(..end) {
        let run_end = run_start + run.len() as u64;
        if run_start > at {
            return false;
        }
        at = at.max(run_end);
        if at >= end {
            return true;
        }
    }
    at >= end
}

/// Add bytes to the run cache, merging with an adjacent run.
fn insert(state: &mut State, offset: u64, bytes: &[u8]) {
    // Skip bytes some run already holds.
    let mut offset = offset;
    let mut bytes = bytes;
    if let Some((&start, run)) = state.runs.range(..=offset).next_back() {
        let end = start + run.len() as u64;
        if end > offset {
            let overlap = ((end - offset) as usize).min(bytes.len());
            offset += overlap as u64;
            bytes = &bytes[overlap..];
        }
    }
    if bytes.is_empty() {
        return;
    }
    // Trim where the next run begins.
    if let Some((&next_start, _)) = state.runs.range(offset + 1..).next() {
        let room = (next_start - offset) as usize;
        bytes = &bytes[..bytes.len().min(room)];
    }
    state.cached += bytes.len() as u64;
    let append_to = state
        .runs
        .range(..=offset)
        .next_back()
        .filter(|(start, run)| **start + run.len() as u64 == offset)
        .map(|(start, _)| *start);
    match append_to {
        Some(start) => state
            .runs
            .get_mut(&start)
            .expect("present")
            .extend_from_slice(bytes),
        None => {
            state.runs.insert(offset, bytes.to_vec());
        }
    }
}

/// Bound the cache: drop what lies far behind the reader, then runs that
/// are not near it.
fn evict(state: &mut State) {
    let limit = READ_AHEAD + KEEP_BEHIND + (8 << 20);
    if state.cached <= limit {
        return;
    }
    let keep_from = state.position.saturating_sub(KEEP_BEHIND);
    let starts: Vec<u64> = state.runs.keys().copied().collect();
    for start in starts {
        if state.cached <= limit {
            break;
        }
        let Some(run) = state.runs.get(&start) else {
            continue;
        };
        let end = start + run.len() as u64;
        if end <= keep_from {
            state.cached -= run.len() as u64;
            state.runs.remove(&start);
        } else if start < keep_from {
            let drop = (keep_from - start) as usize;
            let mut run = state.runs.remove(&start).expect("present");
            run.drain(..drop);
            state.cached -= drop as u64;
            state.runs.insert(keep_from, run);
        }
    }
    // Runs far ahead of the reader (other than the active download) go
    // next; they can be fetched again.
    while state.cached > limit {
        let Some((&start, _)) = state
            .runs
            .iter()
            .rev()
            .find(|(start, _)| **start > state.position + READ_AHEAD)
        else {
            break;
        };
        let run = state.runs.remove(&start).expect("present");
        state.cached -= run.len() as u64;
    }
}

/// RFC 9110 §14.4 single-part byte response. Return the first offset,
/// exclusive end and (when known) representation length. Never merge
/// a reversed, unrepresentable or out-of-bounds interval.
fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let value = value.trim_matches([' ', '\t']);
    value
        .get(..6)
        .filter(|prefix| prefix.eq_ignore_ascii_case("bytes "))?;
    let (range, total) = value[6..].split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    let first = number(first)?;
    let end = number(last)?.checked_add(1)?;
    let total = if total == "*" {
        None
    } else {
        Some(number(total)?)
    };
    (first < end && total.is_none_or(|length| length >= end)).then_some((first, end, total))
}

impl ByteSource for HttpSource {
    fn interrupt_callback(&self) -> Option<InterruptRead> {
        let weak = Arc::downgrade(&self.shared);
        Some(Arc::new(move |why| {
            let Some(shared) = weak.upgrade() else {
                return;
            };
            match why {
                ReadInterrupt::Abort => AbortHandle(shared).abort(),
                ReadInterrupt::Reposition => {
                    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.repositioned = state.repositioned.wrapping_add(1);
                    drop(state);
                    shared.arrived.notify_all();
                }
            }
        }))
    }

    fn set_wait_callback(&mut self, callback: BeforeWait) {
        self.on_wait = Some(callback);
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self.lock();
        state.position = offset;
        let position_id = state.repositioned;
        let mut started = false;
        let mut on_wait = self.on_wait.as_ref();
        // Requests made for this read; a server that keeps answering
        // without the bytes asked for must not be asked forever.
        let mut attempts = 0;
        loop {
            if self.shared.aborted.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "media load aborted",
                ));
            }
            if state.repositioned != position_id {
                // This is a restart at a new position, not a retry of
                // the same read (which "Interrupted" would request).
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let copied = Self::copy_cached(&state, offset, buf);
            if copied > 0 {
                // The reader advanced: let a paused download continue.
                self.shared.resume.notify_waiters();
                return Ok(copied);
            }
            if state.length.is_some_and(|len| offset >= len) {
                return Ok(0);
            }
            if let Some(error) = state.error.take()
                && started
            {
                return Err(io::Error::other(error));
            }
            if let Some(notify) = on_wait.take() {
                // Don't run a player callback under the cache lock. Check
                // the cache again in case data arrived during the callback.
                drop(state);
                if !notify() {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                state = self.lock();
                continue;
            }
            let coming = state
                .download
                .as_ref()
                .is_some_and(|d| d.next <= offset && offset - d.next <= WAIT_AHEAD);
            if !coming {
                if started && state.download.is_none() && state.error.is_none() {
                    // The download ended without reaching `offset`: the
                    // resource is shorter than its length claimed.
                    if state.length.is_none() {
                        return Ok(0);
                    }
                }
                if started && state.ranges == Some(false) && offset > 0 && state.download.is_none()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "server does not support range requests",
                    ));
                }
                attempts += 1;
                if attempts > 3 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "media resource did not deliver the requested bytes",
                    ));
                }
                self.start(&mut state, offset);
                started = true;
            }
            let (next, timeout) = self
                .shared
                .arrived
                .wait_timeout(state, STALL_TIMEOUT)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
            if timeout.timed_out() && state.last_data.is_none_or(|t| t.elapsed() >= STALL_TIMEOUT) {
                drop(state);
                (self.events)(NetworkEvent::Stalled);
                state = self.lock();
            }
        }
    }

    fn len(&self) -> Option<u64> {
        self.lock().length
    }

    fn seekable(&self) -> bool {
        let state = self.lock();
        state.ranges == Some(true) || state.complete
    }
}

impl Drop for HttpSource {
    fn drop(&mut self) {
        self.abort_handle().abort();
    }
}

/// A local file (a `file:` media resource of a local document).
pub struct FileSource {
    file: std::fs::File,
    len: u64,
}

impl FileSource {
    pub fn open(path: &std::path::Path) -> io::Result<Self> {
        let file = std::fs::File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(Self {
            len: metadata.len(),
            file,
        })
    }
}

impl ByteSource for FileSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_at(buf, offset)
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            self.file.seek_read(buf, offset)
        }
    }

    fn len(&self) -> Option<u64> {
        Some(self.len)
    }

    fn seekable(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests;
