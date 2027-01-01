# Local Widevine playback

TRust checks for a compatible local CDM on the first request for
`com.widevine.alpha`. The default directory is
`/usr/lib/widevine-cdm/gmp-widevinecdm/system-installed`. Set
`TRUST_WIDEVINE_DIR` to an absolute directory to override it. Restart TRust
after changing the module or path.

The directory must contain `manifest.json` and either `libwidevinecdm.so`
or the library under `_platform_specific/linux_arm64/` or
`_platform_specific/linux_x64/` for the current architecture. Use only a
trusted, authorized installation. TRust never bundles, downloads or updates
the module.

The Linux build uses a C++17 compiler for the small Chromium CDM interface
adapter on ARM64 and x86-64. Each MediaKeys instance runs its module in a
private `/usr/bin/bwrap` sandbox. Without the adapter, an initialized CDM
and working unprivileged namespaces, Widevine is unavailable. Clear Key
and ordinary media stay available.

Playback uses temporary software sessions with one media element per
MediaKeys object. Secure contexts and the document's `encrypted-media`
Permissions Policy apply. There is no extra site prompt. The page handles
license messages through Encrypted Media Extensions. Persistent licenses,
device attestation, hardware security and HDCP are unsupported.

Run `cargo test --release --lib optional_widevine_session_and_capabilities`
to check session creation without contacting a license server. Repeat with
`TRUST_WIDEVINE_DIR=/dev/null` to exercise the missing-module path.
