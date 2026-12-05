mod framebuffer;
#[path = "../../../common/desktop_input.rs"]
mod input_device;
mod keymap;
mod protocol;

use std::{
    env, fs, io,
    os::{
        fd::{AsFd, AsRawFd, RawFd},
        unix::net::UnixListener,
    },
    path::PathBuf,
    process::{Child, Command, ExitCode, ExitStatus},
    sync::Arc,
    time::Instant,
};

use framebuffer::Framebuffer;
use protocol::{Compositor, Seat};
use wayland_protocols::xdg::shell::server::xdg_wm_base;
use wayland_server::{
    backend::ClientData,
    protocol::{
        wl_compositor, wl_data_device_manager, wl_output, wl_seat, wl_shm, wl_subcompositor,
    },
    Display, DisplayHandle,
};

struct Listener {
    socket: UnixListener,
    path: PathBuf,
}

impl Listener {
    fn bind(path: PathBuf) -> io::Result<Self> {
        let socket = UnixListener::bind(&path)?;
        let listener = Self { socket, path };
        listener.socket.set_nonblocking(true)?;
        Ok(listener)
    }

    fn accept(&self, handle: &mut DisplayHandle) -> Result<(), Box<dyn std::error::Error>> {
        loop {
            match self.socket.accept() {
                Ok((stream, _)) => {
                    handle.insert_client(stream, Arc::new(ClientState))?;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct ClientState;
impl ClientData for ClientState {}

fn poll(
    listener: &Listener,
    display: &Display<Compositor>,
    input: RawFd,
    timeout: i32,
) -> io::Result<()> {
    let mut descriptors = [
        libc::pollfd {
            fd: listener.socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: display.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: input,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    if unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, timeout) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(status) => {
            eprintln!("Wayland application ended with {status}");
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("bloodviolet-compositor: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitStatus, Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let path = PathBuf::from(args.next().ok_or("expected a Wayland socket path")?);
    if !path.is_absolute() {
        return Err("the Wayland socket path must be absolute".into());
    }
    let program = args.next().ok_or("expected a native application path")?;
    let framebuffer = Framebuffer::open().map_err(|error| format!("open framebuffer: {error}"))?;
    let mut display =
        Display::<Compositor>::new().map_err(|error| format!("create Wayland display: {error}"))?;
    let mut handle = display.handle();
    handle.create_global::<Compositor, wl_compositor::WlCompositor, _>(4, ());
    handle.create_global::<Compositor, wl_shm::WlShm, _>(1, ());
    handle.create_global::<Compositor, wl_subcompositor::WlSubcompositor, _>(1, ());
    handle.create_global::<Compositor, wl_output::WlOutput, _>(2, ());
    handle.create_global::<Compositor, wl_data_device_manager::WlDataDeviceManager, _>(1, ());
    handle.create_global::<Compositor, wl_seat::WlSeat, _>(5, ());
    handle.create_global::<Compositor, xdg_wm_base::XdgWmBase, _>(1, ());
    let listener =
        Listener::bind(path).map_err(|error| format!("bind Wayland listener: {error}"))?;

    let seat = Seat::open(framebuffer.width, framebuffer.height)?;
    let mut child = Command::new(program)
        .args(args)
        .env("WAYLAND_DISPLAY", &listener.path)
        .env("XDG_RUNTIME_DIR", listener.path.parent().unwrap())
        .env("XDG_SESSION_TYPE", "wayland")
        .env("GDK_BACKEND", "wayland")
        .env("MOZ_ENABLE_WAYLAND", "1")
        .spawn()
        .map_err(|error| format!("launch native application: {error}"))?;
    let mut state = Compositor::new(framebuffer, seat, handle.clone(), Instant::now());
    let result = serve(&listener, &mut display, &mut handle, &mut state, &mut child);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn serve(
    listener: &Listener,
    display: &mut Display<Compositor>,
    handle: &mut DisplayHandle,
    state: &mut Compositor,
    child: &mut Child,
) -> Result<ExitStatus, Box<dyn std::error::Error>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        poll(listener, display, state.seat.descriptor(), 50)?;
        listener.accept(handle)?;
        display.dispatch_clients(state)?;
        state.forward_input()?;
        display.flush_clients()?;
    }
}
