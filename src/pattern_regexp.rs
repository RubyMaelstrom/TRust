//! HTML #compiled-pattern-regular-expression (local whatwg/html c4aab9ee4):
//! an input's `pattern` attribute is a JavaScript `RegExp` created with the
//! `v` flag. Constraint validation and the `:valid`/`:invalid` selectors run
//! in Rust (selector matching, style worker threads, the presentation arena),
//! where no page realm is reachable, so the ECMAScript semantics come from a
//! private TRust JS realm on a service thread. It compiles patterns and
//! answers over a bounded channel, blocked while idle. Only a control's
//! own DOM can reuse a verdict. Never index the process-wide matcher by
//! field values, including passwords.
//!
//! ECMA-262 §22.2 (RegExp) defines the matcher; HTML's steps are:
//! RegExpCreate(pattern, "v"), which must succeed on its own; then
//! RegExpCreate("^(?:" + pattern + ")$", "v"); the value matches when
//! RegExpBuiltinExec does not return null.

use crate::dom::NodeId;
use rustc_hash::FxHashMap;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Queueing and matching share this budget. An unfinished match is treated as
/// absent for this validation pass and may be retried on a later pass.
const MATCH_BUDGET: Duration = Duration::from_millis(250);
/// Requests beyond this bound fail open instead of making style workers queue
/// unbounded work. Queueing and execution share the same caller deadline.
const PENDING_REQUESTS: usize = 64;
/// Verdicts kept for repeated selector matching across style passes.
const CACHE_ENTRIES: usize = 512;

struct Request {
    pattern: String,
    value: String,
    deadline: Instant,
    reply: SyncSender<Evaluation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Evaluation {
    Complete(Option<bool>),
    Unavailable,
}

impl Evaluation {
    fn verdict(self) -> Option<bool> {
        match self {
            Self::Complete(verdict) => verdict,
            Self::Unavailable => None,
        }
    }
}

/// One result for the current pattern and sanitized value of an input.
/// HTML #attr-input-pattern includes *all* the values of a multiple
/// email control. Store their combined outcome, never their contents.
/// Shared style passes have immutable access to the same DOM. Edits
/// and node moves require exclusive access and retire the prior result.
#[derive(Default)]
pub(crate) struct Verdicts(OnceLock<Mutex<FxHashMap<NodeId, Option<bool>>>>);

impl Verdicts {
    pub(crate) fn forget(&mut self, id: NodeId) {
        if let Some(lock) = self.0.get_mut() {
            lock.get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
        }
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, id: NodeId) -> bool {
        self.0
            .get()
            .is_some_and(|cache| cache.lock().unwrap().contains_key(&id))
    }

    pub(crate) fn capacity(&self) -> usize {
        self.0.get().map_or(0, |lock| {
            lock.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .capacity()
        })
    }

    fn check(&self, id: NodeId, evaluate: impl FnOnce() -> Evaluation) -> Option<bool> {
        let cache = self.0.get_or_init(Default::default);
        if let Ok(cache) = cache.lock()
            && let Some(verdict) = cache.get(&id)
        {
            return *verdict;
        }
        // The service can block. Hold no DOM cache lock across that wait.
        let evaluation = evaluate();
        if let Evaluation::Complete(verdict) = evaluation
            && let Ok(mut cache) = cache.lock()
        {
            if cache.len() >= CACHE_ENTRIES && !cache.contains_key(&id) {
                cache.clear();
            }
            cache.insert(id, verdict);
        }
        evaluation.verdict()
    }

    pub(crate) fn mismatch(&self, id: NodeId, pattern: &str, values: &[&str]) -> bool {
        self.check(id, || {
            let Some(service) = service() else {
                return Evaluation::Unavailable;
            };
            // Queueing and the full list share a single deadline. A
            // deadline cannot establish a verdict or a SyntaxError.
            let deadline = Instant::now() + MATCH_BUDGET;
            for &value in values {
                match evaluate_until(service, pattern, value, deadline) {
                    Evaluation::Complete(Some(true)) => {}
                    other => return other,
                }
            }
            Evaluation::Complete(Some(true))
        }) == Some(false)
    }
}

struct Service {
    queue: SyncSender<Request>,
    programs: Programs,
}

fn service() -> Option<&'static Service> {
    static SERVICE: OnceLock<Option<Service>> = OnceLock::new();
    SERVICE
        .get_or_init(|| {
            let (queue, receiver) = sync_channel(PENDING_REQUESTS);
            let programs = Programs::default();
            let worker = programs.clone();
            std::thread::Builder::new()
                .name("trust-pattern-regexp".into())
                .spawn(move || serve(receiver, worker))
                .ok()
                .map(|_| Service { queue, programs })
        })
        .as_ref()
}

/// URL Pattern #protocol-component-matches-a-special-scheme also uses
/// this matcher. Its subjects are the fixed set of special scheme names,
/// independent of form controls and their validation results.
pub(crate) fn pattern_matches(pattern: &str, value: &str) -> Option<bool> {
    evaluate_until(service()?, pattern, value, Instant::now() + MATCH_BUDGET).verdict()
}

fn evaluate_until(service: &Service, pattern: &str, value: &str, deadline: Instant) -> Evaluation {
    // Only short subjects and expressions run directly on a caller.
    // Compiling and fallback matching stay on the private service. Never
    // copy the subject into a channel for an existing small program.
    if pattern.len() <= 128
        && ascii_subject(value, 1024)
        && let Some(program) = service.programs.lookup(pattern)
    {
        if deadline <= Instant::now() {
            return Evaluation::Unavailable;
        }
        return program.evaluate(value);
    }
    let (reply, answer) = sync_channel(1);
    if service
        .queue
        .try_send(Request {
            pattern: pattern.to_owned(),
            value: value.to_owned(),
            deadline,
            reply,
        })
        .is_err()
    {
        return Evaluation::Unavailable;
    }
    answer
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap_or(Evaluation::Unavailable)
}

/// The realm keeps its own bounded cache of compiled RegExp objects. `null`
/// stands for "no compiled pattern regular expression".
const MATCHER: &str = r#"(() => {
    const compiled = new Map();
    const clear = /(?:)/;
    return (pattern, value) => {
        let regexp = compiled.get(pattern);
        if (regexp === undefined) {
            try {
                new RegExp(pattern, "v");
                regexp = new RegExp("^(?:" + pattern + ")$", "v");
            } catch (error) {
                // ECMA-262 ParsePattern/RegExpInitialize reject invalid
                // patterns with SyntaxError. Other failures are retryable.
                if (!(error instanceof SyntaxError)) throw error;
                regexp = null;
            }
            if (compiled.size >= 64) compiled.clear();
            compiled.set(pattern, regexp);
        }
        if (regexp === null) return null;
        // A missing value asks only for the two syntax checks.
        if (value === undefined) return true;
        const matched = regexp.test(value);
        // A successful match sets RegExp.input and legacy captures even
        // for .test(). Replace them before returning to the idle service.
        if (matched) clear.test("");
        return matched;
    };
})()"#;

/// ECMA-262 #sec-patterns, #sec-compileassertion, #sec-compiletocharset.
/// For ASCII subject strings the corresponding byte patterns have the
/// same literals, word/digit sets, ranges and anchors. With no references
/// to captures or lookarounds the ordering of alternatives and repetition
/// affects only the captures, never the boolean match. JS still validates
/// both standalone and anchored forms with `v` before we use this path.
/// Keep class set operations, Unicode, named groups, inline flags, decimal
/// escapes and engine-specific escapes entirely in the ECMAScript matcher.
fn common_syntax(pattern: &str) -> bool {
    if pattern.len() > 512 || !pattern.is_ascii() {
        return false;
    }
    let s = pattern.as_bytes();
    let mut in_class = false;
    let mut i = 0;
    while i < s.len() {
        let rest = &s[i..];
        match s[i] {
            b'\\' => {
                i += 1;
                const SHARED_ESCAPES: &[u8] = br"dDwWfnrt\^$.*+?()[]{}|/-";
                if !s.get(i).is_some_and(|byte| SHARED_ESCAPES.contains(byte)) {
                    return false;
                }
            }
            b'[' if in_class || rest.starts_with(b"[]") || rest.starts_with(b"[^]") => {
                return false;
            }
            b'[' => in_class = true,
            b']' => in_class = false,
            b'&' | b'-' | b'~' if in_class && s.get(i + 1) == Some(&s[i]) => return false,
            b'(' if !in_class && rest.starts_with(b"(?") && !rest.starts_with(b"(?:") => {
                return false;
            }
            _ => {}
        }
        i += 1;
    }
    !in_class
}

fn ascii_subject(value: &str, limit: usize) -> bool {
    value.len() <= limit && value.is_ascii() && !value.contains('\r')
}

/// Only the private JS service publishes programs, after both v-mode
/// syntax checks. This cache contains rules, never subjects or results.
#[derive(Clone, Default)]
struct Programs(Arc<Mutex<FxHashMap<String, Arc<Program>>>>);

impl Programs {
    fn lookup(&self, pattern: &str) -> Option<Arc<Program>> {
        self.0.lock().ok()?.get(pattern).cloned()
    }

    fn publish(&self, pattern: String, compiled: Program) {
        if let Ok(mut rules) = self.0.lock() {
            if rules.len() >= 16 {
                rules.clear();
            }
            rules.insert(pattern, Arc::new(compiled));
        }
    }
}

struct Program(Vec<regex::bytes::Regex>);

impl Program {
    /// ECMA-262 #sec-compileassertion. A sequence of leading positive
    /// lookaheads with no captures matches at position zero without
    /// consuming input. Test each as a prefix. A disjunction in the
    /// remainder could skip the assertions, so leave it to the engine.
    fn compile(pattern: &str) -> Option<Self> {
        if pattern.len() > 512 || !pattern.is_ascii() {
            return None;
        }
        let mut tail = pattern;
        if tail.starts_with("^(?=") {
            tail = &tail[1..];
        }
        let mut tests = Vec::new();
        while let Some(rest) = tail.strip_prefix("(?=") {
            let (prefix, next) = rest.split_once(')')?;
            // No nested groups or escaped closing delimiter. Syntax
            // still has to pass both ECMAScript constructors.
            if prefix.contains('(') || !common_syntax(prefix) || tests.len() >= 4 {
                return None;
            }
            tests.push(format!(r"\A(?:{prefix})"));
            tail = next;
        }
        if (!tests.is_empty() && tail.contains('|')) || !common_syntax(tail) {
            return None;
        }
        tests.push(format!(r"\A(?:{tail})\z"));
        let count = tests.len();
        tests
            .into_iter()
            .map(|pattern| {
                regex::bytes::RegexBuilder::new(&pattern)
                    .unicode(false)
                    .nest_limit(64)
                    .size_limit((128 << 10) / count)
                    .dfa_size_limit((64 << 10) / count)
                    .build()
                    .ok()
            })
            .collect::<Option<Vec<_>>>()
            .map(Self)
    }

    fn evaluate(&self, value: &str) -> Evaluation {
        Evaluation::Complete(Some(
            self.0
                .iter()
                .all(|program| program.is_match(value.as_bytes())),
        ))
    }
}

struct Matcher {
    linear: Programs,
    engine: trust_js::Engine,
    interrupt: std::sync::Arc<trust_js::RuntimeInterrupt>,
    function: trust_js::embed::Handle,
}

impl Matcher {
    fn new(linear: Programs) -> Option<Self> {
        let interrupt = std::sync::Arc::new(trust_js::RuntimeInterrupt::default());
        let mut engine = trust_js::Engine::new_with_interrupt(interrupt.clone());
        let function = engine.scope(|cx| {
            let function = cx.eval_value(MATCHER).ok()?.ok()?;
            trust_js::embed::Handle::new(cx, &function).ok()
        })?;
        Some(Self {
            engine,
            interrupt,
            function,
            linear,
        })
    }

    fn evaluate(
        &mut self,
        pattern: String,
        value: String,
        deadline: Option<Instant>,
    ) -> Evaluation {
        if deadline.is_some_and(|limit| Instant::now() >= limit) {
            return Evaluation::Unavailable;
        }
        // With dotAll off, JS also excludes CR, LS and PS from a dot.
        // Cap both dimensions even for a linear-time matcher. Large
        // subjects stay interruptible in the ordinary JS service.
        if pattern.len() <= 512 && ascii_subject(&value, 8192) {
            if let Some(compiled) = self.linear.lookup(&pattern) {
                return compiled.evaluate(&value);
            }
            // The host compiler accepts some expressions that JavaScript
            // rejects. It cannot establish the validity of an HTML pattern.
            if let Some(compiled) = Program::compile(&pattern) {
                match self.regexp(pattern.clone(), None, deadline) {
                    Evaluation::Complete(Some(true)) => {}
                    other => return other,
                }
                let result = compiled.evaluate(&value);
                self.linear.publish(pattern, compiled);
                return result;
            }
        }
        self.regexp(pattern, Some(value), deadline)
    }

    fn regexp(
        &mut self,
        pattern: String,
        value: Option<String>,
        deadline: Option<Instant>,
    ) -> Evaluation {
        self.interrupt.set_deadline(deadline);
        let function = &self.function;
        let verdict = self.engine.scope(|cx| {
            let Ok(function) = function.get(cx) else {
                return Evaluation::Unavailable;
            };
            let args = [
                cx.string_from_engine_text(pattern),
                value.map_or(trust_js::embed::Value::Undefined, |value| {
                    cx.string_from_engine_text(value)
                }),
            ];
            let result =
                cx.call_function_interruptible(&function, trust_js::embed::Value::Undefined, &args);
            match result.map(|value| value.kind()) {
                Ok(trust_js::embed::ValueKind::Bool(matched)) => {
                    Evaluation::Complete(Some(matched))
                }
                Ok(trust_js::embed::ValueKind::Null) => Evaluation::Complete(None),
                _ => Evaluation::Unavailable,
            }
        });
        self.interrupt.set_deadline(None);
        verdict
    }
}

fn serve(requests: Receiver<Request>, programs: Programs) {
    let mut matcher = Matcher::new(programs.clone());
    for request in requests {
        let verdict = if request.deadline <= Instant::now() {
            Evaluation::Unavailable
        } else {
            if matcher.is_none() {
                matcher = Matcher::new(programs.clone());
            }
            matcher.as_mut().map_or(Evaluation::Unavailable, |matcher| {
                matcher.evaluate(request.pattern, request.value, Some(request.deadline))
            })
        };
        if verdict == Evaluation::Unavailable {
            // An interruption can bypass the final empty match. Discard
            // that private realm before accepting another request.
            matcher = None;
        }
        let _ = request.reply.send(verdict);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn match_pattern(matcher: &mut Matcher, pattern: &str, value: &str) -> Option<bool> {
        match matcher.evaluate(pattern.to_owned(), value.to_owned(), None) {
            Evaluation::Complete(verdict) => verdict,
            Evaluation::Unavailable => panic!("unbudgeted matcher failed"),
        }
    }

    #[test]
    fn patterns_are_anchored_v_flag_regexps() {
        // Test ECMAScript semantics independently of the host wall-clock
        // budget: Unicode property compilation can be interrupted under load.
        let mut matcher = Matcher::new(Default::default()).expect("private pattern matcher");
        assert_eq!(match_pattern(&mut matcher, "[0-9]+", "123"), Some(true));
        assert_eq!(match_pattern(&mut matcher, "[0-9]+", "12a"), Some(false));
        // Anchored: a partial match does not satisfy the pattern.
        assert_eq!(match_pattern(&mut matcher, "a|b", "ab"), Some(false));
        assert_eq!(match_pattern(&mut matcher, "a|b", "b"), Some(true));
        // Lookahead, as password rules use it.
        assert_eq!(
            match_pattern(&mut matcher, "(?=.*\\d)(?=.*[a-z]).{4,}", "abc1"),
            Some(true)
        );
        assert_eq!(
            match_pattern(&mut matcher, "(?=.*\\d)(?=.*[a-z]).{4,}", "abcd"),
            Some(false)
        );
        // `v`-flag class set operations and string properties.
        assert_eq!(
            match_pattern(&mut matcher, "[\\p{L}--[a-z]]+", "ÀB"),
            Some(true)
        );
        assert_eq!(
            match_pattern(&mut matcher, "[\\p{L}--[a-z]]+", "aB"),
            Some(false)
        );
        assert_eq!(
            match_pattern(&mut matcher, "\\p{RGI_Emoji}", "👍🏽"),
            Some(true)
        );
    }

    #[test]
    fn invalid_patterns_have_no_compiled_regexp() {
        let mut matcher = Matcher::new(Default::default()).expect("private pattern matcher");
        // Invalid under the `v` flag: a lone `{` and an unescaped `(` in a
        // class, and a pattern valid only once wrapped in the anchors.
        assert_eq!(match_pattern(&mut matcher, "a{", "a{"), None);
        assert_eq!(match_pattern(&mut matcher, "[(]", "("), None);
        assert_eq!(match_pattern(&mut matcher, "a)|(b", "a"), None);
    }

    #[test]
    fn interrupted_pattern_evaluation_can_retry_and_cache_a_completed_verdict() {
        let cache = Verdicts::default();
        let mut matcher = Matcher::new(Default::default()).expect("private pattern matcher");
        assert_eq!(
            cache.check(1, || {
                let result = matcher.evaluate(
                    "a+".into(),
                    "aaa".into(),
                    Some(Instant::now() - Duration::from_secs(1)),
                );
                assert_eq!(result, Evaluation::Unavailable);
                result
            }),
            None
        );
        assert_eq!(cache.capacity(), 0);
        assert_eq!(
            cache.check(1, || { matcher.evaluate("a+".into(), "aaa".into(), None) }),
            Some(true)
        );
        assert_eq!(
            cache.check(1, || { panic!("a completed verdict must be cached") }),
            Some(true)
        );
        // A completed invalid pattern is cacheable, unlike an interruption.
        assert_eq!(
            cache.check(2, || { matcher.evaluate("a{".into(), "a{".into(), None) }),
            None
        );
        assert_eq!(
            cache.check(2, || { panic!("a completed SyntaxError must be cached") }),
            None
        );
    }

    #[test]
    fn pattern_matching_releases_legacy_regexp_input_and_captures() {
        let mut matcher = Matcher::new(Default::default()).unwrap();
        for value in ["sample1", "no-match"] {
            let got = match_pattern(&mut matcher, r"(?=sample)([a-z]+)(\d)(?=\b)", value);
            assert_eq!(got, Some(value == "sample1"));
            matcher.engine.scope(|cx| {
                let check = cx.eval_value(
                    r#"if (RegExp.input !== "" || RegExp.lastMatch !== "" ||
                    RegExp.$1 !== "" || RegExp.$2 !== "" || RegExp.lastParen !== "") {
                    throw new Error("a form match survived the request");
                }"#,
                );
                assert!(matches!(check, Ok(Ok(_))));
            });
        }
    }

    #[test]
    fn pattern_verdicts_belong_to_one_control_in_one_dom() {
        let mut first = Verdicts::default();
        let second = Verdicts::default();
        assert_eq!(
            first.check(7, || Evaluation::Complete(Some(false))),
            Some(false)
        );
        assert_eq!(
            second.check(7, || Evaluation::Complete(Some(true))),
            Some(true)
        );
        assert_eq!(
            first.check(7, || panic!("cached in first arena")),
            Some(false)
        );
        first.forget(7);
        assert_eq!(first.check(7, || Evaluation::Complete(None)), None);
        for id in 0..=CACHE_ENTRIES {
            assert_eq!(first.check(id, || Evaluation::Complete(None)), None);
        }
        assert!(first.0.get().unwrap().lock().unwrap().len() <= CACHE_ENTRIES);
        assert_eq!(
            second.check(7, || panic!("still cached in second arena")),
            Some(true)
        );
    }

    #[test]
    fn pattern_linear_boolean_matches_agree_with_v_mode() {
        let mut matcher = Matcher::new(Default::default()).unwrap();
        for pattern in [
            r"(\d+)*$",
            r"ab|bc",
            r"^(ab|a){1,4}b?$",
            r"(?:[0-9]|[A-Za-z_])+",
            r"[^\d]+",
            r"[\w.]+\.[a-z]{2,}",
            r"\W*\d{2}",
            r"\D{1,3}",
            r"\(a\)",
            r"(|a?)+b",
            r"(a|b)*?a",
            r"[^A-Z]+",
            r"\t(?:.*)",
            r"[a-z]+|",
            r"\\d",
            r"^.+$",
        ] {
            assert!(common_syntax(pattern), "{pattern}");
            for value in [
                "", "0", "12", "0z", "x.yz", "a", "aaab", "bc", "XY", "a-b", "(a)", "\\d", "\n",
                "\tA", "9a", "\u{b}",
            ] {
                let expected = matcher.regexp(pattern.into(), Some(value.into()), None);
                assert_eq!(
                    matcher.evaluate(pattern.into(), value.into(), None),
                    expected,
                    "{pattern} {value:?}"
                );
            }
            assert!(matcher.linear.lookup(pattern).is_some(), "{pattern}");
        }
        for pattern in [
            r"(\d)\1",
            r"[\p{L}--[a-z]]",
            r"[a-z&&b]",
            r"[\q{ab|c}]",
            r"(?=a)a",
            r"(?i:a)",
            r"(?<digit>\d)",
            r"(?<=a)b",
            r"\s",
            r"[^]",
            r"[\b]",
            r"\b",
            r"[[a]]",
            r"\u0020",
            "é",
        ] {
            assert!(!common_syntax(pattern), "{pattern}");
        }
        // Even if the translation would parse, ECMAScript must accept
        // the source on its own with v-mode class and escape rules.
        for pattern in ["a)|(b", "[(]", "[A-Z-]", "a{"] {
            assert_eq!(match_pattern(&mut matcher, pattern, "A"), None, "{pattern}");
            assert!(matcher.linear.lookup(pattern).is_none());
        }
        for (pattern, value, want) in [
            (".", "\r", false),
            (".", "\u{2028}", false),
            (".", "🔑", true),
            (r"\d", "٣", false),
            (r"\s", "\u{b}", true),
            (r"\w", "é", false),
            (r"(.)\1", "aa", true),
        ] {
            assert_eq!(match_pattern(&mut matcher, pattern, value), Some(want));
        }
    }

    #[test]
    fn pattern_repeated_groups_return_a_definite_mismatch() {
        // A host time limit is not evidence that a value matched.
        let mut matcher = Matcher::new(Default::default()).unwrap();
        let digits = "0123456789".repeat(128);
        for pattern in [r"(\d+)*$", r"(?:\d|\d\d)+", r"([0-9]+)+"] {
            assert_eq!(match_pattern(&mut matcher, pattern, &digits), Some(true));
            assert!(matcher.linear.lookup(pattern).is_some());
            assert_eq!(
                match_pattern(&mut matcher, pattern, &format!("{digits}x")),
                Some(false)
            );
        }
    }

    #[test]
    fn non_syntax_compile_failure_does_not_poison_the_compiled_pattern_cache() {
        let mut matcher = Matcher::new(Default::default()).expect("private pattern matcher");
        // A private-realm fault injection avoids timing-dependent exhaustion.
        // The second constructor call must retry the same valid pattern.
        let installed = matcher.engine.scope(|cx| {
            matches!(
                cx.eval_value(
                    r#"(() => {
                const NativeRegExp = RegExp;
                let fail = true;
                globalThis.RegExp = function(pattern, flags) {
                    if (fail) { fail = false; throw new RangeError("temporary failure"); }
                    return new NativeRegExp(pattern, flags);
                };
            })()"#,
                ),
                Ok(Ok(_))
            )
        });
        assert!(installed);
        assert_eq!(
            matcher.evaluate("a+".into(), "aaa".into(), None),
            Evaluation::Unavailable
        );
        assert_eq!(
            matcher.evaluate("a+".into(), "aaa".into(), None),
            Evaluation::Complete(Some(true))
        );
    }

    #[test]
    fn pattern_short_edits_share_validated_programs_without_sharing_subjects() {
        let (queue, requests) = sync_channel(1);
        let service = Service {
            queue,
            programs: Programs::default(),
        };
        let mut matcher = Matcher::new(service.programs.clone()).unwrap();
        let deadline = || Instant::now() + MATCH_BUDGET;
        for pattern in [
            r"\d{6}",
            r"(?=.*\d)(?=.*[a-z]).{4,}",
            r"^(?=ab)(?=.*z$)[a-z]+$",
            r"(?=a|b)...",
            r"(?=.{4,})[a-z\d]+",
        ] {
            for value in [
                "", "123456", "123", "a", "abc", "a123", "b1ab", "a12a\n", "abz", "abz0", "abc9z",
                "abcz", "0zabc",
            ] {
                let expected = matcher.regexp(pattern.into(), Some(value.into()), None);
                assert_eq!(
                    matcher.evaluate(pattern.into(), value.into(), None),
                    expected,
                    "{pattern}: {value:?}"
                );
                assert!(service.programs.lookup(pattern).is_some());
                assert_eq!(
                    evaluate_until(&service, pattern, value, deadline()),
                    expected
                );
                assert!(requests.try_recv().is_err(), "no copy in the service queue");
            }
        }
        for pattern in [
            r"(?=abc)xyz|abc",
            r"(?=(a))\1",
            r"(?=a\))a",
            r"(?!b)c",
            r"(?=a)(?=a)(?=a)(?=a)(?=a)a",
        ] {
            assert!(Program::compile(pattern).is_none(), "{pattern}");
        }
        assert_eq!(
            evaluate_until(&service, r"\d{6}", "123456", Instant::now()),
            Evaluation::Unavailable
        );
        assert!(requests.try_recv().is_err());
        assert_eq!(match_pattern(&mut matcher, "[a-z-]+", "-"), None);
        assert!(service.programs.lookup("[a-z-]+").is_none());
    }

    #[test]
    fn pattern_request_queue_and_reply_share_a_bounded_deadline() {
        let (queue, requests) = sync_channel(1);
        let service = Service {
            queue,
            programs: Programs::default(),
        };
        // No receiver is serving requests: an expired deadline cannot wait.
        let deadline = Instant::now() - Duration::from_secs(1);
        assert_eq!(
            evaluate_until(&service, "a", "a", deadline),
            Evaluation::Unavailable
        );
        // The expired request still occupies the one-entry queue. A full
        // queue must also return immediately rather than waiting for capacity.
        assert_eq!(
            evaluate_until(&service, "b", "b", Instant::now() + MATCH_BUDGET),
            Evaluation::Unavailable
        );
        assert_eq!(requests.try_recv().unwrap().deadline, deadline);
        assert!(requests.try_recv().is_err());
    }
}
