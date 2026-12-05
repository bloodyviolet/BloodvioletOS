//! System information exposed through the x86-64 Linux ABI.
use super::{write_user, Syscall, FAULT, SESSION_UID};
use crate::{clock, memory};

pub fn uname(address: u64) -> Syscall {
    const FIELD_BYTES: usize = 65;
    let mut output = [0; FIELD_BYTES * 6];
    for (field, text) in [
        "BloodvioletOS",
        "bloodviolet",
        "0.7.0",
        "BloodvioletOS development",
        "x86_64",
        "(none)",
    ]
    .into_iter()
    .enumerate()
    {
        let start = field * FIELD_BYTES;
        output[start..start + text.len()].copy_from_slice(text.as_bytes());
    }
    write_user(address, &output)
}

pub fn sysinfo(address: u64, tasks: u16) -> Syscall {
    let (total, free) = memory::pool_bytes();
    let mut output = [0; 112];
    for (at, value) in [(0, clock::uptime().as_secs()), (32, total as u64), (40, free as u64)] {
        output[at..at + 8].copy_from_slice(&value.to_ne_bytes());
    }
    output[80..82].copy_from_slice(&tasks.to_ne_bytes());
    output[104..108].copy_from_slice(&1u32.to_ne_bytes()); // mem_unit in bytes.
    write_user(address, &output)
}

pub fn res_ids(addresses: [u64; 3]) -> Syscall {
    let id = SESSION_UID.to_ne_bytes();
    for address in addresses {
        memory::check_user(address as usize, id.len(), true).map_err(|_| FAULT)?;
    }
    for address in addresses {
        write_user(address, &id)?;
    }
    Ok(0)
}

pub fn resolv_conf(network: Option<&crate::network::Network<'_>>, mut output: &mut [u8]) -> usize {
    use core::fmt::Write;
    struct Buffer<'a, 'b>(&'a mut &'b mut [u8]);
    impl Write for Buffer<'_, '_> {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            let (prefix, tail) = core::mem::take(self.0)
                .split_at_mut_checked(text.len()).ok_or(core::fmt::Error)?;
            prefix.copy_from_slice(text.as_bytes());
            *self.0 = tail;
            Ok(())
        }
    }
    let capacity = output.len();
    if let Some(network) = network {
        for address in network.nameservers() {
            writeln!(Buffer(&mut output), "nameserver {}", address).expect("resolver buffer fits");
        }
    }
    capacity - output.len()
}
