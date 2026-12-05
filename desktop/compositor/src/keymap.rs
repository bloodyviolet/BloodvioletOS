//! XKB keymap and modifier state for the Wayland keyboard.
use std::{
    ffi::{c_void, CStr},
    fs::File,
    io::{self, Write},
    os::fd::{AsFd, BorrowedFd, FromRawFd},
    ptr::{self, NonNull},
};

#[link(name = "libxkbcommon.so.0", kind = "dylib", modifiers = "+verbatim")]
extern "C" {
    fn xkb_context_new(flags: u32) -> *mut c_void;
    fn xkb_context_unref(context: *mut c_void);
    fn xkb_keymap_new_from_names(
        context: *mut c_void,
        names: *const c_void,
        flags: u32,
    ) -> *mut c_void;
    fn xkb_keymap_unref(map: *mut c_void);
    fn xkb_keymap_get_as_string(map: *mut c_void, format: u32) -> *mut libc::c_char;
    fn xkb_state_new(map: *mut c_void) -> *mut c_void;
    fn xkb_state_unref(state: *mut c_void);
    fn xkb_state_update_key(state: *mut c_void, key: u32, direction: u32) -> u32;
    fn xkb_state_serialize_mods(state: *mut c_void, components: u32) -> u32;
    fn xkb_state_serialize_layout(state: *mut c_void, components: u32) -> u32;
}

pub(crate) struct Keymap {
    state: NonNull<c_void>,
    file: File,
    pub size: u32,
}

impl Keymap {
    pub fn load() -> io::Result<Self> {
        let error = || io::Error::other("unable to initialize XKB");
        // The context is used only to compile the default rules and layout.
        let (state, text) = unsafe {
            let context = NonNull::new(xkb_context_new(0)).ok_or_else(error)?;
            let map = NonNull::new(xkb_keymap_new_from_names(context.as_ptr(), ptr::null(), 0));
            xkb_context_unref(context.as_ptr());
            let map = map.ok_or_else(error)?;
            let state = NonNull::new(xkb_state_new(map.as_ptr()));
            let text = NonNull::new(xkb_keymap_get_as_string(map.as_ptr(), 1));
            xkb_keymap_unref(map.as_ptr());
            (state, text)
        };
        let text = text.map(|text| {
            let bytes = unsafe { CStr::from_ptr(text.as_ptr()).to_bytes_with_nul().to_vec() };
            unsafe { libc::free(text.as_ptr().cast()) };
            bytes
        });
        let state = state.ok_or_else(error)?;
        let result = (|| {
            let text = text.ok_or_else(error)?;
            let size = u32::try_from(text.len()).map_err(io::Error::other)?;
            let fd = unsafe { libc::memfd_create(c"bloodviolet-xkb".as_ptr(), libc::MFD_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut file = unsafe { File::from_raw_fd(fd) };
            file.write_all(&text)?;
            Ok(Self { state, file, size })
        })();
        if result.is_err() {
            unsafe { xkb_state_unref(state.as_ptr()) };
        }
        result
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }

    pub fn key(&mut self, code: u32, pressed: bool) {
        // XKB keycodes are offset by eight from the evdev codes used on Wayland.
        unsafe { xkb_state_update_key(self.state.as_ptr(), code + 8, u32::from(pressed)) };
    }

    pub fn modifiers(&self) -> [u32; 4] {
        let state = self.state.as_ptr();
        unsafe {
            [
                xkb_state_serialize_mods(state, 1 << 0),   // depressed
                xkb_state_serialize_mods(state, 1 << 1),   // latched
                xkb_state_serialize_mods(state, 1 << 2),   // locked
                xkb_state_serialize_layout(state, 1 << 7), // effective
            ]
        }
    }
}

impl Drop for Keymap {
    fn drop(&mut self) {
        unsafe { xkb_state_unref(self.state.as_ptr()) };
    }
}
