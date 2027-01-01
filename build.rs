//! Build the Window host snapshot using the same engine codec as the runtime.
//! Each Window still evaluates this program with its own Realm and settings.

use std::io::Read;
use std::path::PathBuf;

#[path = "src/js_bootstrap.rs"]
mod js_bootstrap;
#[path = "src/js_host_boundary.rs"]
mod js_host_boundary;

fn main() {
    for path in [
        "build.rs",
        "src/js_bootstrap.rs",
        "src/js_host_boundary.rs",
        "src/js_webgl.js",
        "src/js_web_animations.js",
        "src/js_media_streams.js",
        "src/js_typed_om.js",
        "src/js_platform.js",
        "src/service_worker/client.js",
        "src/js_touch.js",
    ] {
        println!("cargo::rerun-if-changed={path}");
    }

    let source = js_bootstrap::private_bootstrap(js_bootstrap::PRELUDE);
    let snapshot = trust_js::compile_host_snapshot(&source)
        .unwrap_or_else(|error| panic!("Window platform prelude failed to compile: {error}"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo build output directory"));
    build_cdm_host(&out);
    compile_filters(&out);
    std::fs::write(out.join("window-prelude.snapshot"), snapshot)
        .expect("write Window platform prelude snapshot");
}

// Build only the open host adapter. Never link a CDM (or its C++ runtime)
// into the browser. Other targets and toolchains retain Clear Key alone.
fn build_cdm_host(out: &std::path::Path) {
    println!("cargo::rustc-check-cfg=cfg(linux_cdm_host)");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux")
        || !matches!(
            std::env::var("CARGO_CFG_TARGET_ARCH").as_deref(),
            Ok("aarch64" | "x86_64")
        )
    {
        return;
    }
    let source = "src/media/eme/native/host.cc";
    println!("cargo::rerun-if-changed={source}");
    println!("cargo::rerun-if-changed=vendor/chromium-cdm");
    let Ok(compiler) = cc::Build::new().cpp(true).try_get_compiler() else {
        return;
    };
    let status = compiler
        .to_command()
        .args(["-std=c++17", "-Ivendor/chromium-cdm", source, "-ldl", "-o"])
        .arg(out.join("cdm-host"))
        .status();
    if matches!(status, Err(ref e) if e.kind() == std::io::ErrorKind::NotFound) {
        return;
    }
    assert!(
        status.expect("compile CDM host").success(),
        "CDM host compilation failed"
    );
    println!("cargo::rustc-cfg=linux_cdm_host");
}

// No downloads at build or runtime. Use the same engine version and
// options for the native build host and the browser target. Compile all
// sources together so exceptions can cancel rules from either list.
fn compile_filters(out: &std::path::Path) {
    let mut filters = adblock::lists::FilterSet::new(false);
    let mut windows = adblock::lists::FilterSet::new(false);
    let mut generic = std::collections::BTreeSet::new();
    for path in [
        "assets/privacy/easylist.txt.gz",
        "assets/privacy/easyprivacy.txt.gz",
    ] {
        println!("cargo::rerun-if-changed={path}");
        let file = std::fs::File::open(path).unwrap_or_else(|e| panic!("open {path}: {e}"));
        let mut text = String::new();
        flate2::read::GzDecoder::new(file)
            .read_to_string(&mut text)
            .unwrap_or_else(|e| panic!("read {path}: {e}"));
        windows.add_filter_list(popup_filters(&text), Default::default());
        // Generic CSS selectors that start with a class or id are
        // indexed by that token, which can name an ancestor. Ask the
        // engine for the accepted selectors before indexing the subjects.
        for selector in text
            .lines()
            .filter_map(|line| line.trim().strip_prefix("##"))
        {
            let Some(key) = selector.strip_prefix(['.', '#']) else {
                continue;
            };
            let end = key
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_')))
                .unwrap_or(key.len());
            if end > 0 && end < key.len() {
                generic.insert((selector.starts_with('.'), key[..end].to_owned()));
            }
        }
        filters.add_filter_list(text, Default::default());
    }
    let popup = adblock::Engine::new_with_filter_set(windows);
    std::fs::write(out.join("popup-filter.dat"), popup.serialize())
        .expect("write the new-window filter index");
    let engine = adblock::Engine::new_with_filter_set(filters);
    let names = |class: bool| {
        generic
            .iter()
            .filter(move |(kind, _)| *kind == class)
            .map(|(_, name)| name)
    };
    let mut additional =
        engine.hidden_class_id_selectors(names(true), names(false), &Default::default());
    additional.retain(|text| text.contains([' ', '\t', '>', '+', '~', ':']));
    additional.sort_unstable();
    additional.dedup();
    std::fs::write(out.join("cosmetic-relations.txt"), additional.join("\n"))
        .expect("write the generic structural selectors");
    std::fs::write(out.join("content-filter.dat"), engine.serialize())
        .expect("write the content filter index");
}

// Adblock Plus filter options. Only explicit $popup filters
// apply to new windows. The matcher has no popup type, so use its
// document type in a separate index. Keep exception syntax, domains,
// third-party and other qualifiers for the engine to interpret.
fn popup_filters(list: &str) -> String {
    let mut out = String::new();
    for raw in list.lines() {
        let line = raw.trim();
        if line.starts_with(['!', '[']) || !line.contains("popup") {
            continue;
        }
        let Some((pattern, options)) = line.rsplit_once('$') else {
            continue;
        };
        if !options.split(',').any(|option| option == "popup") {
            continue;
        }
        out.push_str(pattern);
        out.push_str("$document");
        for option in options
            .split(',')
            .filter(|s| !matches!(*s, "popup" | "document"))
        {
            out.push(',');
            out.push_str(option);
        }
        out.push('\n');
    }
    out
}
