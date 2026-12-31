//! # Wayland
//!
//! **Note:** Windows don't appear on Wayland until you draw/present to them.
//!
//! By default, Winit loads system libraries using `dlopen`. This can be
//! disabled by disabling the `"wayland-dlopen"` cargo feature.
//!
//! ## Client-side decorations
//!
//! Winit provides client-side decorations by default, but the behaviour can
//! be controlled with the following feature flags:
//!
//! * `wayland-csd-adwaita` (default).
//! * `wayland-csd-adwaita-crossfont`.
//! * `wayland-csd-adwaita-notitle`.

use std::ffi::c_void;
use std::ptr::NonNull;

use crate::event_loop::{ActiveEventLoop, EventLoop, EventLoopBuilder};
use crate::monitor::MonitorHandle;
use crate::window::{Window, WindowAttributes};

pub use crate::window::Theme;
use crate::event_loop::AsyncRequestSerial;
use crate::window::{CustomCursorSource, WindowId};

/// Feedback from a drag begun by [`ActiveEventLoopExtWayland::start_internal_drag`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DragEvent {
    /// Enter or motion, in the target's surface-local logical coordinates.
    Motion { target: WindowId, x: f64, y: f64 },
    /// Left the target.
    Leave,
    /// Dropped on the last target.
    Drop,
    /// The compositor cancelled the drag, including release outside a target.
    Cancelled,
}

/// Additional methods on [`ActiveEventLoop`] that are specific to Wayland.
pub trait ActiveEventLoopExtWayland {
    /// True if the [`ActiveEventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;

    /// Use the current pointer grab to drag between this client's surfaces.
    /// Only the MIME marker is advertised. No payload leaves the client.
    /// Where available, ActivationTokenDone carries the same serial for
    /// activating the drop target after a successful move.
    fn start_internal_drag(
        &self,
        origin: WindowId,
        mime: &'static str,
        icon: Option<CustomCursorSource>,
    ) -> Option<AsyncRequestSerial>;

    /// End an active drag, for example when the origin closes.
    fn cancel_internal_drag(&self, serial: AsyncRequestSerial);
}

impl ActiveEventLoopExtWayland for ActiveEventLoop {
    #[inline]
    fn is_wayland(&self) -> bool {
        self.p.is_wayland()
    }

    fn start_internal_drag(
        &self,
        origin: WindowId,
        mime: &'static str,
        icon: Option<CustomCursorSource>,
    ) -> Option<AsyncRequestSerial> {
        match &self.p {
            crate::platform_impl::ActiveEventLoop::Wayland(wl) => {
                wl.state.borrow_mut().start_internal_drag(origin.0, mime, icon, &wl.queue_handle)
            },
            #[cfg(x11_platform)]
            _ => None,
        }
    }

    fn cancel_internal_drag(&self, serial: AsyncRequestSerial) {
        match &self.p {
            crate::platform_impl::ActiveEventLoop::Wayland(wl) => {
                wl.state.borrow_mut().cancel_internal_drag(serial);
            },
            #[cfg(x11_platform)]
            _ => (),
        }
    }
}

/// Additional methods on [`EventLoop`] that are specific to Wayland.
pub trait EventLoopExtWayland {
    /// True if the [`EventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;
}

impl<T: 'static> EventLoopExtWayland for EventLoop<T> {
    #[inline]
    fn is_wayland(&self) -> bool {
        self.event_loop.is_wayland()
    }
}

/// Additional methods on [`EventLoopBuilder`] that are specific to Wayland.
pub trait EventLoopBuilderExtWayland {
    /// Force using Wayland.
    fn with_wayland(&mut self) -> &mut Self;

    /// Whether to allow the event loop to be created off of the main thread.
    ///
    /// By default, the window is only allowed to be created on the main
    /// thread, to make platform compatibility easier.
    fn with_any_thread(&mut self, any_thread: bool) -> &mut Self;
}

impl<T> EventLoopBuilderExtWayland for EventLoopBuilder<T> {
    #[inline]
    fn with_wayland(&mut self) -> &mut Self {
        self.platform_specific.forced_backend = Some(crate::platform_impl::Backend::Wayland);
        self
    }

    #[inline]
    fn with_any_thread(&mut self, any_thread: bool) -> &mut Self {
        self.platform_specific.any_thread = any_thread;
        self
    }
}

/// Additional methods on [`Window`] that are specific to Wayland.
///
/// [`Window`]: crate::window::Window
pub trait WindowExtWayland {
    /// Returns `xdg_toplevel` of the window or [`None`] if the window is X11 window.
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>>;

    /// Request focus with a token from the user action in another window.
    fn activate_with_token(&self, token: crate::window::ActivationToken);
}

impl WindowExtWayland for Window {
    fn activate_with_token(&self, token: crate::window::ActivationToken) {
        match &self.window {
            crate::platform_impl::Window::Wayland(window) => window.activate_with_token(token),
            #[cfg(x11_platform)]
            _ => (),
        }
    }

    #[inline]
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>> {
        #[allow(clippy::single_match)]
        match &self.window {
            #[cfg(x11_platform)]
            crate::platform_impl::Window::X(_) => None,
            #[cfg(wayland_platform)]
            crate::platform_impl::Window::Wayland(window) => window.xdg_toplevel(),
        }
    }
}

/// Additional methods on [`WindowAttributes`] that are specific to Wayland.
pub trait WindowAttributesExtWayland {
    /// Build window with the given name.
    ///
    /// The `general` name sets an application ID, which should match the `.desktop`
    /// file distributed with your program. The `instance` is a `no-op`.
    ///
    /// For details about application ID conventions, see the
    /// [Desktop Entry Spec](https://specifications.freedesktop.org/desktop-entry-spec/desktop-entry-spec-latest.html#desktop-file-id)
    fn with_name(self, general: impl Into<String>, instance: impl Into<String>) -> Self;
}

impl WindowAttributesExtWayland for WindowAttributes {
    #[inline]
    fn with_name(mut self, general: impl Into<String>, instance: impl Into<String>) -> Self {
        self.platform_specific.name =
            Some(crate::platform_impl::ApplicationName::new(general.into(), instance.into()));
        self
    }
}

/// Additional methods on `MonitorHandle` that are specific to Wayland.
pub trait MonitorHandleExtWayland {
    /// Returns the inner identifier of the monitor.
    fn native_id(&self) -> u32;
}

impl MonitorHandleExtWayland for MonitorHandle {
    #[inline]
    fn native_id(&self) -> u32 {
        self.inner.native_identifier()
    }
}
