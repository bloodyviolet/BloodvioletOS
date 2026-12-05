#[path = "../../common/archive.rs"]
mod archive;

use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

const SECTOR: usize = 512;
const ARCHIVE_AT: usize = 1024 * SECTOR;
const KERNEL_LIMIT: usize = 896 * SECTOR;
const HEADER: usize = 16;
const RECORD: usize = 80;
const MAGIC: &[u8; 8] = b"SPANFS01";
const USAGE: &str =
    "Usage: span-pack create BOOT.bin KERNEL.bin OUTPUT.img [FILE ...]\n       span-pack bundle BASE.img OUTPUT.img [FILE ...]\n       span-pack archive BASE.img APPS.bin [FILE ...]";

type Files = BTreeMap<String, Vec<u8>>;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.trim() == name
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-+ ".contains(&byte))
}

fn read_file(path: &Path, limit: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(format!("{} exceeds {} bytes", path.display(), limit).into());
    }
    Ok(bytes)
}

fn read_archive(image: &[u8]) -> Result<Files> {
    let data = image.get(ARCHIVE_AT..).ok_or("missing Span file archive")?;
    if data.get(..8) != Some(MAGIC) {
        return Err("invalid Span file archive".into());
    }
    let length =
        u32::from_le_bytes(data.get(8..12).ok_or("truncated archive")?.try_into()?) as usize;
    let count =
        u32::from_le_bytes(data.get(12..16).ok_or("truncated archive")?.try_into()?) as usize;
    if count > archive::BIOS_FILES || length < HEADER + count * RECORD || length > archive::BIOS_LIMIT {
        return Err("invalid Span archive length or count".into());
    }
    let data = data.get(..length).ok_or("truncated Span file archive")?;
    let mut files = BTreeMap::new();
    for entry in data[HEADER..HEADER + count * RECORD].chunks_exact(RECORD) {
        let end = entry[..64]
            .iter()
            .position(|&byte| byte == 0)
            .ok_or("invalid archive filename")?;
        let name = std::str::from_utf8(&entry[..end])?;
        if !valid_name(name) {
            return Err("invalid archive filename".into());
        }
        let start = usize::try_from(u64::from_le_bytes(entry[64..72].try_into()?))?;
        let size = usize::try_from(u64::from_le_bytes(entry[72..80].try_into()?))?;
        let end = start.checked_add(size).ok_or("invalid archive file size")?;
        if start < HEADER + count * RECORD {
            return Err("invalid archive file offset".into());
        }
        let bytes = data.get(start..end).ok_or("truncated archive file")?;
        if files.insert(name.into(), bytes.into()).is_some() {
            return Err("duplicate archive filename".into());
        }
    }
    Ok(files)
}

fn write_archive(image: &mut Vec<u8>, files: Files, length: usize) {
    let base = image.len();
    let count = files.len();
    let data_start = HEADER + count * RECORD;
    image.resize(base + data_start, 0);
    let header = &mut image[base..base + HEADER];
    header[..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&(length as u32).to_le_bytes());
    header[12..].copy_from_slice(&(count as u32).to_le_bytes());
    for (index, (name, file)) in files.into_iter().enumerate() {
        let file_offset = image.len() - base;
        let entry_start = base + HEADER + index * RECORD;
        let entry = &mut image[entry_start..entry_start + RECORD];
        entry.fill(0);
        entry[..name.len()].copy_from_slice(name.as_bytes());
        entry[64..72].copy_from_slice(&(file_offset as u64).to_le_bytes());
        entry[72..80].copy_from_slice(&(file.len() as u64).to_le_bytes());
        image.extend_from_slice(&file);
    }
}

fn boot_image(boot: &Path, kernel: &Path) -> Result<Vec<u8>> {
    let mut image = read_file(boot, SECTOR)?;
    if image.len() != SECTOR || image[510..] != [0x55, 0xaa] || image[3..5] != [0, 0] {
        return Err("invalid Span boot sector".into());
    }
    let kernel = read_file(kernel, KERNEL_LIMIT)?;
    if kernel.is_empty() {
        return Err("kernel is empty".into());
    }
    let sectors = kernel.len().div_ceil(SECTOR) as u16;
    image[3..5].copy_from_slice(&sectors.to_le_bytes());
    image.extend_from_slice(&kernel);
    image.resize(ARCHIVE_AT, 0);
    Ok(image)
}

fn save(output: &Path, image: &[u8]) -> Result<()> {
    let filename = output.file_name().ok_or("output requires a filename")?;
    let mut temp_name = filename.to_os_string();
    temp_name.push(format!(".{}.tmp", std::process::id()));
    let temporary = output.with_file_name(temp_name);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = (|| -> io::Result<()> {
        file.write_all(image)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, output)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result?;
    Ok(())
}

fn run() -> Result<()> {
    let arguments: Vec<PathBuf> = env::args_os().skip(1).map(PathBuf::from).collect();
    let (mut image, mut files, output, additions, limit) = match arguments.as_slice() {
        [mode, boot, kernel, output, additions @ ..] if mode == Path::new("create") => (
            boot_image(boot, kernel)?,
            Files::new(),
            output,
            additions,
            archive::BIOS_LIMIT,
        ),
        [mode, base, output, additions @ ..]
            if mode == Path::new("bundle") || mode == Path::new("archive") =>
        {
            let bios = mode == Path::new("bundle");
            let mut image = read_file(base, ARCHIVE_AT + archive::BIOS_LIMIT)?;
            let files = read_archive(&image)?;
            image.truncate(if bios { ARCHIVE_AT } else { 0 });
            let limit = if bios {
                archive::BIOS_LIMIT
            } else {
                archive::UEFI_LIMIT
            };
            (image, files, output, additions, limit)
        }
        _ => return Err(USAGE.into()),
    };
    let file_limit = if limit == archive::BIOS_LIMIT { archive::BIOS_FILES } else { archive::UEFI_FILES };
    let mut archive_size =
        files.values().map(Vec::len).sum::<usize>() + HEADER + RECORD * files.len();
    for path in additions {
        let named = (limit == archive::UEFI_LIMIT)
            .then(|| path.to_str()?.strip_prefix('@')?.split_once('='))
            .flatten();
        let (name, source) = if let Some((name, source)) = named {
            if name.len() > 63
                || !name
                    .split('/')
                    .all(|part| valid_name(part) && !matches!(part, "." | ".."))
            {
                return Err(format!("unsupported archive path: {name}").into());
            }
            (name, Path::new(source))
        } else {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| valid_name(name))
                .ok_or_else(|| format!("unsupported filename: {}", path.display()))?;
            (name, path.as_path())
        };
        let file = read_file(source, limit)?;
        archive_size += file.len();
        if let Some(old) = files.get(name) {
            archive_size -= old.len();
        } else {
            archive_size += RECORD;
        }
        if files.len() + usize::from(!files.contains_key(name)) > file_limit || archive_size > limit
        {
            return Err(format!("archive exceeds {file_limit} files or {limit} bytes").into());
        }
        files.insert(name.into(), file);
    }
    write_archive(&mut image, files, archive_size);
    if limit == archive::BIOS_LIMIT {
        image.resize(image.len().div_ceil(SECTOR) * SECTOR, 0);
    }
    save(output, &image)?;
    println!("Wrote {} ({} bytes)", output.display(), image.len());
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("span-pack: {error}");
            ExitCode::FAILURE
        }
    }
}
