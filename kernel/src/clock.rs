//! Desktop time from a firmware snapshot and the calibrated APIC timer.
use core::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use crate::{cpu, memory};

const TICKS_PER_SECOND: u64 = 100;
const TICK_NANOS: u32 = 1_000_000_000 / TICKS_PER_SECOND as u32;
const TICK: Duration = Duration::from_nanos(TICK_NANOS as u64);
const INVALID: u64 = 22;
const FAULT: u64 = 14;
const NO_DEVICE: u64 = 19;
pub const REALTIME: i32 = 0;
pub const MONOTONIC: i32 = 1;
const REALTIME_COARSE: i32 = 5;
const MONOTONIC_COARSE: i32 = 6;
pub const BOOTTIME: i32 = 7;

static BOOT_TIME: AtomicU64 = AtomicU64::new(0);

pub fn init(boot_unix_ns: u64) {
    BOOT_TIME.store(boot_unix_ns, Ordering::Relaxed);
}

pub fn uptime() -> Duration {
    let ticks = cpu::ticks() as u64;
    Duration::new(
        ticks / TICKS_PER_SECOND,
        (ticks % TICKS_PER_SECOND) as u32 * TICK_NANOS,
    )
}

fn offset(clock: i32) -> Result<Duration, u64> {
    if !cpu::timer_ready() {
        return Err(NO_DEVICE);
    }
    match clock {
        REALTIME | REALTIME_COARSE => match BOOT_TIME.load(Ordering::Relaxed) {
            0 => Err(NO_DEVICE),
            ns => Ok(Duration::from_nanos(ns)),
        },
        MONOTONIC | MONOTONIC_COARSE | BOOTTIME => Ok(Duration::ZERO),
        _ => Err(INVALID),
    }
}

pub fn read_timespec(address: u64) -> Result<Duration, u64> {
    let mut bytes = [0u8; 16];
    memory::user_read(address as usize, &mut bytes).map_err(|_| FAULT)?;
    let seconds = i64::from_ne_bytes(bytes[..8].try_into().unwrap());
    let nanos = i64::from_ne_bytes(bytes[8..].try_into().unwrap());
    if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
        return Err(INVALID);
    }
    Ok(Duration::new(seconds as u64, nanos as u32))
}

pub fn deadline(clock: i32, absolute: bool, address: u64) -> Result<Duration, u64> {
    let time = read_timespec(address)?;
    if absolute {
        return Ok(time.saturating_sub(offset(clock)?));
    }
    offset(MONOTONIC)?;
    // The tick clock is quantized down. Allow the partial tick before
    // measuring a nonzero relative wait.
    let adjustment = if time.is_zero() { Duration::ZERO } else { TICK };
    Ok(uptime().saturating_add(time).saturating_add(adjustment))
}

fn write_time(address: u64, seconds: u64, fraction: u32) -> Result<(), u64> {
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&seconds.to_ne_bytes());
    bytes[8..].copy_from_slice(&u64::from(fraction).to_ne_bytes());
    memory::user_write(address as usize, &bytes, true).map_err(|_| FAULT)
}

pub fn gettime(clock: i32, address: u64, resolution: bool) -> Result<u64, u64> {
    let base = offset(clock)?;
    if resolution && address == 0 {
        return Ok(0);
    }
    let value = if resolution { TICK } else { base + uptime() };
    write_time(address, value.as_secs(), value.subsec_nanos())?;
    Ok(0)
}

pub fn gettimeofday(timeval: u64, timezone: u64) -> Result<u64, u64> {
    if timezone != 0 {
        memory::user_write(timezone as usize, &[0; 8], false).map_err(|_| FAULT)?;
    }
    if timeval != 0 {
        let value = offset(REALTIME)? + uptime();
        write_time(timeval, value.as_secs(), value.subsec_micros())?;
    }
    if timezone != 0 {
        memory::user_write(timezone as usize, &[0; 8], true).map_err(|_| FAULT)?;
    }
    Ok(0)
}

pub fn time(address: u64) -> Result<u64, u64> {
    let seconds = (offset(REALTIME)? + uptime()).as_secs();
    if address != 0 {
        memory::user_write(address as usize, &seconds.to_ne_bytes(), true).map_err(|_| FAULT)?;
    }
    Ok(seconds)
}
