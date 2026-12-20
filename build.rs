//! Build the Window host snapshot using the same engine codec as the runtime.
//! Each Window still evaluates this program with its own Realm and settings.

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
    std::fs::write(out.join("window-prelude.snapshot"), snapshot)
        .expect("write Window platform prelude snapshot");
}
