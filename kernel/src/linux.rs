//! Linux ABI services for native x86-64 ELF applications.
use core::{ptr, str};

use crate::{
    clock,
    cpu::{self, Abi},
    input::{device as inputdev, Foreground},
    media::Media,
    memory::{self, Memory, Protection, PAGE},
    native,
    network::Network,
};

#[path = "linux_archive_cache.rs"]
mod archive_cache;
#[path = "linux_archive_dir.rs"]
mod archive_dir;
#[path = "linux_event.rs"]
mod event;
#[path = "linux_epoll.rs"]
mod epoll;
#[path = "linux_local.rs"]
mod local;
#[path = "linux_locks.rs"]
mod locks;
#[path = "linux_memfile.rs"]
mod memfile;
#[path = "linux_net.rs"]
mod net;
#[path = "linux_unix.rs"]
mod unix;
#[path = "linux_session.rs"]
pub(crate) mod session;
#[path = "linux_system.rs"]
pub(crate) mod system;

const MMAP_BASE: usize = 0x6000_0000_0000;
const MMAP_LENGTH: usize = 1 << 40;
const MMAP_END: usize = MMAP_BASE + MMAP_LENGTH;
pub const APP_END: usize = MMAP_BASE;
const FILES: usize = 256;
pub const MAX_CHILDREN: usize = 16;
const OPEN_OBJECTS: usize = 1024;
pub const SESSION_PID: u32 = 1;
pub const SESSION_UID: u32 = 1000;
const NOFILE: u64 = FILES as u64;
const NONBLOCK: u64 = 0x800;
const CLOEXEC: u64 = 0x80000;
const AT_FDCWD: u64 = -100i64 as u64;
const APP_DIR: &str = "/span/apps";
const DEV_NULL: &str = "/dev/null";
const SELF_FD: &str = "/proc/self/fd/";
const NULL_INODE: u64 = u64::MAX - 1;
const SELF_EXE: &str = "/proc/self/exe";
const STACK_MAP_FORMAT: &[u8; 56] = b"000000000000-000000000000 rw-p 00000000 00:00 0 [stack]\n";
const STACK_MAP: [u8; STACK_MAP_FORMAT.len()] = stack_map();

const fn stack_map() -> [u8; STACK_MAP_FORMAT.len()] {
    let mut line = *STACK_MAP_FORMAT;
    let bottom = memory::STACK_TOP - memory::STACK_BYTES;
    let hex = b"0123456789abcdef";
    let mut i = 0;
    while i < 12 {
        let shift = (11 - i) * 4;
        line[i] = hex[(bottom >> shift) & 15];
        line[13 + i] = hex[(memory::STACK_TOP >> shift) & 15];
        i += 1;
    }
    line
}

const NO_ENTRY: u64 = 2;
const ARG_LIST_TOO_LONG: u64 = 7;
const EXEC_FORMAT: u64 = 8;
const BAD_FD: u64 = 9;
const AGAIN: u64 = 11;
const NO_MEMORY: u64 = 12;
const ACCESS: u64 = 13;
pub(crate) const FAULT: u64 = 14;
pub(crate) const INVALID: u64 = 22;
const TOO_MANY_OPEN_OBJECTS: u64 = 23;
const TOO_MANY_FILES: u64 = 24;
const NO_SYSCALL: u64 = 38;

pub(crate) type Syscall = Result<u64, u64>;

#[derive(Clone, Copy)]
struct File<'a> {
    bytes: &'a [u8],
    offset: usize,
    inode: u64,
    nonblocking: bool,
}

#[derive(Clone, Copy)]
enum Object<'a> {
    File(File<'a>),
    Directory(archive_dir::Directory<'a>),
    Session(SessionFile),
    MemoryFile(MemoryFile),
    Tcp(usize),
    Udp(usize),
    Local(local::Endpoint),
    Unix(unix::Socket),
    Pipe(local::Endpoint, bool), // Direction is writable when true.
    Event(event::Event),
    Epoll(epoll::Handle),
    Null { mode: u64, nonblocking: bool },
    Input { nonblocking: bool },
    Framebuffer { offset: usize, mode: u64, nonblocking: bool },
    Console { output: bool, nonblocking: bool },
}

#[derive(Clone, Copy)]
struct SessionFile {
    index: usize,
    offset: usize,
    flags: u64,
}

#[derive(Clone, Copy)]
struct MemoryFile {
    index: usize,
    offset: usize,
    nonblocking: bool,
    mode: u64,
}

#[derive(Clone, Copy)]
struct OpenObject<'a> {
    object: Object<'a>,
    references: usize,
    descriptors: usize,
    generation: u64,
}

#[derive(Clone, Copy)]
struct Descriptor {
    object: usize,
    cloexec: bool,
}

type DescriptorTable = [Option<Descriptor>; FILES];

struct Io<'a, 'n, 'buf> {
    objects: [Option<OpenObject<'a>>; OPEN_OBJECTS],
    streams: net::Streams<'n, 'buf>,
    resolv_conf: &'a [u8],
    foreground: Option<Foreground<'a>>,
    archive_cache: archive_cache::Cache<'a>,
    local: local::Local,
    unix: unix::Queues,
    memfiles: memfile::Files,
    locks: locks::Table,
    epolls: epoll::Sets,
    inflight: usize,
    collect_rights: bool,
    next_generation: u64,
    session: &'a mut session::Session,
}

impl<'a> Io<'a, '_, '_> {
    fn scanout(&self) -> Option<crate::screen::Scanout> {
        self.foreground.as_ref().map(|device| device.scanout)
    }

    fn require_open_slots(&self, count: usize) -> Result<(), u64> {
        let free = self.objects.iter().filter(|slot| slot.is_none());
        if free.take(count).count() == count {
            Ok(())
        } else {
            Err(TOO_MANY_OPEN_OBJECTS)
        }
    }

    fn open_object(&mut self, object: Object<'a>, cloexec: bool) -> Descriptor {
        // The caller checks capacity before performing any side effects.
        let slot = self.objects.iter().position(Option::is_none).unwrap();
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        self.objects[slot] = Some(OpenObject {
            object,
            references: 1,
            descriptors: 1,
            generation,
        });
        Descriptor { object: slot, cloexec }
    }

    fn retain(&mut self, descriptor: Descriptor) {
        let object = self.objects[descriptor.object].as_mut().unwrap();
        object.references += 1;
        object.descriptors += 1;
    }

    fn close_owned(&mut self, descriptor: Descriptor, owner: u32) {
        let file = match self.objects[descriptor.object].unwrap().object {
            Object::Session(file) => Some(locks::File::Session(file.index)),
            Object::File(file) => Some(locks::File::Archive(file.inode)),
            _ => None,
        };
        if let Some(file) = file {
            self.locks.close(owner, file);
        }
        self.release(descriptor);
    }

    fn release(&mut self, descriptor: Descriptor) {
        let object = self.objects[descriptor.object].as_mut().unwrap();
        object.descriptors -= 1;
        self.collect_rights |= object.descriptors == 0 && self.inflight != 0;
        self.release_reference(descriptor.object);
    }

    fn retain_rights(&mut self, rights: local::Rights) {
        self.inflight += rights.len;
        for slot in rights.iter() {
            self.objects[slot].as_mut().unwrap().references += 1;
        }
    }

    fn release_rights(&mut self, rights: local::Rights) {
        self.inflight -= rights.len;
        self.collect_rights |= rights.len != 0 && self.inflight != 0;
        for slot in rights.iter() {
            self.release_reference(slot);
        }
    }

    fn release_reference(&mut self, index: usize) {
        let slot = &mut self.objects[index];
        let object = slot.as_mut().unwrap();
        object.references -= 1;
        if object.references == 0 {
            self.epolls.remove_object(index);
            match slot.take().unwrap().object {
                Object::Tcp(index) => self.streams.close(index),
                Object::Udp(index) => self.streams.close_datagram(index),
                Object::Local(endpoint) | Object::Pipe(endpoint, _) => {
                    for rights in self.local.close(endpoint) {
                        self.release_rights(rights);
                    }
                }
                Object::Unix(socket) => {
                    if let Some(node) = socket.node {
                        while let Some(pending) = self.unix.pop(node) {
                            self.release_reference(pending);
                        }
                        self.session.close(node);
                    }
                }
                Object::MemoryFile(file) => self.memfiles.close(file.index),
                Object::Session(file) => self.session.close(file.index),
                Object::Epoll(handle) => self.epolls.close(handle),
                _ => (),
            }
        }
    }

    fn collect_cycles(&mut self) {
        if !core::mem::take(&mut self.collect_rights) || self.inflight == 0 {
            return;
        }
        // Socket receive queues can hold other Unix sockets, including their
        // own ends. Only descriptors and queues reachable from them are roots.
        let mut reachable = [false; OPEN_OBJECTS];
        for (marked, entry) in reachable.iter_mut().zip(&self.objects) {
            *marked = entry.is_some_and(|entry| entry.descriptors != 0);
        }
        loop {
            let mut changed = false;
            for (index, entry) in self.objects.iter().enumerate() {
                if !reachable[index] {
                    continue;
                }
                let mut mark = |target: usize| {
                    changed |= !reachable[target];
                    reachable[target] = true;
                };
                match entry.map(|entry| entry.object) {
                    Some(Object::Local(endpoint)) => self.local.queued_rights(endpoint).for_each(mark),
                    Some(Object::Unix(socket)) => {
                        for &target in socket.pending(&self.unix) {
                            mark(usize::from(target));
                        }
                    }
                    _ => {}
                }
            }
            if !changed {
                break;
            }
        }
        for (index, marked) in reachable.into_iter().enumerate() {
            if marked {
                continue;
            }
            if let Some(OpenObject { object: Object::Local(endpoint), .. }) = self.objects[index] {
                for rights in self.local.drain_rights(endpoint) {
                    self.release_rights(rights);
                }
            }
        }
        self.collect_rights = false;
    }

    fn readiness(
        streams: &mut net::Streams<'_, '_>,
        local: &local::Local,
        unix: &unix::Queues,
        foreground: &mut Option<Foreground<'_>>,
        object: Object<'_>,
        events: u16,
    ) -> u16 {
        match object {
            Object::Local(endpoint) => local.readiness(endpoint, events),
            Object::Unix(socket) => if socket.pending(unix).is_empty() { 0 } else { events & net::IN },
            Object::Tcp(index) => streams.readiness(index, events),
            Object::Udp(index) => streams.datagram_readiness(index, events),
            Object::File(_) | Object::Directory(_) => events & net::IN,
            Object::Session(_) | Object::MemoryFile(_) | Object::Null { .. } => {
                events & (net::IN | net::OUT)
            }
            Object::Pipe(endpoint, writing) => local.pipe_readiness(endpoint, writing, events),
            Object::Event(event) => event.readiness(events),
            Object::Input { .. } if events & net::IN != 0 => {
                if foreground.as_mut().is_some_and(|device| device.ready()) {
                    net::IN
                } else {
                    0
                }
            }
            Object::Input { .. } => 0,
            Object::Framebuffer { .. } | Object::Console { output: true, .. } => events & net::OUT,
            Object::Console { output: false, .. } | Object::Epoll(_) => 0,
        }
    }

    fn refresh_epoll(&mut self) {
        self.epolls.refresh(|slot, events| {
            let entry = self.objects[slot].unwrap();
            Self::readiness(&mut self.streams, &self.local, &self.unix, &mut self.foreground, entry.object, events)
        });
    }
}

struct Vm {
    memory: Memory,
    heap: usize,
    brk: usize,
    mmap_cursor: usize,
}

impl Vm {
    fn new(memory: Memory, heap: usize) -> Self {
        Self {
            memory,
            heap,
            brk: heap,
            mmap_cursor: MMAP_BASE,
        }
    }
}

struct Process<'a> {
    parent: u32,
    vm: Option<Vm>,
    executable: crate::media::File<'a>,
    descriptors: DescriptorTable,
    nofile: [u64; 2],
}

struct Access<'a, 'run, 'n, 'buf> {
    process: &'run mut Process<'a>,
    shared_vm: Option<&'run mut Vm>,
    media: Option<&'a Media<'a>>,
    io: &'run mut Io<'a, 'n, 'buf>,
}

struct Run<'a, 'n, 'buf> {
    parent: Process<'a>,
    children: [Option<(u32, Process<'a>)>; MAX_CHILDREN],
    media: Option<&'a Media<'a>>,
    io: Io<'a, 'n, 'buf>,
}

impl<'a, 'n, 'buf> Run<'a, 'n, 'buf> {
    fn access(&mut self, pid: u32) -> Access<'a, '_, 'n, 'buf> {
        let (process, shared_vm) = if pid == SESSION_PID {
            (&mut self.parent, None)
        } else {
            let (_, child) = self.children.iter_mut().flatten().find(|(id, _)| *id == pid).unwrap();
            (child, self.parent.vm.as_mut())
        };
        Access {
            process,
            shared_vm,
            media: self.media,
            io: &mut self.io,
        }
    }

    fn process(&self, pid: u32) -> &Process<'a> {
        if pid == SESSION_PID {
            &self.parent
        } else {
            &self.children.iter().flatten().find(|(id, _)| *id == pid).unwrap().1
        }
    }

    fn release(&mut self, process: Process<'a>) {
        for descriptor in process.descriptors.into_iter().flatten() {
            self.io.release(descriptor);
        }
        self.io.collect_cycles();
    }
}

impl Drop for Run<'_, '_, '_> {
    fn drop(&mut self) {
        for index in 0..MAX_CHILDREN {
            if let Some((_, child)) = self.children[index].take() {
                self.release(child);
            }
        }
        for descriptor in self.parent.descriptors.iter_mut().filter_map(Option::take) {
            self.io.release(descriptor);
        }
        self.io.collect_cycles();
    }
}

// Only user traps on the bootstrap CPU use the active run. It lives on the
// calling kernel stack while cpu::run is executing Linux userspace.
static mut ACTIVE: *mut () = ptr::null_mut();
static mut ACTIVE_PID: u32 = SESSION_PID;
static mut SESSION: session::Session = session::Session::new();

pub fn session_preview(path: &str, bytes: &mut [u8]) -> crate::bytes::Result<usize> {
    // The shell calls this after userspace returns and releases the session.
    unsafe { &*(&raw const SESSION) }
        .preview(path, bytes)
        .map_err(|_| "session file unavailable")
}

fn with_run<T>(operation: impl FnOnce(&mut Run<'_, '_, '_>) -> T) -> Option<T> {
    unsafe { ACTIVE.cast::<Run<'_, '_, '_>>().as_mut() }.map(operation)
}

pub fn pid() -> u32 {
    unsafe { ACTIVE_PID }
}

pub fn create_vfork(pid: u32) -> Result<(), u64> {
    with_run(|run| {
        let slot = run.children.iter_mut().find(|slot| slot.is_none()).ok_or(AGAIN)?;
        let parent = &run.parent;
        let descriptors = parent.descriptors;
        for descriptor in descriptors.into_iter().flatten() {
            run.io.retain(descriptor);
        }
        *slot = Some((
            pid,
            Process {
                parent: SESSION_PID,
                vm: None,
                executable: crate::media::File {
                    name: parent.executable.name,
                    data: parent.executable.data,
                },
                descriptors,
                nofile: parent.nofile,
            },
        ));
        Ok(())
    })
    .ok_or(NO_SYSCALL)?
}

pub fn create_fork(pid: u32) -> Result<(), u64> {
    with_run(|run| {
        let slot = run.children.iter().position(Option::is_none).ok_or(AGAIN)?;
        let parent_pid = self::pid();
        let parent = run.process(parent_pid);
        let vm = parent.vm.as_ref().ok_or(AGAIN)?;
        let new_vm = Vm {
            memory: vm.memory.fork().map_err(|_| NO_MEMORY)?,
            heap: vm.heap,
            brk: vm.brk,
            mmap_cursor: vm.mmap_cursor,
        };
        let child = Process {
            parent: parent_pid,
            vm: Some(new_vm),
            executable: crate::media::File {
                name: parent.executable.name,
                data: parent.executable.data,
            },
            descriptors: parent.descriptors,
            nofile: parent.nofile,
        };
        for descriptor in child.descriptors.into_iter().flatten() {
            run.io.retain(descriptor);
        }
        run.children[slot] = Some((pid, child));
        Ok(())
    })
    .ok_or(NO_SYSCALL)?
}

pub fn switch(pid: u32) {
    if pid == self::pid() {
        return;
    }
    with_run(|run| {
        let parent_vm = run.parent.vm.as_ref().unwrap();
        let vm = if pid == SESSION_PID {
            parent_vm
        } else {
            let (_, child) = run.children.iter().flatten().find(|(id, _)| *id == pid).unwrap();
            child.vm.as_ref().unwrap_or(parent_vm)
        };
        vm.memory.activate();
        unsafe { ACTIVE_PID = pid };
    })
    .expect("Linux address space switch outside a Linux run");
}

pub fn release_child(pid: u32) {
    switch(SESSION_PID);
    with_run(|run| {
        let slot = run.children.iter_mut()
            .find(|slot| slot.as_ref().is_some_and(|(id, _)| *id == pid)).unwrap();
        let (_, child) = slot.take().unwrap();
        for (_, orphan) in run.children.iter_mut().flatten() {
            if orphan.parent == pid {
                orphan.parent = SESSION_PID;
            }
        }
        run.io.locks.exit(pid);
        run.release(child);
    });
}

pub fn run(
    memory: Memory,
    media: Option<&Media<'_>>,
    executable: crate::media::File<'_>,
    heap: usize,
    entry: usize,
    stack: usize,
    arguments: &[usize; 4],
    network: Option<&mut Network<'_>>,
    foreground: Option<Foreground<'_>>,
) -> (u32, &'static str) {
    let mut resolver = [0; 128];
    let resolver_length = system::resolv_conf(network.as_deref(), &mut resolver);
    let mut run = Run {
        parent: Process {
            parent: 0,
            vm: Some(Vm::new(memory, heap)),
            executable,
            descriptors: [None; FILES],
            nofile: [NOFILE; 2],
        },
        children: [const { None }; MAX_CHILDREN],
        media,
        io: Io {
            objects: [None; OPEN_OBJECTS],
            streams: net::Streams::new(network),
            resolv_conf: &resolver[..resolver_length],
            foreground,
            archive_cache: archive_cache::Cache::new(),
            local: local::Local::new(),
            unix: unix::Queues::new(),
            memfiles: memfile::Files::new(),
            locks: locks::Table::new(),
            epolls: epoll::Sets::new(),
            inflight: 0,
            collect_rights: false,
            next_generation: 1,
            session: unsafe { &mut *(&raw mut SESSION) },
        },
    };
    for fd in 0..3 {
        run.access(SESSION_PID).install(
            fd,
            Object::Console {
                output: fd != 0,
                nonblocking: false,
            },
            0,
        );
    }
    unsafe {
        ACTIVE = ptr::from_mut(&mut run).cast();
        ACTIVE_PID = SESSION_PID;
    }
    let result = cpu::run(Abi::Linux, entry, stack, arguments);
    unsafe {
        ACTIVE = ptr::null_mut();
        ACTIVE_PID = SESSION_PID;
    }
    result
}

pub fn reclaim_archive_pages() -> bool {
    with_run(|run| run.io.archive_cache.reclaim_unused() != 0).unwrap_or(false)
}

pub fn syscall(number: u64, args: [u64; 6]) -> Syscall {
    with_run(|run| {
        let result = run.access(pid()).syscall(number, args);
        let result = if matches!(number, 9 | 10 | 285)
            && result == Err(NO_MEMORY)
            && run.io.archive_cache.reclaim_unused() != 0
        {
            run.access(pid()).syscall(number, args)
        } else {
            result
        };
        run.io.collect_cycles();
        run.io.refresh_epoll();
        result
    })
    .ok_or(NO_SYSCALL)?
}

#[derive(Clone, Copy)]
pub struct PendingIo {
    number: u64,
    args: [u64; 6],
    generation: u64,
}

impl PendingIo {
    pub fn blocking(number: u64, args: [u64; 6]) -> Option<Self> {
        let flags = match number {
            44 | 45 => args[3],
            46 | 47 => args[2],
            _ => 0,
        };
        if flags & 0x40 != 0 { // MSG_DONTWAIT
            return None;
        }
        with_run(|run| {
            let access = run.access(pid());
            let descriptor = access.descriptor(args[0]).ok()?;
            let entry = access.io.objects[descriptor.object]?;
            let nonblocking = match entry.object {
                Object::Local(endpoint) | Object::Pipe(endpoint, _) => {
                    *access.io.local.nonblocking(endpoint)
                }
                Object::Unix(socket) => socket.nonblocking,
                Object::Event(event) => event.nonblocking,
                Object::Input { nonblocking } => nonblocking,
                Object::Udp(index) => *access.io.streams.datagram_nonblocking(index),
                _ => return None,
            };
            (!nonblocking).then_some(Self { number, args, generation: entry.generation })
        })
        .flatten()
    }

    pub fn check(self) -> Option<Syscall> {
        let valid = with_run(|run| {
            let access = run.access(pid());
            access.descriptor(self.args[0]).is_ok_and(|descriptor| {
                access.io.objects[descriptor.object]
                    .is_some_and(|entry| entry.generation == self.generation)
            })
        })
        .unwrap_or(false);
        if !valid {
            return Some(Err(BAD_FD));
        }
        match syscall(self.number, self.args) {
            Err(AGAIN) => None,
            result => Some(result),
        }
    }
}

pub fn execve(filename: usize, argv: usize, envp: usize) -> Result<(usize, usize), u64> {
    with_run(|run| {
        let result = run.access(pid()).execve(filename, argv, envp);
        run.io.collect_cycles();
        result
    })
    .ok_or(NO_SYSCALL)?
}

type StartupVector = [Option<(usize, usize)>; native::STARTUP_COUNT];

fn read_startup_vector(
    address: usize,
    strings: &mut [u8],
    cursor: &mut usize,
) -> Result<StartupVector, u64> {
    let mut vector = [None; native::STARTUP_COUNT];
    if address == 0 {
        return Ok(vector);
    }
    for index in 0..=vector.len() {
        let mut pointer = [0; 8];
        let at = address.checked_add(index * 8).ok_or(FAULT)?;
        memory::user_read(at, &mut pointer).map_err(|_| FAULT)?;
        let mut source = usize::from_ne_bytes(pointer);
        if source == 0 {
            return Ok(vector);
        }
        let entry = vector.get_mut(index).ok_or(ARG_LIST_TOO_LONG)?;
        let start = *cursor;
        loop {
            let byte = strings.get_mut(*cursor).ok_or(ARG_LIST_TOO_LONG)?;
            memory::user_read(source, core::slice::from_mut(byte)).map_err(|_| FAULT)?;
            *cursor += 1;
            source += 1; // A successful user read is necessarily below the user-space ceiling.
            if *byte == 0 {
                *entry = Some((start, *cursor - 1));
                break;
            }
        }
    }
    unreachable!()
}

fn path(address: usize, buffer: &mut [u8]) -> Result<&str, u64> {
    for i in 0..buffer.len() {
        let source = address.checked_add(i).ok_or(FAULT)?;
        memory::user_read(source, &mut buffer[i..i + 1]).map_err(|_| FAULT)?;
        if buffer[i] == 0 {
            let mut length = 0;
            for index in 0..i {
                let byte = buffer[index];
                if byte == b'/' && length != 0 && buffer[length - 1] == b'/' {
                    continue;
                }
                buffer[length] = byte;
                length += 1;
            }
            return str::from_utf8(&buffer[..length]).map_err(|_| INVALID);
        }
    }
    Err(36)
}

fn fd_index(number: u64) -> Result<usize, u64> {
    let index = number as usize;
    (index < FILES).then_some(index).ok_or(BAD_FD)
}

fn round_up(value: usize) -> Option<usize> {
    Some(value.checked_add(PAGE - 1)? & !(PAGE - 1))
}

fn span(start: usize, length: usize) -> Result<(usize, usize), u64> {
    if start & (PAGE - 1) != 0 || !(1..=MMAP_LENGTH).contains(&length) {
        return Err(INVALID);
    }
    let end = start
        .checked_add(round_up(length).ok_or(INVALID)?)
        .ok_or(INVALID)?;
    if !memory::user_addr(start) || !memory::user_addr(end - 1) {
        return Err(NO_MEMORY);
    }
    Ok((start, end))
}

pub(crate) fn write_user(address: u64, bytes: &[u8]) -> Syscall {
    memory::user_write(address as usize, bytes, true).map_err(|_| FAULT)?;
    Ok(0)
}

impl<'a> Access<'a, '_, '_, '_> {
    fn vm(&mut self) -> &mut Vm {
        self.process.vm.as_mut().or(self.shared_vm.as_deref_mut()).unwrap()
    }

    fn execve(&mut self, filename: usize, argv: usize, envp: usize) -> Result<(usize, usize), u64> {
        let mut filename_buffer = [0; 512];
        let name = path(filename, &mut filename_buffer)?;
        let relative = name
            .strip_prefix(APP_DIR)
            .and_then(|tail| tail.strip_prefix('/'))
            .or_else(|| (!name.starts_with('/')).then_some(name))
            .ok_or(NO_ENTRY)?;
        let file = self.media.ok_or(NO_ENTRY)?.find(relative).map_err(|_| NO_ENTRY)?;
        let mut strings = [0; native::STARTUP_BYTES];
        let mut cursor = name.len() + 1;
        let mut args = read_startup_vector(argv, &mut strings, &mut cursor)?;
        let env = read_startup_vector(envp, &mut strings, &mut cursor)?;
        if args[0].is_none() {
            args[0] = Some((0, 0));
        }
        let arguments = args.into_iter().flatten().map(|(start, end)| &strings[start..end]);
        let environment = env.into_iter().flatten().map(|(start, end)| &strings[start..end]);
        let mut memory = Memory::new().map_err(|_| NO_MEMORY)?;
        let (entry, stack, heap) = native::load_elf(
            &mut memory,
            file.data,
            name,
            arguments,
            environment,
            self.media,
        )
        .map_err(|reason| match reason {
            "application memory limit reached" => NO_MEMORY,
            "ELF interpreter is missing from live media" => NO_ENTRY,
            _ => EXEC_FORMAT,
        })?;

        for descriptor in &mut self.process.descriptors {
            if descriptor.is_some_and(|entry| entry.cloexec) {
                self.io.close_owned(descriptor.take().unwrap(), pid());
            }
        }
        memory.activate();
        self.process.vm = Some(Vm::new(memory, heap));
        self.process.executable = file;
        Ok((entry, stack))
    }

    fn next_descriptor_slot(&self) -> Result<usize, u64> {
        self.process.descriptors
            .iter()
            .take(self.fd_slots())
            .position(Option::is_none)
            .ok_or(TOO_MANY_FILES)
    }

    fn next_fd(&self) -> Result<usize, u64> {
        let index = self.next_descriptor_slot()?;
        self.io.require_open_slots(1)?;
        Ok(index)
    }

    fn fd_slots(&self) -> usize {
        self.process.nofile[0] as usize
    }

    fn limits(&mut self, pid: u64, resource: u64, new: u64, old: u64) -> Syscall {
        if pid != 0 && pid != u64::from(self::pid()) {
            return Err(3);
        } // ESRCH
        let current = match resource {
            3 => [memory::STACK_BYTES as u64; 2], // RLIMIT_STACK
            4 => [0; 2],                          // RLIMIT_CORE
            7 => self.process.nofile,
            9 => [u64::MAX; 2], // RLIMIT_AS has no separate per-process policy limit.
            _ => return Err(INVALID),
        };
        let mut replacement = current;
        if new != 0 {
            let mut bytes = [0; 16];
            memory::user_read(new as usize, &mut bytes).map_err(|_| FAULT)?;
            replacement = [
                u64::from_ne_bytes(bytes[..8].try_into().unwrap()),
                u64::from_ne_bytes(bytes[8..].try_into().unwrap()),
            ];
            if replacement[0] > replacement[1] {
                return Err(INVALID);
            }
            if replacement[1] > current[1] || (resource != 7 && replacement != current) {
                return Err(1);
            }
        }
        if old != 0 {
            let mut bytes = [0; 16];
            bytes[..8].copy_from_slice(&current[0].to_ne_bytes());
            bytes[8..].copy_from_slice(&current[1].to_ne_bytes());
            write_user(old, &bytes)?;
        }
        if resource == 7 {
            self.process.nofile = replacement;
        }
        Ok(0)
    }

    fn install(&mut self, index: usize, object: Object<'a>, flags: u64) {
        self.process.descriptors[index] = Some(self.io.open_object(object, flags & CLOEXEC != 0));
    }

    fn descriptor(&self, fd: u64) -> Result<Descriptor, u64> {
        self.process.descriptors[fd_index(fd)?].ok_or(BAD_FD)
    }

    fn object(&self, fd: u64) -> Result<Object<'a>, u64> {
        let descriptor = self.descriptor(fd)?;
        Ok(self.io.objects[descriptor.object].unwrap().object)
    }

    fn close(&mut self, fd: u64) -> Syscall {
        let descriptor = self.process.descriptors[fd_index(fd)?].take().ok_or(BAD_FD)?;
        self.io.close_owned(descriptor, pid());
        Ok(0)
    }

    fn socketpair(&mut self, family: u64, kind: u64, protocol: u64, address: u64) -> Syscall {
        let fds = self.fd_pair()?;
        let [left, right] = self.io.local.create(fds, family, kind, protocol, address)?;
        self.install(fds[0], Object::Local(left), kind);
        self.install(fds[1], Object::Local(right), kind);
        Ok(0)
    }

    fn fd_pair(&self) -> Result<[usize; 2], u64> {
        let mut free = (0..self.fd_slots()).filter(|&index| self.process.descriptors[index].is_none());
        let first = free.next().ok_or(TOO_MANY_FILES)?;
        let second = free.next().ok_or(TOO_MANY_FILES)?;
        self.io.require_open_slots(2)?;
        Ok([first, second])
    }

    fn pipe(&mut self, address: u64, flags: u64) -> Syscall {
        if flags & !(CLOEXEC | NONBLOCK) != 0 {
            return Err(INVALID);
        }
        let fds = self.fd_pair()?;
        let [reader, writer] = self.io.local.create(fds, 1, 1 | flags, 0, address)?;
        self.io.local.shutdown(reader, 1)?;
        self.io.local.shutdown(writer, 0)?;
        self.install(fds[0], Object::Pipe(reader, false), flags);
        self.install(fds[1], Object::Pipe(writer, true), flags);
        Ok(0)
    }

    fn eventfd(&mut self, value: u64, flags: u64) -> Syscall {
        let event = event::Event::new(value, flags)?;
        let fd = self.next_fd()?;
        self.install(fd, Object::Event(event), flags);
        Ok(fd as u64)
    }

    fn memfd(&mut self, address: u64, flags: u64) -> Syscall {
        let mut name = [0; 250];
        path(address as usize, &mut name).map_err(|error| if error == 36 { INVALID } else { error })?;
        let fd = self.next_fd()?;
        let (index, cloexec) = self.io.memfiles.open(flags)?;
        self.install(
            fd,
            Object::MemoryFile(MemoryFile { index, offset: 0, nonblocking: false, mode: 2 }),
            if cloexec { CLOEXEC } else { 0 },
        );
        Ok(fd as u64)
    }

    fn epoll_create(&mut self, flags: u64) -> Syscall {
        if flags & !CLOEXEC != 0 {
            return Err(INVALID);
        }
        let fd = self.next_fd()?;
        let handle = self.io.epolls.create()?;
        self.install(fd, Object::Epoll(handle), flags);
        Ok(fd as u64)
    }

    fn epoll_control(&mut self, epfd: u64, op: u64, fd: u64, event: u64) -> Syscall {
        let Object::Epoll(handle) = self.object(epfd)? else {
            return Err(INVALID);
        };
        let descriptor = self.descriptor(fd)?;
        match self.io.objects[descriptor.object].unwrap().object {
            Object::Tcp(_) | Object::Udp(_) | Object::Local(_) | Object::Unix(_) | Object::Pipe(_, _) | Object::Event(_) | Object::Input { .. } => {}
            Object::Epoll(_) if epfd == fd => return Err(INVALID),
            Object::Epoll(_) => return Err(95), // Nested epoll sets are unsupported.
            _ => return Err(1), // EPERM for files without a readiness source.
        }
        self.io.epolls.control(handle, op, fd, descriptor.object, event)?;
        Ok(0)
    }

    fn send_message(&mut self, endpoint: local::Endpoint, address: u64, flags: u64) -> Syscall {
        let descriptors = &self.process.descriptors;
        let (amount, rights) = self.io.local.send_message(endpoint, address, flags, |fd| {
            descriptors[fd_index(fd as u64)?].map(|entry| entry.object).ok_or(BAD_FD)
        })?;
        self.io.retain_rights(rights);
        Ok(amount)
    }

    fn receive_message(&mut self, endpoint: local::Endpoint, address: u64, flags: u64) -> Syscall {
        let mut targets = [0; local::MAX_RIGHTS];
        let mut count = 0;
        for (fd, _) in self.process.descriptors[..self.fd_slots()]
            .iter().enumerate().filter(|(_, entry)| entry.is_none()).take(targets.len())
        {
            targets[count] = fd;
            count += 1;
        }
        let targets = &targets[..count];
        let received = self.io.local.receive_message(endpoint, address, flags, targets)?;
        let cloexec = flags & local::MSG_CMSG_CLOEXEC != 0;
        for (object, &fd) in received.rights.iter().zip(targets).take(received.delivered) {
            let descriptor = Descriptor { object, cloexec };
            self.io.retain(descriptor);
            self.process.descriptors[fd] = Some(descriptor);
        }
        Ok(self.complete_receive(received))
    }

    fn complete_receive(&mut self, received: local::Received) -> u64 {
        if received.consumed {
            self.io.release_rights(received.rights);
        }
        received.amount
    }

    fn local_read(&mut self, endpoint: local::Endpoint, address: u64, length: u64, flags: u64) -> Syscall {
        let received = self.io.local.receive(endpoint, address, length, flags)?;
        Ok(self.complete_receive(received))
    }

    fn memfile_io(
        &mut self,
        fd: u64,
        address: u64,
        count: u64,
        offset: Option<usize>,
        writing: bool,
    ) -> Syscall {
        let descriptor = self.descriptor(fd)?;
        let Object::MemoryFile(file) = &mut self.io.objects[descriptor.object].as_mut().unwrap().object
        else {
            return Err(BAD_FD);
        };
        if (writing && file.mode == 0) || (!writing && file.mode == 1) {
            return Err(BAD_FD);
        }
        let address = address as usize;
        let count = count as usize;
        let position = offset.unwrap_or(file.offset);
        let backing = self.io.memfiles.file_mut(file.index);
        let amount = if writing {
            backing.write(position, address, count)?
        } else {
            backing.read(position, address, count)?
        };
        if offset.is_none() {
            file.offset = position + amount;
        }
        Ok(amount as u64)
    }

    fn event_io(&mut self, fd: u64, address: u64, count: u64, writing: bool) -> Syscall {
        let slot = self.descriptor(fd)?.object;
        let Object::Event(event) = &mut self.io.objects[slot].as_mut().unwrap().object else {
            unreachable!()
        };
        if writing {
            event.write(address, count)
        } else {
            event.read(address, count)
        }
    }

    fn duplicate(&mut self, fd: u64, minimum: u64, exact: bool, cloexec: bool) -> Syscall {
        let mut descriptor = self.descriptor(fd)?;
        let target = if exact {
            let index = fd_index(minimum)?;
            if fd == minimum {
                return Ok(fd);
            }
            if minimum >= self.process.nofile[0] {
                return Err(BAD_FD);
            }
            if self.process.descriptors[index].is_some() {
                self.close(minimum)?;
            }
            index
        } else {
            if minimum >= self.process.nofile[0] {
                return Err(INVALID);
            }
            (minimum as usize..self.fd_slots())
                .find(|&index| self.process.descriptors[index].is_none())
                .ok_or(TOO_MANY_FILES)?
        };
        descriptor.cloexec = cloexec;
        self.io.retain(descriptor);
        self.process.descriptors[target] = Some(descriptor);
        Ok(target as u64)
    }

    fn fcntl(&mut self, fd: u64, operation: u64, value: u64) -> Syscall {
        let descriptor = self.descriptor(fd)?;
        match operation {
            0 | 1030 => self.duplicate(fd, value, false, operation == 1030),
            1 => Ok(u64::from(descriptor.cloexec)),
            2 if value & !1 == 0 => {
                self.process.descriptors[fd_index(fd)?].as_mut().unwrap().cloexec = value != 0;
                Ok(0)
            }
            5..=7 => self.record_lock(fd, operation, value),
            1033 | 1034 => match self.io.objects[descriptor.object].unwrap().object {
                Object::MemoryFile(file) if operation == 1033 && file.mode == 0 => Err(1),
                Object::MemoryFile(file) if operation == 1033 => {
                    self.io.memfiles.file_mut(file.index).seal(value)?;
                    Ok(0)
                }
                Object::MemoryFile(file) => Ok(self.io.memfiles.file(file.index).seals),
                _ => Err(INVALID),
            },
            3 | 4 => {
                let entry = self.io.objects[descriptor.object].as_mut().unwrap();
                if let Object::Session(file) = &mut entry.object {
                    if operation == 3 {
                        return Ok(file.flags);
                    }
                    if value & !(3 | NONBLOCK | 0x400 | 0x8000) != 0 {
                        return Err(INVALID);
                    }
                    file.flags = (file.flags & !(NONBLOCK | 0x400)) | (value & (NONBLOCK | 0x400));
                    return Ok(0);
                }
                let (mode, nonblocking) = match &mut entry.object {
                    Object::File(file) => (0, &mut file.nonblocking),
                    Object::Directory(directory) => (0, &mut directory.nonblocking),
                    Object::MemoryFile(file) => (file.mode, &mut file.nonblocking),
                    Object::Tcp(index) => (2, self.io.streams.nonblocking(*index)),
                    Object::Udp(index) => (2, self.io.streams.datagram_nonblocking(*index)),
                    Object::Local(endpoint) => (2, self.io.local.nonblocking(*endpoint)),
                    Object::Unix(socket) => (2, &mut socket.nonblocking),
                    Object::Pipe(endpoint, writing) => {
                        (u64::from(*writing), self.io.local.nonblocking(*endpoint))
                    }
                    Object::Event(event) => (2, &mut event.nonblocking),
                    Object::Input { nonblocking } => (0, nonblocking),
                    Object::Epoll(_) if operation == 3 => return Ok(2),
                    Object::Epoll(_) => return Err(INVALID),
                    Object::Null { mode, nonblocking } | Object::Framebuffer { mode, nonblocking, .. } => (*mode, nonblocking),
                    Object::Console { output, nonblocking } => (u64::from(*output), nonblocking),
                    Object::Session(_) => unreachable!(),
                };
                if operation == 3 {
                    Ok(mode | if *nonblocking { NONBLOCK } else { 0 })
                } else if value & !(NONBLOCK | 3 | 0x8000) == 0 {
                    *nonblocking = value & NONBLOCK != 0;
                    Ok(0)
                } else {
                    Err(INVALID)
                }
            }
            _ => Err(INVALID),
        }
    }

    fn record_lock(&mut self, fd: u64, operation: u64, address: u64) -> Syscall {
        let open = match self.object(fd)? {
            Object::Session(file) => locks::OpenFile {
                file: locks::File::Session(file.index),
                mode: file.flags & 3,
                offset: file.offset,
                length: self.io.session.stat(file.index).1 as usize,
            },
            Object::File(file) => locks::OpenFile {
                file: locks::File::Archive(file.inode),
                mode: 0,
                offset: file.offset,
                length: file.bytes.len(),
            },
            _ => return Err(INVALID),
        };
        self.io.locks.fcntl(open, pid(), operation, address)
    }

    fn lookup_file(&self, name: &str) -> Result<File<'a>, u64> {
        if name == "/etc/resolv.conf" {
            return Ok(File {
                bytes: self.io.resolv_conf,
                offset: 0,
                inode: 101,
                nonblocking: false,
            });
        }
        if name == "/proc/self/maps" {
            return Ok(File {
                bytes: &STACK_MAP,
                offset: 0,
                inode: 100,
                nonblocking: false,
            });
        }
        let (file, app_path) = if name == SELF_EXE {
            (self.process.executable.name, true)
        } else if let Some(file) = archive_dir::archive_name(name) {
            (file, true)
        } else {
            let file = [
                "/lib/x86_64-linux-gnu/",
                "/usr/lib/x86_64-linux-gnu/",
                "/lib64/",
                "/usr/lib64/",
                "/lib/",
                "/usr/lib/",
            ]
            .iter()
            .find_map(|&dir| name.strip_prefix(dir))
            .filter(|file| file.starts_with("lib") && file.contains(".so"))
            .ok_or(NO_ENTRY)?;
            (file, false)
        };
        if file.is_empty() || (!app_path && file.contains('/')) {
            return Err(NO_ENTRY);
        }
        let bytes = if app_path && file == self.process.executable.name {
            self.process.executable.data
        } else {
            self.media
                .ok_or(NO_ENTRY)?
                .find(file)
                .map_err(|_| NO_ENTRY)?
                .data
        };
        Ok(File {
            bytes,
            offset: 0,
            inode: archive_dir::inode(file),
            nonblocking: false,
        })
    }

    fn open(&mut self, directory: u64, name: usize, flags: u64, mode: u32) -> Syscall {
        let mut buffer = [0; 512];
        let name = self.path_at(directory, name, &mut buffer)?;
        const READ_FLAGS: u64 = NONBLOCK | 0x8000 | CLOEXEC;
        if let Some(number) = name.strip_prefix(SELF_FD) {
            let source = number.parse::<u32>().map_err(|_| NO_ENTRY)?;
            let Object::MemoryFile(file) = self.object(u64::from(source)).map_err(|_| NO_ENTRY)?
            else {
                return Err(NO_ENTRY);
            };
            if flags & 0x20000 != 0 {
                return Err(40); // ELOOP for O_NOFOLLOW.
            }
            let mode = flags & 3;
            if flags & !(READ_FLAGS | 3) != 0 || mode == 3 {
                return Err(INVALID);
            }
            let fd = self.next_fd()?;
            self.io.memfiles.retain(file.index);
            self.install(
                fd,
                Object::MemoryFile(MemoryFile {
                    index: file.index,
                    offset: 0,
                    nonblocking: flags & NONBLOCK != 0,
                    mode,
                }),
                flags,
            );
            return Ok(fd as u64);
        }
        if name == inputdev::PATH {
            if pid() != SESSION_PID {
                return Err(NO_ENTRY);
            }
            self.io.foreground.as_ref().ok_or(NO_ENTRY)?;
            if flags & !READ_FLAGS != 0 {
                return Err(INVALID);
            }
            let fd = self.next_fd()?;
            self.install(fd, Object::Input { nonblocking: flags & NONBLOCK != 0 }, flags);
            return Ok(fd as u64);
        }
        if name == crate::fbdev::PATH {
            self.io.scanout().ok_or(NO_ENTRY)?;
            let mode = flags & 3;
            if !matches!(mode, 1 | 2) || flags & !(READ_FLAGS | 3 | 0x100 | 0x20000) != 0 {
                return Err(INVALID);
            }
            let fd = self.next_fd()?;
            self.install(fd, Object::Framebuffer { offset: 0, mode, nonblocking: flags & NONBLOCK != 0 }, flags);
            return Ok(fd as u64);
        }
        if name == DEV_NULL {
            let mode = flags & 3;
            if mode == 3 || flags & !(READ_FLAGS | 3 | 0x100 | 0x20000) != 0 {
                return Err(INVALID);
            }
            let fd = self.next_fd()?;
            self.install(
                fd,
                Object::Null {
                    mode,
                    nonblocking: flags & NONBLOCK != 0,
                },
                flags,
            );
            return Ok(fd as u64);
        }
        if session::Session::contains(name) {
            const SESSION_FLAGS: u64 =
                READ_FLAGS | 3 | 0x40 | 0x80 | 0x100 | 0x200 | 0x400 | 0x20000;
            if flags & !SESSION_FLAGS != 0 || flags & 3 == 3 {
                return Err(INVALID);
            }
            let slot = self.next_fd()?;
            let index = self.io.session.open(name, flags, mode)?;
            let file = SessionFile {
                index,
                offset: 0,
                flags: flags & (3 | NONBLOCK | 0x400 | 0x8000),
            };
            self.install(slot, Object::Session(file), flags);
            return Ok(slot as u64);
        }
        if let Some(mut folder) = self.archive_directory(name) {
            if flags & !(READ_FLAGS | 0x10000 | 0x20000) != 0 {
                return Err(21); // EISDIR
            }
            folder.nonblocking = flags & NONBLOCK != 0;
            let fd = self.next_fd()?;
            self.install(fd, Object::Directory(folder), flags);
            return Ok(fd as u64);
        }
        if flags & 0x10000 != 0 {
            self.lookup_file(name)?;
            return Err(20); // ENOTDIR
        }
        if flags & !READ_FLAGS != 0 {
            return Err(ACCESS);
        }
        let mut file = self.lookup_file(name)?;
        file.nonblocking = flags & NONBLOCK != 0;
        let index = self.next_fd()?;
        self.install(index, Object::File(file), flags);
        Ok(index as u64)
    }

    fn archive_directory(&self, name: &str) -> Option<archive_dir::Directory<'a>> {
        archive_dir::Directory::find(self.media?, name)
    }

    fn path_at<'b>(&self, fd: u64, address: usize, buffer: &'b mut [u8]) -> Result<&'b str, u64> {
        let name = path(address, buffer)?;
        if name.is_empty() {
            return Err(NO_ENTRY);
        }
        let absolute = name.starts_with('/');
        let length = name.len();
        if absolute || fd as i32 == AT_FDCWD as i32 {
            return str::from_utf8(&buffer[..length]).map_err(|_| INVALID);
        }
        let Object::Directory(folder) = self.object(fd)? else {
            return Err(20); // ENOTDIR
        };
        let prefix = if name == ".." { folder.parent() } else { folder.prefix };
        let suffix_len = if matches!(name, "." | "..") { 0 } else { length };
        let base = APP_DIR.len() + 1;
        let start = base + prefix.len();
        let end = start.checked_add(suffix_len).filter(|&len| len < buffer.len()).ok_or(36u64)?;
        buffer.copy_within(..suffix_len, start);
        buffer[..APP_DIR.len()].copy_from_slice(APP_DIR.as_bytes());
        buffer[APP_DIR.len()] = b'/';
        buffer[base..start].copy_from_slice(prefix.as_bytes());
        str::from_utf8(&buffer[..end]).map_err(|_| INVALID)
    }

    fn getdents(&mut self, fd: u64, address: u64, capacity: usize) -> Syscall {
        let descriptor = self.descriptor(fd)?;
        let Object::Directory(folder) =
            &mut self.io.objects[descriptor.object].as_mut().unwrap().object
        else {
            return Err(20); // ENOTDIR
        };
        folder.getdents(self.media.ok_or(NO_ENTRY)?, address, capacity)
    }

    fn session_io(
        &mut self,
        fd: u64,
        address: u64,
        count: u64,
        offset: Option<usize>,
        writing: bool,
    ) -> Syscall {
        let descriptor = self.descriptor(fd)?;
        let Object::Session(file) = &mut self.io.objects[descriptor.object].as_mut().unwrap().object
        else {
            unreachable!()
        };
        let mode = file.flags & 3;
        if (writing && mode == 0) || (!writing && mode == 1) {
            return Err(BAD_FD);
        }
        let position = if writing && file.flags & 0x400 != 0 {
            self.io.session.stat(file.index).1 as usize
        } else {
            offset.unwrap_or(file.offset)
        };
        let amount = if writing {
            self.io.session
                .write(file.index, position, address, count as usize)?
        } else {
            self.io.session
                .read(file.index, position, address, count as usize)?
        };
        if offset.is_none() && amount != 0 {
            file.offset = position + amount as usize;
        }
        Ok(amount)
    }

    fn file(&mut self, fd: u64) -> Result<&mut File<'a>, u64> {
        let descriptor = self.descriptor(fd)?;
        match &mut self.io.objects[descriptor.object].as_mut().unwrap().object {
            Object::File(file) => Ok(file),
            _ => Err(BAD_FD),
        }
    }

    fn read(&mut self, fd: u64, address: u64, count: u64, offset: Option<usize>) -> Syscall {
        let file = self.file(fd)?;
        let start = offset.unwrap_or(file.offset);
        let bytes = file.bytes.get(start..).unwrap_or(&[]);
        let length = bytes.len().min(count as usize).min(1024 * 1024);
        write_user(address, &bytes[..length])?;
        if offset.is_none() {
            file.offset = start + length;
        }
        Ok(length as u64)
    }

    fn write_framebuffer(&mut self, fd: u64, address: u64, length: u64, position: Option<usize>) -> Syscall {
        let index = self.descriptor(fd)?.object;
        let scanout = self.io.scanout().unwrap();
        let Object::Framebuffer { offset, .. } = &mut self.io.objects[index].as_mut().unwrap().object else {
            unreachable!()
        };
        let size = crate::fbdev::write(scanout, position.unwrap_or(*offset), address, length)?;
        if position.is_none() {
            *offset += size as usize;
        }
        Ok(size)
    }

    fn seek(&mut self, fd: u64, offset: i64, origin: u64) -> Syscall {
        let descriptor = self.descriptor(fd)?;
        let scanout = self.io.scanout();
        let (current, size) = match &mut self.io.objects[descriptor.object].as_mut().unwrap().object {
            Object::File(file) => (&mut file.offset, file.bytes.len()),
            Object::Directory(folder) if origin != 2 => (&mut folder.offset, 0),
            Object::Session(file) => (&mut file.offset, self.io.session.stat(file.index).1 as usize),
            Object::MemoryFile(file) => (&mut file.offset, self.io.memfiles.file(file.index).size),
            Object::Framebuffer { offset, .. } => (offset, scanout.unwrap().byte_len()),
            _ => return Err(29),
        };
        let base = match origin {
            0 => 0,
            1 => *current as i64,
            2 => size as i64,
            _ => return Err(INVALID),
        };
        let position = base
            .checked_add(offset)
            .filter(|&value| value >= 0)
            .ok_or(INVALID)?;
        *current = position as usize;
        Ok(position as u64)
    }

    fn write_stat(file: Option<File<'_>>, is_socket: bool, address: u64) -> Syscall {
        let values = match file {
            Some(file) => (file.inode, file.bytes.len() as u64, 0o100444u32),
            None if is_socket => (1, 0, 0o140777),
            None => (1, 0, 0o020600),
        };
        Self::stat_values(values, address)
    }

    fn stat_values(values: (u64, u64, u32), address: u64) -> Syscall {
        Self::stat_with_links(values, 1, address)
    }

    fn stat_with_links((inode, len, mode): (u64, u64, u32), links: u64, address: u64) -> Syscall {
        let mut stat = [0u8; 144];
        for (at, value) in [
            (0, 1u64),
            (8, inode),
            (16, links),
            (40, if inode == NULL_INODE { 0x103 } else { 0 }),
            (48, len),
            (56, PAGE as u64),
            (64, len.div_ceil(512)),
        ] {
            stat[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        stat[24..28].copy_from_slice(&mode.to_le_bytes());
        stat[28..32].copy_from_slice(&SESSION_UID.to_le_bytes());
        stat[32..36].copy_from_slice(&SESSION_UID.to_le_bytes());
        write_user(address, &stat)
    }

    fn fstat(&self, fd: u64, address: u64) -> Syscall {
        match self.object(fd)? {
            Object::File(file) => Self::write_stat(Some(file), false, address),
            Object::Directory(folder) => Self::stat_values(folder.stat(), address),
            Object::Session(file) => Self::stat_with_links(
                self.io.session.stat(file.index), self.io.session.links(file.index), address,
            ),
            Object::MemoryFile(file) => Self::stat_values(
                (u64::MAX - 1024 + file.index as u64, self.io.memfiles.file(file.index).size as u64, 0o100666),
                address,
            ),
            Object::Pipe(_, _) => Self::stat_values((1, 0, 0o010600), address),
            Object::Event(_) | Object::Epoll(_) => Self::stat_values((1, 0, 0o600), address),
            Object::Null { .. } => Self::stat_values((NULL_INODE, 0, 0o020666), address),
            Object::Input { .. } => Self::stat_values((u64::MAX - 3, 0, 0o020400), address),
            Object::Framebuffer { .. } => Self::stat_values((crate::fbdev::INODE, 0, 0o020220), address),
            Object::Console { .. } => Self::write_stat(None, false, address),
            _ => Self::write_stat(None, true, address),
        }
    }

    fn stat_at(&self, fd: u64, address: usize, result: u64, flags: u64) -> Syscall {
        let mut buffer = [0; 512];
        if flags & 0x1000 != 0 {
            let mut first = [0; 1];
            memory::user_read(address, &mut first).map_err(|_| FAULT)?;
            if first[0] == 0 {
                return self.fstat(fd, result);
            }
        }
        let name = self.path_at(fd, address, &mut buffer)?;
        Self::stat_values(self.path_stat(name)?, result)
    }

    fn path_stat(&self, name: &str) -> Result<(u64, u64, u32), u64> {
        if session::Session::contains(name) {
            return self.io.session.stat_path(name.trim_end_matches('/'));
        }
        match name {
            "/" | "/dev" | "/home" | "/span" => return Ok((2, 0, 0o040555)),
            DEV_NULL => return Ok((NULL_INODE, 0, 0o020666)),
            inputdev::PATH if pid() == SESSION_PID && self.io.foreground.is_some() => {
                return Ok((u64::MAX - 3, 0, 0o020400));
            }
            crate::fbdev::PATH if self.io.scanout().is_some() => return Ok((crate::fbdev::INODE, 0, 0o020220)),
            _ => {}
        }
        if let Some(folder) = self.archive_directory(name) {
            return Ok(folder.stat());
        }
        let file = self.lookup_file(name)?;
        Ok((file.inode, file.bytes.len() as u64, 0o100444))
    }

    fn mkdir(&mut self, directory: u64, address: u64, mode: u32) -> Syscall {
        let mut buffer = [0; 512];
        let name = path(address as usize, &mut buffer)?;
        if !name.starts_with('/') && directory as i32 != AT_FDCWD as i32 {
            return Err(BAD_FD);
        }
        if !session::Session::contains(name) {
            return Err(30);
        } // EROFS
        self.io.session.mkdir(name.trim_end_matches('/'), mode)
    }

    fn unlink(&mut self, fd: u64, address: u64, flags: u64) -> Syscall {
        if flags != 0 {
            return Err(95); // Directory removal is separate from unlinking regular files.
        }
        let mut buffer = [0; 512];
        let name = self.path_at(fd, address as usize, &mut buffer)?;
        if !session::Session::contains(name) {
            self.path_stat(name)?;
            return Err(30); // EROFS
        }
        self.io.session.unlink(name)
    }

    fn rename(&mut self, source_fd: u64, source: u64, destination_fd: u64, destination: u64) -> Syscall {
        let mut source_buffer = [0; 512];
        let mut destination_buffer = [0; 512];
        let source = self.path_at(source_fd, source as usize, &mut source_buffer)?;
        let destination = self.path_at(destination_fd, destination as usize, &mut destination_buffer)?;
        match (session::Session::contains(source), session::Session::contains(destination)) {
            (true, true) => self.io.session.rename(source, destination),
            (false, false) => {
                self.path_stat(source)?;
                Err(30) // EROFS
            }
            _ => {
                self.path_stat(source)?;
                Err(18) // EXDEV
            }
        }
    }

    fn readlink(&self, directory: u64, address: u64, output: u64, capacity: u64) -> Syscall {
        if capacity as i32 <= 0 {
            return Err(INVALID);
        }
        let mut name = [0; 512];
        let name = path(address as usize, &mut name)?;
        if !name.starts_with('/') && directory as i32 != AT_FDCWD as i32 {
            return Err(BAD_FD);
        }
        if name != SELF_EXE {
            self.path_stat(name)?;
            return Err(INVALID);
        }
        let mut target = [0; 512];
        let start = APP_DIR.len() + 1;
        let length = start + self.process.executable.name.len();
        if length > target.len() {
            return Err(36); // ENAMETOOLONG
        }
        target[..APP_DIR.len()].copy_from_slice(APP_DIR.as_bytes());
        target[APP_DIR.len()] = b'/';
        target[start..length].copy_from_slice(self.process.executable.name.as_bytes());
        let count = length.min(capacity as u32 as usize);
        write_user(output, &target[..count])?;
        Ok(count as u64)
    }

    fn mmap(&mut self, args: [u64; 6]) -> Syscall {
        let [start, length, protection, flags, fd, offset] = args;
        const SHARED: u64 = 1;
        const PRIVATE: u64 = 2;
        const FIXED: u64 = 0x10;
        const ANONYMOUS: u64 = 0x20;
        const DENY_WRITE: u64 = 0x800;
        const NO_RESERVE: u64 = 0x4000;
        const STACK: u64 = 0x20000;
        let reserve_only = protection == 0 && flags & ANONYMOUS != 0;
        let shared = flags & (PRIVATE | SHARED) == SHARED;
        if !(shared || flags & (PRIVATE | SHARED) == PRIVATE)
            || (shared && flags & ANONYMOUS != 0)
            || flags & !(SHARED | PRIVATE | FIXED | ANONYMOUS | DENY_WRITE | NO_RESERVE | STACK) != 0
            || offset & (PAGE as u64 - 1) != 0
            || !(1..=MMAP_LENGTH).contains(&(length as usize))
        {
            return Err(INVALID);
        }
        let protection = if flags & ANONYMOUS != 0 {
            Protection::anonymous(protection)
        } else {
            Protection::new(protection)
        }
        .ok_or(ACCESS)?;
        let length = round_up(length as usize).ok_or(INVALID)?;
        let fixed = flags & FIXED != 0;
        let start = if fixed {
            start as usize
        } else {
            let hint = start as usize & !(PAGE - 1);
            let hinted = hint.checked_add(length).filter(|&end| hint >= MMAP_BASE && end <= MMAP_END);
            hinted
                .and_then(|end| Memory::find_unused(hint, end, length))
                .or_else(|| Memory::find_unused(self.vm().mmap_cursor, MMAP_END, length))
                .or_else(|| Memory::find_unused(MMAP_BASE, MMAP_END, length))
                .ok_or(NO_MEMORY)?
        };
        let (start, end) = span(start, length)?;
        if start < MMAP_BASE || end > MMAP_END {
            return Err(NO_MEMORY);
        }
        if shared {
            match self.object(fd)? {
                Object::MemoryFile(file) => {
                    if file.mode == 1 {
                        return Err(ACCESS);
                    }
                    let vm = self.process.vm.as_mut().or(self.shared_vm.as_deref_mut()).unwrap();
                    self.io.memfiles.file(file.index).map(
                        &mut vm.memory, start, length, offset as usize, protection, file.mode == 2,
                    )?;
                }
                Object::File(file) => {
                    if protection.writable() || protection.executable() {
                        return Err(ACCESS);
                    }
                    let offset = offset as usize;
                    let limit = offset.checked_add(length).ok_or(INVALID)?;
                    if limit > file.bytes.len().next_multiple_of(PAGE) {
                        return Err(INVALID);
                    }
                    let data = &file.bytes[offset..limit.min(file.bytes.len())];
                    self.vm().memory.map_immutable(start, length, protection, data)
                        .map_err(|_| NO_MEMORY)?;
                }
                _ => return Err(19), // ENODEV
            }
            if !fixed {
                self.vm().mmap_cursor = end;
            }
            return Ok(start as u64);
        }
        if flags & ANONYMOUS == 0 {
            let file = self.file(fd)?.bytes;
            let offset = offset as usize;
            let tail = file.get(offset..).ok_or(INVALID)?;
            if file.len() >= archive_cache::MIN_BYTES {
                let vm = self.process.vm.as_mut().or(self.shared_vm.as_deref_mut()).unwrap();
                self.io.archive_cache
                    .map_private(&mut vm.memory, start, end, protection, file, offset)
            } else {
                self.vm().memory.replace(start, end, protection, &tail[..tail.len().min(length)])
            }
        } else if reserve_only {
            self.vm().memory.reserve(start, end)
        } else {
            self.vm().memory.replace(start, end, protection, &[])
        }
        .map_err(|_| NO_MEMORY)?;
        if !fixed {
            self.vm().mmap_cursor = end;
        }
        Ok(start as u64)
    }

    fn brk(&mut self, requested: usize) -> Syscall {
        let vm = self.vm();
        if vm.heap == 0 || requested < vm.heap || requested > APP_END {
            return Ok(vm.brk as u64);
        }
        let previous = round_up(vm.brk).ok_or(NO_MEMORY)?;
        let next = round_up(requested).ok_or(NO_MEMORY)?;
        if next > previous {
            if self.vm().memory.replace(previous, next, Protection::new(3).unwrap(), &[]).is_err()
                && (self.io.archive_cache.reclaim_unused() == 0
                    || self.vm().memory.replace(previous, next, Protection::new(3).unwrap(), &[]).is_err())
            {
                return Ok(self.vm().brk as u64);
            }
        } else if next < previous {
            self.vm().memory.release(next, previous);
        }
        self.vm().brk = requested;
        Ok(requested as u64)
    }

    fn ioctl(&mut self, fd: u64, request: u64, address: u64) -> Syscall {
        const FIONBIO: u64 = 0x5421;
        const FIONREAD: u64 = 0x541b;
        let object = self.object(fd)?;
        if request == FIONBIO {
            let mut enabled = [0; 4];
            memory::user_read(address as usize, &mut enabled).map_err(|_| FAULT)?;
            let flags = self.fcntl(fd, 3, 0)?;
            let nonblocking = if i32::from_ne_bytes(enabled) == 0 { 0 } else { NONBLOCK };
            return self.fcntl(fd, 4, (flags & !NONBLOCK) | nonblocking);
        }
        if request == FIONREAD {
            let bytes = match object {
                Object::Local(endpoint) => self.io.local.queued_bytes(endpoint),
                Object::Unix(socket) => socket.queued_bytes()?,
                _ => return Err(25), // ENOTTY
            };
            memory::user_write(address as usize, &bytes.to_ne_bytes(), true).map_err(|_| FAULT)?;
            return Ok(0);
        }
        match object {
            Object::Input { .. } if request == inputdev::GET_CAPABILITIES => {
                let capabilities = self.io.foreground.as_ref().unwrap().capabilities();
                write_user(address, &capabilities.to_ne_bytes())?;
                Ok(0)
            }
            Object::Framebuffer { .. } => crate::fbdev::ioctl(self.io.scanout().unwrap(), request, address),
            _ => Err(25), // ENOTTY
        }
    }

    fn syscall(&mut self, number: u64, args: [u64; 6]) -> Syscall {
        let [a, b, c, d, ..] = args;
        match number {
            0 => match self.object(a)? {
                Object::File(_) => self.read(a, b, c, None),
                Object::Directory(_) => Err(21),
                Object::Session(_) => self.session_io(a, b, c, None, false),
                Object::MemoryFile(_) => self.memfile_io(a, b, c, None, false),
                Object::Tcp(index) => self.io.streams.receive(index, b, c, 0),
                Object::Udp(index) => self.io.streams.receive_datagram(index, [b, c, 0, 0, 0]),
                Object::Unix(_) => Err(107),
                Object::Local(endpoint) | Object::Pipe(endpoint, false) => self.local_read(endpoint, b, c, 0),
                Object::Pipe(_, true) => Err(BAD_FD),
                Object::Event(_) => self.event_io(a, b, c, false),
                Object::Epoll(_) => Err(INVALID),
                Object::Input { .. } => self.io.foreground.as_mut().unwrap().read(b, c),
                Object::Framebuffer { .. } | Object::Console { .. } => Err(BAD_FD),
                Object::Null { mode, .. } => {
                    if mode == 1 {
                        Err(BAD_FD)
                    } else {
                        Ok(0)
                    }
                }
            },
            1 => match self.object(a)? {
                Object::File(_) | Object::Input { .. } => Err(BAD_FD),
                Object::Directory(_) => Err(BAD_FD),
                Object::Session(_) => self.session_io(a, b, c, None, true),
                Object::MemoryFile(_) => self.memfile_io(a, b, c, None, true),
                Object::Tcp(index) => self.io.streams.send(index, b, c, 0),
                Object::Udp(index) => self.io.streams.send_datagram(index, [b, c, 0, 0, 0]),
                Object::Unix(_) => Err(107),
                Object::Local(endpoint) => self.io.local.send(endpoint, b, c, 0),
                Object::Pipe(endpoint, true) => self.io.local.pipe_write(endpoint, b, c),
                Object::Pipe(_, false) => Err(BAD_FD),
                Object::Event(_) => self.event_io(a, b, c, true),
                Object::Epoll(_) => Err(INVALID),
                Object::Null { mode, .. } => Self::discard(mode, b, c),
                Object::Framebuffer { .. } => self.write_framebuffer(a, b, c, None),
                Object::Console { output: true, .. } => {
                    let size = c.min(4096) as usize;
                    memory::user_text(b as usize, size).map_err(|_| FAULT)?;
                    Ok(size as u64)
                }
                Object::Console { output: false, .. } => Err(BAD_FD),
            },
            2 => self.open(AT_FDCWD, a as usize, b, c as u32),
            3 => self.close(a),
            4 | 6 => self.stat_at(AT_FDCWD, a as usize, b, 0),
            5 => self.fstat(a, b),
            8 | 17 => match self.object(a)? {
                Object::File(_) | Object::Session(_) | Object::MemoryFile(_) | Object::Directory(_)
                    if number == 8 => {
                    self.seek(a, b as i64, c)
                }
                Object::File(_) => self.read(a, b, c, Some(d as usize)),
                Object::Directory(_) => Err(21),
                Object::Session(_) => self.session_io(a, b, c, Some(d as usize), false),
                Object::MemoryFile(_) => self.memfile_io(a, b, c, Some(d as usize), false),
                Object::Null { mode, .. } => {
                    if number == 17 && mode == 1 {
                        Err(BAD_FD)
                    } else {
                        Ok(0)
                    }
                }
                _ => Err(29), // ESPIPE
            },
            9 => self.mmap(args),
            10 => {
                let (start, end) = span(a as usize, b as usize)?;
                let protection = Protection::new(c).ok_or(ACCESS)?;
                self.vm().memory
                    .protect(start, end, protection)
                    .map(|_| 0)
                    .map_err(|reason| if reason == "invalid shared mapping protection" { ACCESS } else { NO_MEMORY })
            }
            11 => {
                let (start, end) = span(a as usize, b as usize)?;
                if start < MMAP_BASE || end > MMAP_END {
                    return Err(INVALID);
                }
                self.vm().memory.release(start, end);
                Ok(0)
            }
            12 => self.brk(a as usize),
            18 => match self.object(a)? {
                Object::Session(_) => self.session_io(a, b, c, Some(d as usize), true),
                Object::MemoryFile(_) => self.memfile_io(a, b, c, Some(d as usize), true),
                Object::Framebuffer { .. } if (d as i64) >= 0 => self.write_framebuffer(a, b, c, Some(d as usize)),
                Object::Framebuffer { .. } => Err(INVALID),
                Object::Null { mode, .. } => Self::discard(mode, b, c),
                Object::File(_) => Err(BAD_FD),
                _ => Err(29),
            },
            20 => match self.object(a)? {
                Object::Console { output: true, .. } => cpu::console_writev(b as usize, c),
                Object::Pipe(endpoint, true) => self.io.local.pipe_writev(endpoint, b, c),
                _ => Err(BAD_FD),
            },
            16 => self.ioctl(a, b, c),
            21 => {
                let mut buffer = [0; 512];
                let name = path(a as usize, &mut buffer)?;
                if session::Session::contains(name) {
                    return self.io.session.access(name.trim_end_matches('/'), b);
                }
                self.path_stat(name)?;
                Ok(0)
            }
            22 => self.pipe(a, 0),
            32 => self.duplicate(a, 0, false, false),
            33 => self.duplicate(a, b, true, false),
            41 => {
                let fd = self.next_fd()?;
                let socket = if a == 1 {
                    Object::Unix(unix::Socket::open(b, c)?)
                } else if b & !(NONBLOCK | CLOEXEC) == 2 {
                    Object::Udp(self.io.streams.open_datagram(a, c, b & NONBLOCK != 0)?)
                } else {
                    Object::Tcp(self.io.streams.open(a, b, c)?)
                };
                self.install(fd, socket, b);
                Ok(fd as u64)
            }
            42..=52 | 54 | 55 | 288 => self.socket_syscall(number, args),
            53 => self.socketpair(a, b, c, d),
            63 => system::uname(a),
            72 => self.fcntl(a, b, c),
            79 => {
                let mut directory = [0; APP_DIR.len() + 1];
                if b < directory.len() as u64 {
                    return Err(34); // ERANGE
                }
                directory[..APP_DIR.len()].copy_from_slice(APP_DIR.as_bytes());
                write_user(a, &directory)?;
                Ok(directory.len() as u64)
            }
            74 | 75 if matches!(self.object(a)?, Object::Session(_) | Object::MemoryFile(_)) => Ok(0),
            77 => {
                let object = self.object(a)?;
                if (b as i64) < 0 {
                    return Err(INVALID);
                }
                match object {
                    Object::MemoryFile(file) if file.mode != 0 => {
                        self.io.memfiles.file_mut(file.index).resize(b as usize)?;
                    }
                    Object::Session(file) if file.flags & 3 != 0 => {
                        self.io.session.resize(file.index, b as usize)?;
                    }
                    Object::MemoryFile(_) | Object::Session(_) => return Err(INVALID),
                    _ => return Err(NO_SYSCALL),
                }
                Ok(0)
            }
            82 => self.rename(AT_FDCWD, a, AT_FDCWD, b),
            83 => self.mkdir(AT_FDCWD, a, b as u32),
            87 => self.unlink(AT_FDCWD, a, 0),
            89 => self.readlink(AT_FDCWD, a, b, c),
            96 => clock::gettimeofday(a, b),
            97 if b != 0 => self.limits(0, a, 0, b),
            97 | 160 if b == 0 => Err(FAULT),
            160 => self.limits(0, a, b, 0),
            102 | 104 | 107 | 108 => Ok(u64::from(SESSION_UID)), // Session UID and GID.
            110 => Ok(u64::from(self.process.parent)),
            118 | 120 => system::res_ids([a, b, c]),
            140 if a as u32 == 0 => {
                if b as u32 == 0 || b as u32 == pid() {
                    Ok(20) // The Linux syscall encodes nice 0 as 20.
                } else {
                    Err(3)
                }
            }
            201 => clock::time(a),
            213 if (a as i32) > 0 => self.epoll_create(0),
            213 => Err(INVALID),
            217 => self.getdents(a, b, c as u32 as usize),
            228 | 229 => clock::gettime(a as i32, b, number == 229),
            233 => self.epoll_control(a, b, c, d),
            257 => self.open(a, b as usize, c, d as u32),
            258 => self.mkdir(a, b, c as u32),
            262 => self.stat_at(a, b as usize, c, d),
            263 => self.unlink(a, b, c),
            264 => self.rename(a, b, c, d),
            267 => self.readlink(a, b, c, d),
            284 => self.eventfd(a, 0),
            285 => {
                let object = self.object(a)?;
                let (offset, length) = (c as i64, d as i64);
                if offset < 0 || length <= 0 {
                    return Err(INVALID);
                }
                let end = offset.checked_add(length).ok_or(27u64)? as usize; // EFBIG
                match object {
                    Object::MemoryFile(file) if file.mode != 0 && b as u32 == 0 => {
                        let file = self.io.memfiles.file_mut(file.index);
                        if end > file.size {
                            file.resize(end)?;
                        }
                        Ok(0)
                    }
                    Object::File(_) | Object::MemoryFile(MemoryFile { mode: 0, .. }) => Err(BAD_FD),
                    _ => Err(95), // EOPNOTSUPP
                }
            }
            290 => self.eventfd(a, b),
            291 => self.epoll_create(a),
            292 if a == b || c & !CLOEXEC != 0 => Err(INVALID),
            292 => self.duplicate(a, b, true, c != 0),
            293 => self.pipe(a, b),
            302 => self.limits(a, b, c, d),
            318 => {
                let flags = c as u32;
                if flags & !7 != 0 || flags & 6 == 6 {
                    return Err(INVALID);
                }
                let mut bytes = [0u8; 256];
                let count = bytes.len().min(b as usize);
                if count != 0 && !cpu::fill_random(&mut bytes[..count]) {
                    return Err(AGAIN);
                }
                write_user(a, &bytes[..count])?;
                Ok(count as u64)
            }
            316 if args[4] == 0 => self.rename(a, b, c, d),
            319 => self.memfd(a, u64::from(b as u32)),
            _ => Err(NO_SYSCALL),
        }
    }

    fn socket_syscall(&mut self, number: u64, [fd, b, c, d, e, f]: [u64; 6]) -> Syscall {
        match (self.object(fd)?, number) {
            (
                Object::File(_)
                | Object::Directory(_)
                | Object::Session(_)
                | Object::MemoryFile(_)
                | Object::Pipe(_, _)
                | Object::Event(_)
                | Object::Epoll(_)
                | Object::Null { .. }
                | Object::Input { .. }
                | Object::Framebuffer { .. }
                | Object::Console { .. },
                _,
            ) => Err(88),
            (Object::Unix(_), 42) => self.unix_connect(fd, b, c),
            (Object::Unix(_), 43) => self.unix_accept(fd, b, c, 0),
            (Object::Unix(_), 288) => self.unix_accept(fd, b, c, d),
            (Object::Unix(_), 49) => self.unix_bind(fd, b, c),
            (Object::Unix(_), 50) => self.unix_listen(fd, b as i32),
            (Object::Unix(_), 55) => self.unix_getsockopt(fd, b, c, d, e),
            (Object::Local(_), 42) => Err(106), // EISCONN
            (Object::Tcp(index), 42) => self.io.streams.connect(index, b, c),
            (Object::Local(endpoint), 44) if e == 0 => self.io.local.send(endpoint, b, c, d),
            (Object::Tcp(index), 44) if e == 0 => self.io.streams.send(index, b, c, d),
            (Object::Local(endpoint), 45) if e == 0 && f == 0 => {
                self.local_read(endpoint, b, c, d)
            }
            (Object::Tcp(index), 45) if e == 0 && f == 0 => self.io.streams.receive(index, b, c, d),
            (Object::Udp(index), 42) => self.io.streams.connect_datagram(index, b, c),
            (Object::Udp(index), 44) => self.io.streams.send_datagram(index, [b, c, d, e, f]),
            (Object::Udp(index), 45) => self.io.streams.receive_datagram(index, [b, c, d, e, f]),
            (Object::Udp(index), 49) => self.io.streams.bind_datagram(index, b, c),
            (Object::Udp(index), 54) => self.io.streams.datagram_setsockopt(index, b, c, d, e),
            (Object::Udp(index), 55) => self.io.streams.datagram_getsockopt(index, b, c, d, e),
            (Object::Udp(index), 51 | 52) => self.io.streams.datagram_name(index, b, c, number == 52),
            (_, 44 | 45) => Err(95), // Address-returning and send-to-address forms are unavailable.
            (Object::Local(endpoint), 46) => self.send_message(endpoint, b, c),
            (Object::Local(endpoint), 47) => self.receive_message(endpoint, b, c),
            (Object::Local(endpoint), 48) => self.io.local.shutdown(endpoint, b),
            (Object::Local(endpoint), 54) => self.io.local.setsockopt(endpoint, b, c, d, e),
            (Object::Local(endpoint), 55) => self.io.local.getsockopt(endpoint, b, c, d, e),
            (Object::Tcp(index), 51 | 52) => self.io.streams.tcp_name(index, b, c, number == 52),
            (Object::Tcp(index), 54) => self.io.streams.tcp_setsockopt(index, b, c, d, e),
            (Object::Tcp(index), 55) => self.io.streams.tcp_getsockopt(index, b, c, d, e),
            _ => Err(NO_SYSCALL),
        }
    }

    fn discard(mode: u64, address: u64, count: u64) -> Syscall {
        if mode == 0 {
            return Err(BAD_FD);
        }
        let size = count.min(0x7ffff000) as usize;
        if size != 0
            && (!memory::user_addr(address as usize)
                || !(address as usize)
                    .checked_add(size - 1)
                    .is_some_and(memory::user_addr))
        {
            return Err(FAULT);
        }
        Ok(size as u64)
    }

    fn inspect_poll(&mut self, records: &mut [u8]) -> u64 {
        const POLLNVAL: u16 = 32;
        self.io.streams.pump();
        self.io.refresh_epoll();
        let mut ready = 0;
        for record in records.chunks_exact_mut(8) {
            let fd = i32::from_ne_bytes(record[..4].try_into().unwrap());
            let events = u16::from_ne_bytes([record[4], record[5]]);
            let result = match fd {
                ..=-1 => 0,
                _ => match self.object(fd as u64) {
                    Ok(Object::Epoll(handle)) => {
                        if self.io.epolls.readable(handle) { events & net::IN } else { 0 }
                    }
                    Ok(object) => Io::readiness(&mut self.io.streams, &self.io.local, &self.io.unix, &mut self.io.foreground, object, events),
                    Err(_) => POLLNVAL,
                },
            };
            record[6..8].copy_from_slice(&result.to_ne_bytes());
            ready += u64::from(result != 0);
        }
        ready
    }
}

#[derive(Clone, Copy)]
pub struct EpollRequest {
    handle: epoll::Handle,
    address: usize,
    max: usize,
}

impl EpollRequest {
    pub fn new(fd: u64, address: u64, max: u64) -> Result<Self, u64> {
        let handle = with_run(|run| match run.access(pid()).object(fd)? {
            Object::Epoll(handle) => Ok(handle),
            _ => Err(INVALID),
        })
        .ok_or(NO_SYSCALL)??;
        let max = max as i32 as usize;
        if !(1..=i32::MAX as usize / epoll::EVENT_BYTES).contains(&max) {
            return Err(INVALID);
        }
        let address = address as usize;
        let end = address.checked_add(max * epoll::EVENT_BYTES - 1).ok_or(FAULT)?;
        if !memory::user_addr(address) || !memory::user_addr(end) {
            return Err(FAULT);
        }
        Ok(Self { handle, address, max })
    }

    pub fn check(self, expired: bool) -> Option<Syscall> {
        let result = with_run(|run| {
            run.io.streams.pump();
            run.io.refresh_epoll();
            run.io.epolls.collect(self.handle, self.address, self.max)
        })
        .unwrap_or(Err(NO_SYSCALL));
        match result {
            Ok(0) if !expired => None,
            result => Some(result),
        }
    }
}

const MAX_POLL_FDS: usize = FILES;

#[derive(Clone, Copy)]
pub struct PollRequest {
    address: u64,
    count: usize,
    records: [u8; MAX_POLL_FDS * 8],
}

impl PollRequest {
    pub fn new(address: u64, count: u64) -> Result<Self, u64> {
        if count > MAX_POLL_FDS as u64 {
            return Err(INVALID);
        }
        let mut request = Self {
            address,
            count: count as usize,
            records: [0; MAX_POLL_FDS * 8],
        };
        let bytes = &mut request.records[..request.count * 8];
        memory::user_read(address as usize, bytes).map_err(|_| FAULT)?;
        memory::user_write(address as usize, bytes, false).map_err(|_| FAULT)?;
        Ok(request)
    }

    pub fn check(&mut self, expired: bool) -> Option<Syscall> {
        let records = &mut self.records[..self.count * 8];
        let Some(ready) = with_run(|run| run.access(pid()).inspect_poll(records)) else {
            return Some(Err(NO_SYSCALL));
        };
        if ready == 0 && !expired {
            return None;
        }
        Some(write_user(self.address, records).map(|_| ready))
    }
}
