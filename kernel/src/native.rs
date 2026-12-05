use crate::{
    bytes::{dword, offset, part, qword, word, Result},
    cpu::{self, Abi},
    media::Media,
    memory::{self, Memory, PAGE, STACK_TOP, TRAMPOLINE},
};

fn segment(
    memory: &mut Memory,
    data: &[u8],
    start: usize,
    size: usize,
    write: bool,
    execute: bool,
) -> Result<()> {
    if data.len() > size {
        return Err("segment file data exceeds memory size");
    }
    if start.checked_add(size).ok_or("segment address overflow")? > TRAMPOLINE {
        return Err("segment overlaps reserved user space");
    }
    memory.map(start, size, write, execute)?;
    memory.put(start, data)
}

enum Startup {
    DarwinThread,
    DarwinMain,
    Windows,
}

struct Elf<'a> {
    entry: usize,
    phdr: usize,
    phnum: u16,
    #[cfg(feature = "desktop")]
    end: usize,
    #[cfg(feature = "desktop")]
    interpreter: Option<&'a str>,
    #[cfg(not(feature = "desktop"))]
    _data: core::marker::PhantomData<&'a [u8]>,
}

fn elf<'a>(memory: &mut Memory, data: &'a [u8], pie_base: Option<usize>) -> Result<Elf<'a>> {
    if part(data, 0, 7)? != b"\x7fELF\x02\x01\x01" || word(data, 18)? != 62 {
        return Err("ELF requires little-endian x86-64");
    }
    let base = match word(data, 16)? {
        2 => 0,
        3 => pie_base.ok_or("position-independent ELF requires the live kernel")?,
        _ => return Err("unsupported ELF executable type"),
    };
    if dword(data, 20)? != 1 {
        return Err("unsupported ELF version");
    }
    if word(data, 52)? != 64 || word(data, 54)? != 56 {
        return Err("unsupported ELF header size");
    }
    let count = word(data, 56)?;
    let phoff = qword(data, 32)? as usize;
    let headers = part(data, phoff, count as usize * 56)?;
    let mut phdr = 0;
    #[cfg(feature = "desktop")]
    let mut end = 0;
    #[cfg(feature = "desktop")]
    let mut interpreter = None;
    for header in headers.chunks_exact(56) {
        match dword(header, 0)? {
            1 => {
                let file_offset = qword(header, 8)? as usize;
                let file = part(data, file_offset, qword(header, 32)? as usize)?;
                let start = base
                    .checked_add(qword(header, 16)? as usize)
                    .ok_or("ELF segment address overflow")?;
                let flags = dword(header, 4)?;
                let length = qword(header, 40)? as usize;
                segment(memory, file, start, length, flags & 2 != 0, flags & 1 != 0)?;
                #[cfg(feature = "desktop")]
                {
                    end = end.max(start + length);
                }
                if let Some(delta) = phoff.checked_sub(file_offset) {
                    if part(file, delta, headers.len()).is_ok() {
                        phdr = start + delta;
                    }
                }
            }
            #[cfg(not(feature = "desktop"))]
            2 | 3 => return Err("ELF dynamic linking requires the live kernel"),
            #[cfg(feature = "desktop")]
            3 => {
                if interpreter.is_some() {
                    return Err("multiple ELF interpreter requests");
                }
                let path = part(
                    data,
                    qword(header, 8)? as usize,
                    qword(header, 32)? as usize,
                )?;
                let path = path
                    .strip_suffix(&[0])
                    .ok_or("unterminated ELF interpreter path")?;
                interpreter =
                    Some(core::str::from_utf8(path).map_err(|_| "invalid ELF interpreter path")?);
            }
            _ => {}
        }
    }
    Ok(Elf {
        entry: base
            .checked_add(qword(data, 24)? as usize)
            .ok_or("ELF entry overflow")?,
        phdr,
        phnum: count,
        #[cfg(feature = "desktop")]
        end,
        #[cfg(feature = "desktop")]
        interpreter,
        #[cfg(not(feature = "desktop"))]
        _data: core::marker::PhantomData,
    })
}

fn macho(memory: &mut Memory, data: &[u8]) -> Result<(usize, Startup)> {
    if dword(data, 4)? != 0x0100_0007 || dword(data, 12)? != 2 {
        return Err("Mach-O requires a thin x86-64 executable");
    }
    let count = offset(data, 16)?;
    let mut commands = part(data, 32, offset(data, 20)?)?;
    let mut thread = None;
    let mut main = None;
    let mut text = None;
    for _ in 0..count {
        let length = offset(commands, 4)?;
        if length < 8 || length % 8 != 0 {
            return Err("invalid Mach-O command size");
        }
        let command = part(commands, 0, length)?;
        match dword(command, 0)? {
            0x19 => {
                let file_offset = qword(command, 40)? as usize;
                let file_size = qword(command, 48)? as usize;
                let size = qword(command, 32)? as usize;
                let flags = dword(command, 60)?;
                let name = part(command, 8, 16)?;
                if name != b"__PAGEZERO\0\0\0\0\0\0" {
                    let file = part(data, file_offset, file_size)?;
                    let start = qword(command, 24)? as usize;
                    segment(memory, file, start, size, flags & 2 != 0, flags & 4 != 0)?;
                    if name == b"__TEXT\0\0\0\0\0\0\0\0\0\0"
                        && file_offset == 0
                        && text.replace((start, file_size)).is_some()
                    {
                        return Err("duplicate Mach-O text segment");
                    }
                    let sections = part(command, 72, offset(command, 64)? * 80)?;
                    for section in sections.chunks_exact(80) {
                        if matches!(dword(section, 64)? & 255, 0x9 | 0xa | 0x11..=0x16) {
                            return Err(
                                "Mach-O initializers and thread-local storage are unsupported",
                            );
                        }
                    }
                }
            }
            5 => {
                if dword(command, 8)? != 4 || dword(command, 12)? != 42 {
                    return Err("unsupported Mach-O thread state");
                }
                part(command, 16, 168)?;
                if thread
                    .replace(qword(command, 16 + 16 * 8)? as usize)
                    .is_some()
                {
                    return Err("duplicate Mach-O entry");
                }
            }
            0x8000_0028 => {
                if qword(command, 16)? > 64 * PAGE as u64 {
                    return Err("Mach-O requests too much stack space");
                }
                if main.replace(qword(command, 8)? as usize).is_some() {
                    return Err("duplicate Mach-O entry");
                }
            }
            0xe => {
                let path = command
                    .get(offset(command, 8)?..)
                    .ok_or("invalid Mach-O dyld path")?;
                if !path.starts_with(b"/usr/lib/dyld\0") {
                    return Err("unsupported Mach-O dyld path");
                }
            }
            0xc | 0x8000_0018 | 0x8000_001f | 0x20 | 0x8000_0023 => {
                return Err("Mach-O dynamic libraries are unsupported");
            }
            0x22 | 0x8000_0022 => {
                if [20, 28, 36]
                    .into_iter()
                    .any(|at| dword(command, at) != Ok(0))
                {
                    return Err("Mach-O symbol binding is unsupported");
                }
            }
            0x11 | 0x1a | 0x8000_0034 => {
                return Err("Mach-O initializers and chained fixups are unsupported")
            }
            _ => {}
        }
        commands = &commands[length..];
    }
    if !commands.is_empty() {
        return Err("Mach-O command count mismatch");
    }
    match (main, thread) {
        (Some(entry), None) => {
            let (base, size) = text.ok_or("missing Mach-O text segment")?;
            if entry >= size {
                return Err("Mach-O entry beyond text segment");
            }
            Ok((base + entry, Startup::DarwinMain))
        }
        (None, Some(entry)) => Ok((entry, Startup::DarwinThread)),
        (None, None) => Err("missing Mach-O entry"),
        (Some(_), Some(_)) => Err("conflicting Mach-O entries"),
    }
}

struct Pe<'a> {
    data: &'a [u8],
    sections: &'a [u8],
    headers: &'a [u8],
    base: usize,
    image_size: usize,
}

impl<'a> Pe<'a> {
    fn rva(&self, rva: usize, size: usize) -> Result<usize> {
        if rva.checked_add(size).ok_or("PE address overflow")? > self.image_size {
            return Err("PE address outside image");
        }
        self.base.checked_add(rva).ok_or("PE address overflow")
    }

    fn raw(&self, rva: usize) -> Result<&'a [u8]> {
        if let Some(bytes) = self.headers.get(rva..) {
            if !bytes.is_empty() {
                return Ok(bytes);
            }
        }
        for section in self.sections.chunks_exact(40) {
            let start = offset(section, 12)?;
            let size = offset(section, 16)?;
            if let Some(relative) = rva.checked_sub(start).filter(|&delta| delta < size) {
                return part(self.data, offset(section, 20)? + relative, size - relative);
            }
        }
        Err("PE address has no file data")
    }

    fn name(&self, rva: usize, skip: usize) -> Result<&'a [u8]> {
        let bytes = self.raw(rva)?;
        let bytes = bytes.get(skip..).ok_or("truncated PE name")?;
        let end = bytes
            .iter()
            .take(256)
            .position(|&byte| byte == 0)
            .ok_or("invalid PE name")?;
        Ok(&bytes[..end])
    }

    fn imports(&self, memory: &Memory, rva: usize, size: usize) -> Result<()> {
        if rva == 0 && size == 0 {
            return Ok(());
        }
        self.rva(rva, size)?;
        let table = part(self.raw(rva)?, 0, size)?;
        for descriptor in table.chunks_exact(20) {
            if descriptor == [0; 20] {
                return Ok(());
            }
            let name = self.name(offset(descriptor, 12)?, 0)?;
            if !name.eq_ignore_ascii_case(b"kernel32.dll")
                && !name.eq_ignore_ascii_case(b"kernelbase.dll")
            {
                return Err("unsupported PE import library");
            }
            let iat = offset(descriptor, 16)?;
            let source = match offset(descriptor, 0)? {
                0 => iat,
                value => value,
            };
            for index in 0..=256 {
                let thunk = qword(self.raw(source + index * 8)?, 0)?;
                if thunk == 0 {
                    break;
                }
                if thunk > u32::MAX as u64 || index == 256 {
                    return Err("unsupported PE import thunk");
                }
                let slot = match self.name(thunk as usize, 2)? {
                    b"ExitProcess" => cpu::WIN_EXIT,
                    b"GetStdHandle" => cpu::WIN_STD_HANDLE,
                    b"WriteFile" => cpu::WIN_WRITE_FILE,
                    b"WriteConsoleA" => cpu::WIN_WRITE_CONSOLE,
                    b"GetLastError" => cpu::WIN_LAST_ERROR,
                    _ => return Err("unsupported PE import function"),
                };
                let target = (TRAMPOLINE + slot * 16) as u64;
                memory.put(self.rva(iat + index * 8, 8)?, &target.to_le_bytes())?;
            }
        }
        Err("unterminated PE import table")
    }
}

fn pe(memory: &mut Memory, data: &[u8]) -> Result<usize> {
    let nt = offset(data, 0x3c)?;
    if part(data, nt, 4)? != b"PE\0\0" || word(data, nt + 4)? != 0x8664 {
        return Err("PE requires x86-64");
    }
    let characteristics = word(data, nt + 22)?;
    let optional_size = word(data, nt + 20)? as usize;
    let optional = part(data, nt + 24, optional_size)?;
    if characteristics & 0x2002 != 2 || word(optional, 0)? != 0x20b || word(optional, 68)? != 3 {
        return Err("PE requires a PE32+ console executable");
    }
    if offset(optional, 32)? < PAGE {
        return Err("PE section alignment below one page");
    }
    let count = word(data, nt + 6)? as usize;
    if count == 0 || count > 96 {
        return Err("invalid PE section count");
    }
    let pe = Pe {
        data,
        sections: part(data, nt + 24 + optional_size, count * 40)?,
        headers: part(data, 0, offset(optional, 60)?)?,
        base: qword(optional, 24)? as usize,
        image_size: offset(optional, 56)?,
    };
    if pe.base % PAGE != 0 || pe.headers.len() > pe.image_size {
        return Err("invalid PE image layout");
    }
    segment(memory, pe.headers, pe.base, pe.headers.len(), false, false)?;
    for section in pe.sections.chunks_exact(40) {
        let flags = dword(section, 36)?;
        let raw_size = offset(section, 16)?;
        let size = offset(section, 8)?.max(raw_size);
        let file = if raw_size == 0 {
            &[]
        } else {
            part(data, offset(section, 20)?, raw_size)?
        };
        let start = pe.rva(offset(section, 12)?, size)?;
        segment(
            memory,
            file,
            start,
            size,
            flags & 0x8000_0000 != 0,
            flags & 0x2000_0000 != 0,
        )?;
    }
    let directories = offset(optional, 108)?;
    part(
        optional,
        112,
        directories.checked_mul(8).ok_or("PE directory overflow")?,
    )?;
    for index in [9, 13, 14] {
        if directories > index && offset(optional, 112 + index * 8)? != 0 {
            return Err("PE TLS, delayed imports and CLR are unsupported");
        }
    }
    memory.map(TRAMPOLINE, PAGE, false, true)?;
    for slot in 0..cpu::WIN_CALLS {
        // mov eax, slot; int 0x80; ret
        memory.put(
            TRAMPOLINE + slot * 16,
            &[0xb8, slot as u8, 0, 0, 0, 0xcd, 0x80, 0xc3],
        )?;
    }
    if directories > 1 {
        pe.imports(memory, offset(optional, 120)?, offset(optional, 124)?)?;
    }
    Ok(pe.rva(offset(optional, 16)?, 1)?)
}

fn stack(
    memory: &mut Memory,
    name: &str,
    startup: Startup,
) -> Result<(usize, [usize; 4])> {
    memory.map(
        STACK_TOP - memory::STACK_BYTES,
        memory::STACK_BYTES,
        true,
        false,
    )?;
    if matches!(startup, Startup::Windows) {
        // If a custom entry returns, translate its EAX return value to ExitProcess.
        let return_stub = TRAMPOLINE + 128;
        memory.put(return_stub, &[0x89, 0xc1, 0xe9, 0x79, 0xff, 0xff, 0xff])?;
        let stack = STACK_TOP - 40;
        memory.put(stack, &(return_stub as u64).to_le_bytes())?;
        return Ok((stack, [0; 4]));
    }
    let string = STACK_TOP - 512;
    memory.put(string, name.as_bytes())?;
    // Keep startup strings above the initial stack pointer and clear of auxv.
    let address = STACK_TOP - 4096;
    for (index, word) in [1, string as u64, 0, 0, 0].into_iter().enumerate() {
        memory.put(address + index * 8, &word.to_le_bytes())?;
    }
    match startup {
        Startup::DarwinMain => {
            memory.map(TRAMPOLINE, PAGE, false, true)?;
            // mov edi, eax; mov eax, 0x02000001; syscall; ud2
            memory.put(
                TRAMPOLINE,
                &[0x89, 0xc7, 0xb8, 1, 0, 0, 2, 0x0f, 5, 0x0f, 0x0b],
            )?;
            memory.put(address - 8, &(TRAMPOLINE as u64).to_le_bytes())?;
            return Ok((address - 8, [1, address + 8, address + 24, address + 32]));
        }
        _ => {}
    }
    Ok((address, [0; 4]))
}

struct ElfStartup {
    phdr: usize,
    phnum: u16,
    program_entry: usize,
    interpreter_base: usize,
}

fn map_elf(
    memory: &mut Memory,
    data: &[u8],
    media: Option<&Media<'_>>,
) -> Result<(usize, ElfStartup, usize)> {
    #[cfg(not(feature = "desktop"))]
    let _ = media;
    const PIE_BASE: usize = 0x400000;
    #[cfg(feature = "desktop")]
    const INTERPRETER_BASE: usize = 0x7f00_0000_0000;
    let file = elf(memory, data, cfg!(feature = "desktop").then_some(PIE_BASE))?;
    if !memory.executable(file.entry) {
        return Err("ELF entry point is outside executable memory");
    }
    #[cfg(feature = "desktop")]
    let (entry, interpreter_base) = if let Some(path) = file.interpreter {
        if path != "/lib64/ld-linux-x86-64.so.2" {
            return Err("unsupported ELF interpreter");
        }
        if file.phdr == 0 || file.end >= crate::linux::APP_END {
            return Err(
                "ELF program headers or segment range unavailable to the interpreter",
            );
        }
        let interp = media
            .ok_or("ELF interpreter is missing from live media")?
            .find("ld-linux-x86-64.so.2")
            .map_err(|_| "ELF interpreter is missing from live media")?;
        if word(interp.data, 16)? != 3 {
            return Err("ELF interpreter must be position-independent");
        }
        let loader = elf(memory, interp.data, Some(INTERPRETER_BASE))?;
        if loader.interpreter.is_some() {
            return Err("ELF interpreter itself requests an interpreter");
        }
        (loader.entry, INTERPRETER_BASE)
    } else {
        (file.entry, 0)
    };
    #[cfg(not(feature = "desktop"))]
    let (entry, interpreter_base) = (file.entry, 0);
    #[cfg(feature = "desktop")]
    let heap = if file.end < crate::linux::APP_END {
        (file.end + PAGE - 1) & !(PAGE - 1)
    } else {
        0
    };
    #[cfg(not(feature = "desktop"))]
    let heap = 0;
    Ok((
        entry,
        ElfStartup {
            phdr: file.phdr,
            phnum: file.phnum,
            program_entry: file.entry,
            interpreter_base,
        },
        heap,
    ))
}

pub const STARTUP_COUNT: usize = 64;
pub const STARTUP_BYTES: usize = 8192;

pub fn load_elf<'a>(
    memory: &mut Memory,
    data: &[u8],
    name: &str,
    arguments: impl Iterator<Item = &'a [u8]>,
    environment: impl Iterator<Item = &'a [u8]>,
    media: Option<&Media<'_>>,
) -> Result<(usize, usize, usize)> {
    let (entry, startup, heap) = map_elf(memory, data, media)?;
    if !memory.executable(entry) {
        return Err("entry point is outside executable memory");
    }
    memory.map(
        STACK_TOP - memory::STACK_BYTES,
        memory::STACK_BYTES,
        true,
        false,
    )?;
    let ElfStartup {
        phdr,
        phnum,
        program_entry,
        interpreter_base,
    } = startup;
    #[cfg(not(feature = "desktop"))]
    let random_pointer = 0;
    #[cfg(feature = "desktop")]
    let random_pointer = {
        let mut random = [0; 16];
        if cpu::fill_random(&mut random) {
            let pointer = STACK_TOP - 64;
            memory.put(pointer, &random)?;
            pointer
        } else if interpreter_base != 0 {
            return Err("dynamic ELF requires hardware random bytes");
        } else {
            0
        }
    };
    let platform = STACK_TOP - 96;
    memory.put(platform, b"x86_64\0")?;
    let mut strings = STACK_TOP - 128;
    let mut bytes_left = STARTUP_BYTES;
    let mut write_string = |bytes: &[u8]| -> Result<usize> {
        let count = bytes.len() + 1;
        bytes_left = bytes_left
            .checked_sub(count)
            .ok_or("startup strings exceed capacity")?;
        strings -= count;
        memory.put(strings, bytes)?;
        // The stack is newly allocated and its pages are zero filled.
        Ok(strings)
    };
    let string = write_string(name.as_bytes())?;
    let mut pointers = [0; 2 * (STARTUP_COUNT + 1)];
    let mut cursor = 0;
    let mut argc = 0u64;
    let mut append = |value: Option<&[u8]>| -> Result<()> {
        if let Some(value) = value {
            pointers[cursor] = write_string(value)?;
        }
        cursor += 1;
        Ok(())
    };
    for (index, value) in arguments.enumerate() {
        if index == STARTUP_COUNT {
            return Err("startup vector exceeds capacity");
        }
        append(Some(value))?;
        argc += 1;
    }
    append(None)?;
    for (index, value) in environment.enumerate() {
        if index == STARTUP_COUNT {
            return Err("startup vector exceeds capacity");
        }
        append(Some(value))?;
    }
    append(None)?;
    let aux = [
        (3, phdr as u64),
        (4, 56),
        (5, u64::from(phnum)),
        (6, PAGE as u64),
        (7, interpreter_base as u64),
        (9, program_entry as u64),
        (11, 1000),
        (12, 1000),
        (13, 1000),
        (14, 1000),
        (15, platform as u64),
        (17, 100),
        (23, 0),
        (25, random_pointer as u64),
        (31, string as u64),
        (0, 0),
    ];
    let vector_bytes = (cursor + 1) * 8 + aux.len() * 16;
    let address = ((strings - vector_bytes) & !15).min(STACK_TOP - PAGE);
    memory.put(address, &argc.to_le_bytes())?;
    let mut next = address + 8;
    for pointer in &pointers[..cursor] {
        memory.put(next, &(*pointer as u64).to_le_bytes())?;
        next += 8;
    }
    for (index, (key, value)) in aux.into_iter().enumerate() {
        let dest = next + index * 16;
        memory.put(dest, &(key as u64).to_le_bytes())?;
        memory.put(dest + 8, &value.to_le_bytes())?;
    }
    Ok((entry, address, heap))
}

pub fn run(
    data: &[u8],
    abi: Abi,
    name: &str,
    arguments: &str,
    media: Option<&Media<'_>>,
    #[cfg(feature = "desktop")] network: Option<&mut crate::network::Network<'_>>,
    #[cfg(feature = "desktop")] foreground: Option<crate::input::Foreground<'_>>,
) -> Result<u32> {
    let mut memory = Memory::new()?;
    let (code, reason) = if abi == Abi::Linux {
        let args = core::iter::once(name.as_bytes())
            .chain(arguments.split_ascii_whitespace().map(str::as_bytes));
        #[cfg(feature = "desktop")]
        let home = {
            let mut value = [0; 5 + crate::linux::session::HOME.len()];
            value[..5].copy_from_slice(b"HOME=");
            value[5..].copy_from_slice(crate::linux::session::HOME.as_bytes());
            value
        };
        #[cfg(feature = "desktop")]
        let environment = core::iter::once(home.as_slice());
        #[cfg(not(feature = "desktop"))]
        let environment = core::iter::empty();
        let (entry, stack, _heap) = load_elf(&mut memory, data, name, args, environment, media)?;
        let registers = [0; 4];
        #[cfg(feature = "desktop")]
        {
            memory.activate();
            crate::linux::run(
                memory,
                media,
                crate::media::File { name, data },
                _heap,
                entry,
                stack,
                &registers,
                network,
                foreground,
            )
        }
        #[cfg(not(feature = "desktop"))]
        cpu::run(abi, entry, stack, &registers)
    } else {
        let (entry, startup) = match abi {
            Abi::Darwin => macho(&mut memory, data)?,
            Abi::Windows => (pe(&mut memory, data)?, Startup::Windows),
            Abi::Linux => unreachable!(),
        };
        if !memory.executable(entry) {
            return Err("entry point is outside executable memory");
        }
        let (stack, registers) = stack(&mut memory, name, startup)?;
        #[cfg(feature = "desktop")]
        memory.activate();
        cpu::run(abi, entry, stack, &registers)
    };
    if !reason.is_empty() {
        println!("{}", reason);
    }
    Ok(code)
}
