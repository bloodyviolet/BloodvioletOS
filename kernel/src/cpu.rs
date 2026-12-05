use crate::{console::outb, memory};
use core::{
    arch::{asm, global_asm},
    ptr,
};

const USER_CS: u64 = 0x23;

#[cfg(feature = "desktop")]
#[path = "linux_signal.rs"]
mod signals;
#[cfg(feature = "desktop")]
#[path = "linux_thread.rs"]
mod threads;

#[derive(Clone, Copy, PartialEq)]
#[repr(u64)]
pub enum Abi {
    Linux,
    Darwin,
    Windows,
}

#[cfg(feature = "desktop")]
pub fn fill_random(bytes: &mut [u8]) -> bool {
    use core::arch::x86_64::{__cpuid, _rdrand64_step};

    if unsafe { __cpuid(1) }.ecx & (1 << 30) == 0 {
        return false;
    }
    for chunk in bytes.chunks_mut(8) {
        let mut value = 0;
        if !(0..10).any(|_| unsafe { _rdrand64_step(&mut value) } == 1) {
            return false;
        }
        chunk.copy_from_slice(&value.to_ne_bytes()[..chunk.len()]);
    }
    true
}

static mut ABI: Abi = Abi::Linux;
static mut TICKS: usize = 0;
static mut EXIT_CODE: u32 = 0;
static mut REASON: &'static str = "";
const FS_BASE: u32 = 0xc000_0100;
const GS_BASE: u32 = 0xc000_0101;

#[derive(Clone, Copy)]
#[repr(C, align(16))]
struct FxState([u8; 512]);

#[cfg(feature = "desktop")]
#[derive(Clone, Copy)]
enum Apic {
    Xapic(usize),
    X2apic,
}

#[cfg(feature = "desktop")]
static mut LAPIC: Option<Apic> = None;
#[cfg(feature = "desktop")]
static DESKTOP_TICKS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[repr(C, packed)]
struct TablePointer {
    limit: u16,
    base: u64,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Gate {
    low: u16,
    selector: u16,
    ist: u8,
    attributes: u8,
    middle: u16,
    high: u32,
    reserved: u32,
}

impl Gate {
    const EMPTY: Self = Self {
        low: 0,
        selector: 0,
        ist: 0,
        attributes: 0,
        middle: 0,
        high: 0,
        reserved: 0,
    };

    fn new(address: u64, user: bool) -> Self {
        Self {
            low: address as u16,
            selector: 8,
            ist: 0,
            attributes: if user { 0xee } else { 0x8e },
            middle: (address >> 16) as u16,
            high: (address >> 32) as u32,
            reserved: 0,
        }
    }
}

static mut GDT: [u64; 7] = [
    0,
    0x00af_9a00_0000_ffff,
    0x00cf_9200_0000_ffff,
    0x00cf_f200_0000_ffff,
    0x00af_fa00_0000_ffff,
    0,
    0,
];
static mut TSS: [u8; 104] = [0; 104];
static mut IDT: [Gate; 256] = [Gate::EMPTY; 256];

unsafe fn msr(reg: u32, value: u64) {
    asm!("wrmsr", in("ecx") reg, in("eax") value as u32, in("edx") (value >> 32) as u32,
        options(nostack, preserves_flags));
}

unsafe fn read_msr(reg: u32) -> u64 {
    let low: u32;
    let high: u32;
    asm!("rdmsr", in("ecx") reg, out("eax") low, out("edx") high, options(nostack, preserves_flags));
    u64::from(low) | (u64::from(high) << 32)
}

#[cfg(feature = "desktop")]
impl Apic {
    fn write(self, offset: usize, value: u32) {
        unsafe {
            match self {
                Self::X2apic => msr(0x800 + offset as u32 / 16, u64::from(value)),
                Self::Xapic(base) => ptr::write_volatile((base + offset) as *mut u32, value),
            }
        }
    }

    fn read(self, offset: usize) -> u32 {
        unsafe {
            match self {
                Self::X2apic => read_msr(0x800 + offset as u32 / 16) as u32,
                Self::Xapic(base) => ptr::read_volatile((base + offset) as *const u32),
            }
        }
    }

    fn start() -> Option<Self> {
        if unsafe { core::arch::x86_64::__cpuid(1) }.edx & (1 << 9) == 0 {
            return None;
        }
        let address = unsafe { read_msr(0x1b) };
        if address & (1 << 11) == 0 {
            return None;
        }
        let apic = if address & (1 << 10) != 0 {
            Self::X2apic
        } else {
            Self::Xapic(memory::map_mmio(address as usize & 0x000f_ffff_ffff_f000, 4096).ok()?)
        };

        apic.write(0xf0, 0x1ff);
        apic.write(0x80, 0);
        apic.write(0x320, 1 << 16);
        apic.write(0x3e0, 3); // Divide the APIC clock by 16.

        // Measure the countdown against a 10 ms pulse on PIT channel 2.
        let elapsed = unsafe {
            use crate::console::inb;
            let speaker = inb(0x61) & 0x0f;
            outb(0x61, speaker & !3);
            outb(0x43, 0xb0);
            outb(0x42, 0x9c);
            outb(0x42, 0x2e);
            apic.write(0x380, u32::MAX);
            outb(0x61, (speaker & !2) | 1);
            let done = (0..600_000).any(|_| inb(0x61) & 0x20 != 0);
            let elapsed = u32::MAX - apic.read(0x390);
            apic.write(0x380, 0);
            outb(0x61, speaker);
            done.then_some(elapsed)?
        };
        if !(1000..=100_000_000).contains(&elapsed) {
            return None;
        }
        apic.write(0x350, 1 << 16); // Mask legacy ExtINT.
        apic.write(0x360, 1 << 16);
        apic.write(0x370, 1 << 16);
        apic.write(0x320, (1 << 17) | 32);
        apic.write(0x380, elapsed);
        Some(apic)
    }
}

#[cfg(feature = "desktop")]
pub fn ticks() -> usize {
    DESKTOP_TICKS.load(core::sync::atomic::Ordering::Relaxed)
}

#[cfg(feature = "desktop")]
pub fn timer_ready() -> bool {
    unsafe { LAPIC }.is_some()
}

#[cfg(feature = "desktop")]
pub fn idle() {
    if timer_ready() {
        unsafe {
            asm!("sti", "hlt", "cli", options(nostack));
        }
    } else {
        core::hint::spin_loop();
    }
}

extern "C" {
    static interrupt_handlers: [u64; 35];
    fn enter_user(entry: usize, stack: usize, args: &[usize; 4]);
    #[cfg(feature = "desktop")]
    static clean_fpu: FxState;
    fn syscall_entry();
}

pub fn init(trap_stack: u64) {
    unsafe {
        #[cfg(feature = "desktop")]
        // Linux threads preserve x87, MMX, and SSE state. Disable extended register
        // state that firmware might have enabled until the kernel supports XSAVE.
        asm!(
            "mov rax, cr0", "and rax, {clear_cr0}", "or rax, 2", "mov cr0, rax",
            "mov rax, cr4", "and rax, {clear_cr4}", "or rax, 0x600", "mov cr4, rax",
            clear_cr0 = const !((1i32 << 2) | (1 << 3)), // EM and TS
            clear_cr4 = const !((1i32 << 16) | (1 << 18)), // FSGSBASE and OSXSAVE
            out("rax") _, options(nostack),
        );
        let tss = &raw mut TSS as *mut u8;
        trap_stack_top = trap_stack;
        ptr::write_unaligned(tss.add(4).cast::<u64>(), trap_stack);
        ptr::write_unaligned(tss.add(102).cast::<u16>(), 104);
        let base = tss as u64;
        GDT[5] = 103 | ((base & 0xff_ffff) << 16) | (0x89 << 40) | (((base >> 24) & 0xff) << 56);
        GDT[6] = base >> 32;
        let gdtr = TablePointer {
            limit: 55,
            base: &raw const GDT as u64,
        };
        asm!(
            "lgdt [{}]",
            "push 8", "lea rax, [rip + 2f]", "push rax", "retfq",
            "2:", "mov ax, 0x10", "mov ds, ax", "mov es, ax", "mov ss, ax",
            "mov ax, 0x28", "ltr ax",
            in(reg) &gdtr, lateout("rax") _,
        );

        for vector in 0..33 {
            let target = interrupt_handlers[vector];
            IDT[vector] = Gate::new(target, false);
        }
        IDT[0x80] = Gate::new(interrupt_handlers[33], true);
        IDT[0xff] = Gate::new(interrupt_handlers[34], false);
        let idtr = TablePointer {
            limit: 4095,
            base: &raw const IDT as u64,
        };
        asm!("lidt [{}]", in(reg) &idtr, options(readonly, nostack));
        msr(0xc000_0081, (0x10u64 << 48) | (8u64 << 32));
        msr(0xc000_0082, syscall_entry as usize as u64);
        msr(0xc000_0084, 0x47700);
        msr(FS_BASE, 0);
        msr(GS_BASE, 0);

        enable_smep();

        #[cfg(feature = "desktop")]
        if let Some(apic) = Apic::start() {
            LAPIC = Some(apic);
            outb(0x21, 0xff);
            outb(0xa1, 0xff);
            println!("Timer: local APIC at 100 Hz");
            return;
        }

        // Remap both legacy PICs and unmask only the 100 Hz PIT interrupt.
        for (port, value) in [
            (0x20, 0x11),
            (0xa0, 0x11),
            (0x21, 0x20),
            (0xa1, 0x28),
            (0x21, 4),
            (0xa1, 2),
            (0x21, 1),
            (0xa1, 1),
            (0x21, 0xfe),
            (0xa1, 0xff),
            (0x43, 0x36),
            (0x40, 0x9c),
            (0x40, 0x2e),
        ] {
            outb(port, value);
            outb(0x80, 0);
        }
    }
}

unsafe fn enable_smep() {
    use core::arch::x86_64::{__cpuid, __cpuid_count};

    const CPUID_SMEP: u32 = 1 << 7;
    const CR4_SMEP: u32 = 1 << 20;
    if __cpuid(0).eax >= 7 && __cpuid_count(7, 0).ebx & CPUID_SMEP != 0 {
        // SAFETY: Called at CPL0 during CPU setup. CPUID confirms this CR4
        // bit exists. The executing kernel code is mapped supervisor-only.
        asm!(
            "mov rax, cr4", "or rax, {smep}", "mov cr4, rax",
            smep = const CR4_SMEP, out("rax") _, options(nostack),
        );
    }
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Frame {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rdi: u64,
    rsi: u64,
    rbp: u64,
    rbx: u64,
    rdx: u64,
    rcx: u64,
    rax: u64,
    vector: u64,
    error: u64,
    rip: u64,
    cs: u64,
    flags: u64,
    rsp: u64,
    ss: u64,
}

fn stop(code: u32, reason: &'static str) -> u64 {
    unsafe {
        EXIT_CODE = code;
        REASON = reason;
    }
    1
}

pub const WIN_EXIT: usize = 0;
pub const WIN_STD_HANDLE: usize = 1;
pub const WIN_WRITE_FILE: usize = 2;
pub const WIN_WRITE_CONSOLE: usize = 3;
pub const WIN_LAST_ERROR: usize = 4;
pub const WIN_CALLS: usize = 5;

pub(crate) fn console_writev(iovec: usize, count: u64) -> Result<u64, u64> {
    if count > 32 {
        return Err(22);
    }
    let mut total = 0;
    for index in 0..count as usize {
        let mut pair = [0u8; 16];
        let next = (|| -> crate::bytes::Result<usize> {
            memory::user_read(
                iovec.checked_add(index * 16).ok_or("invalid iovec")?,
                &mut pair,
            )?;
            let addr = crate::bytes::qword(&pair, 0)? as usize;
            let len = (crate::bytes::qword(&pair, 8)? as usize).min(4096 - total);
            memory::user_text(addr, len)?;
            Ok(len)
        })();
        match next {
            Ok(len) => total += len,
            Err(_) if total > 0 => break,
            Err(_) => return Err(14),
        }
        if total == 4096 {
            break;
        }
    }
    Ok(total as u64)
}

fn linux_arch_prctl(op: u64, value: u64) -> Result<u64, u64> {
    let register = match op as u32 {
        0x1001 | 0x1004 => GS_BASE,
        0x1002 | 0x1003 => FS_BASE,
        _ => return Err(22),
    };
    if matches!(op as u32, 0x1001 | 0x1002) {
        if value != 0 && !memory::user_addr(value as usize) {
            return Err(22);
        }
        unsafe { msr(register, value) };
        Ok(0)
    } else {
        let bytes = unsafe { read_msr(register).to_le_bytes() };
        memory::user_write(value as usize, &bytes, true)
            .map(|()| 0)
            .map_err(|_| 14)
    }
}

fn unix(frame: &mut Frame, darwin: bool) -> u64 {
    let (write, exit) = if darwin {
        (0x0200_0004, 0x0200_0001)
    } else {
        (1, 60)
    };
    if frame.rax == exit || (!darwin && frame.rax == 231) {
        return stop(frame.rdi as u8 as u32, "");
    }
    let fixed_console = darwin || !cfg!(feature = "desktop");
    let result = if fixed_console && frame.rax == write && matches!(frame.rdi, 1 | 2) {
        let size = (frame.rdx as usize).min(4096);
        memory::user_text(frame.rsi as usize, size)
            .map(|()| size as u64)
            .map_err(|_| 14)
    } else if darwin {
        Err(if frame.rax == write { 9 } else { 78 })
    } else {
        match frame.rax {
            #[cfg(not(feature = "desktop"))]
            1 => Err(9),
            #[cfg(not(feature = "desktop"))]
            20 if matches!(frame.rdi, 1 | 2) => console_writev(frame.rsi as usize, frame.rdx),
            #[cfg(not(feature = "desktop"))]
            20 => Err(9),
            #[cfg(feature = "desktop")]
            39 => Ok(u64::from(crate::linux::pid())),
            #[cfg(not(feature = "desktop"))]
            39 | 186 | 218 => Ok(1), // One process and one thread.
            158 => linux_arch_prctl(frame.rdi, frame.rsi),
            #[cfg(feature = "desktop")]
            number => crate::linux::syscall(
                number,
                [
                    frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9,
                ],
            ),
            #[cfg(not(feature = "desktop"))]
            _ => Err(38),
        }
    };
    frame.rax = match result {
        Ok(value) => value,
        Err(errno) if darwin => {
            frame.flags |= 1;
            errno
        }
        Err(errno) => 0u64.wrapping_sub(errno),
    };
    0
}

fn windows(frame: &mut Frame) -> u64 {
    let rip = frame.rip as usize;
    let Some(offset) = rip.checked_sub(memory::TRAMPOLINE + 7) else {
        return stop(126, "unexpected Windows API trap");
    };
    if offset % 16 != 0 || offset / 16 >= WIN_CALLS || frame.rax != (offset / 16) as u64 {
        return stop(126, "unexpected Windows API trap");
    }
    frame.rax = match frame.rax as usize {
        WIN_EXIT => return stop(frame.rcx as u32, ""),
        WIN_STD_HANDLE => match frame.rcx as u32 {
            0xffff_fff6 => 0,
            0xffff_fff5 => 1,
            0xffff_fff4 => 2,
            _ => u64::MAX,
        },
        WIN_WRITE_FILE | WIN_WRITE_CONSOLE => {
            let count = frame.r8 as u32;
            let written = frame.r9 as usize;
            let size = count.min(4096);
            let bytes = size.to_le_bytes();
            let count_ok = written == 0 || memory::user_write(written, &bytes, false).is_ok();
            if matches!(frame.rcx, 1 | 2)
                && count_ok
                && memory::user_text(frame.rdx as usize, size as usize).is_ok()
            {
                if written != 0 {
                    let _ = memory::user_write(written, &bytes, true);
                }
                unsafe {
                    WIN_ERROR = 0;
                }
                1
            } else {
                unsafe {
                    WIN_ERROR = 87;
                }
                0
            }
        }
        WIN_LAST_ERROR => unsafe { WIN_ERROR as u64 },
        _ => 0,
    };
    0
}

static mut WIN_ERROR: u32 = 0;

#[no_mangle]
static mut trap_stack_top: u64 = 0;

#[no_mangle]
extern "C" fn dispatch(frame: &mut Frame, _fx: *mut FxState) -> u64 {
    if frame.vector == 255 {
        return 0;
    }
    if frame.vector == 32 {
        #[cfg(feature = "desktop")]
        DESKTOP_TICKS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        unsafe {
            #[cfg(feature = "desktop")]
            if let Some(apic) = LAPIC {
                apic.write(0xb0, 0);
            } else {
                outb(0x20, 0x20);
            }
            #[cfg(not(feature = "desktop"))]
            outb(0x20, 0x20);
        }
        if frame.cs == 8 {
            return 0;
        }
    }
    if frame.cs != USER_CS {
        println!("kernel trap {} at {:#x}", frame.vector, frame.rip);
        crate::halt();
    }
    frame.flags = (frame.flags & 0xcd5) | 0x202;
    let abi = unsafe { ABI };
    let action = match frame.vector {
        32 => {
            unsafe {
                TICKS += 1;
            }
            #[cfg(not(feature = "desktop"))]
            if unsafe { TICKS } >= 200 {
                return stop(124, "CPU time limit reached");
            }
            #[cfg(feature = "desktop")]
            if abi == Abi::Linux && unsafe { TICKS } % 5 == 0 {
                threads::preempt(frame, unsafe { &mut *_fx });
            }
            0
        }
        128 if abi == Abi::Windows => windows(frame),
        128 => stop(126, "unexpected interrupt"),
        129 if abi != Abi::Windows => {
            if abi == Abi::Darwin {
                frame.flags &= !1;
            }
            #[cfg(feature = "desktop")]
            if abi == Abi::Linux {
                // The trap entry supplies an aligned FXSAVE area for user traps.
                threads::syscall(frame, unsafe { &mut *_fx }).unwrap_or_else(|| unix(frame, false))
            } else {
                unix(frame, true)
            }
            #[cfg(not(feature = "desktop"))]
            unix(frame, abi == Abi::Darwin)
        }
        129 => stop(126, "unexpected syscall"),
        0..=31 => {
            let address = if frame.vector == 14 {
                let address: u64;
                unsafe {
                    asm!("mov {}, cr2", out(reg) address, options(nomem, nostack, preserves_flags))
                };
                address
            } else {
                0
            };
            #[cfg(feature = "desktop")]
            if abi == Abi::Linux
                && frame.vector == 14
                && (memory::writable_code_fault(address as usize, frame.error)
                    || (memory::pool_bytes().1 < memory::PAGE && crate::linux::reclaim_archive_pages()
                        && memory::writable_code_fault(address as usize, frame.error)))
            {
                return 0;
            }
            #[cfg(feature = "desktop")]
            if abi == Abi::Linux && threads::exception(frame, unsafe { &*_fx }, address) {
                return 0;
            }
            #[cfg(feature = "desktop")]
            if abi == Abi::Linux {
                let signal = match frame.vector {
                    0 => 8,
                    6 => 4,
                    _ => 11,
                };
                if let Some(action) = threads::terminate_child(signal, frame, unsafe { &mut *_fx }) {
                    return action;
                }
            }
            println!("CPU exception {} at {:#x}", frame.vector, frame.rip);
            if frame.vector == 14 {
                println!(
                    "Page fault address {:#x}, error {:#x}",
                    address, frame.error
                );
            }
            stop(125, "application fault")
        }
        _ => stop(126, "unexpected interrupt"),
    };
    if action == 0 && !memory::user_addr(frame.rsp as usize) {
        return stop(125, "invalid user stack pointer");
    }
    #[cfg(feature = "desktop")]
    if action == 0 && abi == Abi::Linux {
        return threads::deliver_pending(frame, unsafe { &mut *_fx });
    }
    action
}

pub fn run(abi: Abi, entry: usize, stack: usize, args: &[usize; 4]) -> (u32, &'static str) {
    unsafe {
        ABI = abi;
        TICKS = 0;
        EXIT_CODE = 0;
        REASON = "";
        WIN_ERROR = 0;
        #[cfg(feature = "desktop")]
        if abi == Abi::Linux && threads::begin().is_err() {
            return (125, "unable to allocate Linux thread state");
        }
        enter_user(entry, stack, args);
        msr(FS_BASE, 0);
        msr(GS_BASE, 0);
        #[cfg(feature = "desktop")]
        if abi == Abi::Linux {
            threads::end();
        }
        (EXIT_CODE, REASON)
    }
}

global_asm!(
    r#"
.section .text
.global enter_user
enter_user:
    push rbx
    push rbp
    push r12
    push r13
    push r14
    push r15
    mov [rip + return_stack], rsp
    push 0x1b
    push rsi
    push 0x202
    push 0x23
    push rdi
    fxrstor [rip + clean_fpu]
    xor eax, eax
    mov fs, ax
    mov gs, ax
    xor ebx, ebx
    xor ebp, ebp
    xor r8d, r8d
    xor r9d, r9d
    xor r10d, r10d
    xor r11d, r11d
    xor r12d, r12d
    xor r13d, r13d
    xor r14d, r14d
    xor r15d, r15d
    mov rdi, [rdx]
    mov rsi, [rdx + 8]
    mov rcx, [rdx + 24]
    mov rdx, [rdx + 16]
    iretq

.global syscall_entry
syscall_entry:
    mov [rip + user_stack], rsp
    mov rsp, [rip + trap_stack_top]
    push 0x1b
    push qword ptr [rip + user_stack]
    push r11
    push 0x23
    push rcx
    push 0
    push 129
    jmp trap

.macro interrupt number
interrupt_\number:
    .if (\number != 8) && (\number != 10) && (\number != 11) && (\number != 12) && (\number != 13) && (\number != 14) && (\number != 17) && (\number != 21) && (\number != 29) && (\number != 30)
    push 0
    .endif
    push \number
    jmp trap
.endm

.irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31,32,128,255
interrupt \n
.endr

trap:
    cld
    push rax
    push rcx
    push rdx
    push rbx
    push rbp
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
    mov rbx, rsp
    and rsp, -16
    xor esi, esi
    .if {desktop}
    test byte ptr [rbx + {frame_cs}], 3
    jz 1f
    sub rsp, {fx_size}
    mov rdi, rsp
    xor eax, eax
    mov ecx, {fx_size} / 8
    rep stosq
    fxsave64 [rsp]
    mov rsi, rsp
1:
    .endif
    mov rdi, rbx
    call dispatch
    test rax, rax
    jnz leave_user
    .if {desktop}
    test byte ptr [rbx + {frame_cs}], 3
    jz 1f
    fxrstor64 [rsp]
1:
    .endif
    mov rsp, rbx
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rdi
    pop rsi
    pop rbp
    pop rbx
    pop rdx
    pop rcx
    pop rax
    add rsp, 16
    iretq

leave_user:
    mov rsp, [rip + return_stack]
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbp
    pop rbx
    ret

.section .rodata
.balign 8
.global interrupt_handlers
interrupt_handlers:
.irp n,0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31,32,128,255
    .quad interrupt_\n
.endr
.balign 16
.global clean_fpu
clean_fpu:
    .word 0x037f
    .zero 22
    .long 0x1f80
    .zero 484

.section .bss
.balign 8
return_stack:
    .zero 8
user_stack:
    .zero 8
"#,
    desktop = const cfg!(feature = "desktop") as usize,
    frame_cs = const core::mem::offset_of!(Frame, cs),
    fx_size = const core::mem::size_of::<FxState>(),
);
