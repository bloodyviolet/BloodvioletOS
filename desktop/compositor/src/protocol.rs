//! A single-window Wayland compositor with shared-memory buffers and xdg-shell roles.
use std::{
    fs::File,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Instant,
};
use wayland_protocols::xdg::shell::server::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_server::{
    backend::{ClientId, ObjectId},
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_output, wl_region, wl_shm, wl_shm_pool,
        wl_subcompositor, wl_surface,
    },
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak,
};

use crate::framebuffer::{Framebuffer, Rectangle};

#[path = "scene.rs"]
mod scene;
#[path = "subsurface.rs"]
mod subsurface;

#[path = "clipboard.rs"]
mod clipboard;
#[path = "seat.rs"]
mod seat;

use clipboard::Clipboard;
use scene::SurfaceData;
pub(crate) use seat::Seat;

const IMPLEMENTATION_ERROR: u32 = 3; // wl_display.error.implementation

pub(crate) struct Compositor {
    framebuffer: Framebuffer,
    pub(crate) seat: Seat,
    clipboard: Clipboard,
    start: Instant,
    next_serial: u32,
    visible: Option<(ObjectId, Rectangle)>,
}

impl Compositor {
    pub fn new(
        framebuffer: Framebuffer,
        seat: Seat,
        handle: DisplayHandle,
        start: Instant,
    ) -> Self {
        Self {
            framebuffer,
            seat,
            clipboard: Clipboard::new(handle),
            start,
            next_serial: 1,
            visible: None,
        }
    }
}

struct Role {
    shell: Weak<xdg_surface::XdgSurface>,
    window: Option<Weak<xdg_toplevel::XdgToplevel>>,
    serial: Option<u32>,
    configured: bool,
}

struct ShellSurface(wl_surface::WlSurface);

struct Pool {
    file: File,
    size: AtomicUsize,
}

#[derive(Clone)]
struct Buffer {
    pool: Arc<Pool>,
    width: usize,
    height: usize,
    offset: usize,
    stride: usize,
    has_alpha: bool,
}

macro_rules! global {
    ($interface:path $(, $event:ident($format:expr))*) => {
        impl GlobalDispatch<$interface, ()> for Compositor {
            fn bind(
                _: &mut Self, _: &DisplayHandle, _: &Client, resource: New<$interface>,
                _: &(), init: &mut DataInit<'_, Self>,
            ) {
                let _object = init.init(resource, ());
                $(_object.$event($format);)*
            }
        }
    };
}

global!(wl_compositor::WlCompositor);
global!(wl_subcompositor::WlSubcompositor);
global!(xdg_wm_base::XdgWmBase);
global!(
    wl_shm::WlShm,
    format(wl_shm::Format::Argb8888),
    format(wl_shm::Format::Xrgb8888)
);

impl GlobalDispatch<wl_output::WlOutput, ()> for Compositor {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<wl_output::WlOutput>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let output = init.init(resource, ());
        output.geometry(
            0,
            0,
            0,
            0,
            wl_output::Subpixel::Unknown,
            "BloodvioletOS".into(),
            "Live framebuffer".into(),
            wl_output::Transform::Normal,
        );
        output.mode(
            wl_output::Mode::Current,
            state.framebuffer.width as i32,
            state.framebuffer.height as i32,
            0,
        );
        if output.version() >= 2 {
            output.scale(1);
            output.done();
        }
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for Compositor {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &wl_compositor::WlCompositor,
        request: wl_compositor::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_compositor::Request::CreateSurface { id } => {
                init.init(id, SurfaceData::default());
            }
            wl_compositor::Request::CreateRegion { id } => {
                init.init(id, ());
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, SurfaceData> for Compositor {
    fn request(
        state: &mut Self,
        _: &Client,
        surface: &wl_surface::WlSurface,
        request: wl_surface::Request,
        data: &SurfaceData,
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        use wl_surface::Request;
        match request {
            Request::Attach {
                buffer: Some(buffer),
                x,
                y,
            } => {
                if x != 0 || y != 0 {
                    surface.post_error(IMPLEMENTATION_ERROR, "surface offsets are unsupported");
                } else if let Some(data_buffer) = buffer.data::<Buffer>().cloned() {
                    data.0.lock().unwrap().pending = Some(Some((buffer, data_buffer)));
                } else {
                    surface.post_error(IMPLEMENTATION_ERROR, "expected a shared-memory buffer");
                }
            }
            Request::Attach { buffer: None, .. } => data.0.lock().unwrap().pending = Some(None),
            Request::Frame { callback } => data
                .0
                .lock()
                .unwrap()
                .pending_frames
                .push(init.init(callback, ())),
            Request::Commit => state.commit(surface, data),
            Request::SetBufferScale { scale } if scale != 1 => {
                surface.post_error(
                    wl_surface::Error::InvalidScale,
                    "only buffer scale 1 is supported",
                );
            }
            Request::SetBufferTransform { transform }
                if transform != WEnum::Value(wl_output::Transform::Normal) =>
            {
                surface.post_error(
                    wl_surface::Error::InvalidTransform,
                    "only the normal transform is supported",
                );
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _: ClientId,
        surface: &wl_surface::WlSurface,
        data: &SurfaceData,
    ) {
        state.surface_destroyed(surface, data);
    }
}

impl Dispatch<wl_shm::WlShm, ()> for Compositor {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &wl_shm::WlShm,
        request: wl_shm::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let wl_shm::Request::CreatePool { id, fd, size } = request {
            let file = File::from(fd);
            if size <= 0
                || file
                    .metadata()
                    .map_or(true, |info| info.len() < size as u64)
            {
                init.post_error(
                    id,
                    wl_shm::Error::InvalidFd,
                    "pool exceeds the backing file",
                );
            } else {
                init.init(
                    id,
                    Arc::new(Pool {
                        file,
                        size: AtomicUsize::new(size as usize),
                    }),
                );
            }
        }
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, Arc<Pool>> for Compositor {
    fn request(
        _: &mut Self,
        _: &Client,
        pool: &wl_shm_pool::WlShmPool,
        request: wl_shm_pool::Request,
        data: &Arc<Pool>,
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        use wl_shm_pool::Request;
        match request {
            Request::CreateBuffer {
                id,
                offset,
                width,
                height,
                stride,
                format,
            } => {
                if !matches!(
                    format,
                    WEnum::Value(wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888)
                ) {
                    init.post_error(
                        id,
                        wl_shm::Error::InvalidFormat,
                        "expected ARGB8888 or XRGB8888",
                    );
                    return;
                }
                let end = (stride as usize)
                    .checked_mul(height as usize)
                    .and_then(|size| size.checked_add(offset as usize));
                if width <= 0
                    || height <= 0
                    || offset < 0
                    || stride <= 0
                    || stride % 4 != 0
                    || (width as usize).saturating_mul(4) > stride as usize
                    || end.is_none_or(|end| end > data.size.load(Ordering::Relaxed))
                {
                    init.post_error(id, wl_shm::Error::InvalidStride, "buffer exceeds the pool");
                    return;
                }
                init.init(
                    id,
                    Buffer {
                        pool: Arc::clone(data),
                        width: width as usize,
                        height: height as usize,
                        offset: offset as usize,
                        stride: stride as usize,
                        has_alpha: format == WEnum::Value(wl_shm::Format::Argb8888),
                    },
                );
            }
            Request::Resize { size } => {
                if size <= 0
                    || (size as usize) < data.size.load(Ordering::Relaxed)
                    || data
                        .file
                        .metadata()
                        .map_or(true, |info| info.len() < size as u64)
                {
                    pool.post_error(
                        wl_shm::Error::InvalidFd,
                        "pool resize exceeds the backing file or shrinks the pool",
                    );
                } else {
                    data.size.store(size as usize, Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Compositor {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &xdg_wm_base::XdgWmBase,
        request: xdg_wm_base::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let xdg_wm_base::Request::GetXdgSurface { id, surface } = request {
            let surface_data = surface.data::<SurfaceData>().unwrap();
            let mut state = surface_data.0.lock().unwrap();
            if state.role.is_some()
                || state.was_subsurface
                || state.cursor_role
                || matches!(state.pending, Some(Some(_)))
            {
                init.post_error(
                    id,
                    xdg_wm_base::Error::Role,
                    "surface already has a role or a buffer",
                );
                return;
            }
            let shell = init.init(id, ShellSurface(surface.clone()));
            state.role = Some(Role {
                shell: shell.downgrade(),
                window: None,
                serial: None,
                configured: false,
            });
        } else if let xdg_wm_base::Request::CreatePositioner { id } = request {
            init.post_error(
                id,
                xdg_wm_base::Error::InvalidPositioner,
                "popup positioning is unsupported",
            );
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ShellSurface> for Compositor {
    fn request(
        _: &mut Self,
        _: &Client,
        shell: &xdg_surface::XdgSurface,
        request: xdg_surface::Request,
        data: &ShellSurface,
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        use xdg_surface::Request;
        let Some(surface) = data.0.data::<SurfaceData>() else {
            return;
        };
        let mut state = surface.0.lock().unwrap();
        let Some(role) = state.role.as_mut() else {
            return;
        };
        match request {
            Request::GetToplevel { id } => {
                if role.window.is_some() {
                    init.post_error(
                        id,
                        xdg_surface::Error::AlreadyConstructed,
                        "surface already has a role",
                    );
                } else {
                    let window = init.init(id, ShellSurface(data.0.clone()));
                    role.window = Some(window.downgrade());
                }
            }
            Request::GetPopup { id, .. } => {
                init.post_error(
                    id,
                    xdg_wm_base::Error::InvalidPopupParent,
                    "popups are unsupported",
                );
            }
            Request::AckConfigure { serial } => {
                if role.serial == Some(serial) {
                    role.serial = None;
                    role.configured = true;
                } else {
                    shell.post_error(
                        xdg_surface::Error::InvalidSerial,
                        "configure serial is not outstanding",
                    );
                }
            }
            Request::SetWindowGeometry { width, height, .. } if width <= 0 || height <= 0 => {
                shell.post_error(
                    xdg_surface::Error::InvalidSize,
                    "window geometry must have positive dimensions",
                );
            }
            Request::Destroy
                if role
                    .window
                    .as_ref()
                    .is_some_and(|window| window.upgrade().is_ok()) =>
            {
                shell.post_error(
                    xdg_surface::Error::DefunctRoleObject,
                    "destroy the toplevel before its surface",
                );
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ShellSurface> for Compositor {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &xdg_toplevel::XdgToplevel,
        _: xdg_toplevel::Request,
        _: &ShellSurface,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(
        state: &mut Self,
        _: ClientId,
        _: &xdg_toplevel::XdgToplevel,
        data: &ShellSurface,
    ) {
        state.unmap_toplevel(&data.0);
    }
}

macro_rules! ignore_requests {
    ($object:path, $request:path, $data:ty) => {
        impl Dispatch<$object, $data> for Compositor {
            fn request(
                _: &mut Self,
                _: &Client,
                _: &$object,
                _: $request,
                _: &$data,
                _: &DisplayHandle,
                _: &mut DataInit<'_, Self>,
            ) {
            }
        }
    };
}

ignore_requests!(wl_buffer::WlBuffer, wl_buffer::Request, Buffer);
ignore_requests!(wl_callback::WlCallback, wl_callback::Request, ());
ignore_requests!(wl_region::WlRegion, wl_region::Request, ());
ignore_requests!(wl_output::WlOutput, wl_output::Request, ());
