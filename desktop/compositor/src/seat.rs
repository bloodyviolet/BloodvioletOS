//! Deliver foreground hardware input to the focused Wayland client.
use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::OpenOptionsExt,
    },
    sync::atomic::{AtomicU32, Ordering},
};

use crate::{input_device as device, keymap::Keymap};
use wayland_server::protocol::{wl_keyboard, wl_pointer, wl_seat, wl_surface};

use super::{
    scene::with_surface, Client, Compositor, DataInit, Dispatch, DisplayHandle, GlobalDispatch,
    New, Rectangle, Resource, Weak,
};

#[derive(Clone)]
struct Focus {
    surface: Weak<wl_surface::WlSurface>,
    region: Rectangle,
}

#[derive(Default)]
pub(super) struct PointerData(AtomicU32);

pub(super) enum Cursor {
    Arrow,
    Hidden,
    Client {
        surface: Weak<wl_surface::WlSurface>,
        hotspot: (i32, i32),
    },
}

pub(crate) struct Seat {
    source: Option<File>,
    map: Option<Keymap>,
    pointer: bool,
    keyboards: Vec<Weak<wl_keyboard::WlKeyboard>>,
    pointers: Vec<Weak<wl_pointer::WlPointer>>,
    focus: Option<Focus>,
    pointer_focus: Option<Weak<wl_surface::WlSurface>>,
    position: (usize, usize),
    bounds: (usize, usize),
    moved: bool,
    cursor: Cursor,
    pressed: Vec<u32>,
    buttons: u8,
}

impl Seat {
    pub fn open(width: usize, height: usize) -> io::Result<Self> {
        let source = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(device::PATH)
        {
            Ok(file) => Some(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let mut capabilities = 0u32;
        if let Some(file) = &source {
            if unsafe {
                libc::ioctl(
                    file.as_raw_fd(),
                    device::GET_CAPABILITIES,
                    &mut capabilities,
                )
            } < 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        let map = if capabilities & device::KEYBOARD != 0 {
            match Keymap::load() {
                Ok(map) => Some(map),
                Err(error) => {
                    eprintln!("Wayland keyboard unavailable: {error}");
                    None
                }
            }
        } else {
            None
        };
        Ok(Self {
            source,
            map,
            pointer: capabilities & device::POINTER != 0,
            keyboards: Vec::new(),
            pointers: Vec::new(),
            focus: None,
            pointer_focus: None,
            position: (width / 2, height / 2),
            bounds: (width, height),
            moved: false,
            cursor: Cursor::Arrow,
            pressed: Vec::new(),
            buttons: 0,
        })
    }

    pub(super) fn focused_surface(&self) -> Option<wl_surface::WlSurface> {
        self.focus.as_ref()?.surface.upgrade().ok()
    }

    pub fn descriptor(&self) -> RawFd {
        self.source.as_ref().map_or(-1, AsRawFd::as_raw_fd)
    }

    pub fn read(&mut self) -> io::Result<Option<device::InputEvent>> {
        let Some(source) = self.source.as_mut() else {
            return Ok(None);
        };
        let mut bytes = [0; device::EVENT_BYTES];
        match source.read(&mut bytes) {
            Ok(device::EVENT_BYTES) => {
                device::InputEvent::decode(bytes).map(Some).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "unknown foreground input event")
                })
            }
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incomplete foreground input event",
            )),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn focus(
        &mut self,
        target: Option<(&wl_surface::WlSurface, Rectangle)>,
        serials: &mut u32,
    ) {
        let previous = self.focus.take();
        self.focus = target.map(|(surface, region)| Focus {
            surface: surface.downgrade(),
            region,
        });
        let old_surface = previous.as_ref().map(|focus| &focus.surface);
        let new_surface = self.focus.as_ref().map(|focus| &focus.surface);
        if old_surface != new_surface {
            self.keyboards.retain(Weak::is_alive);
            let serial = serial(serials);
            if let Some(surface) = old_surface.and_then(|old| old.upgrade().ok()) {
                for keyboard in matching(&self.keyboards, &surface) {
                    keyboard.leave(serial, &surface);
                }
            }
            if let Some(surface) = new_surface.and_then(|new| new.upgrade().ok()) {
                for keyboard in matching(&self.keyboards, &surface) {
                    self.keyboard_enter(&keyboard, serial, &surface);
                }
            }
        }
        self.position_pointer(serials);
    }

    fn keyboard_enter(
        &self,
        keyboard: &wl_keyboard::WlKeyboard,
        serial: u32,
        surface: &wl_surface::WlSurface,
    ) {
        let keys = self
            .pressed
            .iter()
            .flat_map(|key| key.to_ne_bytes())
            .collect();
        keyboard.enter(serial, surface, keys);
        if let Some(map) = &self.map {
            let [down, latched, locked, group] = map.modifiers();
            keyboard.modifiers(serial, down, latched, locked, group);
        }
    }

    fn pointer_coordinates(&self, region: Rectangle) -> (f64, f64) {
        (
            self.position.0 as f64 - region.x as f64,
            self.position.1 as f64 - region.y as f64,
        )
    }

    fn position_pointer(&mut self, serials: &mut u32) -> bool {
        if !self.pointer {
            return false;
        }
        let over = self.focus.as_ref().filter(|focus| {
            let region = focus.region;
            (region.x..region.x + region.width).contains(&self.position.0)
                && (region.y..region.y + region.height).contains(&self.position.1)
        });
        let target = over.map(|focus| &focus.surface);
        if self.pointer_focus.as_ref() == target {
            return false;
        }
        self.pointers.retain(Weak::is_alive);
        self.cursor = Cursor::Arrow;
        let serial = serial(serials);
        if let Some(previous) = self
            .pointer_focus
            .take()
            .and_then(|surface| surface.upgrade().ok())
        {
            for pointer in matching(&self.pointers, &previous) {
                pointer
                    .data::<PointerData>()
                    .unwrap()
                    .0
                    .store(0, Ordering::Relaxed);
                pointer.leave(serial, &previous);
                pointer_frame(&pointer);
            }
        }
        if let Some(focus) = over {
            if let Ok(surface) = focus.surface.upgrade() {
                let (x, y) = self.pointer_coordinates(focus.region);
                for pointer in matching(&self.pointers, &surface) {
                    enter_pointer(&pointer, serial, &surface, x, y);
                    pointer_frame(&pointer);
                }
            }
            self.pointer_focus = Some(focus.surface.clone());
        }
        true
    }

    pub(super) fn event(
        &mut self,
        event: device::InputEvent,
        time: u32,
        serials: &mut u32,
    ) -> bool {
        match event {
            device::InputEvent::Key { code, pressed } => {
                self.key(u32::from(code), pressed, time, serials);
                false
            }
            device::InputEvent::Pointer { dx, dy, buttons } => {
                self.pointer(dx, dy, buttons, time, serials)
            }
        }
    }

    fn key(&mut self, code: u32, pressed: bool, time: u32, serials: &mut u32) {
        let Some(map) = self.map.as_mut() else { return };
        match (pressed, self.pressed.iter().position(|&key| key == code)) {
            (true, None) => self.pressed.push(code),
            (false, Some(index)) => {
                self.pressed.swap_remove(index);
            }
            _ => return,
        }
        let current = map.modifiers();
        map.key(code, pressed);
        let new = map.modifiers();
        if let Some(surface) = self
            .focus
            .as_ref()
            .and_then(|focus| focus.surface.upgrade().ok())
        {
            let serial = serial(serials);
            let state = if pressed {
                wl_keyboard::KeyState::Pressed
            } else {
                wl_keyboard::KeyState::Released
            };
            for keyboard in matching(&self.keyboards, &surface) {
                keyboard.key(serial, time, code, state);
                if current != new {
                    let [down, latched, locked, group] = new;
                    keyboard.modifiers(serial, down, latched, locked, group);
                }
            }
        }
    }

    fn pointer(&mut self, dx: i32, dy: i32, buttons: u8, time: u32, serials: &mut u32) -> bool {
        if !self.pointer {
            return false;
        }
        let previous = self.position;
        let position = |coordinate: usize, delta: i32, limit: usize| {
            (coordinate as i64 + i64::from(delta)).clamp(0, limit as i64 - 1) as usize
        };
        self.position = (
            position(previous.0, dx, self.bounds.0),
            position(previous.1, dy, self.bounds.1),
        );
        let changed = self.buttons ^ buttons;
        self.buttons = buttons;
        let moved = previous != self.position;
        let entered = self.position_pointer(serials);
        if let (Some(focus), Some(surface)) = (
            &self.focus,
            self.pointer_focus.as_ref().and_then(|p| p.upgrade().ok()),
        ) {
            let (x, y) = self.pointer_coordinates(focus.region);
            for pointer in matching(&self.pointers, &surface) {
                if moved && !entered {
                    pointer.motion(time, x, y);
                }
                for (bit, code) in [0x110, 0x111, 0x112].into_iter().enumerate() {
                    let mask = 1 << bit;
                    if changed & mask != 0 {
                        let state = if buttons & mask != 0 {
                            wl_pointer::ButtonState::Pressed
                        } else {
                            wl_pointer::ButtonState::Released
                        };
                        pointer.button(serial(serials), time, code, state);
                    }
                }
                if (moved && !entered) || changed != 0 {
                    pointer_frame(&pointer);
                }
            }
        }
        self.moved |= moved || changed != 0;
        moved || changed != 0
    }

    pub(super) fn cursor(&self) -> (&Cursor, (usize, usize)) {
        if !self.moved || self.pointer_focus.is_none() {
            (&Cursor::Hidden, self.position)
        } else {
            (&self.cursor, self.position)
        }
    }

    pub(super) fn uses_cursor(&self, surface: &wl_surface::WlSurface) -> bool {
        matches!(&self.cursor, Cursor::Client { surface: cursor, .. } if cursor.id() == surface.id())
    }

    pub(super) fn remove_cursor(&mut self) {
        self.cursor = Cursor::Arrow;
    }

    pub(super) fn paint_arrow(&self, pixels: &mut [u8], region: Rectangle) {
        let (x, y) = self.position;
        for row in 0..14 {
            let right = (row / 2).min((13 - row) * 2);
            for col in 0..=right {
                let (xx, yy) = (x + col, y + row);
                if xx >= region.x
                    && yy >= region.y
                    && xx < region.x + region.width
                    && yy < region.y + region.height
                {
                    let offset = ((yy - region.y) * region.width + (xx - region.x)) * 4;
                    let ink = if col == 0 || col == right { 20 } else { 248 };
                    pixels[offset..offset + 3].fill(ink);
                }
            }
        }
    }
}

fn serial(next: &mut u32) -> u32 {
    let value = *next;
    *next = next.wrapping_add(1).max(1);
    value
}

fn matching<'a, T: Resource + 'a>(
    resources: &'a [Weak<T>],
    surface: &wl_surface::WlSurface,
) -> impl Iterator<Item = T> + 'a {
    let id = surface.id();
    resources
        .iter()
        .filter(move |resource| resource.id().same_client_as(&id))
        .filter_map(|resource| resource.upgrade().ok())
}

fn enter_pointer(
    pointer: &wl_pointer::WlPointer,
    serial: u32,
    surface: &wl_surface::WlSurface,
    x: f64,
    y: f64,
) {
    pointer
        .data::<PointerData>()
        .unwrap()
        .0
        .store(serial, Ordering::Relaxed);
    pointer.enter(serial, surface, x, y);
}

fn pointer_frame(pointer: &wl_pointer::WlPointer) {
    if pointer.version() >= 5 {
        pointer.frame();
    }
}

impl GlobalDispatch<wl_seat::WlSeat, ()> for Compositor {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<wl_seat::WlSeat>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let seat = init.init(resource, ());
        if seat.version() >= 2 {
            seat.name("seat0".into());
        }
        let mut capabilities = wl_seat::Capability::empty();
        if state.seat.map.is_some() {
            capabilities |= wl_seat::Capability::Keyboard;
        }
        if state.seat.pointer {
            capabilities |= wl_seat::Capability::Pointer;
        }
        seat.capabilities(capabilities);
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Compositor {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &wl_seat::WlSeat,
        request: wl_seat::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let seat = &mut state.seat;
        let error = wl_seat::Error::MissingCapability;
        match request {
            wl_seat::Request::GetPointer { id } if seat.pointer => {
                let pointer = init.init(id, PointerData::default());
                seat.pointers.retain(Weak::is_alive);
                seat.pointers.push(pointer.downgrade());
                if let Some(focus) = seat.focus.as_ref() {
                    if let Some(surface) =
                        seat.pointer_focus.as_ref().and_then(|p| p.upgrade().ok())
                    {
                        if surface.id().same_client_as(&pointer.id()) {
                            let (x, y) = seat.pointer_coordinates(focus.region);
                            enter_pointer(&pointer, serial(&mut state.next_serial), &surface, x, y);
                            pointer_frame(&pointer);
                        }
                    }
                }
            }
            wl_seat::Request::GetKeyboard { id } => {
                let Some(map) = seat.map.as_ref() else {
                    init.post_error(id, error, "keyboard unavailable");
                    return;
                };
                let keyboard = init.init(id, ());
                keyboard.keymap(wl_keyboard::KeymapFormat::XkbV1, map.fd(), map.size);
                if keyboard.version() >= 4 {
                    keyboard.repeat_info(25, 500);
                }
                seat.keyboards.retain(Weak::is_alive);
                seat.keyboards.push(keyboard.downgrade());
                if let Some(surface) = seat
                    .focus
                    .as_ref()
                    .and_then(|focus| focus.surface.upgrade().ok())
                {
                    if surface.id().same_client_as(&keyboard.id()) {
                        seat.keyboard_enter(&keyboard, serial(&mut state.next_serial), &surface);
                    }
                }
            }
            wl_seat::Request::GetPointer { id } => {
                init.post_error(id, error, "pointer unavailable")
            }
            wl_seat::Request::GetTouch { id } => init.post_error(id, error, "touch unavailable"),
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Compositor {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &wl_keyboard::WlKeyboard,
        _: wl_keyboard::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<wl_pointer::WlPointer, PointerData> for Compositor {
    fn request(
        state: &mut Self,
        _: &Client,
        pointer: &wl_pointer::WlPointer,
        request: wl_pointer::Request,
        data: &PointerData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let wl_pointer::Request::SetCursor {
            serial,
            surface,
            hotspot_x,
            hotspot_y,
        } = request
        else {
            return;
        };
        if serial == 0
            || serial != data.0.load(Ordering::Relaxed)
            || !state
                .seat
                .pointer_focus
                .as_ref()
                .is_some_and(|focus| focus.id().same_client_as(&pointer.id()))
        {
            return;
        }
        state.seat.cursor = if let Some(surface) = surface {
            let valid = with_surface(&surface, |surface| {
                if surface.role.is_some() || surface.was_subsurface {
                    false
                } else {
                    surface.cursor_role = true;
                    true
                }
            });
            if valid != Some(true) {
                pointer.post_error(wl_pointer::Error::Role, "surface already has another role");
                return;
            }
            Cursor::Client {
                surface: surface.downgrade(),
                hotspot: (hotspot_x, hotspot_y),
            }
        } else {
            Cursor::Hidden
        };
        state.repaint_focused();
    }
}
