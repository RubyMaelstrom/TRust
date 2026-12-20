//! SVG Animations #TimingAttributes and #ClockValueSyntax, SMIL Animation
//! §§3.2–3.3, 3.6.8. A clock offset is signed, a duration is not. Keep
//! interval computation independent of sampling so seeking is O(intervals),
//! even for an animation with billions of iterations.
use super::{Dom, NodeId};

const INDEFINITE: f64 = f64::INFINITY;
pub(super) const MAX_TIMES: usize = 4096;

fn clock(s: &str) -> Option<f64> {
    fn digits(s: &str) -> bool {
        !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())
    }
    fn decimal(s: &str) -> Option<f64> {
        let (whole, fraction) = s.split_once('.').map_or((s, None), |(a, b)| (a, Some(b)));
        if !digits(whole) || fraction.is_some_and(|x| !digits(x)) {
            return None;
        }
        s.parse().ok()
    }
    fn part(s: &str) -> Option<f64> {
        (s.len() == 2 && digits(s) && s.as_bytes()[0] < b'6').then(|| s.parse().ok())?
    }
    let s = s.trim_ascii();
    let seconds = if let Some((first, rest)) = s.split_once(':') {
        let (h, m, last) = if let Some((m, last)) = rest.split_once(':') {
            if !digits(first) {
                return None;
            }
            (first.parse::<f64>().ok()?, part(m)?, last)
        } else {
            (0., part(first)?, rest)
        };
        part(last.split('.').next()?)?;
        (h * 60. + m) * 60. + decimal(last)?
    } else {
        let (s, scale) = [("ms", 0.001), ("s", 1.), ("min", 60.), ("h", 3600.)]
            .into_iter()
            .find_map(|(unit, scale)| s.strip_suffix(unit).map(|s| (s, scale)))
            .unwrap_or((s, 1.));
        decimal(s)? * scale
    };
    seconds.is_finite().then_some(seconds)
}

fn offset(s: &str) -> Option<f64> {
    if let Some(negative) = s.strip_prefix('-') {
        return Some(-clock(negative)?);
    }
    clock(s.strip_prefix('+').unwrap_or(s))
}

pub(super) fn simple_duration(dom: &Dom, id: NodeId) -> f64 {
    dom.get_attribute_ns(id, None, "dur")
        .and_then(clock)
        .filter(|s| *s > 0.)
        .unwrap_or(INDEFINITE)
}

#[derive(Clone, Debug)]
pub(super) enum Trigger {
    Sync(bool),
    Event(String, Option<u32>),
    AccessKey(char),
}

#[derive(Clone, Debug)]
pub(super) struct Condition {
    pub(super) source: Option<String>,
    pub(super) trigger: Trigger,
    pub(super) offset: f64,
    pub(super) end: bool,
}

impl Condition {
    fn parse(value: &str, end: bool) -> Option<Self> {
        // A '-' in an ID or event name is not necessarily an offset.
        let (name, offset) = value
            .rmatch_indices(['+', '-'])
            .find_map(|(i, _)| {
                if value[..i].ends_with('\\') {
                    return None;
                }
                offset(&value[i..]).map(|n| (value[..i].trim_ascii_end(), n))
            })
            .unwrap_or((value, 0.));
        if name.is_empty()
            || name.contains(char::is_whitespace)
            || matches!(name.as_bytes()[0], b'+' | b'-' | b'0'..=b'9')
        {
            return None;
        }
        // SMIL Animation §3.6.7. A quoted dot belongs to the name.
        let split = name
            .match_indices('.')
            .find(|&(i, _)| !name[..i].ends_with('\\'));
        let (source, event) = if let Some((i, _)) = split {
            if i == 0 || i + 1 == name.len() {
                return None;
            }
            (Some(name[..i].replace('\\', "")), &name[i + 1..])
        } else {
            (None, name)
        };
        let trigger = if source.is_some() && matches!(event, "begin" | "end") {
            Trigger::Sync(event == "end")
        } else if let Some(n) = event
            .strip_prefix("repeat(")
            .and_then(|s| s.strip_suffix(')'))
        {
            Trigger::Event("repeatEvent".into(), Some(n.parse().ok()?))
        } else {
            if let Some(key) = event
                .strip_prefix("accessKey(")
                .and_then(|v| v.strip_suffix(')'))
            {
                let mut chars = key.chars();
                let key = chars.next()?;
                if chars.next().is_some() || source.is_some() {
                    return None;
                }
                Trigger::AccessKey(key)
            } else {
                Trigger::Event(event.replace('\\', ""), None)
            }
        };
        Some(Self {
            source,
            trigger,
            offset,
            end,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Interval {
    pub(super) begin: f64,
    pub(super) end: f64,
}

#[derive(Default, Clone, Debug, PartialEq)]
pub(super) struct Instances {
    pub(super) begin: Vec<f64>,
    pub(super) end: Vec<f64>,
}

impl Instances {
    pub(super) fn add(&mut self, end: bool, at: f64) -> bool {
        if !at.is_finite() {
            return false;
        }
        let at = if at == 0. { 0. } else { at };
        let list = if end { &mut self.end } else { &mut self.begin };
        if let Err(i) = list.binary_search_by(|v| v.total_cmp(&at))
            && list.len() < MAX_TIMES
        {
            list.insert(i, at);
            return true;
        }
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Restart {
    Always,
    WhenNotActive,
    Never,
}

#[derive(Clone, Debug)]
pub(super) struct Timing {
    pub(super) simple: f64,
    repeat: f64,
    min: f64,
    max: f64,
    restart: Restart,
    freeze: bool,
    open_end: bool,
    pub(super) conditions: Vec<Condition>,
    pub(super) instances: Instances,
}

impl Timing {
    pub(super) fn new(dom: &Dom, id: NodeId) -> Self {
        let attr = |name| dom.get_attribute_ns(id, None, name).map(str::trim_ascii);
        let simple = simple_duration(dom, id);
        let count = attr("repeatCount").and_then(|s| match s {
            "indefinite" => Some(INDEFINITE),
            _ => s.parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.),
        });
        let limit = attr("repeatDur").and_then(|s| {
            if s == "indefinite" {
                Some(INDEFINITE)
            } else {
                clock(s).filter(|n| *n > 0.)
            }
        });
        let repeat = match (count, limit) {
            (None, None) => simple,
            (Some(n), None) => n * simple,
            (None, Some(limit)) => limit,
            (Some(n), Some(limit)) => (n * simple).min(limit),
        };
        let min = attr("min").and_then(clock).unwrap_or(0.);
        let max = attr("max")
            .and_then(clock)
            .filter(|n| *n > 0.)
            .unwrap_or(INDEFINITE);
        let (min, max) = if min > max {
            (0., INDEFINITE)
        } else {
            (min, max)
        };
        let restart = match attr("restart") {
            Some("whenNotActive") => Restart::WhenNotActive,
            Some("never") => Restart::Never,
            _ => Restart::Always,
        };
        let freeze = attr("fill") == Some("freeze");
        let mut instances = Instances::default();
        let mut conditions = Vec::new();
        let mut open_end = attr("end").is_none();
        for (end, list) in [
            (false, attr("begin").unwrap_or("0s")),
            (true, attr("end").unwrap_or("")),
        ] {
            for item in list.split(';').take(MAX_TIMES) {
                let item = item.trim_ascii();
                if item == "indefinite" {
                    open_end |= end;
                } else if let Some(t) = offset(item) {
                    instances.add(end, t);
                } else if let Some(condition) = Condition::parse(item, end) {
                    open_end |= end && !matches!(condition.trigger, Trigger::Sync(_));
                    conditions.push(condition);
                }
            }
        }
        Self {
            simple,
            repeat,
            min,
            max,
            restart,
            freeze,
            open_end,
            instances,
            conditions,
        }
    }

    /// SMIL Animation §3.6.8. End conditions are independent of the
    /// duration bounds. A resolved end must not be consumed twice.
    pub(super) fn intervals(&self, instances: &Instances) -> Vec<Interval> {
        let mut result = Vec::new();
        let mut after = f64::NEG_INFINITY;
        let mut ends = instances.end.iter().copied().peekable();
        for (i, &begin) in instances.begin.iter().enumerate() {
            if begin < after {
                continue;
            }
            while ends.peek().is_some_and(|&end| end < begin || end == after) {
                ends.next();
            }
            let explicit = match ends.peek() {
                Some(&end) => end,
                None if self.open_end || instances.end.is_empty() => INDEFINITE,
                None => break,
            };
            let active = self.repeat.min(explicit - begin).clamp(self.min, self.max);
            let mut end = begin + active;
            // Even a minimum active duration cannot prevent a restart.
            if self.restart == Restart::Always
                && let Some(&next) = instances.begin.get(i + 1)
            {
                end = end.min(next);
            }
            if end > 0. || begin == 0. && end == 0. {
                result.push(Interval { begin, end });
            }
            if self.restart == Restart::Never {
                break;
            }
            after = end;
        }
        result
    }

    /// §3.6.4. A click can toggle an animation when it is both a begin
    /// and an end condition. Only one of the two actions is taken.
    pub(super) fn accepts(&self, active: bool, begin: bool, end: bool) -> Option<bool> {
        if begin && (!active || self.restart == Restart::Always) {
            Some(false)
        } else if end && active {
            Some(true)
        } else {
            None
        }
    }

    pub(super) fn sample(&self, interval: Interval, now: f64) -> Option<Sample> {
        if now < interval.begin {
            return None;
        }
        let end = interval.end.min(interval.begin + self.repeat);
        let frozen = now >= end;
        if frozen && !self.freeze {
            return None;
        }
        let elapsed = now.min(end) - interval.begin;
        let count = repetitions(elapsed, self.simple);
        // A frozen sample on an exact boundary is the final value of
        // the *preceding* repetition, including its cumulative offset.
        let (iteration, progress) = if frozen && count > 0. && count.fract() == 0. {
            (count - 1., 1.)
        } else {
            (count.floor(), count.fract())
        };
        Some(Sample {
            begin: interval.begin,
            iteration,
            progress,
            running: !frozen && self.simple.is_finite(),
        })
    }

    pub(super) fn next_boundary(&self, interval: Interval, now: f64) -> f64 {
        if now < interval.begin {
            return interval.begin;
        }
        let mut next = interval.end;
        let limit = interval.begin + self.repeat;
        if now < limit {
            next = next.min(limit);
            if self.simple.is_finite() {
                let n = repetitions(now - interval.begin, self.simple).floor() + 1.;
                let repeat = interval.begin + n * self.simple;
                if repeat > now {
                    next = next.min(repeat);
                }
            }
        }
        next
    }

    pub(super) fn repeated_until(&self, interval: Interval) -> f64 {
        interval.end.min(interval.begin + self.repeat)
    }
}

// Decimal clock values can differ by an ulp at a repeat boundary. Do
// not lose a repetition by dividing the two rounded binary values.
pub(super) fn repetitions(elapsed: f64, simple: f64) -> f64 {
    let count = (elapsed / simple).min(f64::MAX);
    if (count - count.round()).abs() <= f64::EPSILON * 8. * count {
        count.round()
    } else {
        count
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Sample {
    pub begin: f64,
    pub iteration: f64,
    pub progress: f64,
    pub running: bool,
}

#[derive(Clone, Copy, Default, Debug)]
pub(super) struct Position {
    /// The active interval or the next to begin (getStartTime).
    pub current: Option<Interval>,
    /// The most recent interval which has begun (possibly frozen).
    pub latest: Option<Interval>,
}

pub(super) fn position(intervals: &[Interval], now: f64) -> Position {
    let count = intervals.partition_point(|i| i.begin <= now);
    let latest = count.checked_sub(1).map(|i| intervals[i]);
    let current = latest
        .filter(|i| now < i.end)
        .or_else(|| intervals.get(count).copied());
    Position { current, latest }
}

impl Instances {
    pub(super) fn extend(&mut self, other: &Self) {
        for &at in &other.begin {
            self.add(false, at);
        }
        for &at in &other.end {
            self.add(true, at);
        }
    }
}
