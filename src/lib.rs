//! Shared TRust browser engine and frontend-independent application contracts.
//!
//! The terminal executable is now a client of this library, as is the native
//! desktop executable. Terminal presentation remains in [`app`] and [`ui`]
//! while the permanent cross-frontend boundary lives in [`core`] and
//! renderer-neutral display data lives in [`render`].

// mimalloc as the global allocator (default-on `mimalloc` feature): ~17%
// faster JS parse+compile, which are dominated by millions of tiny AST/
// CodeBlock allocations. `--no-default-features` falls back to the system
// allocator (pure Rust). See the feature note in Cargo.toml.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Return freed allocator memory to the OS at navigation boundaries.
pub fn release_allocator_memory() {
    #[cfg(feature = "mimalloc")]
    // SAFETY: `mi_collect` is a process-global mimalloc management entry point
    // with no preconditions; it only reclaims memory that is already unused.
    unsafe {
        libmimalloc_sys::mi_collect(true);
    }
}

pub mod accessibility;
mod agent_cluster;
pub mod av1;
pub mod blob_url_store;
pub mod bookmarks;
mod canvas;
mod canvas_filter;
mod canvas_offscreen;
mod canvas_shadow;
mod canvas_text;
pub mod command;
pub mod core;
mod crypto;
pub mod embed;
pub mod finger;
pub mod fragment;
mod history;
mod import_maps;
pub mod page_images;
mod page_threads;
pub mod referrer_policy;
mod relative_color;
pub mod render;
pub mod responsive_image;
mod service_worker;
pub mod site_storage;
pub mod storage;
mod webgl;

// These are the existing engine modules. They are declared exactly once here;
// binaries import this library rather than compiling private copies with `mod`.
pub mod app;
mod compression_host;
pub mod cp437;
mod data_url;
pub mod doc;
mod document_encoding;
pub mod dom;
pub mod download;
pub mod file;
pub mod file_picker;
pub mod file_select;
mod font_system;
mod form_encoding;
pub mod form_validation;
pub mod gemini;
pub mod gopher;
pub mod http;
pub mod img;
mod input;
pub use input::picker as input_picker;
pub mod js;
mod js_bootstrap;
mod js_host_boundary;
pub mod layout2;
mod locale;
pub mod media;
mod native_gpu;
mod net;
pub mod oneshot;
mod pattern_regexp;
mod performance;
pub mod prompt;
mod protocol_handler;
pub mod telnet;
pub mod terminal;
mod terminal_tui;
pub mod terminal_view;
pub mod text;
pub mod theme;
pub mod tls;
pub mod touch;
pub mod trust_js_backend;
pub mod ui;
mod url_bytes;
pub mod webaudio;
pub mod ws;

/// Stable frontend grouping. The root re-exports above remain while the
/// established terminal code is migrated incrementally instead of churned.
pub mod frontend {
    pub mod tui {
        pub use crate::app::{App, TERMINAL_OWNER, parse_port};
    }
}

pub mod dict;
pub mod rdap;
pub mod registration;
pub mod text_reply;
pub mod whois;
