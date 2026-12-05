//! Linux x86-64 signal dispositions and user handler frames.
use super::{memory, Frame, FxState};

const VALID_SIGNALS: usize = 64;
const UNBLOCKABLE: u64 = (1 << (9 - 1)) | (1 << (19 - 1));
const SA_SIGINFO: u64 = 4;
const SA_RESTORER: u64 = 0x04000000;
const SA_NODEFER: u64 = 0x40000000;
const SA_RESETHAND: u64 = 0x80000000;
const FAULT: u64 = 14;
const INVALID: u64 = 22;

// Offsets in the Linux x86-64 rt_sigframe and ucontext.
const UC: usize = 8;
const GREGS: usize = UC + 40;
const UC_MASK: usize = UC + 296;
const INFO: usize = UC_MASK + 8;
const FP: usize = 488;
const FRAME_SIZE: usize = FP + 512;

#[derive(Clone, Copy)]
struct Action {
    handler: u64,
    flags: u64,
    restorer: u64,
    mask: u64,
}

impl Action {
    const DEFAULT: Self = Self {
        handler: 0,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
}

#[derive(Clone, Copy)]
pub struct Saved {
    address: usize,
    frame: Frame,
    fx: FxState,
}

pub struct SignalThread {
    pub mask: u64,
    pub pending: u64,
    saved: Option<Saved>,
}

impl SignalThread {
    pub const fn new(mask: u64) -> Self {
        Self {
            mask,
            pending: 0,
            saved: None,
        }
    }

    pub fn exec(&mut self) {
        self.saved = None;
    }

    pub fn next_pending(&mut self) -> Option<u32> {
        let ready = self.pending & !self.mask;
        if ready == 0 || self.saved.is_some() {
            return None;
        }
        let bit = ready.trailing_zeros();
        self.pending &= !(1u64 << bit);
        Some(bit + 1)
    }

    pub fn mask(&mut self, operation: u64, new: u64, old: u64, size: u64) -> Result<u64, u64> {
        if size != 8 {
            return Err(INVALID);
        }
        let mut mask = self.mask;
        if new != 0 {
            let mut bytes = [0; 8];
            memory::user_read(new as usize, &mut bytes).map_err(|_| FAULT)?;
            let new = u64::from_ne_bytes(bytes);
            mask = match operation as u32 {
                0 => mask | new,
                1 => mask & !new,
                2 => new,
                _ => return Err(INVALID),
            } & !UNBLOCKABLE;
        }
        if old != 0 {
            memory::user_write(old as usize, &self.mask.to_ne_bytes(), true).map_err(|_| FAULT)?;
        }
        self.mask = mask;
        Ok(0)
    }

    pub fn restore(&mut self, frame: &mut Frame, fx: &mut FxState) -> Result<(), u64> {
        let saved = self.saved.ok_or(INVALID)?;
        if frame.rsp as usize != saved.address + UC {
            return Err(FAULT);
        }
        let mut context = [0u8; UC_MASK + 8];
        memory::user_read(saved.address, &mut context).map_err(|_| FAULT)?;
        let mut regs = [0; 23];
        for (index, reg) in regs.iter_mut().enumerate() {
            let at = GREGS + index * 8;
            *reg = u64::from_ne_bytes(context[at..at + 8].try_into().unwrap());
        }
        if !memory::user_addr(regs[15] as usize) || !memory::user_addr(regs[16] as usize) {
            return Err(FAULT);
        }
        *frame = saved.frame;
        [
            frame.r8, frame.r9, frame.r10, frame.r11, frame.r12, frame.r13, frame.r14, frame.r15,
            frame.rdi, frame.rsi, frame.rbp, frame.rbx, frame.rdx, frame.rax, frame.rcx, frame.rsp,
            frame.rip,
        ] = regs[..17].try_into().unwrap();
        frame.flags = (regs[17] & 0xcd5) | 0x202;
        *fx = saved.fx;
        self.mask =
            u64::from_ne_bytes(context[UC_MASK..UC_MASK + 8].try_into().unwrap()) & !UNBLOCKABLE;
        self.saved = None;
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub struct Actions([Action; VALID_SIGNALS]);

impl Actions {
    pub fn exec(&mut self) {
        for action in &mut self.0 {
            if action.handler != 1 {
                *action = Action::DEFAULT;
            }
        }
    }

    pub const fn new() -> Self {
        Self([Action::DEFAULT; VALID_SIGNALS])
    }

    pub fn change(&mut self, signal: u64, new: u64, old: u64, size: u64) -> Result<u64, u64> {
        if signal == 0 || signal > VALID_SIGNALS as u64 || size != 8 {
            return Err(INVALID);
        }
        if new != 0 && matches!(signal, 9 | 19) {
            return Err(INVALID);
        }
        let slot = &mut self.0[signal as usize - 1];
        let mut replacement = *slot;
        if new != 0 {
            let mut bytes = [0; 32];
            memory::user_read(new as usize, &mut bytes).map_err(|_| FAULT)?;
            let field = |at: usize| u64::from_ne_bytes(bytes[at..at + 8].try_into().unwrap());
            replacement = Action {
                handler: field(0),
                flags: field(8),
                restorer: field(16),
                mask: field(24) & !UNBLOCKABLE,
            };
            if replacement.handler > 1
                && (replacement.flags & SA_RESTORER == 0
                    || !memory::user_addr(replacement.handler as usize)
                    || !memory::user_addr(replacement.restorer as usize))
            {
                return Err(INVALID);
            }
        }
        if old != 0 {
            let mut bytes = [0; 32];
            for (output, field) in
                bytes
                    .chunks_exact_mut(8)
                    .zip([slot.handler, slot.flags, slot.restorer, slot.mask])
            {
                output.copy_from_slice(&field.to_ne_bytes());
            }
            memory::user_write(old as usize, &bytes, true).map_err(|_| FAULT)?;
        }
        *slot = replacement;
        Ok(0)
    }

    /// Returns false when default action should run.
    pub fn deliver(
        &mut self,
        thread: &mut SignalThread,
        frame: &mut Frame,
        fx: &FxState,
        signal: u32,
        code: i32,
        fault: u64,
    ) -> bool {
        let index = signal as usize - 1;
        let bit = 1u64 << index;
        let action = self.0[index];
        if action.handler == 1 || (action.handler == 0 && matches!(signal, 17 | 18 | 23 | 28)) {
            return code <= 0;
        }
        if action.handler == 0
            || thread.mask & bit != 0
            || thread.saved.is_some()
            || !memory::executable(action.handler as usize)
            || !memory::executable(action.restorer as usize)
        {
            return false;
        }

        // Preserve the interrupted red zone and enter the handler with RSP % 16 == 8.
        let Some(bottom) = (frame.rsp as usize).checked_sub(128 + FRAME_SIZE + 8) else {
            return false;
        };
        let address = (bottom & !15) + 8;
        let mut bytes = [0; FRAME_SIZE];
        bytes[..8].copy_from_slice(&action.restorer.to_ne_bytes());
        let regs = [
            frame.r8,
            frame.r9,
            frame.r10,
            frame.r11,
            frame.r12,
            frame.r13,
            frame.r14,
            frame.r15,
            frame.rdi,
            frame.rsi,
            frame.rbp,
            frame.rbx,
            frame.rdx,
            frame.rax,
            frame.rcx,
            frame.rsp,
            frame.rip,
            frame.flags,
            frame.cs | frame.ss << 48,
            frame.error,
            if code > 0 { frame.vector } else { 0 },
            thread.mask,
            fault,
            (address + FP) as u64,
        ];
        for (output, value) in bytes[GREGS..].chunks_exact_mut(8).zip(regs) {
            output.copy_from_slice(&value.to_ne_bytes());
        }
        bytes[UC + 24..UC + 28].copy_from_slice(&2u32.to_ne_bytes()); // SS_DISABLE
        bytes[UC_MASK..UC_MASK + 8].copy_from_slice(&thread.mask.to_ne_bytes());
        bytes[INFO..INFO + 4].copy_from_slice(&signal.to_ne_bytes());
        bytes[INFO + 8..INFO + 12].copy_from_slice(&code.to_ne_bytes());
        if code > 0 {
            bytes[INFO + 16..INFO + 24].copy_from_slice(&fault.to_ne_bytes());
        } else {
            bytes[INFO + 16..INFO + 20].copy_from_slice(&crate::linux::pid().to_ne_bytes());
            bytes[INFO + 20..INFO + 24].copy_from_slice(&crate::linux::SESSION_UID.to_ne_bytes());
        }
        bytes[FP..].copy_from_slice(&fx.0);
        if memory::user_write(address, &bytes, true).is_err() {
            return false;
        }
        thread.saved = Some(Saved {
            address,
            frame: *frame,
            fx: *fx,
        });
        thread.mask |= action.mask
            | if action.flags & SA_NODEFER == 0 {
                bit
            } else {
                0
            };
        if action.flags & SA_RESETHAND != 0 {
            self.0[index] = Action::DEFAULT;
        }
        frame.rsp = address as u64;
        frame.rip = action.handler;
        frame.rdi = u64::from(signal);
        if action.flags & SA_SIGINFO != 0 {
            frame.rsi = (address + INFO) as u64;
            frame.rdx = (address + UC) as u64;
        }
        frame.rax = 0;
        true
    }
}
