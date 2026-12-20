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

fn seek(dom: &mut Dom, doc: NodeId, time: f64) {
    let root = dom.get_by_id("svg").unwrap();
    dom.svg_advance(doc, 0., Action::Control(root, "pause", 0.));
    dom.svg_advance(doc, 0., Action::Control(root, "seek", time));
}

#[test]
fn presentation_reaches_computed_style_and_geometry_without_dom_mutation() {
    let (mut dom, doc) = load(
        r#"<svg id="svg" width="200" height="160">
        <rect id="r" x="0" y="8" width="20" height="30" fill="red">
            <animate attributeName="x" dur="2s" from="0" to="50%"/>
            <animate attributeName="width" values="20;60;40" dur="2s" fill="freeze"/>
            <animate attributeName="fill" from="red" to="blue" dur="2s" fill="freeze"/>
        </rect></svg>"#,
    );
    let id = dom.get_by_id("r").unwrap();
    let bbox = |dom: &Dom| {
        dom.svg_bbox(
            id,
            super::super::svg_geometry::BoundingBoxOptions::OBJECT,
            (200., 160.),
        )
    };
    let epoch = dom.epoch();
    seek(&mut dom, doc, 1.);
    assert_eq!(dom.svg_animated_value(id, "x"), Some("50"));
    assert_eq!(dom.computed_value(id, "width").as_deref(), Some("60px"));
    assert_eq!(
        dom.computed_value(id, "fill").as_deref(),
        Some("rgb(128, 0, 128)")
    );
    assert_eq!(
        bbox(&dom),
        [50., 8., 60., 30.],
        "{}",
        dom.svg_render_markup(dom.get_by_id("svg").unwrap(), None)
            .unwrap()
    );
    seek(&mut dom, doc, 2.);
    assert_eq!(bbox(&dom), [0., 8., 40., 30.]);
    assert_eq!(dom.attr(id, "width"), Some("20"));
    assert_eq!(dom.attr(id, "fill"), Some("red"));
    assert_eq!(dom.epoch(), epoch);
}

#[test]
fn value_lists_apply_timing_validation_and_cumulative_offsets() {
    let (mut dom, doc) = load(
        r#"<svg id="svg"><rect id="r" width="10" height="100">
        <animate attributeName="width" values="0;30;20;" repeatCount="3" dur="2s" accumulate="sum" additive="sum" fill="freeze"/>
        <animate attributeName="height" values="0;20;100" calcMode="paced" keyTimes="bad" dur="6s"/>
        <animate attributeName="y" values="0;100" keyTimes="0;0.5" dur="10s"/>
        <animate attributeName="x" values="0;100" keyTimes="0;1;" calcMode="spline" keySplines="0 0 1 1;" dur="6s"/>
        <animate attributeName="opacity" values="0;0.3;0.7;1" keyTimes="0;0.5;0.5;0.9;" calcMode="discrete" dur="6s"/>
    </rect></svg>"#,
    );
    let r = dom.get_by_id("r").unwrap();
    seek(&mut dom, doc, 3.);
    assert_eq!(dom.svg_animated_value(r, "width"), Some("60"));
    assert_eq!(dom.svg_animated_value(r, "height"), Some("50"));
    assert_eq!(dom.svg_animated_value(r, "y"), None);
    assert!(
        (dom.svg_animated_value(r, "x")
            .unwrap()
            .parse::<f64>()
            .unwrap()
            - 50.)
            .abs()
            < 0.01
    );
    assert_eq!(dom.svg_animated_value(r, "opacity"), Some("0.7"));
    seek(&mut dom, doc, 8.);
    assert_eq!(dom.svg_animated_value(r, "width"), Some("70"));
    assert_eq!(dom.svg_animated_value(r, "opacity"), None);
}

#[test]
fn compounds_resample_underlying_values_and_keep_important_rules() {
    let (mut dom, doc) = load(
        r#"<svg id="svg" width="100" height="100">
        <rect id="r" x="5" y="4" style="opacity:.25!important">
            <animate id="a" attributeName="x" by="40" dur="4s" />
            <animate attributeName="x" to="100" dur="4s" />
            <animate attributeName="y" from="1" by="20" dur="4s" />
            <animate attributeName="opacity" from="1" to="0" dur="4s"/>
        </rect></svg>"#,
    );
    let id = dom.get_by_id("r").unwrap();
    seek(&mut dom, doc, 2.);
    assert_eq!(dom.svg_animated_value(id, "x"), Some("62.5"));
    assert_eq!(dom.svg_animated_value(id, "y"), Some("11"));
    assert_eq!(dom.svg_animated_value(id, "opacity"), None);
    dom.set_attr(id, "x", "10");
    dom.svg_advance(doc, 0., Action::Read);
    assert_eq!(dom.svg_animated_value(id, "x"), Some("65"));
    dom.detach(dom.get_by_id("a").unwrap());
    dom.svg_advance(doc, 0., Action::Read);
    assert_eq!(dom.svg_animated_value(id, "x"), Some("55"));
}

#[test]
fn new_animations_wake_an_idle_document_until_their_begin_event() {
    let (mut dom, doc) = load("<body></body>");
    let body = dom
        .descendants(doc)
        .find(|&n| dom.tag_name(n) == Some("body"))
        .unwrap();
    for n in 1..=5 {
        let node = dom.parse_fragment_into(
            "div",
            r#"<svg><a href="start"><set attributeName="href" to="end"/></a></svg>"#,
        )[0];
        dom.svg_advance(doc, n as f64, Action::Read);
        dom.append(body, node);
        assert_eq!(dom.svg_animation_next_change(), Some(0.));
        assert_eq!(tick(&mut dom, doc, n as f64), [("beginEvent".into(), 0)]);
        assert!(dom.svg_animation_next_change().is_none());
        dom.detach(node);
        assert!(tick(&mut dom, doc, n as f64).is_empty());
        assert!(dom.svg_animation_next_change().is_none());
    }
}

#[test]
fn svg_animation_repaints_changed_pixels_then_restores_the_underlying_image() {
    let (mut dom, doc) = load(
        r#"<svg id="svg" width="100" height="40">
        <rect width="20" height="40" fill="red">
          <animate attributeName="x" from="0" to="80" dur="2s"/>
          <set attributeName="fill" to="blue" begin="1s" dur="1s"/>
        </rect>
    </svg>"#,
    );
    let root = dom.get_by_id("svg").unwrap();
    let sample = |dom: &mut Dom, time| {
        seek(dom, doc, time);
        let (url, _) = dom.svg_image_data(root, None).unwrap();
        let image =
            crate::img::decode_graphical(&crate::img::decode_data_url(&url).unwrap()).unwrap();
        let pixel = |x: u32| {
            let at = ((10 * image.width + x) * 4) as usize;
            <[u8; 4]>::try_from(&image.rgba[at..at + 4]).unwrap()
        };
        (pixel(10), pixel(50))
    };
    let red = ([255, 0, 0, 255], [0; 4]);
    assert_eq!(sample(&mut dom, 0.), red);
    assert_eq!(sample(&mut dom, 1.), ([0; 4], [0, 0, 255, 255]));
    assert_eq!(sample(&mut dom, 2.), red);
}

#[test]
fn animated_transform_vectors_accumulate_but_addition_post_multiplies() {
    let (mut dom, doc) = load(
        r#"<svg id="svg" width="200" height="150">
        <rect id="a" transform="scale(2)" width="10" height="10">
          <animateTransform attributeName="transform" from="10" to="30" dur="2s" additive="sum"/>
        </rect>
        <rect id="b" width="10" height="10">
          <animateTransform attributeName="transform" type="scale" from="2" to="3" dur="2s" repeatCount="3" accumulate="sum" fill="freeze"/>
        </rect>
        <rect id="c" width="10" height="10">
          <animateTransform attributeName="transform" type="rotate" from="0 30 40" to="10 30 40" dur="1s" repeatCount="3" accumulate="sum"/>
        </rect>
        <linearGradient id="d"><animateTransform attributeName="gradientTransform" type="translate" values="10;10 30;50 30" dur="2s" calcMode="paced"/></linearGradient>
    </svg>"#,
    );
    let a = dom.get_by_id("a").unwrap();
    let b = dom.get_by_id("b").unwrap();
    let c = dom.get_by_id("c").unwrap();
    let d = dom.get_by_id("d").unwrap();
    seek(&mut dom, doc, 1.);
    assert_eq!(
        dom.svg_animated_value(a, "transform"),
        Some("scale(2) translate(20 0)")
    );
    let ctm = dom.svg_ctm(a, false, (200., 150.)).unwrap();
    assert_eq!(ctm, [2., 0., 0., 2., 40., 0.]);
    assert_eq!(
        dom.svg_animated_value(c, "transform"),
        Some("rotate(10 60 80)")
    );
    assert_eq!(
        dom.svg_animated_value(d, "gradientTransform"),
        Some("translate(15 30)")
    );
    seek(&mut dom, doc, 6.);
    assert_eq!(dom.svg_animated_value(b, "transform"), Some("scale(9 9)"));
    assert_eq!(dom.attr(a, "transform"), Some("scale(2)"));
}

#[test]
fn motion_uses_arc_length_pacing_and_a_separate_transform_layer() {
    let (mut dom, doc) = load(
        r#"<svg id="svg" width="240" height="120">
        <rect id="r" width="10" height="10" transform="translate(10 20)">
            <animateMotion path="M0 0 H30 V100" dur="2s" rotate="auto" fill="freeze"/>
        </rect>
        <circle id="c" r="5"><animateMotion path="M10 10 C10 110 110 110 110 10" rotate="auto-reverse" dur="2s"/></circle>
    </svg>"#,
    );
    let r = dom.get_by_id("r").unwrap();
    let c = dom.get_by_id("c").unwrap();
    seek(&mut dom, doc, 1.);
    let equal = |node, expected: [f64; 6]| {
        let matrix = dom.svg_ctm(node, false, (240., 120.)).unwrap();
        for (n, target) in matrix.into_iter().zip(expected) {
            assert!((n - target).abs() < 0.0001, "{matrix:?} vs {expected:?}");
        }
    };
    equal(r, [0., 1., -1., 0., 40., 55.]);
    equal(c, [-1., 0., 0., -1., 60., 85.]);
    assert_eq!(dom.attr(r, "transform"), Some("translate(10 20)"));
    assert_eq!(dom.svg_animated_value(r, "transform"), None);
}

#[test]
fn motion_timing_reference_precedence_and_reversal_are_live() {
    let (mut dom, doc) = load(
        r##"<svg id="svg" width="200" height="100">
        <line id="route" display="none" x2="120"/>
        <rect id="a" width="10" height="10">
          <animateMotion path="M10 50 H120" dur="4s" keyPoints="1;0" keyTimes="0;1"><mpath href="#route"/></animateMotion>
        </rect>
        <rect id="b" width="10" height="10">
          <animateMotion values="0 0;50% 20;150 20" dur="4s" calcMode="discrete" keyTimes="0;0.25;1"/>
        </rect>
        <rect id="c" width="10" height="10">
          <animateMotion path="M54 19 L54 19" dur="4s" rotate="auto"/>
        </rect>
    </svg>"##,
    );
    let point = |dom: &Dom, name| {
        let m = dom
            .svg_ctm(dom.get_by_id(name).unwrap(), false, (200., 100.))
            .unwrap();
        (m[4], m[5])
    };
    seek(&mut dom, doc, 1.);
    assert_eq!(point(&dom, "a"), (90., 0.));
    assert_eq!(point(&dom, "b"), (100., 20.));
    assert_eq!(point(&dom, "c"), (54., 19.));
    dom.set_attr(dom.get_by_id("route").unwrap(), "x2", "100");
    dom.svg_advance(doc, 0., Action::Read);
    assert_eq!(point(&dom, "a"), (75., 0.));
    assert!(dom.svg_animation_next_change().is_none());
}

#[test]
fn motion_pixels_and_container_bounds_account_for_addition_after_scale() {
    let (mut dom, doc) = load(
        r#"<svg id="svg" width="100" height="40">
        <g id="g"><rect width="10" height="10" fill="red">
          <animateTransform attributeName="transform" type="scale" values="2;2" dur="2s"/>
          <animateMotion from="0,0" to="40,0" dur="2s"/>
          <animateMotion values="5,2" additive="sum" dur="2s"/>
        </rect></g>
    </svg>"#,
    );
    seek(&mut dom, doc, 1.);
    let group = dom.get_by_id("g").unwrap();
    let bbox = dom.svg_bbox(
        group,
        super::super::svg_geometry::BoundingBoxOptions::OBJECT,
        (100., 40.),
    );
    let root = dom.get_by_id("svg").unwrap();
    assert_eq!(
        bbox,
        [50., 4., 20., 20.],
        "{}",
        dom.svg_render_markup(root, None).unwrap()
    );
    let (url, _) = dom.svg_image_data(root, None).unwrap();
    let image = crate::img::decode_graphical(&crate::img::decode_data_url(&url).unwrap()).unwrap();
    let alpha = |x: u32| image.rgba[((10 * image.width + x) * 4 + 3) as usize];
    assert_eq!((alpha(10), alpha(60)), (0, 255));
}

#[test]
fn paint_components_resolve_late_and_keep_references() {
    let (dom, _doc) = load(
        r##"<svg id="svg" fill="currentColor" color="red">
        <g><path id="a" color="blue" stroke="url(#line) currentColor"/>
        <path id="b" color="green" style="fill: context-fill" />
        <path id="c" fill="initial" stroke="none" />
        <stop id="p" stop-color="red"/>
        </g></svg>"##,
    );
    let value = |id, property| {
        dom.cssom_resolved_value(dom.get_by_id(id).unwrap(), property)
            .unwrap()
    };
    assert_eq!(value("a", "fill"), "rgb(0, 0, 255)");
    let stroke = value("a", "stroke");
    assert!(
        stroke.starts_with("url(") && stroke.ends_with(") rgb(0, 0, 255)"),
        "{stroke}"
    );
    assert_eq!(value("b", "fill"), "context-fill");
    assert_eq!(value("c", "fill"), "rgb(0, 0, 0)");
    assert_eq!(value("c", "stroke"), "none");
    assert_eq!(value("p", "stop-color"), "rgb(255, 0, 0)");
    assert_eq!(value("a", "lighting-color"), "rgb(255, 255, 255)");
    assert_eq!(
        dom.attr(dom.get_by_id("a").unwrap(), "stroke"),
        Some("url(#line) currentColor")
    );
}

#[test]
fn animated_paints_use_live_ancestors_and_same_frame_color() {
    let (mut dom, doc) = load(
        r##"<svg id="svg">
        <g id="parent" fill="lime" color="blue">
            <g>
                <rect id="child" color="red" stroke="none" width="8" height="8">
                    <animate attributeName="stroke" from="currentc\olor" to="white" dur="2s" />
                    <animate attributeName="fill" from="black" to="inherit" dur="2s"/>
                    <set attributeName="color" to="blue"/>
                </rect>
                <rect id="in" width="8" height="8" x="10"><animate attributeName="fill" to="white" dur="2s"/></rect>
            </g>
            <set attributeName="fill" to="red"/>
        </g>
    </svg>"##,
    );
    seek(&mut dom, doc, 1.);
    let child = dom.get_by_id("child").unwrap();
    let value = |dom: &Dom, id, prop| dom.cssom_resolved_value(id, prop).unwrap();
    assert_eq!(value(&dom, child, "stroke"), "rgb(128, 128, 255)");
    assert_eq!(value(&dom, child, "fill"), "rgb(128, 0, 0)");
    assert_eq!(
        value(&dom, dom.get_by_id("in").unwrap(), "fill"),
        "rgb(255, 128, 128)"
    );
    assert_eq!(dom.attr(child, "stroke"), Some("none"));
    seek(&mut dom, doc, 3.);
    assert_eq!(value(&dom, child, "fill"), "rgb(255, 0, 0)");
    assert_eq!(value(&dom, child, "stroke"), "none");
}

#[test]
fn animated_color_delta_and_linear_rgb_follow_the_target() {
    let (mut dom, doc) = load(
        r#"<svg id="svg">
        <rect id="a"><animate attributeName="fill" from="transparent" by="red" dur="2s"/></rect>
        <rect id="b" color-interpolation="linearRGB"><animate color-interpolation="sRGB" attributeName="fill" from="black" to="white" dur="2s"/></rect>
        <rect id="c"><animate attributeName="fill" from="transparent" to="red" dur="2s"/></rect>
    </svg>"#,
    );
    seek(&mut dom, doc, 1.);
    let value = |id| {
        dom.svg_animated_value(dom.get_by_id(id).unwrap(), "fill")
            .unwrap()
    };
    assert_eq!(value("a"), "rgba(128, 0, 0, 0.5)");
    assert_eq!(value("b"), "rgb(188, 188, 188)");
    assert_eq!(value("c"), "rgba(255, 0, 0, 0.5)");
}

#[test]
fn mixed_lengths_retain_the_one_definite_viewport_axis_before_layout() {
    let (mut dom, doc) = load(
        r#"<svg id="svg" width="800">
        <rect id="w" width="10" height="12"><animate attributeName="width" by="calc(4% + 8px)" dur="4s"/></rect>
        <svg width="50%" height="80" viewBox="0 0 40 20">
            <circle id="c" r="2"><animateMotion values="0 0;50% 80%" dur="4s"/></circle>
        </svg></svg>"#,
    );
    let root = dom.get_by_id("svg").unwrap();
    let w = dom.get_by_id("w").unwrap();
    let c = dom.get_by_id("c").unwrap();
    seek(&mut dom, doc, 2.);
    assert_eq!(dom.svg_initial_size(w), (800., 150.));
    assert_eq!(dom.svg_animated_value(w, "width"), Some("30"));
    assert_eq!(
        &dom.svg_ctm(c, false, (800., 150.)).unwrap()[4..],
        &[160., 32.]
    );
    dom.set_attr(root, "width", "400");
    dom.svg_advance(doc, 0., Action::Read);
    assert_eq!(dom.svg_animated_value(w, "width"), Some("22"));
    dom.remove_attr(root, "width");
    dom.set_attr(root, "height", "500");
    assert_eq!(dom.svg_initial_size(w), (300., 500.));
}

#[test]
fn class_presentation_changes_selector_dependencies_without_attribute_writes() {
    let (mut dom, doc) = load(
        r#"<style>
        .base {fill: red}
        .changed {fill: blue}
        g.changed rect {stroke: green}
        .changed + rect {fill: orange}
        g[class~=changed] circle {fill: pink}
        svg:has(.changed) > ellipse {fill: lime}
    </style><svg id="svg" width="200" height="100">
        <g class="base" id="g"><rect id="a" width="10" height="10"/><circle id="c"/>
            <set attributeName="class" to="changed other" begin="1s" dur="2s"/>
        </g><rect id="b"/><ellipse id="e"/>
    </svg>"#,
    );
    let id = |dom: &Dom, name| dom.get_by_id(name).unwrap();
    let color = |dom: &Dom, name, prop| dom.cssom_resolved_value(id(dom, name), prop).unwrap();
    let g = id(&dom, "g");
    let epoch = dom.epoch();
    assert_eq!(color(&dom, "a", "fill"), "rgb(255, 0, 0)");
    assert_eq!(color(&dom, "a", "stroke"), "none");
    assert_eq!(color(&dom, "b", "fill"), "rgb(0, 0, 0)");
    assert_eq!(color(&dom, "c", "fill"), "rgb(255, 0, 0)");
    assert_eq!(color(&dom, "e", "fill"), "rgb(0, 0, 0)");
    seek(&mut dom, doc, 1.);
    assert_eq!(dom.epoch(), epoch);
    assert_eq!(dom.attr(g, "class"), Some("base"));
    assert_eq!(dom.svg_animated_value(g, "class"), Some("changed other"));
    assert_eq!(color(&dom, "a", "fill"), "rgb(0, 0, 255)");
    assert_eq!(color(&dom, "a", "stroke"), "rgb(0, 128, 0)");
    assert_eq!(color(&dom, "b", "fill"), "rgb(255, 165, 0)");
    assert_eq!(color(&dom, "c", "fill"), "rgb(255, 192, 203)");
    assert_eq!(color(&dom, "e", "fill"), "rgb(0, 255, 0)");
    dom.set_attr(g, "class", "absent");
    dom.svg_advance(doc, 0., Action::Read);
    assert_eq!(color(&dom, "b", "fill"), "rgb(255, 165, 0)");
    seek(&mut dom, doc, 3.);
    assert_eq!(dom.attr(g, "class"), Some("absent"));
    assert_eq!(color(&dom, "a", "fill"), "rgb(0, 0, 0)");
    assert_eq!(color(&dom, "a", "stroke"), "none");
    assert_eq!(color(&dom, "b", "fill"), "rgb(0, 0, 0)");
    assert_eq!(color(&dom, "e", "fill"), "rgb(0, 0, 0)");
}

#[test]
fn animated_display_reaches_fast_style_reads_and_the_raster_resource() {
    let (mut dom, doc) = load(
        r#"<svg id="svg" width="30" height="20">
        <rect id="r" style="display:none" width="10" height="10" fill="red">
           <set attributeName="display" to="block" begin="1s" dur="1s"/>
        </rect>
    </svg>"#,
    );
    let r = dom.get_by_id("r").unwrap();
    assert_eq!(dom.effective_display(r).as_deref(), Some("none"));
    seek(&mut dom, doc, 1.);
    assert_eq!(dom.effective_display(r).as_deref(), Some("block"));
    assert_eq!(
        dom.cssom_resolved_value(r, "display").as_deref(),
        Some("block")
    );
    let (url, _) = dom
        .svg_image_data(dom.get_by_id("svg").unwrap(), None)
        .unwrap();
    let image = crate::img::decode_graphical(&crate::img::decode_data_url(&url).unwrap()).unwrap();
    assert_eq!(image.rgba[3], 255);
    seek(&mut dom, doc, 2.);
    assert_eq!(dom.effective_display(r).as_deref(), Some("none"));
}

#[test]
fn preload_seek_and_rewind_do_not_replay_past_repetitions() {
    let mut dom = Dom::parse_document(
        r#"<svg id="svg">
        <animate id="later" begin="5s" dur="1s" repeatCount="3"/>
        <animate id="start" begin="0s" dur="2s" repeatCount="6"/>
    </svg>"#,
    );
    let doc = dom.document();
    let svg = dom.get_by_id("svg").unwrap();
    let early = dom.get_by_id("start").unwrap();
    seek(&mut dom, doc, 6.5);
    let events = dom.svg_advance(doc, 0., Action::Load("en")).unwrap();
    let batch: serde_json::Value = serde_json::from_str(&events).unwrap();
    let repeats: Vec<_> = batch[1]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["kind"] == "repeatEvent")
        .collect();
    assert_eq!(repeats.len(), 1);
    assert_eq!(repeats[0]["node"], early);
    assert_eq!(repeats[0]["detail"], 3);
    seek(&mut dom, doc, 5.5);
    assert!(tick(&mut dom, doc, 0.).is_empty());
    dom.svg_advance(doc, 0., Action::Control(svg, "unpause", 0.));
    assert_eq!(
        tick(&mut dom, doc, 0.6),
        [("repeatEvent".into(), 1), ("repeatEvent".into(), 3)]
    );
}

#[test]
fn scripted_end_lifetime_tracks_the_active_interval() {
    let (mut dom, doc) = load(
        r#"<svg id="svg"><rect id="r">
        <set id="s" attributeName="fill" begin="indefinite" to="green"/>
    </rect></svg>"#,
    );
    let s = dom.get_by_id("s").unwrap();
    let r = dom.get_by_id("r").unwrap();
    dom.svg_advance(doc, 0., Action::Control(s, "end", 0.));
    dom.svg_advance(doc, 0., Action::Control(s, "begin", 0.));
    assert_eq!(dom.svg_animated_value(r, "fill"), Some("rgb(0, 128, 0)"));
    dom.svg_advance(doc, 1., Action::Control(s, "end", 1.));
    tick(&mut dom, doc, 3.);
    assert_eq!(dom.svg_animated_value(r, "fill"), None);
    let root = dom.get_by_id("svg").unwrap();
    dom.svg_advance(doc, 3., Action::Control(root, "seek", 1.5));
    tick(&mut dom, doc, 4.);
    assert_eq!(dom.svg_animated_value(r, "fill"), Some("rgb(0, 128, 0)"));
}

#[test]
fn path_inheritance_and_signed_view_box_offsets_apply_to_composed_values() {
    let (mut dom, doc) = load(
        r#"<svg id="svg" width="100" height="100" viewBox="0 0 300 300">
        <animate attributeName="viewBox" by="0 0 -100 -100" dur="2s"/>
        <g style="d:path('M0 0h100')"><path id="p"><animate attributeName="d" values="M0 0h50;inherit" dur="2s"/></path></g>
    </svg>"#,
    );
    seek(&mut dom, doc, 1.);
    let root = dom.get_by_id("svg").unwrap();
    let p = dom.get_by_id("p").unwrap();
    assert_eq!(dom.svg_animated_value(root, "viewBox"), Some("0 0 250 250"));
    assert_eq!(dom.svg_animated_value(p, "d"), Some("M 0 0 H 75"));
}

#[test]
fn reflected_units_change_without_rescaling_the_paint_sample() {
    let (mut dom, doc) = load(
        r#"<svg id="svg" width="200" height="100">
         <rect id="r" width="10" height="20"><animate attributeName="width" from="100" to="100%" dur="4s"/></rect>
         <text id="t"><animate attributeName="dx" from="50px 10" to="100% 2in" dur="4s"/></text>
         <marker id="m" orient="0deg"><animate attributeName="orient" from="0deg" to="200grad" dur="4s"/></marker>
         </svg>"#,
    );
    let r = dom.get_by_id("r").unwrap();
    let t = dom.get_by_id("t").unwrap();
    let m = dom.get_by_id("m").unwrap();
    seek(&mut dom, doc, 2.);
    assert_eq!(dom.svg_reflected_value(r, "width").as_deref(), Some("150"));
    assert_eq!(
        dom.svg_reflected_value(t, "dx").as_deref(),
        Some("125px 101")
    );
    assert_eq!(
        dom.svg_reflected_value(m, "orient").as_deref(),
        Some("90deg")
    );
    seek(&mut dom, doc, 3.);
    assert_eq!(
        dom.svg_reflected_value(r, "width").as_deref(),
        Some("87.5%")
    );
    assert_eq!(dom.svg_animated_value(r, "width"), Some("175"));
    assert_eq!(
        dom.svg_animation_style(r, "width").as_deref(),
        Some("175px")
    );
    assert_eq!(
        dom.svg_reflected_value(m, "orient").as_deref(),
        Some("150grad")
    );
    assert_eq!(dom.svg_animated_value(m, "orient"), Some("135"));
    assert!(
        dom.svg_reflected_value(t, "dx")
            .unwrap()
            .starts_with("81.25% 1.")
    );
    seek(&mut dom, doc, 4.);
    assert!(dom.svg_reflected_value(t, "dx").is_none());
    assert_eq!(dom.attr(r, "width"), Some("10"));
}

#[test]
fn settled_seeks_preserve_the_clock_and_resume_on_changes() {
    let (mut dom, doc) = load(
        r#"<svg id="svg"><rect id="r" height="8">
        <animate id="a" attributeName="height" from="0" to="20" dur="4s" fill="freeze"/>
    </rect></svg>"#,
    );
    let root = dom.get_by_id("svg").unwrap();
    let a = dom.get_by_id("a").unwrap();
    let r = dom.get_by_id("r").unwrap();
    seek(&mut dom, doc, 4.);
    let graph = &dom.svg_animation.documents[&doc].graph;
    assert!(graph.settled_seek(Some(5.), 4.));
    assert!(!graph.settled_seek(Some(4.), 3.));
    tick(&mut dom, doc, 0.);
    dom.svg_advance(doc, 0., Action::Control(root, "seek", 1e6));
    assert_eq!(dom.svg_animation_time(root, 0.), 1e6);
    assert_eq!(dom.svg_animated_value(r, "height"), Some("20"));
    assert!(tick(&mut dom, doc, 0.).is_empty());
    dom.set_attr(a, "to", "24");
    dom.svg_advance(doc, 0., Action::Control(root, "seek", 1e6 + 1.));
    assert_eq!(dom.svg_animated_value(r, "height"), Some("24"));
    dom.svg_advance(doc, 0., Action::Control(a, "begin", 0.));
    assert_eq!(dom.svg_animated_value(r, "height"), Some("0"));
    dom.svg_advance(doc, 0., Action::Control(root, "seek", 1e6 + 3.));
    assert_eq!(dom.svg_animated_value(r, "height"), Some("12"));
    dom.svg_advance(doc, 0., Action::Control(root, "seek", 1.));
    assert_eq!(dom.svg_animated_value(r, "height"), Some("6"));
}
