use super::*;

fn compute(syntax: &str, value: &str) -> Option<String> {
    Syntax::parse(syntax)
        .unwrap()
        .compute(value, &Context::validation())
        .map(|value| value.text)
}

// CSS Values 5 #substitution guards last only for the current invocation;
// independent style reads must not acquire dependencies on earlier reads.
// Exercise a page-sized walk and mutation in both debug and release tests.
#[test]
fn property_resolution_preserves_styles_across_repeated_reads_and_mutation() {
    let mut html = String::from(
        r#"<style>
        @property --space {syntax:'<length>';inherits:true;initial-value:1px}
        html {font-size:62.5%;--ink:#2c2c2c;--paper:#fbfbfd;--family:Arial,sans-serif}
        body {font-size:14px;line-height:1.5;--space:2em}
        div {color:var(--ink);background-color:var(--paper);font-family:var(--family);
             width:var(--space);--alpha:1;opacity:var(--alpha)}
        #cycle {--space:var(--space);--bad:var(--bad);height:var(--bad,7px)}
        </style><body><div id=cycle></div>"#,
    );
    for n in 0..320 {
        html.push_str(&format!("<div id=n{n}>Example text</div>"));
    }
    let mut dom = Dom::parse_document(&html);
    let nodes: Vec<_> = (0..320)
        .map(|n| dom.get_by_id(&format!("n{n}")).unwrap())
        .collect();
    let cycle = dom.get_by_id("cycle").unwrap();
    let root = dom.style_scope_root_element(cycle).unwrap();
    for pass in 0..3 {
        // A real cycle must default without contaminating subsequent reads.
        assert_eq!(dom.resolve_vars(cycle, "var(--bad,7px)"), "7px");
        for &node in &nodes {
            assert_eq!(dom.font_px(root), 10.);
            assert_eq!(dom.font_px(node), 14.);
            for (property, expected) in [
                ("color", if pass == 0 { "#2c2c2c" } else { "#123456" }),
                ("background-color", "#fbfbfd"),
                ("font-family", "Arial,sans-serif"),
                ("line-height", "1.5"),
                ("width", "28px"),
                ("opacity", "1"),
            ] {
                assert_eq!(
                    dom.computed_value_resolved(node, property).as_deref(),
                    Some(expected),
                    "pass {pass}, node {node}, {property}"
                );
            }
        }
        if pass == 0 {
            dom.set_attr(root, "style", "--ink:#123456");
        }
    }
}

#[test]
fn registered_syntax_components_and_computed_types() {
    for (syntax, value, expected) in [
        ("<length>", "1in", "96px"),
        ("<length>", "0", "0px"),
        ("<number>", "calc(6 / 2)", "3"),
        ("<integer>", "calc(-1.5)", "-1"),
        ("<angle>", "0.5turn", "180deg"),
        ("<time>", "125ms", "0.125s"),
        ("<resolution>", "192dpi", "2dppx"),
        ("<percentage>", "25%", "25%"),
        (
            "<length-percentage>",
            "calc(2in + 10%)",
            "calc(10% + 192px)",
        ),
        ("<length>+", "1in 2px", "96px 2px"),
        ("<number>#", "1,2, 3", "1, 2, 3"),
        ("small | <length>", "small", "small"),
        ("<custom-ident>", "MiXeD", "MiXeD"),
        ("<string>", "'a b'", "\"a b\""),
        ("<color>", "red", "rgb(255, 0, 0)"),
        (
            "<transform-list>",
            "translate(1in, 2px) rotate(.5turn)",
            "translate(96px, 2px) rotate(180deg)",
        ),
        ("*", "", ""),
        ("*", "default", "default"),
    ] {
        assert_eq!(
            compute(syntax, value).as_deref(),
            Some(expected),
            "{syntax}: {value}"
        );
    }
    for (syntax, value) in [
        ("<length>", "1"),
        ("<length>", "calc(0)"),
        ("<length>", "10%"),
        ("<integer>", "1.5"),
        ("<integer>", "1.0"),
        ("<number>", "calc(1px + 2)"),
        ("<number>#", "1 2"),
        ("<number>+", "1,2"),
        ("<length>", "calc(1px+ 2px)"),
        ("<custom-ident>", "default"),
        ("small", "SMALL"),
        ("<color>", "garbage"),
        ("<transform-list>", "none"),
        ("<url>", "foo"),
    ] {
        assert_eq!(compute(syntax, value), None, "{syntax}: {value}");
    }
    for syntax in [
        "",
        "<Length>",
        "<unknown>",
        "<length>++",
        "<length> #",
        "<transform-list>+",
        "* | a",
        "a || b",
        "inherit",
        "a /*comment*/ | b",
    ] {
        assert!(Syntax::parse(syntax).is_none(), "{syntax}");
    }
}

#[test]
fn registered_properties_compute_before_inheritance_and_substitution() {
    let dom = Dom::parse_document(
        r#"<style>
        @property --size { syntax: '<length>'; inherits: true; initial-value: 1px; }
        @property --own { syntax: '<length>'; inherits: false; initial-value: 3px; }
        @property --empty { initial-value: ; }
        #p {font-size:20px; --size:2em; --own:5em; --untyped:2em}
        #c {font-size:10px; width:var(--size); height:var(--own)}
        #c::before {--size:3em; font-size:4px; width:var(--size); height:var(--own)}
        </style><div id=p><div id=c></div></div>"#,
    );
    let p = dom.get_by_id("p").unwrap();
    let c = dom.get_by_id("c").unwrap();
    assert_eq!(dom.custom_prop(p, "--size").as_deref(), Some("40px"));
    assert_eq!(dom.custom_prop(c, "--size").as_deref(), Some("40px"));
    assert_eq!(dom.custom_prop(c, "--own").as_deref(), Some("3px"));
    assert_eq!(dom.custom_prop(c, "--untyped").as_deref(), Some("2em"));
    assert_eq!(dom.custom_prop(c, "--empty").as_deref(), Some(""));
    assert_eq!(
        dom.computed_value_resolved(c, "width").as_deref(),
        Some("40px")
    );
    assert_eq!(
        dom.pseudo_layout_value(c, PseudoEl::Before, "width")
            .as_deref(),
        Some("12px")
    );
    assert_eq!(
        dom.pseudo_layout_value(c, PseudoEl::Before, "height")
            .as_deref(),
        Some("3px")
    );
}

#[test]
fn registered_colors_preserve_currentcolor_through_inheritance_and_substitution() {
    // CSS Properties and Values #substitution and CSS Color 4
    // #resolving-other-colors: inherit and substitute computed tokens.
    // CSS Color 5 #resolving-mix and #resolving-rcs retain currentcolor
    // even inside a function until resolving the used color.
    let mut dom = Dom::parse_document(
        r#"<style>
          @property --ink { syntax:'<color>'; inherits:true; initial-value:black }
          @property --mix { syntax:'<color>'; inherits:true; initial-value:black }
          @property --list { syntax:'<color>#'; inherits:true; initial-value:white }
          @property --choice { syntax:'<custom-ident> | <color>'; inherits:true; initial-value:black }
          #parent { color:blue; color-scheme:light;
            --ink:light-dark(currentcolor, red);
            --mix:color-mix(in srgb, light-dark(currentcolor, blue) 20%, white 20%);
            --list:color(from currentcolor srgb b g r), Canvas;
            --choice:light-dark(currentcolor, blue);
            --unregistered:currentcolor;
          }
          #child { color:red; color-scheme:dark; background-color:var(--ink) }
          #child::before { content:''; color:lime; --ink:light-dark(blue, currentcolor) }
          #inherited { color:var(--ink); --choice:currentcolor }
        </style>
        <div id=parent><div id=child><div id=inherited></div></div></div>"#,
    );
    let parent = dom.get_by_id("parent").unwrap();
    let child = dom.get_by_id("child").unwrap();
    let inherited = dom.get_by_id("inherited").unwrap();
    assert_eq!(
        dom.custom_prop(child, "--ink").as_deref(),
        Some("currentcolor")
    );
    for (id, name, expected) in [
        (parent, "--ink", "rgb(0, 0, 255)"),
        (child, "--ink", "rgb(255, 0, 0)"),
        (child, "--mix", "color(srgb 1 0.5 0.5 / 0.4)"),
        (child, "--list", "color(srgb 0 0 1), rgb(255, 255, 255)"),
        (child, "--choice", "rgb(255, 0, 0)"),
        (child, "--unregistered", "currentcolor"),
        (child, "background-color", "rgb(255, 0, 0)"),
        (inherited, "--choice", "currentcolor"),
        (inherited, "color", "rgb(255, 0, 0)"),
    ] {
        assert_eq!(
            dom.cssom_resolved_value(id, name).as_deref(),
            Some(expected),
            "{name}"
        );
    }
    assert_eq!(
        dom.cssom_pseudo_resolved_value(child, PseudoEl::Before, "--ink")
            .as_deref(),
        Some("rgb(0, 255, 0)")
    );
    dom.set_attr(parent, "style", "color-scheme:dark");
    assert_eq!(
        dom.cssom_resolved_value(child, "--list").as_deref(),
        Some("color(srgb 0 0 1), rgb(28, 27, 34)")
    );
}

#[test]
fn registered_color_functions_validate_all_arguments() {
    // CSS Color 5 #light-dark requires a pair of colors for a color
    // value. An invalid branch invalidates the whole typed declaration.
    for value in [
        "light-dark(lime, nonsense)",
        "light-dark(lime, url(example))",
        "light-dark(lime, red, blue)",
        "color-mix(in srgb, light-dark(lime, none), blue)",
        "color(from currentcolor srgb x g b)",
    ] {
        assert_eq!(compute("<color>", value), None, "{value}");
    }
    let dom = Dom::parse_document(
        r#"<style>
          @property --ink { syntax:'<color>'; inherits:false; initial-value:magenta }
          #target { color:red; --ink:color(from currentcolor srgb calc(0.5 / r) g b) }
          #precision {
            color:rgb(0 0 0 / .001);
            --ink:color-mix(in srgb, currentcolor, rgb(0 0 0 / .001));
          }
        </style><div id=target></div><div id=precision></div>"#,
    );
    let target = dom.get_by_id("target").unwrap();
    assert_eq!(
        dom.cssom_resolved_value(target, "--ink").as_deref(),
        Some("color(srgb 0.5 0 0)")
    );
    assert_eq!(
        dom.cssom_resolved_value(dom.get_by_id("precision").unwrap(), "--ink")
            .as_deref(),
        Some("color(srgb 0 0 0 / 0.001)")
    );
}

#[test]
fn registered_properties_late_registration_and_cssom_mutation() {
    let mut dom = Dom::parse_document(
        "<style id=s>@property --x {syntax:'<length>';initial-value:1px;inherits:false} #c{--x:2em}</style><div id=c style='font-size:10px;width:var(--x)'></div>",
    );
    let c = dom.get_by_id("c").unwrap();
    let sheet = dom.get_by_id("s").unwrap();
    assert_eq!(dom.custom_prop(c, "--x").as_deref(), Some("20px"));
    dom.set_cssom_sheet(
        sheet,
        "@property --x {syntax:'<number>';initial-value:7;inherits:false} #c{--x:2em}".into(),
        "".into(),
        false,
    );
    assert_eq!(dom.custom_prop(c, "--x").as_deref(), Some("7"));
    dom.register_property(DOCUMENT, "--x", "<length>", false, Some("8px".into()), None)
        .unwrap();
    assert_eq!(dom.custom_prop(c, "--x").as_deref(), Some("20px"));
    assert_eq!(
        dom.register_property(DOCUMENT, "--x", "invalid", false, None, None),
        Err("InvalidModificationError")
    );
    assert_eq!(
        dom.register_property(
            DOCUMENT,
            "--bad",
            "<length>",
            false,
            Some("1em".into()),
            None
        ),
        Err("SyntaxError")
    );
    assert!(
        dom.register_property(DOCUMENT, "--bad", "*", true, None, None)
            .is_ok()
    );
    dom.set_cssom_sheet(sheet, "".into(), "".into(), false);
    assert_eq!(dom.custom_prop(c, "--x").as_deref(), Some("8px"));
}

#[test]
fn registered_properties_cycles_and_token_boundaries() {
    let dom = Dom::parse_document(
        r#"<style>
        @property --x {syntax:'<length>';initial-value:3px;inherits:false}
        @property --n {syntax:'<number>';initial-value:2;inherits:false}
        #self {--x:var(--x);width:var(--x,99px)}
        #fallback {--ok:blue;--x:var(--ok,var(--x));width:var(--x,99px)}
        #font {--x:2em;font-size:var(--x);width:var(--x)}
        #split {--raw:var(--n)px;--x:var(--n)px;width:var(--x)}
        </style><div style='font-size:20px'><div id=self></div><div id=fallback></div><div id=font></div><div id=split></div></div>"#,
    );
    for id in ["self", "fallback", "font", "split"] {
        let node = dom.get_by_id(id).unwrap();
        assert_eq!(dom.custom_prop(node, "--x").as_deref(), Some("3px"), "{id}");
    }
    let font = dom.get_by_id("font").unwrap();
    assert_eq!(dom.font_px(font), 20.);
    assert_eq!(
        dom.custom_prop(dom.get_by_id("split").unwrap(), "--raw")
            .as_deref(),
        Some("2/**/px")
    );
}

#[test]
fn substitution_uses_only_required_fallbacks_and_preserves_invalid_inheritance() {
    let mut dom = Dom::parse_document(
        r#"<style>
        @property --token { syntax: "*"; inherits: true; initial-value: seed }
        @property --local { syntax: "*"; inherits: false; initial-value: local-seed }
        @property --typed { syntax: "<length>"; inherits: true; initial-value: 2px }
        #outer { --plain: outer; --token: outer; --typed: 13px }
        #mid { --token: var(--absent); --plain: var(--absent); --local: var(--local, blue);
               --typed: var(--absent); --base: 7px; --skip: var(--base, var(--skip));
               --indirect: var(--skip); padding-left: var(--indirect, 19px) }
        #mid::before { content: "test"; --local: inherit; margin-left: var(--local, 11px) }
        #reset { --local: initial; --token: unset }
        </style><div id=outer><div id=mid><p id=child></p><p id=reset></p></div></div>"#,
    );
    let mid = dom.get_by_id("mid").unwrap();
    let child = dom.get_by_id("child").unwrap();
    let reset = dom.get_by_id("reset").unwrap();
    for name in ["--plain", "--token"] {
        assert_eq!(dom.custom_prop(mid, name), None);
        assert_eq!(dom.custom_prop(child, name), None);
    }
    assert_eq!(dom.custom_prop(mid, "--local"), None);
    assert_eq!(
        dom.custom_prop(child, "--local").as_deref(),
        Some("local-seed")
    );
    assert_eq!(
        dom.custom_prop(reset, "--local").as_deref(),
        Some("local-seed")
    );
    assert_eq!(dom.custom_prop(reset, "--token"), None);
    assert!(ComputeView(&dom).matches_custom_style(child, "--token", Some("inherit"), None));
    assert!(
        !dom.cssom_computed_names(child, None)
            .iter()
            .any(|name| name == "--token")
    );
    assert_eq!(dom.custom_prop(mid, "--typed").as_deref(), Some("13px"));
    assert_eq!(
        dom.cssom_pseudo_resolved_value(mid, PseudoEl::Before, "margin-left")
            .as_deref(),
        Some("11px")
    );
    assert_eq!(dom.custom_prop(mid, "--skip").as_deref(), Some("7px"));
    assert_eq!(
        dom.computed_value_resolved(mid, "padding-left").as_deref(),
        Some("7px")
    );

    // The same fallback becomes live, so it now closes a real self-cycle.
    dom.set_attr(mid, "style", "--base:initial");
    assert_eq!(dom.custom_prop(mid, "--indirect"), None);
    assert_eq!(
        dom.computed_value_resolved(mid, "padding-left").as_deref(),
        Some("19px")
    );
    dom.set_attr(mid, "style", "--base:9px");
    assert_eq!(
        dom.computed_value_resolved(mid, "padding-left").as_deref(),
        Some("9px")
    );
    assert_eq!(dom.custom_prop(mid, "--skip").as_deref(), Some("9px"));
}

#[test]
fn custom_declaration_var_argument_syntax_preserves_earlier_values() {
    let invalid = [
        "var()",
        "var(, 10px)",
        "var({})",
        "var({}, 10px)",
        "var(--base {--name})",
        "var({--name} --base)",
        "var(--base, VAR())",
        r"VAR(--base, V\41 R(,10px))",
        r"var(--base, \76 ar({/* empty */}))",
        "var(--base, calc(var(,10px) + 1px))",
    ];
    for value in invalid {
        assert!(!cssom::supports("--probe", value), "{value}");
        assert_eq!(
            cssom::operation("expand", "--probe", value),
            serde_json::json!([]),
            "a setter leaves the existing declaration alone: {value}"
        );
        let declarations = cssom::tests_parse(&format!("--probe:17px; --probe:{value}!important"));
        assert_eq!(
            cssom::tests_get("--probe", &declarations),
            "17px",
            "{value}"
        );
    }
    // Name substitution and parsing are separate. Validate the provisional
    // argument without requiring it to already be a <custom-property-name>.
    for value in [
        "var(--base,)",
        "var(--base ())",
        "var({--base, --other})",
        "var(var(--name), 10px)",
        "var({var(--name)})",
        "var(attr(data-name type(*)), 10px)",
        "var(...var(--empty) {--name})",
        "var(--base, var(not-a-name))",
        "var(--base, red, {blue})",
        r"VAR(--base, \76 ar(--other,))",
        r#"var(--base, "var()")"#,
        "var/**/()",
    ] {
        assert!(cssom::supports("--probe", value), "{value}");
    }

    let dom = Dom::parse_document(
        r#"<style>
        #sheet { --base:7px; --probe:17px; --probe:var(--base, var()) !important;
                 width:var(--probe) }
        </style>
        <div id=sheet></div>
        <div id=inline style="--base:7px; --probe:17px; --probe:VAR(--base, var(,10px));
                              width:var(--probe)"></div>"#,
    );
    for name in ["sheet", "inline"] {
        let id = dom.get_by_id(name).unwrap();
        assert_eq!(dom.custom_prop(id, "--probe").as_deref(), Some("17px"));
        assert_eq!(
            dom.computed_value_resolved(id, "width").as_deref(),
            Some("17px")
        );
    }
}

#[test]
fn registered_rules_optional_descriptors_and_multiple_names() {
    let rule=PropertyRule::parse("--a, --b", "syntax:'<length>'; syntax:'bad |'; inherits:false;inherits:banana;initial-value:1in;initial-value:red;unknown:yes;").unwrap();
    assert_eq!(rule.names, ["--a", "--b"]);
    assert!(!rule.registration.inherits);
    assert_eq!(rule.registration.initial.as_deref(), Some("1in"));
    let defaults = PropertyRule::parse("--a", "").unwrap();
    assert!(defaults.registration.inherits);
    assert_eq!(defaults.registration.syntax_text, "*");
    assert_eq!(defaults.registration.initial, None);
    assert!(PropertyRule::parse("--a, bad", "").is_none());
}

#[test]
fn registered_images_transforms_and_math_validate_nested_grammars() {
    for (syntax, value, expected) in [
        ("<length>", "calc(1in * 2px / 4px)", "48px"),
        ("<number>", "sin(90deg)", "1"),
        ("<number>", "pow(2,3)", "8"),
        ("<length>", "round(line-width, .1px)", "1px"),
        ("<length>", "round(line-width, 2.9px)", "2px"),
        ("<length>", "round(line-width, .1px, 2px)", "2px"),
        ("<length>", "mod(-18px,5px)", "2px"),
        (
            "<length-percentage>",
            "clamp(none, 10%, 2in)",
            "clamp(none, 10%, 192px)",
        ),
        (
            "<length-percentage>",
            "round(up, 50%, 10px)",
            "round(up, 50%, 10px)",
        ),
        (
            "<image>",
            "linear-gradient(to right in srgb, red 1in, blue)",
            "linear-gradient(to right in srgb, rgb(255, 0, 0) 96px, rgb(0, 0, 255))",
        ),
        (
            "<image>",
            "radial-gradient(circle 1in at left top, red, blue)",
            "radial-gradient(circle 96px at left top, rgb(255, 0, 0), rgb(0, 0, 255))",
        ),
        (
            "<image>",
            "conic-gradient(from .5turn, red 0, blue 100%)",
            "conic-gradient(from 180deg, rgb(255, 0, 0) 0deg, rgb(0, 0, 255) 100%)",
        ),
        (
            "<image>",
            "cross-fade(red 20%, blue)",
            "cross-fade(rgb(255, 0, 0) 20%, rgb(0, 0, 255) 80%)",
        ),
        ("<image>", "image(red)", "image(rgb(255, 0, 0))"),
        (
            "<image>",
            "-webkit-image-set('a' 2x)",
            "image-set(url(\"a\") 2dppx)",
        ),
        ("<color>", "rgb(calc(100 + 20) 0 0)", "rgb(120, 0, 0)"),
        ("<transform-function>", "scale(50%, 2)", "scale(0.5, 2)"),
    ] {
        assert_eq!(
            compute(syntax, value).as_deref(),
            Some(expected),
            "{syntax}: {value}"
        );
    }
    for (syntax, value) in [
        ("<image>", "radial-gradient(banana, red, blue)"),
        ("<image>", "radial-gradient(circle 10px 20px, red, blue)"),
        ("<image>", "radial-gradient(ellipse 10px, red, blue)"),
        ("<image>", "linear-gradient(to right left, red, blue)"),
        ("<image>", "linear-gradient(in srgb longer hue, red, blue)"),
        ("<image>", "conic-gradient(from 1px, red, blue)"),
        ("<image>", "linear-gradient(red, 20%, 40%, blue)"),
        ("<image>", "linear-gradient(red, blue, 20%)"),
        ("<image>", "image-set(image-set('a' 1x) 2x)"),
        ("<image>", "cross-fade(red 101%, blue)"),
        ("<image>", "image(red, blue)"),
        ("<url>", "url('x' 2px)"),
        ("<transform-function>", "translate(1px 2px)"),
        ("<transform-function>", "matrix(1,2,3,4,5)"),
        ("<length>", "round(line-width, 2)"),
    ] {
        assert!(compute(syntax, value).is_none(), "{syntax}: {value}");
    }
}

#[test]
fn registered_cycle_results_are_read_order_independent_and_mutable() {
    for unit in ["em", "rem", "lh", "rlh"] {
        for font_first in [false, true] {
            let html = format!(
                "<style>@property --x {{syntax:'<length>';initial-value:3px;inherits:false}} html {{--x:2{unit};font-size:var(--x);line-height:var(--x)}} </style><p id=c></p>"
            );
            let mut dom = Dom::parse_document(&html);
            let root = dom.document_element().unwrap();
            if font_first {
                assert_eq!(dom.font_px(root), FONT_SIZE_INITIAL, "{unit}");
            }
            assert_eq!(
                dom.custom_prop(root, "--x").as_deref(),
                Some("3px"),
                "{unit} first={font_first}"
            );
            assert_eq!(dom.font_px(root), FONT_SIZE_INITIAL, "{unit}");
            dom.set_attr(root, "style", "font-size:10px;line-height:20px;--x:2em");
            assert_eq!(
                dom.custom_prop(root, "--x").as_deref(),
                Some("20px"),
                "mutated {unit}"
            );
        }
    }
    let mut html = String::from("<div id=c style='--n0:1px;");
    for n in 1..40 {
        html.push_str(&format!("--n{n}:var(--n{},var(--n{}));", n - 1, n - 1));
    }
    html.push_str("width:var(--n39)'></div>");
    let dom = Dom::parse_document(&html);
    let c = dom.get_by_id("c").unwrap();
    assert_eq!(dom.custom_prop(c, "--n39").as_deref(), Some("1px"));
}

#[test]
fn registered_urls_keep_the_winning_stylesheet_base() {
    let mut dom = Dom::parse_document(
        r#"<link id=a rel=stylesheet href='https://example.test/a/style.css'>
        <link id=b rel=stylesheet href='https://example.test/b/style.css'><div id=c></div>"#,
    );
    dom.set_doc_url(Some(
        url::Url::parse("https://example.test/page/index.html").unwrap(),
    ));
    let a = dom.get_by_id("a").unwrap();
    let b = dom.get_by_id("b").unwrap();
    let c = dom.get_by_id("c").unwrap();
    dom.set_cssom_sheet(a,"@property --a {syntax:'<url>';inherits:false;initial-value:url(init.png)} #c {--a:url(image.png)}".into(),"".into(),false);
    dom.set_cssom_sheet(b,"@property --b {syntax:'<url>';inherits:false;initial-value:url(init.png)} #c {--b:var(--a)}".into(),"".into(),false);
    assert_eq!(
        dom.custom_prop(c, "--a").as_deref(),
        Some("url(\"https://example.test/a/image.png\")")
    );
    assert_eq!(
        dom.custom_prop(c, "--b").as_deref(),
        Some("url(\"https://example.test/a/image.png\")")
    );
    dom.set_attr(c, "style", "--a:initial;--b:url(inline.png)");
    assert_eq!(
        dom.custom_prop(c, "--a").as_deref(),
        Some("url(\"https://example.test/a/init.png\")")
    );
    assert_eq!(
        dom.custom_prop(c, "--b").as_deref(),
        Some("url(\"https://example.test/page/inline.png\")")
    );
    dom.register_property(DOCUMENT, "--image", "<image>", false, None, None)
        .unwrap();
    dom.set_attr(c, "style", "--image:image-set('' 1x, '#local' 2x)");
    assert_eq!(
        dom.custom_prop(c, "--image").as_deref(),
        Some("image-set(url(\"\") 1dppx, url(\"#local\") 2dppx)")
    );
}

#[test]
fn registered_names_are_css_identifiers_and_custom_values_remain_case_sensitive() {
    let dom = Dom::parse_document(
        r#"<style>@\70 roperty --a\:b {syntax:'<number>';inherits:false;initial-value:2} #c {--a\:b:3}</style><div id=c style='width:calc(var(--a\:b) * 1px)'></div>"#,
    );
    let c = dom.get_by_id("c").unwrap();
    assert_eq!(dom.custom_prop(c, "--a:b").as_deref(), Some("3"));
    assert_eq!(
        dom.computed_value_resolved(c, "width").as_deref(),
        Some("calc(3 * 1px)")
    );
}

#[test]
fn registered_frames_have_separate_registries_and_reset_on_navigation() {
    let mut dom = Dom::parse_document(
        "<style>@property --x {syntax:'<number>';inherits:false;initial-value:1}</style><iframe id=f></iframe>",
    );
    let frame = dom.get_by_id("f").unwrap();
    dom.install_frame_document(frame,"<style>@property --x {syntax:'<number>';inherits:false;initial-value:2}</style><p id=child></p>","https://frame.test/").unwrap();
    let child = dom.get_by_id("child").unwrap();
    assert_eq!(dom.custom_prop(frame, "--x").as_deref(), Some("1"));
    assert_eq!(dom.custom_prop(child, "--x").as_deref(), Some("2"));
    let document = dom.frame_document(frame).unwrap();
    dom.register_property(document, "--x", "<number>", false, Some("3".into()), None)
        .unwrap();
    dom.set_adopted_sheets(
        document,
        vec![(
            "@property --adopted {initial-value:old-document}".into(),
            None,
        )],
    );
    assert_eq!(dom.custom_prop(frame, "--x").as_deref(), Some("1"));
    assert_eq!(dom.custom_prop(child, "--x").as_deref(), Some("3"));
    assert_eq!(
        dom.custom_prop(child, "--adopted").as_deref(),
        Some("old-document")
    );
    dom.install_frame_document(frame, "<p id=next></p>", "https://frame.test/next")
        .unwrap();
    assert_eq!(dom.custom_prop(dom.get_by_id("next").unwrap(), "--x"), None);
    assert_eq!(
        dom.custom_prop(dom.get_by_id("next").unwrap(), "--adopted"),
        None
    );
}

// DOM a2331a45 #concept-node-document / #concept-node-adopt; CSS Properties &
// Values 954df531 #determining-registration / #shadow-dom. Registration follows
// the node document even when presentation links place a Document below an iframe.
#[test]
fn registration_uses_node_document_through_fallback_shadow_adoption_and_navigation() {
    let mut dom = Dom::parse_document("<iframe id=f></iframe>");
    let frame = dom.get_by_id("f").unwrap();
    dom.install_frame_document(
        frame,
        "<div id=child><section id=host></section></div>",
        "https://child.test/",
    )
    .unwrap();
    let child_document = dom.frame_document(frame).unwrap();
    let child = dom.get_by_id("child").unwrap();
    let host = dom.get_by_id("host").unwrap();
    let shadow = dom.attach_shadow(host);
    let shadow_child = dom.create_element("span");
    dom.append(shadow, shadow_child);
    let fallback = dom.create_element("div");
    dom.append(frame, fallback);
    let other_document = dom.create_document("text/html");
    for (document, value) in [
        (DOCUMENT, "1"),
        (child_document, "2"),
        (other_document, "3"),
    ] {
        dom.register_property(
            document,
            "--identity",
            "<number>",
            false,
            Some(value.into()),
            None,
        )
        .unwrap();
    }
    let check = |dom: &Dom, node, document, expected| {
        assert_eq!(dom.owner_document(node), Some(document));
        assert_eq!(dom.registration_document(node), document);
        assert_eq!(
            dom.custom_prop(node, "--identity").as_deref(),
            Some(expected)
        );
    };
    check(&dom, frame, DOCUMENT, "1");
    check(&dom, fallback, DOCUMENT, "1");
    check(&dom, child, child_document, "2");
    check(&dom, shadow_child, child_document, "2");

    dom.detach(host);
    check(&dom, shadow_child, child_document, "2");
    dom.adopt_node(other_document, host).unwrap();
    check(&dom, shadow_child, other_document, "3");
    dom.adopt_node(other_document, frame).unwrap();
    check(&dom, frame, other_document, "3");
    check(&dom, fallback, other_document, "3");
    check(&dom, child, child_document, "2");

    let next_body = dom
        .install_frame_document(frame, "<p id=next></p>", "https://child.test/next")
        .unwrap();
    let next = dom
        .descendants(next_body)
        .find(|&node| dom.attr(node, "id") == Some("next"))
        .unwrap();
    let next_document = dom.frame_document(frame).unwrap();
    dom.register_property(
        next_document,
        "--identity",
        "<number>",
        false,
        Some("4".into()),
        None,
    )
    .unwrap();
    check(&dom, next, next_document, "4");
    check(&dom, child, child_document, "2");
    check(&dom, shadow_child, other_document, "3");
    check(&dom, fallback, other_document, "3");
}

#[test]
fn typed_math_keeps_ieee_zeros_exact_quotients_and_percent_hints() {
    let max = "340282350000000000000000000000000000000";
    let min = "-340282350000000000000000000000000000000";
    for (syntax, value, expected) in [
        // CSS Values 4 #calc-ieee: 0⁻ orders below 0⁺ in comparisons.
        ("<number>", "calc(1 / min(0, 0 * -1))", min),
        ("<number>", "calc(1 / max(0 * -1, 0))", max),
        ("<number>", "calc(1 / clamp(0, 0 * -1, 1))", max),
        // Division divides rather than multiplying by a reciprocal.
        ("<number>", "calc(-103 / -103)", "1"),
        ("<number>", "round(up, -103 + -103 / -103 - 1, 10)", "-100"),
        // #round-func: an identifier that is no <rounding-strategy> begins
        // the first calculation.
        ("<number>", "round(infinity, 5)", max),
        ("<number>", "round(-Infinity, 5)", min),
        // #calc-type-checking: sign() is a <number> made consistent with a
        // percentage argument, valid where percentages are.
        ("<percentage>", "calc(sign(10%) * 50%)", "50%"),
        ("<number>", "sign(10px)", "1"),
    ] {
        assert_eq!(
            compute(syntax, value).as_deref(),
            Some(expected),
            "{syntax}: {value}"
        );
    }
    // Typed OM #cssnumericvalue-match: a percent hint matches no <number>
    // where percentages are not allowed.
    for value in ["sign(10%)", "calc(10% / 1%)", "round(1, 1%)"] {
        assert_eq!(compute("<number>", value), None, "{value}");
    }
}

#[test]
fn registered_numeric_ranges_preserve_valid_calculations() {
    for (syntax, value, expected) in [
        ("<number>", "calc(NaN)", "0"),
        ("<length>", "calc(0px / 0)", "0px"),
        ("<number>", "calc(1 / infinity)", "0"),
        (
            "<number>",
            "calc(1 / calc(1 / -infinity))",
            "-340282350000000000000000000000000000000",
        ),
        (
            "<number>",
            "calc(3e38 * 2)",
            "340282350000000000000000000000000000000",
        ),
        ("<resolution>", "calc(-1dppx)", "0dppx"),
        ("<url>", "src('')", "src(\"\")"),
        ("<url>", "url()", "url(\"\")"),
        (
            "<transform-function>",
            "perspective(calc(-1px))",
            "perspective(0px)",
        ),
        (
            "<image>",
            "cross-fade(red calc(110%), blue)",
            "cross-fade(rgb(255, 0, 0) 100%, rgb(0, 0, 255) 0%)",
        ),
        (
            "<image>",
            "radial-gradient(circle calc(-1px), red)",
            "radial-gradient(circle 0px, rgb(255, 0, 0))",
        ),
        (
            "<image>",
            "radial-gradient(circle 20%, red)",
            "radial-gradient(circle 20%, rgb(255, 0, 0))",
        ),
        (
            "<image>",
            "radial-gradient(closest-side farthest-side, red)",
            "radial-gradient(closest-side farthest-side, rgb(255, 0, 0))",
        ),
    ] {
        assert_eq!(
            compute(syntax, value).as_deref(),
            Some(expected),
            "{syntax}: {value}"
        );
    }
    for (syntax, value) in [
        ("<resolution>", "-1dppx"),
        ("<transform-function>", "perspective(-1px)"),
        ("<image>", "radial-gradient(circle -1px, red)"),
        (
            "<image>",
            "radial-gradient(circle closest-side farthest-side, red)",
        ),
    ] {
        assert_eq!(compute(syntax, value), None, "{syntax}: {value}");
    }
}

#[test]
fn registered_rules_keep_strings_and_global_conditional_definitions() {
    let dom = Dom::parse_document(
        r#"<style>
        @property --string {syntax:'<string>';initial-value:'/*literal*/';inherits:false}
        @container (width > 90000px) {@property --container {initial-value:container}}
        @scope (.missing) {@property --scope {initial-value:scope}}
        @media print {@property --media {initial-value:print}}
        @supports (display:impossible) {@property --supports {initial-value:impossible}}
        </style><div id=c></div>"#,
    );
    let c = dom.get_by_id("c").unwrap();
    for (name, expected) in [
        ("--string", Some("\"/*literal*/\"")),
        ("--container", Some("container")),
        ("--scope", Some("scope")),
        ("--media", None),
        ("--supports", None),
    ] {
        assert_eq!(dom.custom_prop(c, name).as_deref(), expected, "{name}");
    }
}

#[test]
fn registered_css_wide_fallbacks_obey_the_registration_inherit_flag() {
    let dom = Dom::parse_document(
        r#"<style>
        @property --yes {syntax:'<number>';inherits:true;initial-value:2}
        @property --no {syntax:'<number>';inherits:false;initial-value:3}
        #p {--yes:7;--no:8}
        #initial {--yes:var(--missing,initial);--no:var(--missing,initial)}
        #inherit {--yes:var(--missing,inherit);--no:var(--missing,inherit)}
        #unset {--yes:var(--missing,unset);--no:var(--missing,unset)}
        #invalid {--yes:red;--no:red}
        </style><div id=p><div id=initial></div><div id=inherit></div><div id=unset></div><div id=invalid></div></div>"#,
    );
    for (id, yes, no) in [
        ("initial", "2", "3"),
        ("inherit", "7", "8"),
        ("unset", "7", "3"),
        ("invalid", "7", "3"),
    ] {
        let node = dom.get_by_id(id).unwrap();
        assert_eq!(dom.custom_prop(node, "--yes").as_deref(), Some(yes), "{id}");
        assert_eq!(dom.custom_prop(node, "--no").as_deref(), Some(no), "{id}");
    }
    assert_eq!(
        compute("<color>", "rgb(none 0 0 / none)").as_deref(),
        Some("color(srgb none 0 0 / none)")
    );
    assert_eq!(
        compute("<color>", "hsl(none 100% 50%)").as_deref(),
        Some("hsl(none 100% 50%)")
    );
    assert_eq!(compute("<color>", "rgb(10%, 0, 0)"), None);
    assert_eq!(compute("<color>", "rgb(none, 0, 0)"), None);
}

// CSS Viewport 1 #zoom-property, CSS Values 4 #calc-range, CSS Cascade
// #inheriting. Non-inherited computed factors compose later in layout.
#[test]
fn zoom_property_accepts_factors_with_percentages_and_computes_before_inheritance() {
    for v in [
        "1",
        "0",
        "0%",
        "75%",
        "1.5",
        "calc(125% * 2)",
        "calc(-2)",
        "initial",
        "inherit",
    ] {
        assert!(cssom::supports("zoom", v), "{v}");
    }
    for v in [
        "-1",
        "-1%",
        "1px",
        "1 2",
        "auto",
        "reset",
        "document",
        "normal",
        "calc(2em * 2)",
    ] {
        assert!(!cssom::supports("zoom", v), "{v}");
    }
    let mut dom = Dom::parse_document(
        r#"<!doctype html>
      <main id=p style="font-size:20px;zoom:calc(1 + sign(1em - 16px))">
        <div id=i style="font-size:10px;zoom:inherit"></div>
        <div id=c></div>
      </main>"#,
    );
    let id = |s: &str| dom.get_by_id(s).unwrap();
    for (node, want) in [(id("p"), "2"), (id("i"), "2"), (id("c"), "1")] {
        assert_eq!(
            dom.cssom_resolved_value(node, "zoom").as_deref(),
            Some(want)
        );
    }
    let c = id("c");
    for (css, want) in [
        ("zoom:0", "1"),
        ("zoom:0%", "1"),
        ("zoom:75%", "0.75"),
        ("zoom:calc(100% - 50%)", "0.5"),
        ("zoom:calc(-1)", "1"),
        ("zoom:2;zoom:-1", "2"),
        ("zoom:2;--bad: -3%;zoom:var(--bad)", "1"),
        ("zoom:var(--p);--p:calc(1.5 * 100%)", "1.5"),
    ] {
        dom.set_attr(c, "style", css);
        assert_eq!(
            dom.cssom_resolved_value(c, "zoom").as_deref(),
            Some(want),
            "{css}"
        );
    }
}

// CSS Shadow 1 §4.1, CSS Viewport 1 #effective-zoom.
#[test]
fn effective_zoom_is_a_flat_tree_product_invalidated_by_slot_and_style_changes() {
    let mut dom = Dom::parse_document(
        "<!doctype html><main style='zoom:2'><x-host id=h style='zoom:125%'><div id=i style='zoom:50%'></div></x-host></main>",
    );
    let host = dom.get_by_id("h").unwrap();
    let child = dom.get_by_id("i").unwrap();
    let root = dom.attach_shadow(host);
    let slot = dom.create_element("slot");
    dom.set_attr(slot, "style", "zoom: 3");
    dom.append(root, slot);
    let second = dom.create_element("slot");
    dom.set_attr(second, "name", "second");
    dom.set_attr(second, "style", "zoom: 200%");
    dom.append(root, second);
    assert_eq!(dom.effective_zoom(child), 3.75);
    dom.set_attr(slot, "style", "zoom: 4");
    assert_eq!(dom.effective_zoom(child), 5.);
    dom.set_attr(child, "slot", "second");
    assert_eq!(dom.effective_zoom(child), 2.5);
    dom.set_attr(host, "style", "zoom:0");
    assert_eq!(dom.effective_zoom(child), 2.);
    assert_eq!(
        dom.cssom_resolved_value(child, "zoom").as_deref(),
        Some("0.5")
    );
}

#[test]
fn intersection_observer_margin_accepts_only_absolute_css_tokens_and_percentages() {
    let parse = super::observer_margin;
    assert_eq!(
        parse(" /* empty */ "),
        Some(([0.; 4], 0, "0px 0px 0px 0px".into()))
    );
    assert_eq!(
        parse("30% 1in/**/-.25PX"),
        Some(([30., 96., -0.25, 96.], 1, "30% 96px -0.25px 96px".into()))
    );
    assert_eq!(parse("12pt +5%").unwrap().2, "16px 5% 16px 5%");
    assert_eq!(
        parse(r"1\70 x 1.25pc -5e1% 1cm").unwrap().2,
        "1px 20px -50% 37.795276px"
    );
    for invalid in [
        "0",
        "0.0",
        "1px 2px 3px 4px 5px",
        "2em",
        "5px,",
        "1.2mm 0",
        "calc(2px)",
        "2% / 3%",
        "2. px",
    ] {
        assert!(parse(invalid).is_none(), "{invalid}");
    }
}
