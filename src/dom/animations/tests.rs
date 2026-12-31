use super::*;

fn setup(css: &str, body: &str) -> Dom {
    let mut dom = Dom::parse_document(&format!(
        "<!doctype html><style>body{{margin:0}}{css}</style>{body}"
    ));
    dom.set_viewport_px(800., 600.);
    dom
}

fn value(dom: &Dom, id: &str, property: &str) -> Option<String> {
    dom.computed_value_resolved(dom.get_by_id(id).unwrap(), property)
}

#[test]
fn touch_action_does_not_change_through_animation_sampling() {
    let mut dom = setup(
        "#target{touch-action:pan-y;animation:policy 2s linear both}\
         @keyframes policy{from{touch-action:none}to{touch-action:pan-x}}",
        "<div id=target></div>",
    );
    for time in [0.0, 1.0, 2.0] {
        dom.update_css_animations(time);
        assert_eq!(
            value(&dom, "target", "touch-action").as_deref(),
            Some("pan-y")
        );
    }
}

#[test]
fn animation_composition_combines_in_list_order_before_interpolation() {
    let mut dom = setup(
        "div{width:10px;animation:a 2s linear,b 2s linear;animation-composition:replace,add}
        #both{animation-composition:add} #last{animation-composition:add,replace}
        @keyframes a{from{width:0px}to{width:20px}}
        @keyframes b{from{width:2px}to{width:4px}}",
        "<div id=base></div><div id=both></div><div id=last></div>",
    );
    assert!(dom.css_animations_declared());
    dom.update_css_animations(0.);
    dom.update_css_animations(1.);
    assert_eq!(value(&dom, "base", "width").as_deref(), Some("13px"));
    assert_eq!(value(&dom, "both", "width").as_deref(), Some("23px"));
    assert_eq!(value(&dom, "last", "width").as_deref(), Some("3px"));
}

#[test]
fn svg_geometry_effects_compose_lengths_percentages_and_negative_offsets() {
    use crate::dom::svg_geometry::BoundingBoxOptions;
    let mut dom = setup(
        "#a { animation:slide 2s linear both; animation-composition:add }
         #b { animation:grow 2s linear both; animation-composition:accumulate }
         #c { animation:round 2s linear both }
         @keyframes slide{ from{x:-10px;y:10%} to{x:10%;y:-40px} }
         @keyframes grow{from{cx:0px;cy:0px;r:10px} to{cx:100px;cy:-20px;r:30px}}
         @keyframes round{from{rx:10px;ry:10%} to{rx:20px;ry:20%}}",
        r#"<svg width="200" height="100">
            <rect id="a" x="2" y="3" width="20" height="40"/>
            <circle id="b" cx="20" cy="50" r="5"/>
            <ellipse id="c" cx="50" cy="50"/>
        </svg>"#,
    );
    let bbox = |dom: &Dom, name| {
        dom.svg_bbox(
            dom.get_by_id(name).unwrap(),
            BoundingBoxOptions::OBJECT,
            (200., 100.),
        )
    };
    dom.update_css_animations(0.);
    let _ = dom.take_css_animation_updates();
    dom.update_css_animations(1.);
    assert!(
        dom.take_css_animation_updates().1,
        "the baked SVG needs new layout"
    );
    for (name, expected) in [
        ("a", [7., -12., 20., 40.]),
        ("b", [45., 15., 50., 50.]),
        ("c", [35., 35., 30., 30.]),
    ] {
        let got = bbox(&dom, name);
        for (x, y) in got.into_iter().zip(expected) {
            assert!((x - y).abs() < 0.001, "{name} {got:?}");
        }
    }
    assert_eq!(dom.attr(dom.get_by_id("b").unwrap(), "r"), Some("5"));
}

#[test]
fn svg_geometry_composition_clamps_only_the_final_radius() {
    let mut dom = setup(
        "#a,#b { animation:shrink 2s cubic-bezier(0,2,1,2) both }
         #a { animation-composition:add }
         @keyframes shrink {from{r:10px;cx:10px} to{r:0px;cx:0px}}",
        "<svg><circle id=a r=20 cx=20 /><circle id=b /></svg>",
    );
    dom.update_css_animations(0.);
    dom.update_css_animations(1.);
    // The easing function yields 1.625 at the midpoint.
    assert_eq!(value(&dom, "a", "r").as_deref(), Some("13.75px"));
    assert_eq!(value(&dom, "b", "r").as_deref(), Some("0px"));
    assert_eq!(value(&dom, "b", "cx").as_deref(), Some("-6.25px"));
}

#[test]
fn animation_composition_keyframe_overrides_and_implicit_endpoints() {
    let mut dom=setup("#mixed{width:10px;animation:m 2s linear}
        #implicit{width:10px;animation:lower 2s linear,upper 2s linear;animation-composition:replace,add}
        @keyframes m{from{width:5px;animation-composition:add}to{width:25px;animation-composition:replace}}
        @keyframes lower{from,to{width:30px}} @keyframes upper{to{width:10px}}",
        "<div id=mixed></div><div id=implicit></div>");
    dom.update_css_animations(0.);
    dom.update_css_animations(1.);
    assert_eq!(value(&dom, "mixed", "width").as_deref(), Some("20px"));
    assert_eq!(value(&dom, "implicit", "width").as_deref(), Some("35px"));
}

#[test]
fn animation_composition_distinguishes_transform_addition_and_accumulation() {
    let mut dom = setup(
        "div{transform:scale(2);animation:s 2s linear;animation-composition:add}
        #acc{animation-composition:accumulate}
        @keyframes s{from{transform:scale(3)}to{transform:scale(5)}}",
        "<div id=add></div><div id=acc></div>",
    );
    dom.update_css_animations(0.);
    dom.update_css_animations(1.);
    assert_eq!(
        value(&dom, "add", "transform").as_deref(),
        Some("scale(2, 2) scale(4, 4)")
    );
    assert_eq!(
        value(&dom, "acc", "transform").as_deref(),
        Some("scale(5, 5)")
    );
    assert_eq!(
        dom.css_animation_definitions(dom.get_by_id("add").unwrap())
            .len(),
        1
    );
    assert!(dom.css_composition_can_composite(dom.get_by_id("add").unwrap()));
    assert!(dom.css_animations_keep_alive());
}

#[test]
fn animation_composition_filters_and_non_additive_colors_follow_their_types() {
    let mut dom=setup("div{filter:blur(2px) brightness(2);color:red;animation:f 2s linear;animation-composition:add}
        #acc{animation-composition:accumulate} #mismatch{filter:contrast(2);animation-composition:accumulate}
        @keyframes f{from,to{filter:blur(4px) brightness(3);color:blue}}",
        "<div id=add></div><div id=acc></div><div id=mismatch></div>");
    dom.update_css_animations(0.);
    dom.update_css_animations(1.);
    assert_eq!(
        value(&dom, "add", "filter").as_deref(),
        Some("blur(2px) brightness(2) blur(4px) brightness(3)")
    );
    assert_eq!(
        value(&dom, "acc", "filter").as_deref(),
        Some("blur(6px) brightness(4)")
    );
    assert_eq!(
        value(&dom, "mismatch", "filter").as_deref(),
        Some("blur(4px) brightness(3)")
    );
    assert_eq!(
        value(&dom, "add", "color").as_deref(),
        Some("rgb(0, 0, 255)")
    );
}

#[test]
fn animation_composition_keeps_each_duplicate_keyframe_blocks_operation() {
    let mut dom=setup("#a{width:10px;height:10px;animation:f 2s linear}
        @keyframes f{from{width:5px;animation-composition:add}from{height:5px;animation-composition:replace}
                    to{width:15px;height:15px;animation-composition:replace}}","<div id=a></div>");
    dom.update_css_animations(0.);
    dom.update_css_animations(1.);
    assert_eq!(value(&dom, "a", "width").as_deref(), Some("15px"));
    assert_eq!(value(&dom, "a", "height").as_deref(), Some("10px"));
}

#[test]
fn animation_composition_clamps_after_later_effects_can_restore_range() {
    let mut dom=setup("#a{width:0px;animation:a 2s cubic-bezier(0,2,1,2),b 2s linear;animation-composition:replace,add}
        @keyframes a{from{width:20px}to{width:0px}} @keyframes b{from,to{width:30px}}","<div id=a></div>");
    dom.update_css_animations(0.);
    dom.update_css_animations(1.);
    // At halfway the eased progress is 1.625: -12.5px + 30px = 17.5px.
    assert_eq!(value(&dom, "a", "width").as_deref(), Some("17.5px"));
}

#[test]
fn animation_composition_uses_the_current_underlying_transition() {
    let mut dom = setup(
        "#a{margin-left:10px;transition:margin-left 2s linear}
        #a.on{margin-left:30px} #a.animate{animation:delta 10s linear;animation-composition:add}
        @keyframes delta{from,to{margin-left:5px}}",
        "<div id=a></div>",
    );
    let a = dom.get_by_id("a").unwrap();
    dom.update_css_transitions(0.);
    dom.set_attr(a, "class", "on");
    dom.update_css_transitions(1.);
    dom.update_css_transitions(1.5);
    assert_eq!(value(&dom, "a", "margin-left").as_deref(), Some("15px"));
    dom.set_attr(a, "class", "on animate");
    dom.update_css_transitions(1.5);
    dom.update_css_animations(1.5);
    assert_eq!(value(&dom, "a", "margin-left").as_deref(), Some("20px"));
    dom.update_css_transitions(2.);
    dom.update_css_animations(2.);
    assert_eq!(value(&dom, "a", "margin-left").as_deref(), Some("25px"));
}

#[test]
fn color_animation_origin_reaches_computed_values_and_inheritance() {
    let mut dom = setup(
        "#a{color:black;animation:fade 2s linear}
         @keyframes fade{from{color:rgb(0, 0, 0)}to{color:rgb(200, 100, 0)}}",
        "<div id=a>a<span id=b>b</span><p id=c style='color:green'>c</p></div>",
    );
    // Warm the caches with the base values first.
    assert_eq!(value(&dom, "b", "color").as_deref(), Some("black"));
    dom.update_css_animations(0.);
    assert_eq!(value(&dom, "a", "color").as_deref(), Some("rgb(0, 0, 0)"));
    dom.update_css_animations(1.);
    assert_eq!(
        value(&dom, "a", "color").as_deref(),
        Some("rgb(100, 50, 0)")
    );
    // CSS Cascade 5 #inheriting: the animated computed value inherits.
    assert_eq!(
        value(&dom, "b", "color").as_deref(),
        Some("rgb(100, 50, 0)")
    );
    assert_eq!(value(&dom, "c", "color").as_deref(), Some("green"));
    dom.update_css_animations(1.5);
    assert_eq!(
        value(&dom, "b", "color").as_deref(),
        Some("rgb(150, 75, 0)")
    );
    // Paint-only: no relayout was requested.
    assert_eq!(dom.take_css_animation_updates(), (true, false));
    // fill-mode none: after the active interval the base value returns.
    dom.update_css_animations(2.5);
    assert_eq!(value(&dom, "a", "color").as_deref(), Some("black"));
    assert_eq!(value(&dom, "b", "color").as_deref(), Some("black"));
}

#[test]
fn animated_rows_are_not_shared_with_equal_cascades() {
    // Two siblings with one cascade, started at different times: their
    // descendants inherit different animated colors.
    let mut dom = setup(
        ".x{animation:c 1s linear infinite}
         @keyframes c{from{color:rgb(0, 0, 0)}to{color:rgb(200, 0, 0)}}",
        "<div class=x id=a><i id=ai>a</i></div><div id=b><i id=bi>b</i></div>",
    );
    dom.update_css_animations(0.);
    let b = dom.get_by_id("b").unwrap();
    dom.set_attr(b, "class", "x");
    dom.update_css_animations(0.25);
    assert_eq!(value(&dom, "ai", "color").as_deref(), Some("rgb(50, 0, 0)"));
    assert_eq!(value(&dom, "bi", "color").as_deref(), Some("rgb(0, 0, 0)"));
    dom.update_css_animations(0.5);
    assert_eq!(
        value(&dom, "ai", "color").as_deref(),
        Some("rgb(100, 0, 0)")
    );
    assert_eq!(value(&dom, "bi", "color").as_deref(), Some("rgb(50, 0, 0)"));
}

#[test]
fn important_declarations_outrank_animations() {
    // CSS Cascade 5 #cascade-origin.
    let mut dom = setup(
        "#a{color:blue!important;background-color:red;animation:c 1s linear}
         #b{animation:c 1s linear}
         @keyframes c{from{color:rgb(0, 0, 0);background-color:rgb(0, 0, 0)}
                      to{color:rgb(200, 0, 0);background-color:rgb(200, 0, 0)}}",
        "<div id=a>a</div><div id=b style='background-color:green !important'>b</div>",
    );
    dom.update_css_animations(0.);
    dom.update_css_animations(0.5);
    assert_eq!(value(&dom, "a", "color").as_deref(), Some("blue"));
    assert_eq!(
        value(&dom, "a", "background-color").as_deref(),
        Some("rgb(100, 0, 0)")
    );
    assert_eq!(value(&dom, "b", "color").as_deref(), Some("rgb(100, 0, 0)"));
    assert_eq!(
        value(&dom, "b", "background-color").as_deref(),
        Some("green")
    );
}

#[test]
fn missing_keyframes_use_underlying_values_and_fill_modes_apply() {
    // CSS Animations 1 #keyframes: an absent 0%/100% keyframe takes the
    // computed value; #animation-fill-mode before/after the active interval.
    let mut dom = setup(
        "#a{background-color:rgb(0, 0, 200);animation:to-red 2s linear 1s both}
         #b{background-color:rgb(0, 0, 200);animation:to-red 2s linear 1s}
         @keyframes to-red{to{background-color:rgb(200, 0, 0)}}",
        "<div id=a></div><div id=b></div>",
    );
    dom.update_css_animations(0.);
    // Delay phase: backwards fill applies the (implicit) 0% keyframe.
    assert_eq!(
        value(&dom, "a", "background-color").as_deref(),
        Some("rgb(0, 0, 200)")
    );
    assert_eq!(
        value(&dom, "b", "background-color").as_deref(),
        Some("rgb(0, 0, 200)")
    );
    dom.update_css_animations(2.);
    assert_eq!(
        value(&dom, "a", "background-color").as_deref(),
        Some("rgb(100, 0, 100)")
    );
    dom.update_css_animations(5.);
    assert_eq!(
        value(&dom, "a", "background-color").as_deref(),
        Some("rgb(200, 0, 0)")
    );
    assert_eq!(
        value(&dom, "b", "background-color").as_deref(),
        Some("rgb(0, 0, 200)")
    );
}

#[test]
fn direction_iterations_easing_and_play_state() {
    let mut dom = setup(
        "#alt{animation:w 1s linear 3 alternate both}
         #steps{animation:w 1s steps(2, end) infinite}
         #paused{animation:w 4s linear -1s paused}
         @keyframes w{from{width:0px}to{width:100px}}",
        "<div id=alt></div><div id=steps></div><div id=paused></div>",
    );
    dom.update_css_animations(0.);
    dom.update_css_animations(1.25);
    // The second iteration plays in reverse.
    assert_eq!(value(&dom, "alt", "width").as_deref(), Some("75px"));
    assert_eq!(value(&dom, "steps", "width").as_deref(), Some("0px"));
    // A paused animation holds its (negative-delay) current time.
    assert_eq!(value(&dom, "paused", "width").as_deref(), Some("25px"));
    dom.update_css_animations(1.75);
    assert_eq!(value(&dom, "steps", "width").as_deref(), Some("50px"));
    assert_eq!(value(&dom, "paused", "width").as_deref(), Some("25px"));
    dom.update_css_animations(9.);
    // Three iterations ending forwards: the third ends at 100%.
    assert_eq!(value(&dom, "alt", "width").as_deref(), Some("100px"));

    // CSS Animations 1 #timing-functions: a keyframe's own timing function
    // eases only the interval it starts.
    let mut dom = setup(
        "#kf{animation:k 1s linear}
         @keyframes k{0%{width:0px;animation-timing-function:steps(1, end)}50%{width:50px}
                      100%{width:100px}}",
        "<div id=kf></div>",
    );
    dom.update_css_animations(10.);
    dom.update_css_animations(10.25);
    assert_eq!(value(&dom, "kf", "width").as_deref(), Some("0px"));
    dom.update_css_animations(10.75);
    assert_eq!(value(&dom, "kf", "width").as_deref(), Some("75px"));
}

#[test]
fn play_state_pauses_and_resumes_the_current_time() {
    let mut dom = setup(
        "#a{animation:w 4s linear}.paused{animation-play-state:paused}
         @keyframes w{from{width:0px}to{width:100px}}",
        "<div id=a></div>",
    );
    let a = dom.get_by_id("a").unwrap();
    dom.update_css_animations(0.);
    dom.update_css_animations(1.);
    dom.set_attr(a, "class", "paused");
    dom.update_css_animations(1.);
    dom.update_css_animations(3.);
    assert_eq!(value(&dom, "a", "width").as_deref(), Some("25px"));
    dom.set_attr(a, "class", "");
    dom.update_css_animations(3.);
    dom.update_css_animations(4.);
    assert_eq!(value(&dom, "a", "width").as_deref(), Some("50px"));
}

#[test]
fn layout_properties_relayout_and_font_size_composes() {
    let mut dom = setup(
        "#a{font-size:10px;animation:grow 1s linear}
         @keyframes grow{from{font-size:10px;letter-spacing:0px}to{font-size:30px;letter-spacing:4px}}
         #b{font-size:2em}",
        "<div id=a><span id=b>x</span></div>",
    );
    dom.update_css_animations(0.);
    let _ = dom.take_css_animation_updates();
    let epoch = dom.layout_presentation_epoch();
    dom.update_css_animations(0.5);
    assert_eq!(dom.take_css_animation_updates(), (false, true));
    assert_ne!(dom.layout_presentation_epoch(), epoch);
    let b = dom.get_by_id("b").unwrap();
    assert_eq!(dom.font_px(b), 40.);
    assert_eq!(value(&dom, "b", "letter-spacing").as_deref(), Some("2px"));

    // CSS Fonts 4 #font-size-prop: `em` keyframes are relative to the
    // parent, and an absent keyframe uses the computed size.
    let mut dom = setup(
        "#p{font-size:10px}#a{font-size:2em;animation:em 1s linear}
         @keyframes em{to{font-size:4em}}",
        "<div id=p><div id=a>a</div></div>",
    );
    let a = dom.get_by_id("a").unwrap();
    dom.update_css_animations(0.);
    dom.update_css_animations(0.5);
    assert_eq!(dom.font_px(a), 30.);
    // A discrete property flips at the midpoint from its underlying
    // (here initial) value (CSS Values 4 #discrete).
    let mut dom = setup(
        "#a{animation:s 1s linear}@keyframes s{to{border-top-style:dashed}}",
        "<div id=a>a</div>",
    );
    dom.update_css_animations(0.);
    dom.update_css_animations(0.25);
    assert_eq!(
        value(&dom, "a", "border-top-style").as_deref(),
        Some("none")
    );
    dom.update_css_animations(0.75);
    assert_eq!(
        value(&dom, "a", "border-top-style").as_deref(),
        Some("dashed")
    );
}

#[test]
fn keyframe_values_resolve_var_currentcolor_and_shorthands() {
    let mut dom = setup(
        "#a{--glow:rgb(0, 0, 200);color:rgb(200, 0, 0);animation:g 1s linear}
         @keyframes g{from{border:2px solid currentcolor;text-shadow:0 0 4px var(--glow)}
                      to{border:2px solid rgb(0, 0, 0);text-shadow:0 0 8px var(--glow)}}",
        "<div id=a>a</div>",
    );
    dom.update_css_animations(0.);
    dom.update_css_animations(0.5);
    assert_eq!(
        value(&dom, "a", "border-top-color").as_deref(),
        Some("rgb(100, 0, 0)")
    );
    assert_eq!(
        value(&dom, "a", "text-shadow").as_deref(),
        Some("rgb(0, 0, 200) 0px 0px 6px")
    );
}

#[test]
fn background_position_keyframes_interpolate_logical_edge_offsets() {
    let mut dom = setup(
        "#a{direction:rtl;--start:x-start 10px;animation:move 1s linear}
         @keyframes move{from{background-position-x:var(--start)}to{background-position-x:x-end}}",
        "<div id=a></div>",
    );
    dom.update_css_animations(0.);
    dom.update_css_animations(0.25);
    assert_eq!(
        dom.cssom_resolved_value(dom.get_by_id("a").unwrap(), "background-position-x")
            .as_deref(),
        Some("calc(75% - 7.5px)"),
    );
}

#[test]
fn display_keyframes_preserve_a_visible_underlying_owner_even_at_none() {
    let mut dom = setup(
        "@keyframes pop { from {display:var(--start)} to {display:inline} }
         @keyframes hidden { from {display:none} to {display:none} }
         #a {--start:none; animation:pop 2s linear infinite}
         #b {animation:hidden 2s infinite}
         #a::after {content:'marker'}
         #a.active::after {animation:pop 1s backwards}",
        "<div id=a></div><div id=b></div>",
    );
    let a = dom.get_by_id("a").unwrap();
    let b = dom.get_by_id("b").unwrap();
    dom.update_css_animations(0.);
    assert_eq!(
        dom.cssom_pseudo_resolved_value(a, PseudoEl::After, "display")
            .as_deref(),
        Some("inline")
    );
    assert_eq!(dom.effective_display(a).as_deref(), Some("none"));
    assert_eq!(dom.effective_display(b).as_deref(), Some("none"));
    assert_eq!(dom.take_css_animation_events().len(), 2);
    // A new style pass at the hidden sample must not cancel/restart.
    dom.set_attr(a, "style", "border:1px solid");
    dom.set_attr(b, "style", "color:blue");
    dom.update_css_animations(0.5);
    assert_eq!(dom.effective_display(a).as_deref(), Some("inline"));
    assert_eq!(dom.effective_display(b).as_deref(), Some("none"));
    assert!(dom.take_css_animation_events().is_empty());
    dom.update_css_animations(2.5);
    assert_eq!(
        dom.take_css_animation_events()
            .iter()
            .filter(|e| e.2 == "animationiteration")
            .count(),
        2
    );
}

#[test]
fn display_keyframes_close_a_subtree_after_the_last_visible_sample() {
    let mut dom = setup(
        "@keyframes keep { from {display:grid; margin-top:10px} to {display:grid; margin-top:30px} }
         @keyframes spin { to {rotate:180deg} }
         #a.closing {display:none; animation:keep 2s linear}
         #b {animation:spin 10s linear}
         #c {display:none !important;animation:keep 1s infinite}",
        "<div id=a><button id=b>Close</button></div><div id=c></div>"
    );
    let a = dom.get_by_id("a").unwrap();
    let b = dom.get_by_id("b").unwrap();
    let c = dom.get_by_id("c").unwrap();
    dom.update_css_animations(0.);
    assert!(!dom.is_inert(b));
    assert!(!dom.animations.elements.contains_key(&(c, None)));
    dom.set_attr(a, "class", "closing");
    dom.update_css_animations(1.);
    dom.update_css_animations(2.);
    assert_eq!(dom.effective_display(a).as_deref(), Some("grid"));
    assert_eq!(value(&dom, "a", "margin-top").as_deref(), Some("20px"));
    assert!(dom.is_inert(b));
    assert!(dom.animations.elements.contains_key(&(b, None)));
    dom.take_css_animation_events();
    dom.update_css_animations(3.);
    assert_eq!(dom.effective_display(a).as_deref(), Some("none"));
    let events = dom.take_css_animation_events();
    assert!(
        events.iter().any(|e| e.0 == a && e.2 == "animationend"),
        "{events:?}"
    );
    assert!(
        events.iter().any(|e| e.0 == b && e.2 == "animationcancel"),
        "{events:?}"
    );
    assert!(dom.animations.elements.is_empty());
    assert!(!dom.css_animations_keep_alive());
}

#[test]
fn display_none_cancels_and_events_follow_phases() {
    let mut dom = setup(
        "#a{animation:w 1s linear 0.5s 2}.gone{display:none}
         @keyframes w{to{width:100px}}",
        "<div id=a></div>",
    );
    let a = dom.get_by_id("a").unwrap();
    dom.update_css_animations(0.);
    assert!(dom.take_css_animation_events().is_empty());
    assert_eq!(dom.css_animation_next_change(), Some(0.5));
    dom.update_css_animations(0.6);
    let start = dom.take_css_animation_events();
    assert_eq!(start, vec![(a, "w".into(), "animationstart", 0., "")]);
    dom.update_css_animations(1.6);
    let iteration = dom.take_css_animation_events();
    assert_eq!(
        iteration,
        vec![(a, "w".into(), "animationiteration", 1., "")]
    );
    dom.set_attr(a, "class", "gone");
    dom.update_css_animations(1.75);
    let cancel = dom.take_css_animation_events();
    assert_eq!(cancel.len(), 1);
    assert_eq!(cancel[0].2, "animationcancel");
    assert!((cancel[0].3 - 1.25).abs() < 1e-9);
    assert!(!dom.css_animations_keep_alive());

    let mut dom = setup(
        "#a{animation:w 1s linear}@keyframes w{to{width:100px}}",
        "<div id=a></div>",
    );
    dom.update_css_animations(0.);
    dom.update_css_animations(3.);
    let events = dom.take_css_animation_events();
    let kinds = events.iter().map(|event| event.2).collect::<Vec<_>>();
    assert_eq!(kinds, ["animationstart", "animationend"]);
    assert_eq!(events[1].3, 1.);
}

#[test]
fn frame_targets_report_running_paint_only_animations() {
    let mut dom = setup(
        "#a{animation:c 1s infinite}#b{animation:w 1s infinite}#c{animation:c 1s infinite paused}
         #d{animation:c 1s 5s}
         @keyframes c{to{color:red}}@keyframes w{to{width:10px}}",
        "<p id=a>a</p><p id=b>b</p><p id=c>c</p><p id=d>d</p>",
    );
    dom.update_css_animations(0.);
    let mut targets = dom.css_animation_frame_targets();
    targets.sort_by_key(|target| target.node);
    let a = dom.get_by_id("a").unwrap();
    let b = dom.get_by_id("b").unwrap();
    assert_eq!(
        targets,
        vec![
            FrameTarget {
                node: a,
                paint_only: true
            },
            FrameTarget {
                node: b,
                paint_only: false
            }
        ]
    );
    // The delayed animation needs a wake when it starts, not frames now.
    assert_eq!(dom.css_animation_next_change(), Some(5.));
    assert!(dom.css_animations_keep_alive());
}

#[test]
fn invisible_paint_only_animations_can_be_throttled() {
    let dom = setup(
        "p{animation:c 1s infinite;height:20px;margin:0}
         @keyframes c{to{color:red}}
         .hidden{visibility:hidden}.clear{opacity:0}
         .fixed{position:fixed;top:2000px}",
        "<p id=near>near</p><p id=hidden class=hidden>h</p>
         <p id=shown class=hidden><span style='visibility:visible'>v</span></p>
         <div class=clear><p id=clear>c</p></div><p id=far>far</p><p id=fixed class=fixed>f</p>",
    );
    let far = dom.get_by_id("far").unwrap();
    let fixed = dom.get_by_id("fixed").unwrap();
    let rect = |id: NodeId| {
        Some(if id == far || id == fixed {
            (0., 5000., 100., 20.)
        } else {
            (0., 0., 100., 20.)
        })
    };
    let view = (0., 0., 800., 600.);
    let invisible = |id: &str| dom.css_animation_invisible(dom.get_by_id(id).unwrap(), view, &rect);
    assert!(!invisible("near"));
    assert!(invisible("hidden"));
    assert!(!invisible("shown"));
    assert!(invisible("clear"));
    assert!(invisible("far"));
    // Fixed boxes move with the viewport rather than the document.
    assert!(!invisible("fixed"));
    // Scrolling the far element into view resumes it.
    assert!(!dom.css_animation_invisible(far, (0., 4800., 800., 600.), &rect));
}

#[test]
fn offscreen_svg_animation_preserves_timing_geometry_and_the_return_frame() {
    // A page font change in a parallel test would rescan the animations
    // and reset their offscreen state between these timeline samples.
    let _inputs = crate::layout2::stable_global_layout_inputs();
    let mut dom = setup(
        "circle{animation:grow 4s linear forwards}
         @keyframes grow{from{r:10px}to{r:30px}}",
        "<svg id=root width=100 height=100><circle id=dot cx=50 cy=50 r=10 /></svg>",
    );
    let root = dom.get_by_id("root").unwrap();
    let dot = dom.get_by_id("dot").unwrap();
    let rect = |id| (id == root).then_some((0., 2000., 100., 100.));
    dom.update_css_animations(0.);
    let initial = dom.svg_image_data(root, None).unwrap();
    dom.take_css_animation_updates();
    dom.take_css_animation_events();
    let epoch = dom.layout_presentation_epoch();
    dom.update_svg_animation_visibility((0., 0., 800., 600.), &rect);
    assert!(dom.svg_animation_offscreen(dot));
    assert_eq!(dom.css_animation_next_change(), Some(4.));
    dom.update_css_animations(2.);
    assert_eq!(dom.layout_presentation_epoch(), epoch);
    assert_eq!(dom.take_css_animation_updates(), (false, false));
    assert_eq!(value(&dom, "dot", "r").as_deref(), Some("20px"));
    // SVG 2 #BoundingBoxes: script sees the current geometry even when
    // the image in the retained presentation hasn't been rebuilt.
    let bounds = dom.svg_bbox(dot, svg_geometry::BoundingBoxOptions::OBJECT, (100., 100.));
    assert!((bounds[2] - 40.).abs() < 0.01, "{bounds:?}");
    dom.update_css_animations(4.);
    assert_eq!(dom.take_css_animation_events()[0].2, "animationend");
    assert_eq!(dom.layout_presentation_epoch(), epoch);
    // Resume inside the prepaint margin even though the effect is now
    // filling and won't generate any more frames of its own.
    assert!(dom.update_svg_animation_visibility((0., 1300., 800., 600.), &rect));
    assert!(!dom.svg_animation_offscreen(dot));
    assert_eq!(dom.take_css_animation_updates(), (false, true));
    assert_ne!(dom.svg_image_data(root, None).unwrap(), initial);
    assert_eq!(value(&dom, "dot", "r").as_deref(), Some("30px"));
}

#[test]
fn transparent_svg_animation_defers_paint_but_not_geometry_or_reveal() {
    let _inputs = crate::layout2::stable_global_layout_inputs();
    let mut dom = setup(
        "#group{position:fixed;opacity:0;transform:scale(.5)}
         svg{overflow:visible;animation:turn 4s linear infinite}
         @keyframes turn{from{transform:rotate(0deg)}to{transform:rotate(180deg)}}",
        "<div id=group><svg id=root width=100 height=100><circle r=10 /></svg></div>",
    );
    let root = dom.get_by_id("root").unwrap();
    let group = dom.get_by_id("group").unwrap();
    let rect = |id| (id == root).then_some((0., -1000., 100., 100.));
    let view = (0., 0., 800., 600.);
    dom.update_css_animations(0.);
    dom.svg_image_data(root, None).unwrap();
    dom.take_css_animation_updates();
    dom.update_svg_animation_visibility(view, &rect);
    assert!(dom.svg_animation_offscreen(root));
    let before = value(&dom, "root", "transform");
    dom.update_css_timeline_for_paint(1.);
    assert_eq!(dom.take_css_animation_updates(), (false, false));
    assert_ne!(value(&dom, "root", "transform"), before);
    // An explicit CSSOM geometry read at the same sample needs the transform.
    dom.update_css_animations(1.);
    assert_eq!(dom.take_css_animation_updates(), (false, true));
    dom.update_css_timeline_for_paint(2.);
    assert_eq!(dom.take_css_animation_updates(), (false, false));
    dom.set_attr(group, "style", "opacity:1");
    dom.update_css_animations(2.);
    dom.update_svg_animation_visibility(view, &rect);
    assert!(!dom.svg_animation_offscreen(root));
    dom.take_css_animation_updates();
    dom.update_css_timeline_for_paint(3.);
    assert_eq!(dom.take_css_animation_updates(), (false, true));
}

#[test]
fn transparent_svg_animation_requires_an_invisible_group_and_local_effects() {
    for (group, track, other) in [
        ("opacity:1", "", ""),
        ("opacity:0;display:contents", "", ""),
        ("opacity:0;animation:fade 1s infinite", "", ""),
        ("opacity:0", "width:200px", ""),
        ("opacity:0", "", "<svg><use href='#root'/></svg>"),
    ] {
        let mut dom = setup(
            &format!(
                "#group{{{group}}}#root{{animation:turn 4s linear infinite}}
                 @keyframes turn{{to{{transform:rotate(90deg);{track}}}}}
                 @keyframes fade{{to{{opacity:1}}}}"
            ),
            &format!("<div id=group><svg id=root><circle r=10 /></svg></div>{other}"),
        );
        let root = dom.get_by_id("root").unwrap();
        dom.update_css_animations(0.);
        dom.svg_image_data(root, None).unwrap();
        if !other.is_empty() {
            let user = dom
                .descendants(dom.document())
                .find(|&id| id != root && dom.tag_name(id) == Some("svg"))
                .unwrap();
            dom.svg_image_data(user, None).unwrap();
        }
        dom.update_svg_animation_visibility((0., 0., 800., 600.), &|id| {
            (id == root).then_some((0., -1000., 100., 100.))
        });
        assert!(
            !dom.svg_animation_offscreen(root),
            "{group} {track} {other}"
        );
    }
}

#[test]
fn offscreen_svg_animation_ignores_unrelated_paint_server_references() {
    let mut dom = setup(
        "circle{animation:pulse 1s linear infinite}@keyframes pulse{to{opacity:.2}}",
        r##"<svg id="other"><defs><linearGradient id="gradient"/></defs>
            <rect width="40" height="40" fill="url(#gradient)"/></svg>
            <svg><circle class="dot" r="20"/></svg>"##,
    );
    let dot = dom
        .descendants(dom.document())
        .find(|&id| dom.tag_name(id) == Some("circle"))
        .unwrap();
    let root = dom.svg_outermost(dot).unwrap();
    let other = dom.get_by_id("other").unwrap();
    dom.update_css_animations(0.);
    dom.svg_image_data(other, None).unwrap();
    dom.svg_image_data(root, None).unwrap();
    assert!(dom.svg_dirty_consumers(&[dot], false).contains(&other));
    dom.update_svg_animation_visibility((0., 0., 800., 600.), &|id| {
        (id == root).then_some((0., 2000., 100., 100.))
    });
    assert!(dom.svg_animation_offscreen(dot));
}

#[test]
fn offscreen_svg_animation_keeps_shared_and_moving_graphics_live() {
    for (style, other) in [
        ("position:fixed", ""),
        ("transform:translateY(-2000px)", ""),
        ("overflow:visible", ""),
        ("", "<svg id=other><use href='#shared'/></svg>"),
    ] {
        let mut dom = setup(
            "circle{animation:grow 4s linear infinite}@keyframes grow{from{r:10px}to{r:30px}}",
            &format!(
                "<svg id=root style='{style}'><g id=shared><circle id=dot r=10 /></g></svg>{other}"
            ),
        );
        let root = dom.get_by_id("root").unwrap();
        let dot = dom.get_by_id("dot").unwrap();
        dom.update_css_animations(0.);
        dom.svg_image_data(root, None).unwrap();
        if let Some(user) = dom.get_by_id("other") {
            dom.svg_image_data(user, None).unwrap();
        }
        dom.update_svg_animation_visibility((0., 0., 800., 600.), &|id| {
            (id == root).then_some((0., 2000., 100., 100.))
        });
        assert!(!dom.svg_animation_offscreen(dot), "{style} {other}");
    }
}

#[test]
fn unanimated_documents_do_no_animation_work() {
    let mut dom = setup("p{color:red}", "<p id=a>a</p>");
    dom.update_css_animations(0.);
    dom.update_css_animations(1.);
    assert!(dom.animations.elements.is_empty());
    assert!(dom.animations.values.is_empty());
    assert!(!dom.animations.keyframes.get());
    let a = dom.get_by_id("a").unwrap();
    dom.set_attr(a, "class", "x");
    dom.flush_style_invalidations();
    assert!(dom.animations.invalid.borrow().is_empty());
    assert!(!dom.css_animations_declared());
}

#[test]
fn inherited_colors_relayout_subtrees_that_rasterize_inline_svg() {
    // Inline SVG resolves `currentColor` when it is rasterized during box
    // construction, so an inherited color change below it is not paint-only.
    let mut dom = setup(
        "#a{animation:c 1s linear infinite}#b{animation:c 1s linear infinite}
         @keyframes c{from{color:rgb(0, 0, 0)}to{color:rgb(200, 0, 0)}}",
        "<div id=a><svg><circle r=4 fill=currentColor /></svg></div><div id=b><p id=p>p</p></div>",
    );
    dom.update_css_animations(0.);
    let _ = dom.take_css_animation_updates();
    dom.update_css_animations(0.25);
    // `a` relayouts; `b` only repaints.
    assert_eq!(dom.take_css_animation_updates(), (true, true));
    assert_eq!(dom.animations.last_layout_changes, 1);
    assert_eq!(dom.animations.last_paint_changes, 1);
    let p = dom.get_by_id("p").unwrap();
    let svg = dom.create_element_ns("http://www.w3.org/2000/svg", None, "svg");
    dom.append(p, svg);
    dom.update_css_animations(0.5);
    assert_eq!(dom.animations.last_layout_changes, 2);
    assert_eq!(dom.animations.last_paint_changes, 0);
}

/// CSS Animations 1 #animations applies to pseudo-elements: an animation
/// declared on `::before` samples into that pseudo-element's style only —
/// including the compositor properties, which the frontend does not sample
/// for pseudo-elements — for layout, the baked presentation snapshot and
/// `getComputedStyle(el, "::before")`; its events name the pseudo-element.
#[test]
fn pseudo_element_animations_sample_into_the_pseudo_element_style() {
    let mut dom = setup(
        "@keyframes grow{from{width:0px;color:rgb(0, 0, 0);opacity:0}\
         to{width:100px;color:rgb(200, 0, 0);opacity:1}}
         #a{color:rgb(0, 0, 0)}
         #a::before{content:'x';display:inline-block;animation:grow 1s linear}
         #a::after{content:'y';display:inline-block}",
        "<div id=a>t</div>",
    );
    let a = dom.get_by_id("a").unwrap();
    dom.update_css_animations(0.);
    dom.update_css_animations(0.5);
    let before = |dom: &Dom, property: &str| dom.pseudo_layout_value(a, PseudoEl::Before, property);
    assert_eq!(before(&dom, "width").as_deref(), Some("50px"));
    assert_eq!(before(&dom, "color").as_deref(), Some("rgb(100, 0, 0)"));
    assert_eq!(before(&dom, "opacity").as_deref(), Some("0.5"));
    // The originating element and its other pseudo-element are untouched.
    assert_eq!(value(&dom, "a", "color").as_deref(), Some("rgb(0, 0, 0)"));
    assert_ne!(
        dom.pseudo_layout_value(a, PseudoEl::After, "width")
            .as_deref(),
        Some("50px")
    );
    // Layout's box style and the stylesheet-free snapshot follow the sample.
    let style = crate::layout2::BoxStyle::of_pseudo(
        &dom,
        a,
        PseudoEl::Before,
        crate::layout2::value::Vp { w: 800., h: 600. },
    );
    assert_eq!(style.width.resolve(Some(800.)), Some(50.));
    assert!(
        dom.baked_pseudo_style(a, PseudoEl::Before)
            .contains("width:50px;"),
        "{}",
        dom.baked_pseudo_style(a, PseudoEl::Before)
    );
    assert_eq!(
        dom.cssom_pseudo_resolved_value(a, PseudoEl::Before, "color")
            .as_deref(),
        Some("rgb(100, 0, 0)")
    );
    let events = dom.take_css_animation_events();
    assert_eq!(
        events,
        vec![(a, "grow".into(), "animationstart", 0., "::before")]
    );
    // Removing the generated content removes the pseudo-element and cancels
    // its animation.
    dom.set_attr(a, "id", "b");
    dom.update_css_animations(0.6);
    assert_eq!(
        dom.take_css_animation_events(),
        vec![(a, "grow".into(), "animationcancel", 0.6, "::before")]
    );
    assert_eq!(dom.pseudo_layout_value(a, PseudoEl::Before, "width"), None);
}
