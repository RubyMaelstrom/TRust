//! Client-internal drags on the same connection and seat as the implicit grab.
//! Wayland core wl_data_device.start_drag, wl_data_offer and wl_data_source v3.
//! The source is needed for notification of a release outside our surfaces.

use sctk::reexports::client::protocol::wl_data_device::{self, WlDataDevice};
use sctk::reexports::client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use sctk::reexports::client::protocol::wl_data_offer::{self, WlDataOffer};
use sctk::reexports::client::protocol::wl_data_source::{self, WlDataSource};
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{
    delegate_noop, event_created_child, Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use sctk::shell::WaylandSurface;

use super::seat::WinitPointerDataExt;
use super::state::WinitState;
use super::types::cursor::CustomCursor;
use super::types::xdg_activation::XdgActivationTokenData;
use super::WindowId;
use crate::event::WindowEvent;
use crate::event_loop::AsyncRequestSerial;
use crate::platform::wayland::DragEvent;
use crate::window::CustomCursorSource;

#[derive(Default)]
pub(super) struct Drags {
    // v3 has no destructor. Bind the singleton only on the first drag.
    manager: Option<WlDataDeviceManager>,
    active: Option<Box<Drag>>,
}

struct Drag {
    serial: AsyncRequestSerial,
    origin: WindowId,
    mime: &'static str,
    source: WlDataSource,
    device: WlDataDevice,
    icon: Option<WlSurface>,
    target: Option<WindowId>,
    matching_offer: Option<WlDataOffer>,
    offer: Option<WlDataOffer>,
    accepted: bool,
    dropped: bool,
}

impl Drop for Drag {
    fn drop(&mut self) {
        if let Some(offer) = self.offer.take() {
            offer.destroy();
        }
        self.source.destroy();
        self.device.release();
        if let Some(icon) = self.icon.take() {
            icon.destroy();
        }
    }
}

impl WinitState {
    pub(crate) fn start_internal_drag(
        &mut self,
        origin: WindowId,
        mime: &'static str,
        icon: Option<CustomCursorSource>,
        qh: &QueueHandle<Self>,
    ) -> Option<AsyncRequestSerial> {
        let window = self.windows.get_mut().get(&origin)?.lock().ok()?;
        let pointer = window.pointers.iter().find_map(|pointer| pointer.upgrade())?;
        let data = pointer.pointer().winit_data();
        self.drags.active = None;
        let manager = match &self.drags.manager {
            Some(manager) => manager,
            None => self.drags.manager.insert(self.registry_state.bind_one(qh, 3..=3, ()).ok()?),
        };
        let serial = AsyncRequestSerial::get();
        // xdg-activation-v1: identify the user gesture at its origin. The
        // receiving window may be unfocused or may not exist yet.
        if let Some(activation) = &self.xdg_activation {
            let request = XdgActivationTokenData::Obtain((origin, serial));
            let token = activation.global().get_activation_token(qh, request);
            token.set_serial(data.latest_button_serial(), data.seat());
            token.set_surface(window.window.wl_surface());
            token.commit();
        }
        let device = manager.get_data_device(data.seat(), qh, ());
        let source = manager.create_data_source(qh, ());
        source.offer(mime.to_owned());
        source.set_actions(DndAction::Move);
        let surface = icon.as_ref().map(|_| self.compositor_state.create_surface(qh));
        device.start_drag(
            Some(&source),
            window.window.wl_surface(),
            surface.as_ref(),
            data.latest_button_serial(),
        );
        if let (Some(surface), Some(icon)) = (&surface, icon) {
            let mut pool = self.custom_cursor_pool.lock().unwrap();
            let image = CustomCursor::new(&mut pool, &icon.inner.0);
            if image.buffer.attach_to(surface).is_ok() {
                if surface.version() >= 5 {
                    surface.offset(-image.hotspot_x, -image.hotspot_y);
                }
                if surface.version() >= 4 {
                    surface.damage_buffer(0, 0, image.w, image.h);
                } else {
                    surface.damage(0, 0, image.w, image.h);
                }
                surface.commit();
            }
        }
        self.drags.active = Some(Box::new(Drag {
            serial,
            origin,
            mime,
            source,
            device,
            icon: surface,
            target: None,
            matching_offer: None,
            offer: None,
            accepted: false,
            dropped: false,
        }));
        Some(serial)
    }

    pub(crate) fn cancel_internal_drag(&mut self, serial: AsyncRequestSerial) {
        if self.drags.active.as_ref().is_some_and(|drag| drag.serial == serial) {
            self.drags.active = None;
        }
    }
}

delegate_noop!(WinitState: ignore WlDataDeviceManager);

impl Dispatch<WlDataDevice, ()> for WinitState {
    event_created_child!(WinitState, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ())
    ]);

    fn event(
        state: &mut Self,
        device: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_data_device::Event;
        // This device never reads the clipboard.
        if let Event::Selection { id: Some(offer) } = event {
            offer.destroy();
            return;
        }
        let Some(drag) = state.drags.active.as_mut().filter(|d| d.device == *device) else {
            if let Event::Enter { id: Some(offer), .. } = event {
                offer.destroy();
            }
            return;
        };
        let event = match event {
            Event::Enter { serial, surface, x, y, id: Some(offer) } => {
                if drag.matching_offer.take().as_ref() != Some(&offer) {
                    offer.destroy();
                    return;
                }
                let target = super::make_wid(&surface);
                drag.target = Some(target);
                drag.accepted = false;
                offer.accept(serial, Some(drag.mime.to_owned()));
                offer.set_actions(DndAction::Move, DndAction::Move);
                drag.offer = Some(offer);
                DragEvent::Motion { target: crate::window::WindowId(target), x, y }
            },
            Event::Motion { x, y, .. } => {
                let Some(target) = drag.target else { return };
                DragEvent::Motion { target: crate::window::WindowId(target), x, y }
            },
            Event::Leave => {
                if let Some(offer) = drag.offer.take() {
                    offer.destroy();
                }
                drag.target = None;
                DragEvent::Leave
            },
            Event::Drop => {
                let Some(offer) = drag.offer.take() else { return };
                // wl_data_offer.finish is legal only after a chosen action.
                if drag.accepted {
                    offer.finish();
                }
                offer.destroy();
                drag.dropped = true;
                if drag.accepted { DragEvent::Drop } else { DragEvent::Cancelled }
            },
            _ => return,
        };
        state.events_sink.push_window_event(
            WindowEvent::WaylandDrag { serial: drag.serial, event },
            drag.origin,
        );
    }
}

impl Dispatch<WlDataOffer, ()> for WinitState {
    fn event(
        state: &mut Self,
        offer: &WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(drag) = state.drags.active.as_mut() else { return };
        match event {
            wl_data_offer::Event::Offer { mime_type } if mime_type == drag.mime => {
                drag.matching_offer = Some(offer.clone());
            },
            wl_data_offer::Event::Action { dnd_action } if drag.offer.as_ref() == Some(offer) => {
                drag.accepted = dnd_action == WEnum::Value(DndAction::Move);
            },
            _ => (),
        }
    }
}

impl Dispatch<WlDataSource, ()> for WinitState {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // No serialized data: Send's owned fd closes here without writing.
        if !matches!(event, wl_data_source::Event::Cancelled | wl_data_source::Event::DndFinished) {
            return;
        }
        let Some(drag) = state.drags.active.as_ref().filter(|d| d.source == *source) else {
            return;
        };
        if !drag.dropped {
            state.events_sink.push_window_event(
                WindowEvent::WaylandDrag { serial: drag.serial, event: DragEvent::Cancelled },
                drag.origin,
            );
        }
        state.drags.active = None;
    }
}
