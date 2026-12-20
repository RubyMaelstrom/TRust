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
    compile_filters(&out);
    std::fs::write(out.join("window-prelude.snapshot"), snapshot)
        .expect("write Window platform prelude snapshot");
}

// No downloads at build or runtime. Use the same engine version and
// options for the native build host and the browser target. Compile all
// sources together so exceptions can cancel rules from either list.
fn compile_filters(out: &std::path::Path) {
    let mut filters = adblock::lists::FilterSet::new(false);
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
        filters.add_filter_list(text, Default::default());
    }
    let engine = adblock::Engine::new_with_filter_set(filters);
    std::fs::write(out.join("content-filter.dat"), engine.serialize())
        .expect("write the content filter index");
}
