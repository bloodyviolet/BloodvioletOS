//! Cooperative Linux scheduling for a desktop application and its children.
use core::{ops::{Deref, DerefMut}, time::Duration};

use super::signals::{Actions, SignalThread};
use super::{clean_fpu, idle, memory, msr, read_msr, stop, Frame, FxState, FS_BASE, GS_BASE};
use crate::{
    clock,
    linux::{self, EpollRequest, PendingIo, PollRequest, MAX_CHILDREN, SESSION_PID},
};

const THREADS_PER_PROCESS: usize = 256;
const THREADS: usize = THREADS_PER_PROCESS * (MAX_CHILDREN + 1);
const CLONE_VM: u64 = 0x100;
const CLONE_FS: u64 = 0x200;
const CLONE_FILES: u64 = 0x400;
const CLONE_SIGHAND: u64 = 0x800;
const CLONE_THREAD: u64 = 0x10000;
const CLONE_VFORK: u64 = 0x4000;
const VFORK_SIGCHLD: u64 = CLONE_VFORK | CLONE_VM | 17;
const CLONE_SYSVSEM: u64 = 0x40000;
const CLONE_SETTLS: u64 = 0x80000;
const CLONE_PARENT_SETTID: u64 = 0x100000;
const CLONE_CHILD_CLEARTID: u64 = 0x200000;
const CLONE_CHILD_SETTID: u64 = 0x1000000;
const SIGCHLD: u64 = 17;
const FORK_FLAGS: u64 = SIGCHLD | CLONE_CHILD_CLEARTID | CLONE_CHILD_SETTID;
const REQUIRED: u64 = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;
const SUPPORTED: u64 =
    REQUIRED | CLONE_SYSVSEM | CLONE_SETTLS | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID;
const FUTEX_PRIVATE: u32 = 128;
const FUTEX_REALTIME: u32 = 256;
const FUTEX_ALL_BITS: u32 = u32::MAX;
const TIMED_OUT: u64 = 110;

struct Context {
    frame: Frame,
    fx: FxState,
    fs: u64,
    gs: u64,
}

struct Thread {
    pid: u32,
    tid: u32,
    clear_tid: usize,
    waiting: Option<Wait>,
    suspended: Option<Context>,
    signals: SignalThread,
}

// Large wait records and saved registers consume one frame per live thread.
struct ThreadSlot(memory::SharedFrame);

impl ThreadSlot {
    fn new(thread: Thread) -> Result<Self, u64> {
        const _: () = assert!(size_of::<Thread>() <= memory::PAGE && memory::PAGE % align_of::<Thread>() == 0);
        let frame = memory::SharedFrame::new().map_err(|_| 11u64)?;
        unsafe { frame.as_ptr().cast::<Thread>().write(thread) };
        Ok(Self(frame))
    }
}

impl Deref for ThreadSlot {
    type Target = Thread;

    fn deref(&self) -> &Thread {
        unsafe { &*self.0.as_ptr().cast::<Thread>() }
    }
}

impl DerefMut for ThreadSlot {
    fn deref_mut(&mut self) -> &mut Thread {
        unsafe { &mut *self.0.as_ptr().cast::<Thread>() }
    }
}

impl Drop for ThreadSlot {
    fn drop(&mut self) {
        unsafe { self.0.as_ptr().cast::<Thread>().drop_in_place() };
        self.0.release();
    }
}

#[derive(Clone, Copy)]
enum Wait {
    Futex {
        space: u32,
        address: usize,
        mask: u32,
        deadline: Option<Duration>,
    },
    Sleep(Duration),
    Readiness {
        request: Readiness,
        deadline: Option<Duration>,
    },
    Vfork,
    Child(ChildWait),
}

impl Wait {
    fn deadline(self) -> Option<Duration> {
        match self {
            Self::Futex { deadline, .. } => deadline,
            Self::Sleep(deadline) => Some(deadline),
            Self::Readiness { deadline, .. } => deadline,
            Self::Vfork | Self::Child(_) => None,
        }
    }

    fn can_progress_while_idle(self) -> bool {
        self.deadline().is_some() || matches!(self, Self::Readiness { .. })
    }
}

#[derive(Clone, Copy)]
enum Readiness {
    Poll(PollRequest),
    Epoll(EpollRequest),
    Io(PendingIo),
}

impl Readiness {
    fn check(self, expired: bool) -> Option<Result<u64, u64>> {
        match self {
            Self::Poll(mut request) => request.check(expired),
            Self::Epoll(request) => request.check(expired),
            Self::Io(request) => request.check(),
        }
    }
}

struct Child {
    pid: u32,
    parent: u32,
    vfork_caller: Option<usize>,
    leader_exit: Option<u32>,
    status: Option<u32>,
    actions: Actions,
}

#[derive(Clone, Copy)]
enum ChildOutput {
    Status(usize),
    Siginfo(usize),
}

#[derive(Clone, Copy)]
struct ChildWait {
    pid: i32,
    output: ChildOutput,
    nohang: bool,
    keep: bool,
}

impl ChildWait {
    fn from_frame(frame: &Frame) -> Result<Self, u64> {
        if frame.rax == 61 {
            let pid = frame.rdi as i32;
            if pid == 0 || pid < -1 || frame.rdx & !1 != 0 || frame.r10 != 0 {
                return Err(22);
            }
            return Ok(Self {
                pid,
                output: ChildOutput::Status(frame.rsi as usize),
                nohang: frame.rdx & 1 != 0,
                keep: false,
            });
        }
        const WEXITED: u64 = 4;
        const WNOWAIT: u64 = 0x01000000;
        let pid = match frame.rdi {
            0 => -1, // P_ALL
            1 if frame.rsi as i32 > 0 => frame.rsi as i32, // P_PID
            _ => return Err(22),
        };
        if frame.r10 & WEXITED == 0 || frame.r10 & !(WEXITED | WNOWAIT | 1) != 0 || frame.r8 != 0 {
            return Err(22);
        }
        Ok(Self {
            pid,
            output: ChildOutput::Siginfo(frame.rdx as usize),
            nohang: frame.r10 & 1 != 0,
            keep: frame.r10 & WNOWAIT != 0,
        })
    }

    fn report(self, child: Option<(u32, u32)>) -> Result<u64, u64> {
        match self.output {
            ChildOutput::Status(address) => {
                let Some((pid, status)) = child else { return Ok(0) };
                if address != 0 {
                    memory::user_write(address, &status.to_ne_bytes(), true).map_err(|_| 14u64)?;
                }
                Ok(u64::from(pid))
            }
            ChildOutput::Siginfo(address) => {
                if address != 0 {
                    let mut info = [0; 128];
                    if let Some((pid, status)) = child {
                        let signal = status & 0x7f;
                        let (code, value) = if signal == 0 { (1u32, status >> 8) } else { (2, signal) };
                        for (at, word) in [(0, 17u32), (8, code), (16, pid), (20, linux::SESSION_UID), (24, value)] {
                            info[at..at + 4].copy_from_slice(&word.to_ne_bytes());
                        }
                    }
                    memory::user_write(address, &info, true).map_err(|_| 14u64)?;
                }
                Ok(0)
            }
        }
    }
}

struct Scheduler {
    threads: [Option<ThreadSlot>; THREADS],
    current: usize,
    next_tid: u32,
    leader_exit: Option<u32>,
    actions: Actions,
    children: [Option<Child>; MAX_CHILDREN],
}

static mut SCHEDULER: Scheduler = Scheduler::new();

impl Scheduler {
    const fn new() -> Self {
        Self {
            threads: [const { None }; THREADS],
            current: 0,
            next_tid: 2,
            leader_exit: None,
            actions: Actions::new(),
            children: [const { None }; MAX_CHILDREN],
        }
    }

    fn actions(&mut self, pid: u32) -> &mut Actions {
        if pid == SESSION_PID {
            &mut self.actions
        } else {
            &mut self.child(pid).actions
        }
    }

    fn current_signal_state(&mut self) -> (&mut Actions, &mut SignalThread) {
        let thread = self.threads[self.current].as_mut().unwrap();
        let actions = if thread.pid == SESSION_PID {
            &mut self.actions
        } else {
            &mut self.children.iter_mut().flatten().find(|child| child.pid == thread.pid).unwrap().actions
        };
        (actions, &mut thread.signals)
    }

    fn next_tid(&self) -> Result<u32, u64> {
        self.next_tid
            .checked_add(1)
            .filter(|&id| id <= i32::MAX as u32)
            .ok_or(11u64)
    }

    fn child(&mut self, pid: u32) -> &mut Child {
        self.children.iter_mut().flatten().find(|child| child.pid == pid).unwrap()
    }

    fn count_threads(&self, pid: u32) -> usize {
        self.threads.iter().flatten().filter(|thread| thread.pid == pid).count()
    }

    fn affinity(&self, tid: u32, length: usize, address: usize) -> Result<u64, u64> {
        let size = core::mem::size_of::<usize>();
        if length < size || length % size != 0 {
            return Err(22);
        }
        if tid != 0 && !self.threads.iter().flatten().any(|thread| thread.tid == tid) {
            return Err(3);
        }
        memory::user_write(address, &1usize.to_ne_bytes(), true).map_err(|_| 14u64)?;
        Ok(size as u64)
    }

    fn clone_thread(&mut self, frame: &Frame, fx: &FxState) -> Result<u64, u64> {
        let flags = frame.rdi;
        let stack = frame.rsi as usize;
        let tls = frame.r8;
        if flags & REQUIRED != REQUIRED || flags & !SUPPORTED != 0 || !memory::user_addr(stack) {
            return Err(22); // EINVAL
        }
        if flags & CLONE_SETTLS != 0 && tls != 0 && !memory::user_addr(tls as usize) {
            return Err(22);
        }
        let pid = linux::pid();
        if self.count_threads(pid) == THREADS_PER_PROCESS {
            return Err(11);
        }
        memory::user_write(stack - 1, &[0], false).map_err(|_| 14u64)?;
        let slot = self.threads.iter().position(Option::is_none).ok_or(11u64)?;
        let tid = self.next_tid;
        let next_tid = self.next_tid()?;
        let mut child = *frame;
        child.rax = 0;
        child.rsp = stack as u64;
        let fs = if flags & CLONE_SETTLS != 0 {
            tls
        } else {
            unsafe { read_msr(FS_BASE) }
        };
        let clear_tid = if flags & CLONE_CHILD_CLEARTID != 0 {
            frame.r10 as usize
        } else {
            0
        };
        let thread = ThreadSlot::new(Thread {
            pid,
            tid,
            clear_tid,
            signals: SignalThread::new(self.threads[self.current].as_ref().unwrap().signals.mask),
            waiting: None,
            suspended: Some(Context {
                frame: child,
                fx: *fx,
                fs,
                gs: unsafe { read_msr(GS_BASE) },
            }),
        })?;
        if flags & CLONE_PARENT_SETTID != 0 {
            memory::user_write(frame.rdx as usize, &tid.to_ne_bytes(), true).map_err(|_| 14u64)?;
        }
        self.threads[slot] = Some(thread);
        self.next_tid = next_tid;
        Ok(u64::from(tid))
    }

    fn vfork(&mut self, frame: &mut Frame, fx: &mut FxState, stack: usize) -> Result<(), u64> {
        if linux::pid() != SESSION_PID {
            return Err(11);
        }
        let child_slot = self.children.iter().position(Option::is_none).ok_or(11u64)?;
        if stack != 0 {
            let bottom = stack.checked_sub(1).ok_or(14u64)?;
            memory::user_write(bottom, &[0], false).map_err(|_| 14u64)?;
        }
        let slot = self.threads.iter().position(Option::is_none).ok_or(11u64)?;
        let child_pid = self.next_tid;
        let next_tid = self.next_tid()?;
        let mut child_frame = *frame;
        child_frame.rax = 0;
        if stack != 0 {
            child_frame.rsp = stack as u64;
        }
        let thread = ThreadSlot::new(Thread {
            pid: child_pid,
            tid: child_pid,
            clear_tid: 0,
            waiting: None,
            suspended: Some(Context {
                frame: child_frame,
                fx: *fx,
                fs: unsafe { read_msr(FS_BASE) },
                gs: unsafe { read_msr(GS_BASE) },
            }),
            signals: SignalThread::new(self.threads[self.current].as_ref().unwrap().signals.mask),
        })?;
        linux::create_vfork(child_pid)?;
        self.threads[slot] = Some(thread);
        self.children[child_slot] = Some(Child {
            pid: child_pid,
            parent: SESSION_PID,
            vfork_caller: Some(self.current),
            leader_exit: None,
            status: None,
            actions: self.actions,
        });
        self.next_tid = next_tid;
        self.threads[self.current].as_mut().unwrap().waiting = Some(Wait::Vfork);
        self.suspend(frame, fx);
        self.resume(slot, frame, fx);
        Ok(())
    }

    fn fork(&mut self, frame: &Frame, fx: &FxState, flags: u64) -> Result<u64, u64> {
        let parent = linux::pid();
        let child_slot = self.children.iter().position(Option::is_none).ok_or(11u64)?;
        let thread_slot = self.threads.iter().position(Option::is_none).ok_or(11u64)?;
        let child_pid = self.next_tid;
        let next_tid = self.next_tid()?;
        let address = frame.r10 as usize;
        if flags & CLONE_CHILD_SETTID != 0 {
            memory::user_write(address, &[0; 4], false).map_err(|_| 14u64)?;
        }
        let mut child = *frame;
        child.rax = 0;
        let thread = ThreadSlot::new(Thread {
            pid: child_pid,
            tid: child_pid,
            clear_tid: if flags & CLONE_CHILD_CLEARTID != 0 { address } else { 0 },
            waiting: None,
            suspended: Some(Context {
                frame: child,
                fx: *fx,
                fs: unsafe { read_msr(FS_BASE) },
                gs: unsafe { read_msr(GS_BASE) },
            }),
            signals: SignalThread::new(self.threads[self.current].as_ref().unwrap().signals.mask),
        })?;
        linux::create_fork(child_pid)?;
        if flags & CLONE_CHILD_SETTID != 0 {
            linux::switch(child_pid);
            let write = memory::user_write(address, &child_pid.to_ne_bytes(), true);
            linux::switch(parent);
            if write.is_err() {
                linux::release_child(child_pid);
                linux::switch(parent);
                return Err(12);
            }
        }
        self.threads[thread_slot] = Some(thread);
        self.children[child_slot] = Some(Child {
            pid: child_pid,
            parent,
            vfork_caller: None,
            leader_exit: None,
            status: None,
            actions: *self.actions(parent),
        });
        self.next_tid = next_tid;
        Ok(u64::from(child_pid))
    }

    fn release_vfork_caller(&mut self, pid: u32) {
        if let Some(slot) = self.child(pid).vfork_caller.take() {
            let caller = self.threads[slot].as_mut().unwrap();
            caller.waiting = None;
            caller.suspended.as_mut().unwrap().frame.rax = u64::from(pid);
        }
    }

    fn try_reap(&mut self, waiter: ChildWait, parent: u32) -> Result<Option<u64>, u64> {
        let mut matched = false;
        for slot in &mut self.children {
            let Some(child) = slot.as_ref() else { continue };
            if child.parent != parent || (waiter.pid != -1 && waiter.pid != child.pid as i32) {
                continue;
            }
            matched = true;
            if let Some(exit_status) = child.status {
                let result = waiter.report(Some((child.pid, exit_status)))?;
                if !waiter.keep {
                    *slot = None;
                }
                return Ok(Some(result));
            }
        }
        matched.then_some(None).ok_or(10)
    }

    fn wait_child(&mut self, frame: &mut Frame, fx: &mut FxState) -> Result<(), u64> {
        let waiter = ChildWait::from_frame(frame)?;
        if let Some(result) = self.try_reap(waiter, linux::pid())? {
            frame.rax = result;
        } else if waiter.nohang {
            frame.rax = waiter.report(None)?;
        } else {
            return self.park(Wait::Child(waiter), frame, fx);
        }
        Ok(())
    }

    fn finish_child(&mut self, status: u32, frame: &mut Frame, fx: &mut FxState) -> u64 {
        let pid = linux::pid();
        for thread in &mut self.threads {
            if thread.as_ref().is_some_and(|thread| thread.pid == pid) {
                *thread = None;
            }
        }
        linux::release_child(pid);
        self.release_vfork_caller(pid);
        self.child(pid).status = Some(status);
        for child in self.children.iter_mut().flatten() {
            if child.parent == pid {
                child.parent = SESSION_PID;
            }
        }
        for slot in 0..THREADS {
            let (waiter, parent) = match self.threads[slot].as_deref() {
                Some(Thread { pid, waiting: Some(Wait::Child(waiter)), .. }) => (*waiter, *pid),
                _ => continue,
            };
            linux::switch(parent);
            let result = match self.try_reap(waiter, parent) {
                Ok(Some(value)) => Ok(value),
                Ok(None) => continue,
                Err(error) => Err(error),
            };
            let waiter = self.threads[slot].as_mut().unwrap();
            waiter.waiting = None;
            waiter.suspended.as_mut().unwrap().frame.rax =
                result.unwrap_or_else(|error| 0u64.wrapping_sub(error));
        }
        if let Some(slot) = self.wait_for_runnable() {
            self.resume(slot, frame, fx);
            0
        } else {
            stop(125, "all Linux threads are blocked after child exit")
        }
    }

    fn signal(&mut self, pid: u64, target: u64, signal: u64) -> Result<u64, u64> {
        if pid != u64::from(linux::pid())
            || target != self.threads[self.current].as_ref().unwrap().tid as u64
        {
            return Err(3); // Only self-directed signals in the active Linux process are supported.
        }
        if signal > 64 {
            return Err(22);
        }
        if signal != 0 {
            self.threads[self.current].as_mut().unwrap().signals.pending |= 1 << (signal - 1);
        }
        Ok(0)
    }

    fn next(&self) -> Option<usize> {
        (1..=THREADS)
            .map(|offset| (self.current + offset) % THREADS)
            .find(|&slot| {
                self.threads[slot]
                    .as_ref()
                    .is_some_and(|thread| thread.waiting.is_none() && thread.suspended.is_some())
            })
    }

    fn resume(&mut self, slot: usize, frame: &mut Frame, fx: &mut FxState) {
        let context = self.threads[slot]
            .as_mut()
            .unwrap()
            .suspended
            .take()
            .unwrap();
        self.current = slot;
        linux::switch(self.threads[slot].as_ref().unwrap().pid);
        *frame = context.frame;
        *fx = context.fx;
        unsafe {
            msr(FS_BASE, context.fs);
            msr(GS_BASE, context.gs);
        }
    }

    fn yield_now(&mut self, frame: &mut Frame, fx: &mut FxState) {
        frame.rax = 0;
        self.schedule_peer(frame, fx);
    }

    fn schedule_peer(&mut self, frame: &mut Frame, fx: &mut FxState) {
        self.expire_waiters();
        if let Some(slot) = self.next() {
            self.suspend(frame, fx);
            self.resume(slot, frame, fx);
        }
    }

    fn suspend(&mut self, frame: &Frame, fx: &FxState) {
        self.threads[self.current].as_mut().unwrap().suspended = Some(Context {
            frame: *frame,
            fx: *fx,
            fs: unsafe { read_msr(FS_BASE) },
            gs: unsafe { read_msr(GS_BASE) },
        });
    }

    fn has_idle_work(&self) -> bool {
        self.threads
            .iter()
            .flatten()
            .any(|thread| thread.waiting.is_some_and(Wait::can_progress_while_idle))
    }

    fn expire_waiters(&mut self) {
        let now = clock::uptime();
        let previous_pid = linux::pid();
        for thread in self.threads.iter_mut().flatten() {
            let Some(wait) = thread.waiting else { continue };
            let expired = wait.deadline().is_some_and(|deadline| deadline <= now);
            let result = match wait {
                Wait::Readiness { request, .. } => {
                    linux::switch(thread.pid);
                    request.check(expired)
                }
                Wait::Futex { .. } if expired => Some(Err(TIMED_OUT)),
                Wait::Sleep(_) if expired => Some(Ok(0)),
                _ => None,
            };
            if let Some(result) = result {
                thread.waiting = None;
                thread.suspended.as_mut().unwrap().frame.rax =
                    result.unwrap_or_else(|error| 0u64.wrapping_sub(error));
            }
        }
        linux::switch(previous_pid);
    }

    fn poll(&mut self, frame: &mut Frame, fx: &mut FxState) -> Result<(), u64> {
        let timeout_millis = |value: u64| {
            let milliseconds = value as i32;
            (milliseconds >= 0).then(|| Duration::from_millis(milliseconds as u64))
        };
        let timeout_timespec = |value: u64| {
            (value != 0).then(|| clock::read_timespec(value)).transpose()
        };
        let timeout = match frame.rax {
            271 if frame.r10 != 0 => return Err(95), // Temporary signal masks are pending.
            281 | 441 if frame.r8 != 0 => return Err(95),
            7 => timeout_millis(frame.rdx),
            271 => timeout_timespec(frame.rdx)?,
            441 => timeout_timespec(frame.r10)?,
            _ => timeout_millis(frame.r10),
        };
        let request = match frame.rax {
            7 | 271 => Readiness::Poll(PollRequest::new(frame.rdi, frame.rsi)?),
            _ => Readiness::Epoll(EpollRequest::new(frame.rdi, frame.rsi, frame.rdx)?),
        };
        let immediate = timeout == Some(Duration::ZERO) || !super::timer_ready();
        if let Some(result) = request.check(immediate) {
            frame.rax = result?;
            return Ok(());
        }
        let deadline = timeout.map(|duration| clock::uptime() + duration + Duration::from_millis(10));
        self.park(Wait::Readiness { request, deadline }, frame, fx)
    }

    fn io(&mut self, frame: &mut Frame, fx: &mut FxState) -> Result<(), u64> {
        let number = frame.rax;
        let args = [frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9];
        match linux::syscall(number, args) {
            Ok(value) => {
                frame.rax = value;
                Ok(())
            }
            Err(11) if super::timer_ready() => {
                let request = PendingIo::blocking(number, args).ok_or(11u64)?;
                self.park(
                    Wait::Readiness {
                        request: Readiness::Io(request),
                        deadline: None,
                    },
                    frame,
                    fx,
                )
            }
            Err(error) => Err(error),
        }
    }

    fn wait_for_runnable(&mut self) -> Option<usize> {
        loop {
            self.expire_waiters();
            if let Some(slot) = self.next() {
                return Some(slot);
            }
            if !self.has_idle_work() {
                return None;
            }
            idle();
        }
    }

    fn wake(&mut self, address: usize, mask: u32, limit: u32) -> u32 {
        self.expire_waiters();
        let mut count = 0;
        let space = self.futex_space();
        for thread in self.threads.iter_mut().flatten() {
            if count == limit {
                break;
            }
            if matches!(thread.waiting, Some(Wait::Futex { space: owner, address: waiting, mask: bits, .. })
                if owner == space && waiting == address && bits & mask != 0)
            {
                thread.waiting = None;
                count += 1;
            }
        }
        count
    }

    fn futex_space(&self) -> u32 {
        let pid = linux::pid();
        if self.children.iter().flatten().any(|child| child.pid == pid && child.vfork_caller.is_some()) {
            SESSION_PID
        } else {
            pid
        }
    }

    fn futex(&mut self, frame: &mut Frame, fx: &mut FxState) -> Result<(), u64> {
        let address = frame.rdi as usize;
        let flags = frame.rsi as u32;
        let operation = flags & !(FUTEX_PRIVATE | FUTEX_REALTIME);
        let value = frame.rdx as u32;
        if address & 3 != 0 {
            return Err(22);
        }
        if !memory::user_addr(address) {
            return Err(14);
        }
        let mask = match operation {
            0 | 1 => FUTEX_ALL_BITS,   // WAIT and WAKE
            9 | 10 => frame.r9 as u32, // WAIT_BITSET and WAKE_BITSET
            _ => return Err(38),
        };
        if mask == 0 || (flags & FUTEX_REALTIME != 0 && !matches!(operation, 0 | 9)) {
            return Err(22);
        }
        if matches!(operation, 1 | 10) {
            if value > i32::MAX as u32 {
                return Err(22);
            }
            frame.rax = u64::from(self.wake(address, mask, value));
            return Ok(());
        }
        let deadline = if frame.r10 == 0 {
            None
        } else {
            let clock_id = if flags & FUTEX_REALTIME != 0 {
                clock::REALTIME
            } else {
                clock::MONOTONIC
            };
            Some(clock::deadline(clock_id, operation == 9, frame.r10)?)
        };
        let mut bytes = [0; 4];
        memory::user_read(address, &mut bytes).map_err(|_| 14u64)?;
        if u32::from_ne_bytes(bytes) != value {
            return Err(11);
        }
        if deadline.is_some_and(|deadline| deadline <= clock::uptime()) {
            return Err(TIMED_OUT);
        }
        self.park(
            Wait::Futex {
                space: self.futex_space(),
                address,
                mask,
                deadline,
            },
            frame,
            fx,
        )
    }

    fn sleep(&mut self, frame: &mut Frame, fx: &mut FxState) -> Result<(), u64> {
        let (clock_id, flags, address) = if frame.rax == 35 {
            (clock::MONOTONIC, 0, frame.rdi)
        } else {
            (frame.rdi as i32, frame.rsi as i32, frame.rdx)
        };
        if !matches!(
            clock_id,
            clock::REALTIME | clock::MONOTONIC | clock::BOOTTIME
        ) || flags & !1 != 0
        {
            return Err(22);
        }
        let deadline = clock::deadline(clock_id, flags == 1, address)?;
        frame.rax = 0;
        if deadline <= clock::uptime() {
            return Ok(());
        }
        self.park(Wait::Sleep(deadline), frame, fx)
    }

    fn park(&mut self, wait: Wait, frame: &mut Frame, fx: &mut FxState) -> Result<(), u64> {
        // One CPU executes kernel code. A peer cannot change a futex word
        // between the value check and the wait registration.
        self.expire_waiters();
        if !wait.can_progress_while_idle() && self.next().is_none() && !self.has_idle_work() {
            return Err(35); // EDEADLK
        }
        self.threads[self.current].as_mut().unwrap().waiting = Some(wait);
        frame.rax = 0;
        self.suspend(frame, fx);
        let next = self.wait_for_runnable().unwrap();
        self.resume(next, frame, fx);
        Ok(())
    }

    fn exit(&mut self, frame: &mut Frame, fx: &mut FxState) -> u64 {
        let thread = self.threads[self.current].take().unwrap();
        if thread.clear_tid != 0 && memory::user_write(thread.clear_tid, &[0; 4], true).is_ok() {
            self.wake(thread.clear_tid, FUTEX_ALL_BITS, 1);
        }
        let code = frame.rdi as u8 as u32;
        let process_has_threads = self.count_threads(thread.pid) != 0;
        let leader_exit = if thread.pid == SESSION_PID {
            &mut self.leader_exit
        } else {
            &mut self.child(thread.pid).leader_exit
        };
        if thread.tid == thread.pid {
            *leader_exit = Some(code);
        }
        if !process_has_threads {
            let code = leader_exit.unwrap_or(code);
            return if thread.pid == SESSION_PID {
                stop(code, "")
            } else {
                self.finish_child(code << 8, frame, fx)
            };
        }
        if let Some(slot) = self.wait_for_runnable() {
            self.resume(slot, frame, fx);
            0
        } else {
            stop(125, "all Linux threads are blocked on futexes")
        }
    }

    fn exec(&mut self, frame: &mut Frame, fx: &mut FxState) -> Result<(), u64> {
        let pid = linux::pid();
        if self.count_threads(pid) != 1 {
            return Err(11); // Sibling-thread teardown is not implemented yet.
        }
        let (entry, stack) = linux::execve(
            frame.rdi as usize,
            frame.rsi as usize,
            frame.rdx as usize,
        )?;
        let thread = self.threads[self.current].as_mut().unwrap();
        thread.signals.exec();
        thread.clear_tid = 0;
        thread.tid = pid;
        self.actions(pid).exec();
        if pid == SESSION_PID {
            self.leader_exit = None;
        } else {
            self.child(pid).leader_exit = None;
            self.release_vfork_caller(pid);
        }
        *frame = Frame {
            rip: entry as u64,
            rsp: stack as u64,
            flags: 0x202,
            cs: frame.cs,
            ss: frame.ss,
            ..Frame::default()
        };
        unsafe {
            *fx = clean_fpu;
            msr(FS_BASE, 0);
            msr(GS_BASE, 0);
        }
        Ok(())
    }
}

pub(super) fn begin() -> Result<(), u64> {
    let leader = ThreadSlot::new(Thread {
        pid: SESSION_PID,
        tid: SESSION_PID,
        clear_tid: 0,
        waiting: None,
        suspended: None,
        signals: SignalThread::new(0),
    })?;
    // The bootstrap CPU owns the scheduler for the lifetime of the user run.
    unsafe { (&mut *(&raw mut SCHEDULER)).threads[0] = Some(leader) };
    Ok(())
}

pub(super) fn end() {
    unsafe { SCHEDULER = Scheduler::new() };
}

pub(super) fn preempt(frame: &mut Frame, fx: &mut FxState) {
    // Timer traps from kernel mode return before reaching the user scheduler.
    let scheduler = unsafe { &mut *(&raw mut SCHEDULER) };
    scheduler.schedule_peer(frame, fx);
}

pub(super) fn exception(frame: &mut Frame, fx: &FxState, address: u64) -> bool {
    let (signo, code) = match frame.vector {
        0 => (8, 1),                                          // SIGFPE, FPE_INTDIV
        6 => (4, 2),                                          // SIGILL, ILL_ILLOPN
        13 => (11, 128),                                      // SIGSEGV, SI_KERNEL
        14 => (11, if frame.error & 1 == 0 { 1 } else { 2 }), // SEGV_MAPERR or SEGV_ACCERR
        _ => return false,
    };
    let scheduler = unsafe { &mut *(&raw mut SCHEDULER) };
    let (actions, signals) = scheduler.current_signal_state();
    let fault = if matches!(frame.vector, 0 | 6) {
        frame.rip
    } else {
        address
    };
    actions.deliver(signals, frame, fx, signo, code, fault)
}

pub(super) fn terminate_child(status: u32, frame: &mut Frame, fx: &mut FxState) -> Option<u64> {
    (linux::pid() != SESSION_PID)
        .then(|| (unsafe { &mut *(&raw mut SCHEDULER) }).finish_child(status, frame, fx))
}

pub(super) fn deliver_pending(frame: &mut Frame, fx: &mut FxState) -> u64 {
    let scheduler = unsafe { &mut *(&raw mut SCHEDULER) };
    let (actions, signals) = scheduler.current_signal_state();
    if let Some(signo) = signals.next_pending() {
        if !actions.deliver(signals, frame, fx, signo, -6, 0) {
            return if linux::pid() == SESSION_PID {
                stop(128 + signo, "terminated by Linux signal")
            } else {
                scheduler.finish_child(signo, frame, fx)
            };
        }
    }
    0
}

pub(super) fn syscall(frame: &mut Frame, fx: &mut FxState) -> Option<u64> {
    // Only user-mode Linux syscall traps use the scheduler. Nested kernel timer
    // interrupts never enter here and there is no second CPU running user code.
    let scheduler = unsafe { &mut *(&raw mut SCHEDULER) };
    match frame.rax {
        0 | 1 | 20 | 42..=47 | 288 => {
            if let Err(error) = scheduler.io(frame, fx) {
                frame.rax = 0u64.wrapping_sub(error);
            }
        }
        7 | 232 | 271 | 281 | 441 => {
            if let Err(error) = scheduler.poll(frame, fx) {
                frame.rax = 0u64.wrapping_sub(error);
            }
        }
        24 => scheduler.yield_now(frame, fx),
        13 | 14 => {
            let result = if frame.rax == 13 {
                scheduler
                    .actions(linux::pid())
                    .change(frame.rdi, frame.rsi, frame.rdx, frame.r10)
            } else {
                scheduler.threads[scheduler.current]
                    .as_mut()
                    .unwrap()
                    .signals
                    .mask(frame.rdi, frame.rsi, frame.rdx, frame.r10)
            };
            frame.rax = result.unwrap_or_else(|error| 0u64.wrapping_sub(error));
        }
        15 => {
            if scheduler.threads[scheduler.current]
                .as_mut()
                .unwrap()
                .signals
                .restore(frame, fx)
                .is_err()
            {
                return Some(if linux::pid() == SESSION_PID {
                    stop(139, "invalid Linux signal frame")
                } else {
                    scheduler.finish_child(11, frame, fx)
                });
            }
        }
        35 | 230 => {
            if let Err(error) = scheduler.sleep(frame, fx) {
                frame.rax = 0u64.wrapping_sub(error);
            }
        }
        56 if frame.rdi == VFORK_SIGCHLD => {
            if let Err(error) = scheduler.vfork(frame, fx, frame.rsi as usize) {
                frame.rax = 0u64.wrapping_sub(error);
            }
        }
        56 if frame.rsi == 0 && frame.rdi & !FORK_FLAGS == 0 && frame.rdi & 0xff == SIGCHLD => {
            frame.rax = scheduler.fork(frame, fx, frame.rdi)
                .unwrap_or_else(|error| 0u64.wrapping_sub(error));
        }
        56 => {
            frame.rax = scheduler
                .clone_thread(frame, fx)
                .unwrap_or_else(|error| 0u64.wrapping_sub(error));
        }
        57 => {
            frame.rax = scheduler.fork(frame, fx, SIGCHLD)
                .unwrap_or_else(|error| 0u64.wrapping_sub(error));
        }
        58 => {
            if let Err(error) = scheduler.vfork(frame, fx, 0) {
                frame.rax = 0u64.wrapping_sub(error);
            }
        }
        59 => {
            if let Err(error) = scheduler.exec(frame, fx) {
                frame.rax = 0u64.wrapping_sub(error);
            }
        }
        60 => return Some(scheduler.exit(frame, fx)),
        61 | 247 => {
            if let Err(error) = scheduler.wait_child(frame, fx) {
                frame.rax = 0u64.wrapping_sub(error);
            }
        }
        231 if linux::pid() != SESSION_PID => {
            return Some(scheduler.finish_child((frame.rdi as u8 as u32) << 8, frame, fx));
        }
        62 | 200 | 234 => {
            let pid = u64::from(linux::pid());
            let tid = scheduler.threads[scheduler.current].as_ref().unwrap().tid as u64;
            let (pid, tid, signal) = match frame.rax {
                62 => (if frame.rdi == 0 { pid } else { frame.rdi }, tid, frame.rsi),
                200 => (pid, frame.rdi, frame.rsi),
                _ => (frame.rdi, frame.rsi, frame.rdx),
            };
            frame.rax = scheduler
                .signal(pid, tid, signal)
                .unwrap_or_else(|error| 0u64.wrapping_sub(error));
        }
        99 => {
            let tasks = scheduler.threads.iter().flatten().count() as u16;
            frame.rax = linux::system::sysinfo(frame.rdi, tasks)
                .unwrap_or_else(|error| 0u64.wrapping_sub(error));
        }
        186 | 218 => {
            let thread = scheduler.threads[scheduler.current].as_mut().unwrap();
            if frame.rax == 218 {
                thread.clear_tid = frame.rdi as usize;
            }
            frame.rax = u64::from(thread.tid);
        }
        202 => {
            if let Err(error) = scheduler.futex(frame, fx) {
                frame.rax = 0u64.wrapping_sub(error);
            }
        }
        204 => {
            frame.rax = scheduler
                .affinity(frame.rdi as u32, frame.rsi as u32 as usize, frame.rdx as usize)
                .unwrap_or_else(|error| 0u64.wrapping_sub(error));
        }
        _ => return None,
    }
    Some(0)
}
