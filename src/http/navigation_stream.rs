//! An admitted network navigation body. HTTP, Fetch and redirects use the
//! usual BodyStream. HTML's character decoder is independently incremental.
//! See WHATWG HTML (c4aab9ee), #read-html and #encoding-sniffing-algorithm.

use super::*;
use encoding_rs::{CoderResult, Encoding};
use std::task::Poll;
use tokio::sync::{mpsc, oneshot};

const INPUT_QUEUE: usize = 4;
const INPUT_CHUNK_BYTES: usize = 16 * 1024;

type BodyRead = (BodyStream, Result<Option<Vec<u8>>, String>);

enum Tail {
    Idle(BodyStream),
    Reading(futures::future::BoxFuture<'static, BodyRead>),
    Complete { body: BodyStream, response_end: f64 },
}

impl Tail {
    async fn next(self) -> BodyRead {
        match self {
            Self::Idle(mut body) => {
                let piece = body.next().await;
                (body, piece)
            }
            Self::Reading(read) => read.await,
            Self::Complete { body, .. } => (body, Ok(None)),
        }
    }
}

pub(crate) struct BodyPrefix {
    bytes: Vec<u8>,
    ends: [Option<usize>; INPUT_QUEUE + 1],
    tail: Tail,
}

impl BodyPrefix {
    pub(crate) async fn read(mut body: BodyStream) -> Result<Self, String> {
        let mut bytes = Vec::new();
        let mut ends = [None; INPUT_QUEUE + 1];
        // Resolve even a split BOM before installing the parser, as for an
        // ordinary streamed Start.
        while bytes.len() < 3 {
            let Some(piece) = body.next().await? else {
                ends[0] = Some(bytes.len());
                return Ok(Self {
                    ends,
                    bytes,
                    tail: Tail::Complete {
                        body,
                        response_end: crate::performance::now_ms(),
                    },
                });
            };
            if bytes.is_empty() {
                bytes = piece;
            } else {
                bytes.extend(piece);
            }
        }
        ends[0] = Some(bytes.len());
        // Only look one parser queue ahead. A read may consume some message
        // framing before parking, so keep the same future for the parser.
        for i in 1..ends.len() {
            if bytes.len() > INPUT_QUEUE * INPUT_CHUNK_BYTES {
                break;
            }
            let mut read: futures::future::BoxFuture<'static, BodyRead> = Box::pin(async move {
                let piece = body.next().await;
                (body, piece)
            });
            match futures::poll!(&mut read) {
                Poll::Pending => {
                    return Ok(Self {
                        bytes,
                        ends,
                        tail: Tail::Reading(read),
                    });
                }
                Poll::Ready((read_body, result)) => match result {
                    Ok(None) => {
                        return Ok(Self {
                            bytes,
                            ends,
                            tail: Tail::Complete {
                                body: read_body,
                                response_end: crate::performance::now_ms(),
                            },
                        });
                    }
                    Ok(Some(piece))
                        if bytes.len() + piece.len() <= INPUT_QUEUE * INPUT_CHUNK_BYTES =>
                    {
                        body = read_body;
                        bytes.extend(piece);
                        ends[i] = Some(bytes.len());
                    }
                    ready => {
                        // Apply even an immediately available body error after
                        // giving the parser its original prefix.
                        let read = Box::pin(std::future::ready((read_body, ready)));
                        return Ok(Self {
                            bytes,
                            ends,
                            tail: Tail::Reading(read),
                        });
                    }
                },
            }
        }
        Ok(Self {
            bytes,
            ends,
            tail: Tail::Idle(body),
        })
    }

    pub(crate) fn complete(&self) -> Option<&[u8]> {
        matches!(self.tail, Tail::Complete { .. }).then_some(self.bytes.as_slice())
    }

    /// Fetch #fetch-finale records the response body's end on the network
    /// side. A validated end can already be known before the parser accepts
    /// any bytes, so initialize the Document with that record directly.
    fn prepare_stream_timing(
        &self,
        timing: &mut crate::performance::FetchTiming,
    ) -> Option<Box<crate::performance::FetchTiming>> {
        if let Tail::Complete { body, response_end } = &self.tail {
            set_end_timing(timing, body, *response_end);
            None
        } else {
            timing.response_end = 0.0;
            Some(Box::new(timing.clone()))
        }
    }

    pub(crate) fn install_complete(self, response: &mut Response) {
        let Tail::Complete { body, response_end } = self.tail else {
            unreachable!("complete response plans require a validated body end");
        };
        if let Some(timing) = response.timing.as_mut() {
            set_end_timing(timing, &body, response_end);
        }
        response.body = self.bytes;
    }
}

pub(crate) struct Start {
    tail: Tail,
    prefix: Vec<u8>,
    ends: [Option<usize>; INPUT_QUEUE + 1],
    encoding: &'static Encoding,
    commit: Option<oneshot::Receiver<()>>,
    timing: Option<Box<crate::performance::FetchTiming>>,
}

pub(crate) enum Input {
    Text(String),
    Eof,
    Failed(String),
}

impl Start {
    /// Decode with certain confidence once the BOM and supported transport
    /// label have been decided. Even a split BOM takes precedence.
    fn new(
        input: BodyPrefix,
        transport: &'static Encoding,
        commit: oneshot::Receiver<()>,
        timing: Option<Box<crate::performance::FetchTiming>>,
    ) -> Self {
        Self::from_prefix(input, transport, Some(commit), timing)
    }

    fn from_prefix(
        input: BodyPrefix,
        transport: &'static Encoding,
        commit: Option<oneshot::Receiver<()>>,
        timing: Option<Box<crate::performance::FetchTiming>>,
    ) -> Self {
        let BodyPrefix {
            bytes: mut prefix,
            mut ends,
            tail,
        } = input;
        let (encoding, skip) = Encoding::for_bom(&prefix).unwrap_or((transport, 0));
        prefix.drain(..skip);
        for end in ends.iter_mut().flatten() {
            *end -= skip;
        }
        Self {
            tail,
            prefix,
            ends,
            encoding,
            commit,
            timing,
        }
    }

    /// The ordinary controller acknowledges the generation-checked
    /// navigation before running author scripts. A dropped permit cancels the
    /// body and no page actor is initialized for the retired Document.
    pub(crate) fn begin(
        self,
        net: &tokio::runtime::Handle,
        finished: impl FnOnce(Box<crate::performance::FetchTiming>) + Send + 'static,
    ) -> Option<(mpsc::Receiver<Input>, tokio::task::AbortHandle)> {
        self.begin_with_notifications(net, finished, || {})
    }

    fn begin_with_notifications(
        self,
        net: &tokio::runtime::Handle,
        finished: impl FnOnce(Box<crate::performance::FetchTiming>) + Send + 'static,
        queued: impl Fn() + Send + Sync + 'static,
    ) -> Option<(mpsc::Receiver<Input>, tokio::task::AbortHandle)> {
        let Self {
            tail,
            prefix,
            ends,
            encoding,
            commit,
            timing,
        } = self;
        if let Some(commit) = commit {
            commit.blocking_recv().ok()?;
        }
        let (tx, rx) = mpsc::channel(INPUT_QUEUE);
        let producer = net.spawn(async move {
            let mut decoder = encoding.new_decoder_without_bom_handling();
            let mut start = 0;
            for end in ends.into_iter().flatten() {
                if !send_decoded(&tx, &queued, &mut decoder, &prefix[start..end], false).await {
                    return;
                }
                start = end;
            }
            drop(prefix);
            let (mut body, mut piece) = tokio::select! {
                biased;
                () = tx.closed() => return,
                read = tail.next() => read,
            };
            let (end, response_end) = loop {
                match piece {
                    Ok(Some(piece)) => {
                        if !send_decoded(&tx, &queued, &mut decoder, &piece, false).await {
                            return;
                        }
                    }
                    Ok(None) => {
                        let response_end = crate::performance::now_ms();
                        if !send_decoded(&tx, &queued, &mut decoder, &[], true).await {
                            return;
                        }
                        break (Input::Eof, response_end);
                    }
                    Err(error) => break (Input::Failed(error), crate::performance::now_ms()),
                }
                piece = tokio::select! {
                    biased;
                    () = tx.closed() => return,
                    piece = body.next() => piece,
                };
            };
            if let Some(mut timing) = timing {
                set_end_timing(&mut timing, &body, response_end);
                finished(timing);
            }
            if tx.send(end).await.is_ok() {
                queued();
            }
        });
        Some((rx, producer.abort_handle()))
    }
}

async fn send_decoded(
    send: &mpsc::Sender<Input>,
    queued: &impl Fn(),
    decoder: &mut encoding_rs::Decoder,
    bytes: &[u8],
    last: bool,
) -> bool {
    // The queue is also bounded in bytes. A compressed transfer may
    // produce a large decoded piece, so split before transcoding or enqueueing.
    for chunk in bytes
        .chunks(INPUT_CHUNK_BYTES)
        .chain(last.then_some(&[][..]))
    {
        let Some(capacity) = decoder.max_utf8_buffer_length(chunk.len()) else {
            return false;
        };
        let mut text = String::with_capacity(capacity);
        let (result, read, _) = decoder.decode_to_string(chunk, &mut text, last);
        debug_assert_eq!(result, CoderResult::InputEmpty);
        debug_assert_eq!(read, chunk.len());
        if !text.is_empty() {
            if send.send(Input::Text(text)).await.is_err() {
                return false;
            }
            queued();
        }
    }
    true
}

fn set_end_timing(
    timing: &mut crate::performance::FetchTiming,
    body: &BodyStream,
    response_end: f64,
) {
    timing.response_end = response_end;
    timing.encoded_body_size = body.encoded_size();
    timing.decoded_body_size = body.decoded_size();
}

pub(crate) async fn buffer(response: &mut Response, mut body: BodyStream) -> Result<(), String> {
    while let Some(piece) = body.next().await? {
        response.body.extend_from_slice(&piece);
    }
    if let Some(timing) = response.timing.as_mut() {
        set_end_timing(timing, &body, crate::performance::now_ms());
    }
    Ok(())
}

/// HTML #read-html for a child navigable. The prefix and connection
/// remain owned here until the active document accepts them. Replacing
/// the request before that point drops the body without starting a task.
pub(crate) struct FrameBody(Start);

impl FrameBody {
    pub(crate) fn encoding(&self) -> &'static Encoding {
        self.0.encoding
    }

    pub(crate) fn begin(
        self,
        net: &tokio::runtime::Handle,
        finished: impl FnOnce(Box<crate::performance::FetchTiming>) + Send + 'static,
        queued: impl Fn() + Send + Sync + 'static,
    ) -> (mpsc::Receiver<Input>, tokio::task::AbortHandle) {
        self.0
            .begin_with_notifications(net, finished, queued)
            .expect("frame bodies are handed to their parser after commit")
    }
}

/// Retain the ordinary Fetch checks and byte limits. A complete prefix
/// costs no extra parser or networking turns. A tentative encoding still
/// needs the document decoder's late-declaration/reparse path.
pub(crate) async fn fetch_frame(
    request: &Request,
    policy: crate::referrer_policy::ReferrerPolicy,
) -> Result<(FetchResponseDetails, Option<Box<FrameBody>>), String> {
    let mut body = None;
    let mut details =
        fetch_with_timing_into(request, policy, Some(&mut body), request.web.response_body)
            .await
            .map_err(|error| error.message)?;
    let Some(body) = body else {
        return Ok((details, None));
    };
    let response = &mut details.response;
    let transport = crate::document_encoding::transport_encoding(&response.content_type);
    let html = response
        .content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("text/html");
    if html
        && !matches!(response.status, 204 | 205)
        && !crate::download::attachment_headers(&response.headers)
        && let Some(encoding) = transport
    {
        let prefix = tokio::time::timeout(FETCH_TIMEOUT, BodyPrefix::read(body))
            .await
            .map_err(|_| "frame response timed out")??;
        if prefix.complete().is_some() {
            prefix.install_complete(response);
        } else {
            let timing = response
                .timing
                .as_deref_mut()
                .and_then(|t| prefix.prepare_stream_timing(t));
            let input = Start::from_prefix(prefix, encoding, None, timing);
            return Ok((details, Some(Box::new(FrameBody(input)))));
        }
    } else {
        tokio::time::timeout(FETCH_TIMEOUT, buffer(response, body))
            .await
            .map_err(|_| "frame response timed out")??;
    }
    Ok((details, None))
}

/// Serve the tightly admitted private streamed cohort through the ordinary
/// browser controller, including live channels before the first layout.
pub(crate) fn start_page(
    mut response: Response,
    body: BodyPrefix,
    transport: &'static Encoding,
    storage: crate::js::WebStorage,
    window: tokio::sync::watch::Receiver<crate::core::WindowEnvironment>,
    history: crate::history::Load,
) -> Response {
    if let Some(snapshot) = history.as_ref() {
        snapshot.select_in_group(&response, false, window.borrow().traversable.popup_sandbox);
    }
    let pending_timing = response
        .timing
        .as_deref_mut()
        .and_then(|timing| body.prepare_stream_timing(timing));
    let (committed, commit) = oneshot::channel();
    let input = Start::new(body, transport, commit, pending_timing);
    let crate::core::WindowEnvironment {
        viewport,
        device_pixel_ratio,
        screen_position,
        fullscreen_supported,
        traversable,
        ..
    } = *window.borrow();
    let viewport = (
        viewport.width.round().clamp(1.0, u16::MAX as f32) as u16,
        viewport.height.round().clamp(1.0, u16::MAX as f32) as u16,
    );
    let cache: std::sync::Arc<PageCache> = Default::default();
    let blobs = response.blobs.clone().unwrap_or_default();
    response.blobs = Some(blobs.clone());
    if response.service_client.is_none() {
        response.service_client = crate::trust_js_backend::prepare_service_worker_document(
            &storage,
            &blobs,
            tokio::runtime::Handle::current(),
            &response.url,
            traversable,
        );
    }
    response.images = Some(cache.images());
    let refresh = ParserRefresh::take_for_traversable(&mut response, traversable);
    crate::img::begin_document_svg_navigation();
    crate::font_system::install_page_fonts(Vec::new());
    let env = crate::js::PageEnv {
        referrer: response.referrer.clone(),
        referrer_policy: response_referrer_policy(&response),
        content_policies: crate::http::embedding::ContentPolicy::headers(&response.headers),
        permissions_policy: crate::http::permissions_policy::Policy::headers(&response.headers),
        requests_origin_cluster: crate::agent_cluster::requested(&response.headers),
        viewport,
        cell_px: (1, 1),
        device_pixel_ratio,
        screen_position,
        initial_window: Some(window),
        terminal_presentation: false,
        navigation_timing: response.timing.clone(),
        navigation_history: history,
        document_encoding: input.encoding,
        document_language: content_language(&response.headers).map(str::to_owned),
        net: Some(tokio::runtime::Handle::current()),
        service_client: response.service_client.clone(),
        storage: Some(storage),
        blobs,
        cache,
        fullscreen_supported,
        traversable,
        last_modified: document_last_modified(&response.url, &response.headers),
        ..crate::js::PageEnv::bare(response.url.as_str())
    };
    let (handle, events) = crate::trust_js_backend::spawn_streamed_navigation(input, env, refresh);
    response.js = Some(crate::js::Outcome {
        before_dom_content_loaded: true,
        ..Default::default()
    });
    response.live = Some(LivePage {
        handle,
        events,
        navigation_commit: Some(committed),
        traversable,
    });
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::body_stream::ExternalBody;
    use std::collections::VecDeque;

    struct ReadyBody(VecDeque<Result<Option<Vec<u8>>, String>>);

    impl ExternalBody for ReadyBody {
        fn next(&mut self) -> futures::future::BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
            Box::pin(std::future::ready(self.0.pop_front().unwrap_or(Ok(None))))
        }
    }

    #[tokio::test]
    async fn ready_body_validates_eof_and_retains_decoded_piece_boundaries() {
        let body = BodyStream::external(Box::new(ReadyBody(VecDeque::from([
            Ok(Some(vec![0xef])),
            Ok(Some(b"\xbb\xbfabc".to_vec())),
            Ok(Some(b"def".to_vec())),
        ]))));
        let prefix = BodyPrefix::read(body).await.unwrap();
        assert_eq!(prefix.complete(), Some(&b"\xef\xbb\xbfabcdef"[..]));
        let (_, commit) = oneshot::channel();
        let start = Start::new(prefix, encoding_rs::WINDOWS_1252, commit, None);
        assert_eq!(start.encoding, encoding_rs::UTF_8);
        assert_eq!(start.prefix, b"abcdef");
        assert_eq!(start.ends, [Some(3), Some(6), None, None, None]);
    }

    struct HeldBody {
        reads: u8,
        release: Option<oneshot::Receiver<Vec<u8>>>,
    }

    impl ExternalBody for HeldBody {
        fn next(&mut self) -> futures::future::BoxFuture<'_, Result<Option<Vec<u8>>, String>> {
            self.reads += 1;
            match self.reads {
                1 => Box::pin(std::future::ready(Ok(Some(b"prefix".to_vec())))),
                2 => {
                    // Like a partial HTTP framing read, starting this step
                    // changes state before the future becomes Pending.
                    let receiver = self.release.take().unwrap();
                    Box::pin(
                        async move { receiver.await.map(Some).map_err(|error| error.to_string()) },
                    )
                }
                _ => Box::pin(std::future::ready(Ok(None))),
            }
        }
    }

    #[tokio::test]
    async fn complete_transfer_timing_precedes_the_parser_queue() {
        let body = BodyStream::external(Box::new(ReadyBody(VecDeque::from([
            Ok(Some(b"body".to_vec())),
            Ok(None),
        ]))));
        let prefix = BodyPrefix::read(body).await.unwrap();
        let Tail::Complete { response_end, .. } = &prefix.tail else {
            panic!("complete body");
        };
        let mut timing = crate::performance::FetchTiming::default();
        assert!(prefix.prepare_stream_timing(&mut timing).is_none());
        assert_eq!(timing.response_end, *response_end);
        assert_ne!(timing.response_end, 0.0);
        assert_eq!((timing.encoded_body_size, timing.decoded_body_size), (4, 4));
    }

    #[tokio::test]
    async fn stalled_lookahead_is_the_next_parser_read() {
        let (send, receive) = oneshot::channel();
        let body = BodyStream::external(Box::new(HeldBody {
            reads: 0,
            release: Some(receive),
        }));
        let prefix = BodyPrefix::read(body).await.unwrap();
        assert!(prefix.complete().is_none());
        assert_eq!(prefix.bytes, b"prefix");
        let mut timing = crate::performance::FetchTiming {
            response_end: 1.0,
            ..Default::default()
        };
        let pending = prefix.prepare_stream_timing(&mut timing).unwrap();
        assert_eq!((timing.response_end, pending.response_end), (0.0, 0.0));
        send.send(b"suffix".to_vec()).unwrap();
        let (mut body, first) = prefix.tail.next().await;
        assert_eq!(first.unwrap().unwrap(), b"suffix");
        assert!(body.next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn lookahead_failure_remains_after_the_prefix() {
        let body = BodyStream::external(Box::new(ReadyBody(VecDeque::from([
            Ok(Some(b"prefix".to_vec())),
            Err(String::from("invalid framing")),
        ]))));
        let prefix = BodyPrefix::read(body).await.unwrap();
        assert!(prefix.complete().is_none());
        assert_eq!(prefix.bytes, b"prefix");
        assert_eq!(prefix.tail.next().await.1.unwrap_err(), "invalid framing");
    }
}
