//! SVG Animations timeline and SMIL Animation §§3.3, 3.6.8.

use super::*;

fn load(html: &str) -> (Dom, NodeId) {
    let mut dom = Dom::parse_document(html);
    let doc = dom.document();
    dom.svg_advance(doc, 0., Action::Load("en-US,en"));
    (dom, doc)
}

fn tick(dom: &mut Dom, doc: NodeId, seconds: f64) -> Vec<(String, u32)> {
    let Some(json) = dom.svg_advance(doc, seconds, Action::Tick) else {
        return Vec::new();
    };
    let batch: serde_json::Value = serde_json::from_str(&json).unwrap();
    batch[1]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["kind"].as_str().unwrap().to_owned(),
                e["detail"].as_u64().unwrap() as u32,
            )
        })
        .collect()
}

#[test]
fn nested_svg_timeline_holds_before_load_and_during_pause() {
    let mut dom = Dom::parse_document(
        r#"<svg id="outer"><svg id="inner"><set id="a" begin="3s"/></svg></svg>"#,
    );
    let doc = dom.document();
    let outer = dom.get_by_id("outer").unwrap();
    let inner = dom.get_by_id("inner").unwrap();
    let a = dom.get_by_id("a").unwrap();
    dom.svg_advance(doc, 1., Action::Control(outer, "pause", 0.));
    dom.svg_advance(doc, 1., Action::Control(outer, "seek", 2.));
    assert!(dom.svg_animation_paused(inner));
    assert_eq!(dom.svg_animation_time(inner, 1.), 0.);
    dom.svg_advance(doc, 7., Action::Load("en"));
    dom.svg_advance(doc, 8., Action::Control(inner, "seek", 90.));
    assert_eq!(dom.svg_animation_time(a, 8.), 2.);
    assert_eq!(dom.svg_start_time(a, 8.), Some(3.));
    assert!(dom.svg_animation_next_change().is_none());
    dom.svg_advance(doc, 10., Action::Control(outer, "unpause", 0.));
    assert_eq!(dom.svg_animation_next_change(), Some(11.));
    assert_eq!(tick(&mut dom, doc, 11.), [("beginEvent".into(), 0)]);
    assert_eq!(dom.svg_animation_time(inner, 11.), 3.);
    assert!(dom.svg_animation_next_change().is_none());
}

#[test]
fn intervals_ignore_the_past_and_restart_with_fractional_freeze() {
    let dom = Dom::parse_document(
        r#"<svg>
        <animate id="a" begin="-3s; 1; 1500ms" dur="00:02" repeatCount="3.5" repeatDur="5s" fill="freeze"/>
        <animate id="b" begin="-1s;1;1.5;3.0" dur="1s" min="1s" max="3s" restart="whenNotActive"/>
        <animate id="c" begin="0;2s" dur="1:00:00.5" max="0.5min" restart="never"/>
        <animate id="d" begin="0" dur="2" min="5s" end="1s"/>
        <animate id="e" begin="0" dur="2" min="5s" end="1s" fill="freeze"/>
    </svg>"#,
    );
    let timing = |id| TimingForTest::new(&dom, id);
    let a = timing("a");
    assert_eq!(a.intervals, [(-3., 1.), (1., 1.5), (1.5, 6.5)]);
    let frozen = a.at(9.).unwrap();
    assert_eq!(
        (frozen.iteration, frozen.progress, frozen.running),
        (2., 0.5, false)
    );
    assert_eq!(timing("b").intervals, [(1., 2.), (3., 4.)]);
    assert_eq!(timing("c").intervals, [(0., 30.)]);
    assert_eq!(timing("d").intervals, [(0., 5.)]);
    assert!(timing("d").at(4.).is_none());
    assert_eq!(timing("e").at(4.).unwrap().progress, 1.);
}

struct TimingForTest {
    timing: timing::Timing,
    intervals: Vec<(f64, f64)>,
}
impl TimingForTest {
    fn new(dom: &Dom, name: &str) -> Self {
        let timing = timing::Timing::new(dom, dom.get_by_id(name).unwrap());
        let intervals = timing
            .intervals(&timing.instances)
            .into_iter()
            .map(|i| (i.begin, i.end))
            .collect();
        Self { timing, intervals }
    }
    fn at(&self, now: f64) -> Option<timing::Sample> {
        let &(begin, end) = self.intervals.iter().rev().find(|(b, _)| *b <= now)?;
        self.timing.sample(timing::Interval { begin, end }, now)
    }
}

#[test]
fn timed_events_ignore_target_validity_and_preserve_restart_order() {
    let (mut dom, doc) = load(
        r##"<svg><animate id="a" href="#bad" begin="1s; 3s" dur="1s" repeatCount="4"/></svg>"##,
    );
    let a = dom.get_by_id("a").unwrap();
    assert!(dom.svg_animation_target(a).is_none());
    assert_eq!(
        tick(&mut dom, doc, 4.5),
        [
            ("beginEvent".into(), 0),
            ("repeatEvent".into(), 1),
            ("endEvent".into(), 0),
            ("beginEvent".into(), 0),
            ("repeatEvent".into(), 1)
        ]
    );
    assert_eq!(
        tick(&mut dom, doc, 8.),
        [
            ("repeatEvent".into(), 2),
            ("repeatEvent".into(), 3),
            ("endEvent".into(), 0)
        ]
    );
    assert_eq!(dom.svg_start_time(a, 8.), None);
    assert!(dom.svg_animation_next_change().is_none());
}

#[test]
fn syncbase_cycles_are_bounded_and_start_from_resolved_instances() {
    let (mut dom, doc) = load(
        r#"<svg>
        <set id="a" begin="0; b.end" dur="1s"/>
        <set id="b" begin="a.end" dur="1s"/>
        <set id="c" begin="d.begin+1s"/>
        <set id="d" begin="c.begin-1s"/>
    </svg>"#,
    );
    let a = dom.get_by_id("a").unwrap();
    let b = dom.get_by_id("b").unwrap();
    let c = dom.get_by_id("c").unwrap();
    for i in 1..11 {
        let t = i as f64 + 0.5;
        let events = tick(&mut dom, doc, t);
        assert_eq!(events.len(), 2, "{i} {events:?}");
        assert_eq!(
            dom.svg_start_time(if i % 2 == 0 { a } else { b }, t),
            Some(i as f64)
        );
        assert_eq!(dom.svg_start_time(c, t), None);
    }
}

#[test]
fn event_based_animation_is_scoped_and_does_not_mutate_content() {
    let (mut dom, doc) = load(
        r#"<svg><a id="target" href="start">
        <set attributeName="href" to="changed" begin="click" end="click" restart="whenNotActive"/>
    </a></svg>"#,
    );
    let a = dom.get_by_id("target").unwrap();
    let epoch = dom.epoch();
    dom.svg_advance(doc, 1., Action::Event(a, "click", 0, None));
    assert_eq!(dom.svg_animated_value(a, "href"), Some("changed"));
    assert_eq!(dom.attr(a, "href"), Some("start"));
    dom.svg_advance(doc, 2., Action::Event(a, "click", 0, None));
    assert_eq!(dom.svg_animated_value(a, "href"), None);
    assert_eq!(dom.epoch(), epoch);
    assert_eq!(
        tick(&mut dom, doc, 3.),
        [("beginEvent".into(), 0), ("endEvent".into(), 0)]
    );
}

#[test]
fn svg_animations_require_a_real_href_target_and_preserve_primary_href() {
    // SVG 2 linking #XLinkRefAttrs and HTML #html-sanitization.
    let (dom, _) = load(
        r#"<svg>
        <a id="a" href="one"><set attributeName="xlink:href" to="wrong"/></a>
        <a id="b" xlink:href="one"><set attributeName="xlink:href" to="two"/></a>
        <a id="c" href="one"><set attributeName="p:href" to="wrong"/></a>
        <a id="d" href="one"><set attributeName="xlink:href:x" to="wrong"/></a>
    </svg>"#,
    );
    for id in ["a", "c", "d"] {
        assert_eq!(
            dom.svg_animated_value(dom.get_by_id(id).unwrap(), "href"),
            None
        );
    }
    assert_eq!(
        dom.svg_animated_value(dom.get_by_id("b").unwrap(), "href"),
        Some("two")
    );
}
