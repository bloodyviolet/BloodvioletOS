use crate::{
    bytes::{crc32, dword, offset, part, word, Result},
    console,
    memory::dex_scratch,
};
use core::slice;
use miniz_oxide::inflate::{
    core::{
        decompress, inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF, DecompressorOxide,
    },
    TINFLStatus,
};

const DEX_LIMIT: usize = 8 * 1024 * 1024;
const ACTIVITY: &[u8] = b"Landroid/app/Activity;";
const BUNDLE: &[u8] = b"Landroid/os/Bundle;";
const STRING: &[u8] = b"Ljava/lang/String;";

fn apk<'a>(data: &'a [u8], scratch: &'a mut [u8]) -> Result<&'a [u8]> {
    let eocd = (data.len().saturating_sub(65_557)..=data.len().saturating_sub(22))
        .rev()
        .find(|&at| {
            part(data, at, 4) == Ok(b"PK\x05\x06")
                && word(data, at + 20).is_ok_and(|comment| at + 22 + comment as usize == data.len())
        })
        .ok_or("missing ZIP directory")?;
    let count = word(data, eocd + 10)?;
    if dword(data, eocd + 4)? != 0 || count == 0xffff || count != word(data, eocd + 8)? {
        return Err("split ZIP and ZIP64 are unsupported");
    }
    let dir_start = offset(data, eocd + 16)?;
    let mut entries = part(&data[..eocd], dir_start, offset(data, eocd + 12)?)?;
    let mut dex_entry = None;
    let mut manifest = false;
    for _ in 0..count {
        if part(entries, 0, 4)? != b"PK\x01\x02" {
            return Err("invalid ZIP directory entry");
        }
        let len = word(entries, 28)? as usize;
        let name = part(entries, 46, len)?;
        match name {
            b"AndroidManifest.xml" => manifest = true,
            b"classes.dex" if dex_entry.is_none() => dex_entry = Some(part(entries, 0, 46)?),
            b"classes.dex" => return Err("duplicate classes.dex"),
            name if name.starts_with(b"classes") && name.ends_with(b".dex") => {
                return Err("multi-DEX APKs are unsupported");
            }
            _ => {}
        }
        let size = 46 + len + word(entries, 30)? as usize + word(entries, 32)? as usize;
        entries = entries.get(size..).ok_or("truncated ZIP directory")?;
    }
    if !entries.is_empty() || !manifest {
        return Err("ZIP requires an AndroidManifest.xml entry");
    }
    let entry = dex_entry.ok_or("APK has no classes.dex")?;
    let method = word(entry, 10)?;
    let flags = word(entry, 8)?;
    let size = offset(entry, 24)?;
    let compressed_size = offset(entry, 20)?;
    if size > scratch.len() || flags & 1 != 0 || word(entry, 34)? != 0 {
        return Err("unsupported ZIP encryption, size or disk");
    }
    let local = &data[..dir_start];
    let header = part(local, offset(entry, 42)?, 30)?;
    let file_start = offset(entry, 42)? + 30;
    if part(header, 0, 4)? != b"PK\x03\x04"
        || word(header, 6)? != flags
        || word(header, 8)? != method
        || part(local, file_start, word(header, 26)? as usize)? != b"classes.dex"
    {
        return Err("ZIP local header disagrees with directory");
    }
    let packed = part(
        local,
        file_start + 11 + word(header, 28)? as usize,
        compressed_size,
    )?;
    let dex = match method {
        0 if size == packed.len() => packed,
        8 => {
            let target = &mut scratch[..size];
            let (status, used, written) = decompress(
                &mut DecompressorOxide::new(),
                packed,
                target,
                0,
                TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
            );
            if status != TINFLStatus::Done || used != packed.len() || written != size {
                return Err("invalid deflated classes.dex");
            }
            target
        }
        _ => return Err("unsupported ZIP compression"),
    };
    if crc32(0, dex) != dword(entry, 16)? {
        return Err("classes.dex CRC mismatch");
    }
    Ok(dex)
}

fn leb(data: &mut &[u8]) -> Result<u32> {
    let mut value = 0u32;
    for shift in (0..35).step_by(7) {
        let (&byte, rest) = data.split_first().ok_or("truncated DEX integer")?;
        *data = rest;
        if shift == 28 && byte > 15 {
            return Err("DEX integer overflow");
        }
        value |= u32::from(byte & 127) << shift;
        if byte < 128 {
            return Ok(value);
        }
    }
    Err("invalid DEX integer")
}

struct Dex<'a> {
    data: &'a [u8],
    strings: &'a [u8],
    types: &'a [u8],
    protos: &'a [u8],
    fields: &'a [u8],
    methods: &'a [u8],
    classes: &'a [u8],
}

#[derive(Clone, Copy)]
enum Entry {
    Main,
    Activity,
}

impl<'a> Dex<'a> {
    fn new(data: &'a [u8]) -> Result<Self> {
        if part(data, 0, 4)? != b"dex\n"
            || !matches!(
                part(data, 4, 4)?,
                b"035\0" | b"037\0" | b"038\0" | b"039\0" | b"040\0"
            )
            || offset(data, 32)? != data.len()
            || dword(data, 36)? != 112
            || dword(data, 40)? != 0x1234_5678
        {
            return Err("unsupported DEX header");
        }
        let table = |at, row| part(data, offset(data, at + 4)?, offset(data, at)? * row);
        Ok(Self {
            data,
            strings: table(56, 4)?,
            types: table(64, 4)?,
            protos: table(72, 12)?,
            fields: table(80, 8)?,
            methods: table(88, 8)?,
            classes: table(96, 32)?,
        })
    }

    fn string(&self, index: u32) -> Result<&'a [u8]> {
        let start = offset(self.strings, index as usize * 4)?;
        let mut string = self.data.get(start..).ok_or("DEX string outside file")?;
        leb(&mut string)?;
        let end = string
            .iter()
            .take(4097)
            .position(|&byte| byte == 0)
            .ok_or("DEX string missing a terminator in the first 4097 bytes")?;
        Ok(&string[..end])
    }

    fn ty(&self, index: u32) -> Result<&'a [u8]> {
        self.string(dword(self.types, index as usize * 4)?)
    }

    fn method(&self, index: u32) -> Result<(&'a [u8], &'a [u8], u16)> {
        let item = part(self.methods, index as usize * 8, 8)?;
        Ok((
            self.ty(u32::from(word(item, 0)?))?,
            self.string(dword(item, 4)?)?,
            word(item, 2)?,
        ))
    }

    fn signature(&self, proto: u16, returns: &[u8], args: &[&[u8]]) -> Result<bool> {
        let desc = part(self.protos, proto as usize * 12, 12)?;
        let param_off = offset(desc, 8)?;
        if self.ty(dword(desc, 4)?)? != returns {
            return Ok(false);
        }
        if param_off == 0 {
            return Ok(args.is_empty());
        }
        if offset(self.data, param_off)? != args.len() {
            return Ok(false);
        }
        for (index, &ty) in args.iter().enumerate() {
            if self.ty(u32::from(word(self.data, param_off + 4 + index * 2)?))? != ty {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn entry(&self) -> Result<(usize, Entry)> {
        let mut candidate = None;
        for class in self.classes.chunks_exact(32) {
            let start = offset(class, 24)?;
            if start == 0 {
                continue;
            }
            let class_id = dword(class, 0)?;
            let super_id = dword(class, 8)?;
            let is_activity = super_id != u32::MAX && self.ty(super_id)? == ACTIVITY;
            let mut encoded = self
                .data
                .get(start..)
                .ok_or("DEX class data outside file")?;
            let fields = u64::from(leb(&mut encoded)?) + u64::from(leb(&mut encoded)?);
            let direct = leb(&mut encoded)?;
            let virtuals = leb(&mut encoded)?;
            if fields as usize > self.fields.len() / 8
                || u64::from(direct) + u64::from(virtuals) > (self.methods.len() / 8) as u64
            {
                return Err("invalid DEX class member count");
            }
            for _ in 0..fields {
                leb(&mut encoded)?;
                leb(&mut encoded)?;
            }
            let class_name = self.ty(class_id)?;
            for (is_virtual, count) in [(false, direct), (true, virtuals)] {
                let mut index = 0u32;
                for _ in 0..count {
                    index = index
                        .checked_add(leb(&mut encoded)?)
                        .ok_or("DEX method index overflow")?;
                    let flags = leb(&mut encoded)?;
                    let address = leb(&mut encoded)? as usize;
                    let (owner, name, proto) = self.method(index)?;
                    if owner != class_name {
                        return Err("DEX class and method owner disagree");
                    }
                    if address == 0 {
                        continue;
                    }
                    let entry = if is_virtual
                        && is_activity
                        && flags & 8 == 0
                        && name == b"onCreate"
                        && self.signature(proto, b"V", &[BUNDLE])?
                    {
                        Entry::Activity
                    } else if !is_virtual
                        && flags & 9 == 9
                        && name == b"main"
                        && self.signature(proto, b"V", &[b"[Ljava/lang/String;"])?
                    {
                        Entry::Main
                    } else {
                        continue;
                    };
                    if candidate.replace((address, entry)).is_some() {
                        return Err("multiple supported DEX entry methods");
                    }
                }
            }
        }
        candidate.ok_or("no supported Activity.onCreate or static main method")
    }

    fn invoke(
        &self,
        opcode: u8,
        method: u16,
        args: &[Value],
        output: &mut usize,
    ) -> Result<Option<Value>> {
        let (owner, name, proto) = self.method(u32::from(method))?;
        if opcode == 0x6f
            && owner == ACTIVITY
            && name == b"onCreate"
            && self.signature(proto, b"V", &[BUNDLE])?
            && matches!(args, [Value::This, Value::Null])
        {
            return Ok(None);
        }
        if opcode == 0x71
            && owner == b"Landroid/util/Log;"
            && self.signature(proto, b"I", &[STRING, STRING])?
            && matches!(name, b"v" | b"d" | b"i" | b"w" | b"e")
        {
            if let [Value::Text(tag), Value::Text(message)] = args {
                let tag = self.string(*tag)?;
                let message = self.string(*message)?;
                consume_output(output, tag.len() + message.len() + 16)?;
                print!("Android ");
                console::safe_text(name);
                print!("/");
                console::safe_text(tag);
                print!(": ");
                console::safe_text(message);
                println!();
                return Ok(Some(Value::Int(message.len() as i32)));
            }
        }
        if opcode == 0x6e && owner == b"Ljava/io/PrintStream;" && name == b"println" {
            match args {
                [Value::Stdout, Value::Text(message)]
                    if self.signature(proto, b"V", &[STRING])? =>
                {
                    let message = self.string(*message)?;
                    consume_output(output, message.len() + 1)?;
                    console::safe_text(message);
                    println!();
                    return Ok(None);
                }
                [Value::Stdout, Value::Int(value)] if self.signature(proto, b"V", &[b"I"])? => {
                    consume_output(output, 12)?;
                    println!("{}", value);
                    return Ok(None);
                }
                _ => {}
            }
        }
        Err("unsupported Android framework call")
    }

    fn system_out(&self, field: u16) -> Result<Value> {
        let field = part(self.fields, field as usize * 8, 8)?;
        if self.ty(u32::from(word(field, 0)?))? == b"Ljava/lang/System;"
            && self.ty(u32::from(word(field, 2)?))? == b"Ljava/io/PrintStream;"
            && self.string(dword(field, 4)?)? == b"out"
        {
            Ok(Value::Stdout)
        } else {
            Err("unsupported Android static field")
        }
    }

    fn execute(&self, code: usize, entry: Entry) -> Result<()> {
        let header = part(self.data, code, 16)?;
        let count = word(header, 0)? as usize;
        let inputs = word(header, 2)? as usize;
        let expected = match entry {
            Entry::Main => 1,
            Entry::Activity => 2,
        };
        if count > 256 || count < inputs || inputs != expected || word(header, 6)? != 0 {
            return Err("unsupported DEX registers or exception handlers");
        }
        let mut registers = [Value::Unset; 256];
        let regs = &mut registers[..count];
        match entry {
            Entry::Main => regs[count - 1] = Value::EmptyArgs,
            Entry::Activity => {
                regs[count - 2] = Value::This;
                regs[count - 1] = Value::Null;
            }
        }
        let code = part(self.data, code + 16, offset(header, 12)? * 2)?;
        let mut pc = 0usize;
        let mut result = None;
        let mut output = 16 * 1024;
        for _ in 0..100_000 {
            let insn = word(code, pc * 2)?;
            let opcode = insn as u8;
            let hi = (insn >> 8) as usize;
            let get = |register| regs.get(register).copied().ok_or("invalid DEX register");
            let next = match opcode {
                0x00 if insn == 0 => pc + 1,
                0x01 | 0x07 => {
                    let value = get(hi >> 4)?;
                    write(regs, hi & 15, value)?;
                    pc + 1
                }
                0x0a => {
                    write(
                        regs,
                        hi,
                        result.take().ok_or("DEX move-result without value")?,
                    )?;
                    pc + 1
                }
                0x0e if hi == 0 => return Ok(()),
                0x12 => {
                    let value = ((hi as u8 as i8) >> 4) as i32;
                    write(regs, hi & 15, Value::Int(value))?;
                    pc + 1
                }
                0x13 => {
                    let value = word(code, (pc + 1) * 2)? as i16 as i32;
                    write(regs, hi, Value::Int(value))?;
                    pc + 2
                }
                0x14 => {
                    let value = dword(code, (pc + 1) * 2)? as i32;
                    write(regs, hi, Value::Int(value))?;
                    pc + 3
                }
                0x1a | 0x1b => {
                    let (index, units) = if opcode == 0x1a {
                        (u32::from(word(code, (pc + 1) * 2)?), 2)
                    } else {
                        (dword(code, (pc + 1) * 2)?, 3)
                    };
                    self.string(index)?;
                    write(regs, hi, Value::Text(index))?;
                    pc + units
                }
                0x28 => jump(pc, hi as i8 as i16, code)?,
                0x29 => jump(pc, word(code, (pc + 1) * 2)? as i16, code)?,
                0x38..=0x3d => {
                    let value = get(hi)?.integer()?;
                    let take = match opcode {
                        0x38 => value == 0,
                        0x39 => value != 0,
                        0x3a => value < 0,
                        0x3b => value >= 0,
                        0x3c => value > 0,
                        _ => value <= 0,
                    };
                    let distance = word(code, (pc + 1) * 2)? as i16;
                    if take {
                        jump(pc, distance, code)?
                    } else {
                        pc + 2
                    }
                }
                0x62 => {
                    let value = self.system_out(word(code, (pc + 1) * 2)?)?;
                    write(regs, hi, value)?;
                    pc + 2
                }
                0x6e | 0x6f | 0x71 => {
                    let index = word(code, (pc + 1) * 2)?;
                    let list = word(code, (pc + 2) * 2)?;
                    let mut args = [Value::Unset; 5];
                    let length = hi >> 4;
                    if length > args.len() {
                        return Err("unsupported DEX argument count");
                    }
                    for (arg, register) in args[..length].iter_mut().zip([
                        list & 15,
                        (list >> 4) & 15,
                        (list >> 8) & 15,
                        list >> 12,
                        (hi & 15) as u16,
                    ]) {
                        *arg = get(register as usize)?;
                    }
                    result = self.invoke(opcode, index, &args[..length], &mut output)?;
                    pc + 3
                }
                0xd8 => {
                    let pair = word(code, (pc + 1) * 2)?;
                    let value = get((pair & 255) as usize)?.integer()?;
                    write(
                        regs,
                        hi,
                        Value::Int(value.wrapping_add((pair >> 8) as i8 as i32)),
                    )?;
                    pc + 2
                }
                _ => {
                    println!("DEX opcode {:#04x} at code unit {}", opcode, pc);
                    return Err("unsupported DEX opcode");
                }
            };
            if !matches!(opcode, 0x6e | 0x6f | 0x71) {
                result = None;
            }
            pc = next;
        }
        Err("DEX instruction limit reached")
    }
}

#[derive(Clone, Copy)]
enum Value {
    Unset,
    Int(i32),
    Text(u32),
    This,
    Null,
    EmptyArgs,
    Stdout,
}

impl Value {
    fn integer(self) -> Result<i32> {
        match self {
            Self::Int(value) => Ok(value),
            _ => Err("DEX expected an integer register"),
        }
    }
}

fn write(regs: &mut [Value], at: usize, value: Value) -> Result<()> {
    *regs.get_mut(at).ok_or("invalid DEX register")? = value;
    Ok(())
}

fn consume_output(remaining: &mut usize, size: usize) -> Result<()> {
    *remaining = remaining
        .checked_sub(size)
        .ok_or("DEX console output limit reached")?;
    Ok(())
}

fn jump(pc: usize, distance: i16, code: &[u8]) -> Result<usize> {
    pc.checked_add_signed(distance as isize)
        .filter(|&at| at < code.len() / 2)
        .ok_or("DEX branch outside method")
}

pub fn run(data: &[u8]) -> Result<u32> {
    let dex = if data.starts_with(b"PK\x03\x04") {
        // This fixed scratch range follows the read-only file archive in physical RAM.
        // The shell executes one program at a time and retains no scratch references.
        let scratch = unsafe { slice::from_raw_parts_mut(dex_scratch() as *mut u8, DEX_LIMIT) };
        apk(data, scratch)?
    } else {
        if data.len() > DEX_LIMIT {
            return Err("DEX exceeds the size limit");
        }
        data
    };
    let vm = Dex::new(dex)?;
    let (address, entry) = vm.entry()?;
    vm.execute(address, entry)?;
    Ok(0)
}
