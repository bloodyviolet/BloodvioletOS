//! Committed shared-memory surfaces and their software composition.
use std::{
    io,
    os::unix::fs::FileExt,
    sync::{Arc, Mutex},
};

use super::{
    wl_buffer, wl_callback, wl_surface, xdg_surface, Buffer, Compositor, Rectangle, Resource, Role,
    Weak, IMPLEMENTATION_ERROR,
};

pub(super) const MAX_DEPTH: usize = 32;

#[derive(Default)]
pub(super) struct SurfaceData(pub Mutex<Surface>);

type SurfaceRef = Weak<wl_surface::WlSurface>;
pub(super) type Stack = Vec<Option<Placement>>;

#[derive(Clone)]
pub(super) struct Placement {
    pub surface: SurfaceRef,
    pub position: (i32, i32),
}
type Attachment = Option<(wl_buffer::WlBuffer, Buffer)>;

pub(super) struct Surface {
    pub role: Option<Role>,
    pub was_subsurface: bool,
    pub cursor_role: bool,
    pub child: Option<Child>,
    pub pending: Option<Attachment>,
    pub pending_frames: Vec<wl_callback::WlCallback>,
    pub stack: Stack,
    pub next_stack: Stack,
    cached: Option<Attachment>,
    pub cached_stack: Option<Stack>,
    frames: Vec<wl_callback::WlCallback>,
    image: Option<Arc<Image>>,
}

impl Default for Surface {
    fn default() -> Self {
        Self {
            role: None,
            was_subsurface: false,
            cursor_role: false,
            child: None,
            pending: None,
            pending_frames: Vec::new(),
            stack: vec![None],
            next_stack: vec![None],
            cached: None,
            cached_stack: None,
            frames: Vec::new(),
            image: None,
        }
    }
}

pub(super) struct Child {
    pub parent: SurfaceRef,
    pub sync: bool,
}

struct Image {
    width: usize,
    height: usize,
    has_alpha: bool,
    pixels: Vec<u8>,
}

impl Image {
    fn read(buffer: &Buffer) -> io::Result<Self> {
        let stride = buffer.width * 4;
        let size = stride * buffer.height;
        if size > 64 * 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "shared-memory buffer exceeds 64 MiB",
            ));
        }
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(size).map_err(io::Error::other)?;
        pixels.resize(size, 0);
        for (row, bytes) in pixels.chunks_exact_mut(stride).enumerate() {
            buffer
                .pool
                .file
                .read_exact_at(bytes, (buffer.offset + row * buffer.stride) as u64)?;
        }
        Ok(Self {
            width: buffer.width,
            height: buffer.height,
            has_alpha: buffer.has_alpha,
            pixels,
        })
    }
}

impl Surface {
    fn cache(&mut self) {
        if let Some(pending) = self.pending.take() {
            release(self.cached.replace(pending).flatten());
        }
        self.frames.append(&mut self.pending_frames);
        self.cached_stack = Some(self.next_stack.clone());
    }

    fn apply(&mut self) -> io::Result<()> {
        if let Some(attachment) = self.cached.take() {
            self.image = attachment
                .as_ref()
                .map(|(_, buffer)| Image::read(buffer).map(Arc::new))
                .transpose()?;
            release(attachment);
        }
        if let Some(stack) = self.cached_stack.take() {
            self.stack = stack;
        }
        Ok(())
    }

    pub fn unmap(&mut self) {
        self.image = None;
        release(self.cached.take().flatten());
    }
}

fn release(attachment: Attachment) {
    if let Some((resource, _)) = attachment {
        if resource.is_alive() {
            resource.release();
        }
    }
}

pub(super) fn with_surface<R>(
    surface: &wl_surface::WlSurface,
    apply: impl FnOnce(&mut Surface) -> R,
) -> Option<R> {
    let data = surface.data::<SurfaceData>()?;
    Some(apply(&mut data.0.lock().unwrap()))
}

pub(super) fn parent(surface: &wl_surface::WlSurface) -> Option<wl_surface::WlSurface> {
    with_surface(surface, |state| state.child.as_ref()?.parent.upgrade().ok()).flatten()
}

fn root_and_sync(surface: &wl_surface::WlSurface) -> (wl_surface::WlSurface, bool) {
    let mut root = surface.clone();
    let mut synchronized = false;
    while let Some(child) = with_surface(&root, |state| {
        state
            .child
            .as_ref()
            .map(|child| (child.parent.clone(), child.sync))
    })
    .flatten()
    {
        let Ok(parent) = child.0.upgrade() else { break };
        root = parent;
        synchronized |= child.1;
    }
    (root, synchronized)
}

fn apply_tree(
    surface: &wl_surface::WlSurface,
    inherited_sync: bool,
    depth: usize,
) -> io::Result<()> {
    if depth >= MAX_DEPTH {
        return Err(io::Error::other("surface tree exceeds compositor depth"));
    }
    let Some(stack) = with_surface(surface, |state| {
        state.apply()?;
        Ok::<_, io::Error>(state.stack.clone())
    })
    .transpose()?
    else {
        return Ok(());
    };
    for child in stack
        .into_iter()
        .flatten()
        .filter_map(|child| child.surface.upgrade().ok())
    {
        let sync = with_surface(&child, |state| {
            state.child.as_ref().is_some_and(|child| child.sync)
        })
        .unwrap_or(false);
        if inherited_sync || sync {
            apply_tree(&child, true, depth + 1)?;
        }
    }
    Ok(())
}

struct Layer {
    surface: wl_surface::WlSurface,
    image: Arc<Image>,
    x: i64,
    y: i64,
}

impl Layer {
    fn clip(&self, width: usize, height: usize) -> Option<Rectangle> {
        let x = self.x.max(0);
        let y = self.y.max(0);
        let right = (self.x + self.image.width as i64).min(width as i64);
        let bottom = (self.y + self.image.height as i64).min(height as i64);
        (right > x && bottom > y).then(|| Rectangle {
            x: x as usize,
            y: y as usize,
            width: (right - x) as usize,
            height: (bottom - y) as usize,
        })
    }

    fn draw(&self, pixels: &mut [u8], region: Rectangle, clip: Rectangle) {
        for y in clip.y..clip.y + clip.height {
            let src = ((y as i64 - self.y) as usize * self.image.width
                + (clip.x as i64 - self.x) as usize)
                * 4;
            let dst = ((y - region.y) * region.width + clip.x - region.x) * 4;
            let bytes = clip.width * 4;
            let src = &self.image.pixels[src..src + bytes];
            let dst = &mut pixels[dst..dst + bytes];
            if !self.image.has_alpha {
                dst.copy_from_slice(src);
            } else {
                for (from, to) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                    let inverse = 255 - u16::from(from[3]);
                    for i in 0..3 {
                        to[i] = from[i]
                            .saturating_add(((u16::from(to[i]) * inverse + 127) / 255) as u8);
                    }
                }
            }
        }
    }
}

fn layers(surface: &wl_surface::WlSurface, x: i64, y: i64, depth: usize, output: &mut Vec<Layer>) {
    if depth >= MAX_DEPTH {
        return;
    }
    let Some((image, stack)) = with_surface(surface, |state| {
        Some((state.image.clone()?, state.stack.clone()))
    })
    .flatten() else {
        return;
    };
    for child in stack {
        match child {
            None => output.push(Layer {
                surface: surface.clone(),
                image: image.clone(),
                x,
                y,
            }),
            Some(child) => {
                if let Ok(surface) = child.surface.upgrade() {
                    layers(
                        &surface,
                        x + i64::from(child.position.0),
                        y + i64::from(child.position.1),
                        depth + 1,
                        output,
                    );
                }
            }
        }
    }
}

impl Compositor {
    pub(super) fn commit(&mut self, surface: &wl_surface::WlSurface, data: &SurfaceData) {
        let mut state = data.0.lock().unwrap();
        if let Some(role) = state.role.as_ref() {
            let Some(shell) = role.shell.upgrade().ok() else {
                return;
            };
            let Some(window) = role
                .window
                .as_ref()
                .and_then(|window| window.upgrade().ok())
            else {
                shell.post_error(
                    xdg_surface::Error::NotConstructed,
                    "create a toplevel before committing",
                );
                return;
            };
            if !role.configured {
                if matches!(state.pending, Some(Some(_))) {
                    shell.post_error(
                        xdg_surface::Error::UnconfiguredBuffer,
                        "acknowledge configure before attaching a buffer",
                    );
                    return;
                }
                let role = state.role.as_mut().unwrap();
                if role.serial.is_none() {
                    let serial = self.next_serial;
                    self.next_serial = self.next_serial.wrapping_add(1).max(1);
                    window.configure(0, 0, Vec::new());
                    shell.configure(serial);
                    role.serial = Some(serial);
                }
                state.cache();
                return;
            }
            if matches!(state.pending, Some(None)) {
                let role = state.role.as_mut().unwrap();
                role.configured = false;
                role.serial = None;
            }
        }
        let toplevel = state.role.is_some();
        state.cache();
        drop(state);
        let (root, sync) = root_and_sync(surface);
        if !sync {
            self.apply_and_draw(surface, &root, toplevel);
        }
    }

    pub(super) fn desynchronize(&mut self, surface: &wl_surface::WlSurface) {
        let (root, sync) = root_and_sync(surface);
        if !sync {
            self.apply_and_draw(surface, &root, false);
        }
    }

    fn apply_and_draw(
        &mut self,
        surface: &wl_surface::WlSurface,
        root: &wl_surface::WlSurface,
        take_focus: bool,
    ) {
        let result = apply_tree(surface, false, 0).and_then(|()| {
            if take_focus || self.is_visible(root) {
                self.draw(root)
            } else if self.seat.uses_cursor(surface) {
                self.draw_focused()
            } else {
                Ok(())
            }
        });
        if let Err(error) = result {
            surface.post_error(
                IMPLEMENTATION_ERROR,
                format!("unable to present surface: {error}"),
            );
        }
    }

    fn is_visible(&self, surface: &wl_surface::WlSurface) -> bool {
        self.visible
            .as_ref()
            .is_some_and(|(id, _)| *id == surface.id())
    }

    pub(crate) fn forward_input(&mut self) -> io::Result<()> {
        let mut repaint = false;
        for _ in 0..64 {
            let Some(event) = self.seat.read()? else {
                break;
            };
            let time = self.start.elapsed().as_millis() as u32;
            repaint |= self.seat.event(event, time, &mut self.next_serial);
        }
        if repaint {
            self.draw_focused()?;
        }
        Ok(())
    }

    fn draw_focused(&mut self) -> io::Result<()> {
        if let Some(surface) = self.seat.focused_surface() {
            self.draw(&surface)?;
        }
        Ok(())
    }

    pub(super) fn repaint_focused(&mut self) {
        let _ = self.draw_focused();
    }

    pub(super) fn redraw_parent(&mut self, parent: &wl_surface::WlSurface) {
        let (root, _) = root_and_sync(parent);
        if self.is_visible(&root) {
            let _ = self.draw(&root);
        }
    }

    pub(super) fn surface_destroyed(
        &mut self,
        surface: &wl_surface::WlSurface,
        data: &SurfaceData,
    ) {
        let parent = {
            let mut state = data.0.lock().unwrap();
            state.unmap();
            state
                .child
                .take()
                .and_then(|child| child.parent.upgrade().ok())
        };
        if let Some(parent) = parent {
            self.remove_child(surface, &parent);
        }
        if self.seat.uses_cursor(surface) {
            self.seat.remove_cursor();
            self.repaint_focused();
        }
        self.clear(surface);
    }

    pub(super) fn unmap_toplevel(&mut self, surface: &wl_surface::WlSurface) {
        with_surface(surface, |state| {
            state.unmap();
            if let Some(role) = state.role.as_mut() {
                role.window = None;
                role.configured = false;
                role.serial = None;
            }
        });
        self.clear(surface);
    }

    fn clear(&mut self, surface: &wl_surface::WlSurface) {
        if self.is_visible(surface) {
            let (_, region) = self.visible.take().unwrap();
            self.seat.focus(None, &mut self.next_serial);
            self.clipboard.focus(None);
            let _ = self.framebuffer.clear(region);
        }
    }

    fn draw(&mut self, root: &wl_surface::WlSurface) -> io::Result<()> {
        let Some(image) = with_surface(root, |state| state.image.clone()).flatten() else {
            self.clear(root);
            return Ok(());
        };
        let placement = self.framebuffer.placement(image.width, image.height);
        let mut scene = Vec::new();
        layers(root, placement.x as i64, placement.y as i64, 0, &mut scene);
        let clips: Vec<_> = scene
            .iter()
            .filter_map(|layer| {
                Some((
                    layer,
                    layer.clip(self.framebuffer.width, self.framebuffer.height)?,
                ))
            })
            .collect();
        let bounds = clips
            .iter()
            .map(|(_, clip)| *clip)
            .reduce(|a, b| {
                let x = a.x.min(b.x);
                let y = a.y.min(b.y);
                Rectangle {
                    x,
                    y,
                    width: (a.x + a.width).max(b.x + b.width) - x,
                    height: (a.y + a.height).max(b.y + b.height) - y,
                }
            })
            .unwrap();
        let size = bounds.width * bounds.height * 4;
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(size).map_err(io::Error::other)?;
        pixels.resize(size, 0);
        for (layer, clip) in &clips {
            layer.draw(&mut pixels, bounds, *clip);
        }
        if let Some((_, previous)) = &self.visible {
            if *previous != bounds {
                self.framebuffer.clear(*previous)?;
            }
        }
        self.seat
            .focus(Some((root, placement)), &mut self.next_serial);
        self.clipboard.focus(Some(root));
        use super::seat::Cursor;
        let (cursor, position) = self.seat.cursor();
        match cursor {
            Cursor::Arrow => self.seat.paint_arrow(&mut pixels, bounds),
            Cursor::Hidden => {}
            Cursor::Client { surface, hotspot } => {
                if let Ok(surface) = surface.upgrade() {
                    if let Some(image) =
                        with_surface(&surface, |state| state.image.clone()).flatten()
                    {
                        let layer = Layer {
                            surface,
                            image,
                            x: position.0 as i64 - i64::from(hotspot.0),
                            y: position.1 as i64 - i64::from(hotspot.1),
                        };
                        if let Some(clip) =
                            layer.clip(self.framebuffer.width, self.framebuffer.height)
                        {
                            let x = clip.x.max(bounds.x);
                            let y = clip.y.max(bounds.y);
                            let right = (clip.x + clip.width).min(bounds.x + bounds.width);
                            let bottom = (clip.y + clip.height).min(bounds.y + bounds.height);
                            if right > x && bottom > y {
                                layer.draw(
                                    &mut pixels,
                                    bounds,
                                    Rectangle {
                                        x,
                                        y,
                                        width: right - x,
                                        height: bottom - y,
                                    },
                                );
                            }
                            complete_frames(
                                &layer.surface,
                                self.start.elapsed().as_millis() as u32,
                            );
                        }
                    }
                }
            }
        }
        self.framebuffer.write(bounds, &pixels)?;
        let first = self.visible.is_none();
        self.visible = Some((root.id(), bounds));
        let timestamp = self.start.elapsed().as_millis() as u32;
        for (layer, _) in clips {
            complete_frames(&layer.surface, timestamp);
        }
        if first {
            println!("Wayland window presented");
        }
        Ok(())
    }
}

fn complete_frames(surface: &wl_surface::WlSurface, timestamp: u32) {
    with_surface(surface, |state| {
        for frame in state.frames.drain(..) {
            frame.done(timestamp);
        }
    });
}
