# TRust Agent Guide

## README ownership

`README.md` is user-owned. Edit it only when the user explicitly asks.

## Engineering principles

- Favor standards-compliant, general solutions over site-specific workarounds.
  `web-standards-skill` provides a local library of official specifications.
- Prefer pure Rust where practical and keep protocol layers auditable.
- Bound CPU and memory use, with zero idle spin.
- Keep pages and terminal sessions usable when individual resources, scripts,
  or background tasks fail.

Cargo uses the sibling TRust JS engine at `../trust-js/crates/trust-js`.
TRust supplies networking and TLS.

## Commits

Commit coherent changes as work progresses. Commits need no separate approval
and are independent of release promotion. Push only when explicitly requested.

## Release promotion

The user tests `target/release/trust-desktop` for acceptance.

Install only after the user has tested and explicitly approved the build for
promotion. Confirm that `cargo build --release` succeeded for the current
source tree and install that exact artifact with

```sh
install -m 0755 target/release/trust-desktop /home/ruby/.local/bin/trust-desktop
```

Verify that the built and installed files are byte-identical with `cmp` or
matching `sha256sum` output.
