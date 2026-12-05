pub type Result<T> = core::result::Result<T, &'static str>;

pub fn crc32(previous: u32, data: &[u8]) -> u32 {
    let mut value = !previous;
    for &byte in data {
        value ^= u32::from(byte);
        for _ in 0..8 {
            value = (value >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(value & 1));
        }
    }
    !value
}

pub fn part(data: &[u8], offset: usize, length: usize) -> Result<&[u8]> {
    let end = offset.checked_add(length).ok_or("offset overflow")?;
    data.get(offset..end).ok_or("truncated file")
}

pub fn word(data: &[u8], offset: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        part(data, offset, 2)?.try_into().unwrap(),
    ))
}

pub fn dword(data: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        part(data, offset, 4)?.try_into().unwrap(),
    ))
}

pub fn qword(data: &[u8], offset: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(
        part(data, offset, 8)?.try_into().unwrap(),
    ))
}

pub fn offset(data: &[u8], at: usize) -> Result<usize> {
    Ok(dword(data, at)? as usize)
}
