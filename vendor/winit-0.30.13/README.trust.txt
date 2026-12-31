winit 0.30.13, crates.io source at e9809ef54b18499bb4f2cac945719ecc2a61061b.
Only the build inputs, manifest, license and source are included here.

TRust needs the native Wayland pointer grab for client-internal tab drags.
The public 0.30 API exposes neither the button serial nor data-device events.
src/platform/wayland.rs and src/event.rs expose the start/cancel requests
and feedback. src/platform_impl/linux/wayland/internal_drag.rs implements
them on the existing queue, registered in mod.rs and state.rs. The window
extension in window/mod.rs applies the gesture's activation token. No second
pointer, connection, thread, idle listener, or exported page data is needed.
