//! Once a pressed tab leaves its strip, the gesture belongs to DesktopApp.
//! Keep the live tab in its source until drop. Only a successful transfer
//! changes either window's tabs. No polling or per-window drag listeners.

use super::*;
use tabs::TabId;
use trust::render::{TAB_STRIP_HEIGHT, TabStripGeometry, TabStripState, paint_tab_strip};
use winit::dpi::PhysicalPosition;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use winit::platform::wayland::{ActiveEventLoopExtWayland, DragEvent, WindowExtWayland};

pub(super) struct Drag {
    source: WindowKey,
    tab: TabId,
    hotspot: CssPoint,
    /// Last compositor hit, including the local point for a fresh hit test
    /// if the receiving strip was changed by a page before release.
    over: Option<(WindowKey, CssPoint)>,
    screen: Option<PhysicalPosition<i32>>,
    activation_token: Option<winit::window::ActivationToken>,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    wayland: Option<AsyncRequestSerial>,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    x11: Option<(x11rb::rust_connection::RustConnection, usize)>,
}

impl DesktopWindow {
    fn accepts_tab(&self) -> bool {
        !self.closed
            && !self.page_fullscreen
            && self.pointer_lock.is_none()
            && self.quitting.is_none()
            && self.unload_prompt.is_none()
            && self.file_dialog.is_none()
            && self.tab.input_dialog.is_none()
    }

    fn can_move(&self, id: TabId) -> bool {
        self.tab.id == id
            && self.accepts_tab()
            && !self.leaving.contains_key(&id)
            && !self.queued_unload_prompts.iter().any(|(tab, _)| *tab == id)
    }

    fn insertion_at(&self, point: CssPoint) -> Option<usize> {
        if !self.accepts_tab() || !(0.0..self.strip_height()).contains(&point.y) {
            return None;
        }
        let strip = TabStripGeometry::new(
            self.metrics.css.width,
            self.tabs.order.len(),
            self.strip.scroll,
        );
        insertion(&strip, point)
    }

    /// Paint just one tab once. Its tiny raster follows the pointer, without
    /// copying or rerendering the page on motion.
    fn tab_icon(&self, hotspot: CssPoint) -> Option<winit::window::CustomCursorSource> {
        let geometry = TabStripGeometry::new(480.0, 1, 0.0);
        let size = PhysicalSize::new(geometry.new_tab.x.ceil() as u32, TAB_STRIP_HEIGHT as u32);
        let viewport = ViewportMetrics::from_physical(size, ScaleFactor::new(1.0));
        let mut scene = Scene {
            viewport,
            primitives: Vec::new(),
            controls: Vec::new(),
            content_viewport: geometry.viewport,
            image_store: self.image_store.clone(),
            canvas_images: HashMap::new(),
            page_scroll_containers: Vec::new(),
            page_size: viewport.css,
        };
        let tab = tabs::strip_entry(&self.tab);
        if let Some(icon) = &tab.icon {
            icon.install(&scene.image_store);
        }
        paint_tab_strip(
            &mut scene.primitives,
            &geometry,
            &[tab],
            &TabStripState {
                window_focused: true,
                ..Default::default()
            },
        );
        let mut frame = VelloCpuRenderer::new().render_rgba(&scene).ok()?;
        for alpha in frame.pixels.iter_mut().skip(3).step_by(4) {
            *alpha = (*alpha).min(190);
        }
        CustomCursor::from_rgba(
            frame.pixels,
            size.width as u16,
            size.height as u16,
            ((geometry.viewport.x + hotspot.x) as u16).min(size.width as u16 - 1),
            (hotspot.y as u16).min(size.height as u16 - 1),
        )
        .ok()
    }
}

/// Drop before or after a tab's midpoint. The empty strip appends, and the
/// native window controls never receive a tab or a click from this gesture.
fn insertion(strip: &TabStripGeometry, point: CssPoint) -> Option<usize> {
    if !strip.strip.contains(point) || point.x >= strip.minimize.x {
        return None;
    }
    if point.x >= strip.new_tab.x {
        return Some(strip.tabs.len());
    }
    Some(
        strip
            .tabs
            .partition_point(|slot| point.x >= slot.x + slot.width / 2.0),
    )
}

impl DesktopApp {
    pub(super) fn begin_tab_drag(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        source: WindowKey,
        tab: TabId,
        hotspot: CssPoint,
    ) {
        self.cancel_tab_drag(event_loop);
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let multiple = self.windows.len() > 1;
        let Some(from) = self.window_mut(source).filter(|w| w.can_move(tab)) else {
            return;
        };
        let drag = Box::new(Drag {
            source,
            tab,
            hotspot,
            over: None,
            screen: None,
            activation_token: None,
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            wayland: None,
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            x11: None,
        });
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let mut drag = drag;
        if let (Some(event_loop), Some(native)) = (event_loop, &from.window) {
            let icon = from.tab_icon(hotspot);
            // Redraws must not re-hit-test the page under a captured drag.
            from.pointer_inside = false;
            // Wayland has no global window coordinates. The compositor
            // supplies the actual target and logical coordinates via
            // wl_data_device.enter/motion, even across mixed-DPI outputs.
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            if multiple && event_loop.is_wayland() {
                drag.wayland =
                    event_loop.start_internal_drag(native.id(), "application/x-trust-tab", icon);
                if drag.wayland.is_some() {
                    // wl_data_device takes the grab, so the source will
                    // receive a drag completion instead of a button up.
                    from.clear_strip_press();
                }
                self.drag = Some(drag);
                return;
            }
            if let Some(icon) = icon {
                native.set_cursor(event_loop.create_custom_cursor(icon));
            } else {
                native.set_cursor(CursorIcon::Grabbing);
            }
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            if !event_loop.is_wayland() {
                drag.x11 = x11rb::connect(None).ok();
            }
            let id = native.id();
            let point = from.pointer;
            self.drag = Some(drag);
            self.captured_motion(id, point);
        } else {
            self.drag = Some(drag);
        }
    }

    fn point_tab_drag(&mut self, hit: Option<(WindowKey, CssPoint)>) {
        let Some(drag) = &mut self.drag else { return };
        let previous = std::mem::replace(&mut drag.over, hit);
        if let Some((key, _)) = previous
            && hit.is_none_or(|(next, _)| next != key)
            && let Some(old) = self.window_mut(key)
        {
            old.set_tab_insertion(None);
        }
        if let Some((key, point)) = hit
            && let Some(target) = self.window_mut(key)
        {
            target.set_tab_insertion(target.insertion_at(point));
        }
    }

    /// With native pointer capture the motion stays relative to the
    /// capturing window. Translate physical pixels before applying the
    /// destination scale (CSSOM View §4).
    fn captured_motion(&mut self, id: WindowId, point: CssPoint) {
        let Some(from) = self.native_window_mut(id) else {
            return;
        };
        let key = from.event_proxy.window();
        from.pointer = point;
        let Some(origin) = from.window.as_ref().and_then(|w| w.inner_position().ok()) else {
            // The implicit grab suffices for a single Wayland window.
            self.point_tab_drag(Some((key, point)));
            return;
        };
        let scale = from.metrics.scale_factor.get();
        let screen = PhysicalPosition::new(
            origin.x + (f64::from(point.x) * scale).round() as i32,
            origin.y + (f64::from(point.y) * scale).round() as i32,
        );
        let Some(drag) = self.drag.as_mut() else {
            return;
        };
        drag.screen = Some(screen);
        let hit = drag.window_at(&self.windows, screen);
        self.point_tab_drag(hit);
    }

    pub(super) fn tab_drag_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: WindowId,
        event: &WindowEvent,
    ) -> bool {
        let Some(drag) = self.drag.as_mut() else {
            return false;
        };
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if let WindowEvent::ActivationTokenDone { serial, token } = event
            && drag.wayland == Some(*serial)
        {
            drag.activation_token = Some(token.clone());
            return true;
        }
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if let WindowEvent::WaylandDrag { serial, event } = event {
            if drag.wayland != Some(*serial) {
                return true;
            }
            match *event {
                DragEvent::Motion { target, x, y } => {
                    let hit = self
                        .native_window_mut(target)
                        .map(|w| (w.event_proxy.window(), CssPoint::new(x as f32, y as f32)));
                    self.point_tab_drag(hit);
                }
                DragEvent::Leave => self.point_tab_drag(None),
                DragEvent::Drop => self.drop_tab(Some(event_loop)),
                // wl_data_source.cancelled also means release outside all
                // receiving surfaces. An explicit Escape cancels separately.
                DragEvent::Cancelled if drag.over.is_none() => self.drop_tab(Some(event_loop)),
                DragEvent::Cancelled => self.cancel_tab_drag(Some(event_loop)),
            }
            return true;
        }
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                if drag.wayland.is_some() {
                    // These pointer samples were queued before start_drag.
                    return true;
                }
                if let Some(window) = self.native_window_mut(id) {
                    let point = window.metrics.physical_to_css(position.x, position.y);
                    self.captured_motion(id, point);
                }
                true
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => {
                // A normal release can race a compositor refusing the grab.
                drag.cancel_native(Some(event_loop));
                self.drop_tab(Some(event_loop));
                true
            }
            WindowEvent::MouseInput { .. } | WindowEvent::MouseWheel { .. } => true,
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed
                    && event.logical_key == WinitKey::Named(NamedKey::Escape) =>
            {
                if let Some(window) = self.native_window_mut(id) {
                    window.swallowed_keys.insert(event.physical_key);
                }
                self.cancel_tab_drag(Some(event_loop));
                true
            }
            WindowEvent::Focused(false) => {
                let source = drag.source;
                if self
                    .native_window_mut(id)
                    .is_some_and(|w| w.event_proxy.window() == source)
                {
                    self.cancel_tab_drag(Some(event_loop));
                }
                false
            }
            _ => false,
        }
    }

    fn end_tab_drag(&mut self) -> Option<Box<Drag>> {
        let drag = self.drag.take()?;
        if let Some((key, _)) = drag.over
            && let Some(window) = self.window_mut(key)
        {
            window.set_tab_insertion(None);
        }
        if let Some(from) = self.window_mut(drag.source)
            && let Some(native) = &from.window
        {
            native.set_cursor(CursorIcon::Default);
            from.cursor_icon = CursorIcon::Default;
            from.cursor_custom = None;
            from.pointer_inside = drag.over.is_some_and(|(key, point)| {
                key == drag.source
                    && CssRect::new(0.0, 0.0, from.metrics.css.width, from.metrics.css.height)
                        .contains(point)
            });
        }
        Some(drag)
    }

    pub(super) fn cancel_tab_drag(&mut self, event_loop: Option<&ActiveEventLoop>) {
        if let Some(drag) = self.end_tab_drag() {
            drag.cancel_native(event_loop);
        }
    }

    fn drop_tab(&mut self, event_loop: Option<&ActiveEventLoop>) {
        let Some(drag) = self.end_tab_drag() else {
            return;
        };
        let Some(from) = self.window_mut(drag.source) else {
            return;
        };
        from.clear_strip_press();
        if !from.can_move(drag.tab) {
            return;
        }
        let count = from.tabs.order.len();
        let size = from.metrics.css;
        if let Some((key, point)) = drag.over {
            let Some(target) = self.window_mut(key) else {
                return;
            };
            if let Some(index) = target.insertion_at(point) {
                if key == drag.source {
                    if let Some(old) = target.tabs.index_of(drag.tab) {
                        target.tabs.order.remove(old);
                        target
                            .tabs
                            .order
                            .insert(index - usize::from(old < index), drag.tab);
                        target.strip.reveal_active = true;
                        target.request_strip_redraw();
                        target.update_accessibility(false);
                    }
                } else {
                    self.transfer_tab(&drag, key, index, false);
                }
                return;
            }
            if !target.accepts_tab()
                || !window_chrome::outside_strip(point, target.metrics.css.width)
            {
                return;
            }
        }
        // A single-tab window is already detached. It can still merge
        // into any other strip above.
        if count == 1 {
            return;
        }
        // Prepare a working native window before giving up the live tab.
        let key = self.add_window(NewWindow {
            size: Some((f64::from(size.width), f64::from(size.height))),
            activation_token: drag.activation_token.clone().map(|token| token.into_raw()),
            ..Default::default()
        });
        if let Some(event_loop) = event_loop
            && let Some(new) = self.window_mut(key)
        {
            new.resumed(event_loop);
            if new.closed {
                return;
            }
            if let (Some(native), Some(screen)) = (&new.window, drag.screen) {
                place_window(native, screen, drag.hotspot);
            }
        }
        if !self.transfer_tab(&drag, key, 0, true)
            && let Some(new) = self.window_mut(key)
        {
            new.close_now();
        }
    }

    fn transfer_tab(&mut self, drag: &Drag, target: WindowKey, index: usize, fresh: bool) -> bool {
        let Some(src) = self
            .windows
            .iter()
            .position(|w| w.event_proxy.window() == drag.source && w.can_move(drag.tab))
        else {
            return false;
        };
        let Some(destination) = self.window_mut(target).filter(|w| w.accepts_tab()) else {
            return false;
        };
        if target == drag.source {
            return false;
        }
        let images = destination.image_store.clone();
        let from = &mut self.windows[src];
        // The LRU belongs to the window. Carry already decoded pixels by
        // shared reference, including frozen pages that cannot fetch again.
        for &handle in &from.tab.image_loads.completed {
            if let Some(image) = from.image_store.get(handle) {
                images.insert(handle, image);
            }
        }
        let hotspots = std::mem::take(&mut from.cursor_hotspots);
        from.custom_cursors.clear();
        let tab = if from.tabs.order.len() == 1 {
            from.end_tab_interactions();
            // Drop the emptied native shell. close_now would unload the
            // traversable that we are about to show in the other window.
            self.windows.remove(src).tab
        } else {
            let Some(tab) = from.take_shown_tab() else {
                return false;
            };
            from.release_unused_images(&tab);
            tab
        };
        let target = self.window_mut(target).expect("validated destination");
        target.custom_cursors.clear();
        target.cursor_hotspots = hotspots;
        target.adopt_tab(tab, index, fresh);
        if !fresh && let Some(native) = &target.window {
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            if let Some(token) = &drag.activation_token {
                native.activate_with_token(token.clone());
                return true;
            }
            native.focus_window();
        }
        true
    }
}

/// Keep the tab under the pointer as far as the drop monitor permits.
/// A monitor to the left or above the primary has a negative origin.
fn place_window(window: &Window, screen: PhysicalPosition<i32>, hotspot: CssPoint) {
    let scale = window.scale_factor();
    let mut position = PhysicalPosition::new(
        screen.x - (f64::from(hotspot.x) * scale).round() as i32,
        screen.y - (f64::from(hotspot.y) * scale).round() as i32,
    );
    for monitor in window.available_monitors() {
        let origin = monitor.position();
        let size = monitor.size();
        if (0..size.width as i32).contains(&(screen.x - origin.x))
            && (0..size.height as i32).contains(&(screen.y - origin.y))
        {
            let outer = window.outer_size();
            position.x = position.x.clamp(
                origin.x,
                origin.x + size.width.saturating_sub(outer.width) as i32,
            );
            position.y = position.y.clamp(
                origin.y,
                origin.y + size.height.saturating_sub(outer.height) as i32,
            );
            break;
        }
    }
    window.set_outer_position(position);
}

impl Drag {
    fn cancel_native(&self, _event_loop: Option<&ActiveEventLoop>) {
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if let (Some(event_loop), Some(serial)) = (_event_loop, self.wayland) {
            event_loop.cancel_internal_drag(serial);
        }
    }

    fn window_at(
        &self,
        windows: &[DesktopWindow],
        screen: PhysicalPosition<i32>,
    ) -> Option<(WindowKey, CssPoint)> {
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if let Some((connection, number)) = &self.x11 {
            use x11rb::{connection::Connection as _, protocol::xproto::ConnectionExt as _};
            let root = connection.setup().roots.get(*number)?.root;
            // X11 TranslateCoordinates returns the mapped child at that
            // point. Follow WM frames without targeting obscured clients.
            let mut child = root;
            for _ in 0..8 {
                let hit = connection
                    .translate_coordinates(root, child, screen.x as i16, screen.y as i16)
                    .ok()?
                    .reply()
                    .ok()?;
                if let Some(w) = windows.iter().find(|w| {
                    w.window
                        .as_ref()
                        .is_some_and(|native| u64::from(native.id()) == u64::from(child))
                }) {
                    return Some((
                        w.event_proxy.window(),
                        w.metrics
                            .physical_to_css(f64::from(hit.dst_x), f64::from(hit.dst_y)),
                    ));
                }
                if hit.child == 0 {
                    break;
                }
                child = hit.child;
            }
            return None;
        }
        #[cfg(windows)]
        // SAFETY: WindowFromPoint accepts a screen POINT by value. Its
        // result is only compared with live winit window handles.
        let top = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::WindowFromPoint(
                windows_sys::Win32::Foundation::POINT {
                    x: screen.x,
                    y: screen.y,
                },
            )
        };
        windows.iter().rev().find_map(|w| {
            let native = w.window.as_ref()?;
            #[cfg(windows)]
            if u64::from(native.id()) != top as u64 {
                return None;
            }
            if native.is_minimized() == Some(true) {
                return None;
            }
            let origin = native.inner_position().ok()?;
            let point = w.metrics.physical_to_css(
                f64::from(screen.x - origin.x),
                f64::from(screen.y - origin.y),
            );
            CssRect::new(0.0, 0.0, w.metrics.css.width, w.metrics.css.height)
                .contains(point)
                .then_some((w.event_proxy.window(), point))
        })
    }
}

#[cfg(test)]
impl DesktopApp {
    /// Exercise the same press, motion, hand-off and drop without creating
    /// native windows. A real Wayland event loop is needed for the proxies.
    pub(crate) fn drag_for_test(
        &mut self,
        from: usize,
        to: Option<(usize, CssPoint)>,
        cancel: bool,
    ) {
        let window = &mut self.windows[from];
        let slot = window.strip_geometry().tabs[window.tabs.index_of(window.tab.id).unwrap()];
        let x = slot.x + 24.0;
        window.pointer = CssPoint::new(x, 12.0);
        window.handle_pointer_button(ElementState::Pressed, MouseButton::Left);
        window.pointer_moved(None, CssPoint::new(x, 100.0));
        self.serve();
        assert!(self.drag.is_some(), "a vertical drag leaves the strip");
        if let Some((index, point)) = to {
            self.point_tab_drag(Some((self.windows[index].event_proxy.window(), point)));
        }
        if cancel {
            self.cancel_tab_drag(None);
        } else {
            self.drop_tab(None);
        }
        assert!(self.drag.is_none());
    }

    pub(crate) fn deliver_tab_wake_for_test(&mut self, id: TabId) {
        self.tab_event(id, DesktopEvent::BrowserWake);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insertion_uses_visible_slots_and_both_ends_of_the_strip() {
        let strip = TabStripGeometry::new(960.0, 2, 0.0);
        let insert = |x| insertion(&strip, CssPoint::new(x, 10.0));
        let first = strip.tabs[0];
        assert_eq!(insert(-1.0), None);
        assert_eq!(insert(0.0), Some(0));
        assert_eq!(insert(first.x + first.width * 0.49), Some(0));
        assert_eq!(insert(first.x + first.width * 0.50), Some(1));
        assert_eq!(insert(strip.new_tab.x + 40.0), Some(2));
        assert_eq!(insert(strip.minimize.x), None);
        assert_eq!(
            insertion(&strip, CssPoint::new(1.0, TAB_STRIP_HEIGHT)),
            None
        );

        let scrolled = TabStripGeometry::new(480.0, 8, 2.0 * 112.0);
        assert_eq!(insertion(&scrolled, CssPoint::new(5.0, 5.0)), Some(2));
    }

    #[test]
    fn detaching_tolerates_a_little_vertical_drift() {
        let outside = |x, y| window_chrome::outside_strip(CssPoint::new(x, y), 480.0);
        assert!(!outside(60.0, TAB_STRIP_HEIGHT + 4.0));
        assert!(!outside(65.0, -4.0));
        assert!(outside(60.0, 2.0 * TAB_STRIP_HEIGHT));
        assert!(outside(-100.0, 8.0));
        assert!(outside(600.0, 8.0));
    }
}
