//! Read-only directories over the live application archive.
use super::{write_user, Syscall, APP_DIR, INVALID};
use crate::media::Media;

pub fn archive_name(name: &str) -> Option<&str> {
    match name {
        APP_DIR | "." => Some(""),
        "/etc/fonts/fonts.conf" => Some("fonts.conf"),
        name if matches!(name, "/usr/share/fonts" | "/usr/share/icons" | "/usr/share/mime")
            || name.starts_with("/usr/share/fonts/")
            || name.starts_with("/usr/share/icons/")
            || name.starts_with("/usr/share/mime/") =>
        {
            name.strip_prefix("/usr/share/")
        }
        name if name.starts_with("/usr/share/X11/xkb/") || name == "/usr/share/X11/xkb" => {
            name.strip_prefix("/usr/share/X11/")
        }
        _ => name
            .strip_prefix(APP_DIR)
            .and_then(|tail| tail.strip_prefix('/'))
            .or_else(|| (!name.starts_with('/')).then_some(name)),
    }
}

pub fn inode(name: &str) -> u64 {
    // Stable inode numbers distinguish same-size files in the dynamic loader.
    name.bytes().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

#[derive(Clone, Copy)]
pub struct Directory<'a> {
    pub prefix: &'a str,
    pub offset: usize,
    pub nonblocking: bool,
}

impl<'a> Directory<'a> {
    pub fn find(media: &Media<'a>, name: &str) -> Option<Self> {
        let name = archive_name(name)?.trim_end_matches('/');
        let prefix = if name.is_empty() {
            ""
        } else {
            media.files().flatten().find_map(|file| {
                file.name
                    .strip_prefix(name)
                    .filter(|rest| rest.starts_with('/'))
                    .map(|_| &file.name[..name.len() + 1])
            })?
        };
        Some(Self { prefix, offset: 0, nonblocking: false })
    }

    pub fn stat(self) -> (u64, u64, u32) {
        (inode(self.prefix.trim_end_matches('/')), 0, 0o040555)
    }

    pub fn parent(self) -> &'a str {
        let path = self.prefix.trim_end_matches('/');
        path.rsplit_once('/').map_or("", |(parent, _)| parent)
    }

    pub fn getdents(
        &mut self,
        media: &Media<'a>,
        address: u64,
        capacity: usize,
    ) -> Syscall {
        let mut data = [0; 4096];
        let limit = capacity.min(data.len());
        let mut used = 0;
        let mut next = self.offset;
        let mut push = |name: &str, ino: u64, kind: u8, index: usize| {
            let size = (19 + name.len() + 1).next_multiple_of(8);
            if used + size > limit {
                return false;
            }
            let record = &mut data[used..used + size];
            record[..8].copy_from_slice(&ino.to_ne_bytes());
            record[8..16].copy_from_slice(&(index as u64 + 1).to_ne_bytes());
            record[16..18].copy_from_slice(&(size as u16).to_ne_bytes());
            record[18] = kind;
            record[19..19 + name.len()].copy_from_slice(name.as_bytes());
            next = index + 1;
            used += size;
            true
        };
        let mut full = false;
        for (index, (name, ino)) in [(".", self.stat().0), ("..", inode(self.parent()))]
            .into_iter().enumerate().skip(self.offset)
        {
            if !push(name, ino, 4, index) {
                full = true;
                break;
            }
        }
        if !full {
            for (index, file) in media.files().enumerate().skip(self.offset.saturating_sub(2)) {
                let Ok(file) = file else { continue };
                let Some(suffix) = file.name.strip_prefix(self.prefix) else { continue };
                let name = suffix.split('/').next().unwrap();
                let immediate = |other: &str| {
                    other.strip_prefix(self.prefix).is_some_and(|rest| {
                        rest == name || rest.strip_prefix(name).is_some_and(|tail| tail.starts_with('/'))
                    })
                };
                if media.files().take(index).flatten().any(|prior| immediate(prior.name)) {
                    continue;
                }
                let is_dir = media.files().flatten().any(|descendant| {
                    immediate(descendant.name) && descendant.name.len() > self.prefix.len() + name.len()
                });
                let child = &file.name[..self.prefix.len() + name.len()];
                if !push(name, inode(child), if is_dir { 4 } else { 8 }, index + 2) {
                    full = true;
                    break;
                }
            }
        }
        if used == 0 && full {
            return Err(INVALID);
        }
        write_user(address, &data[..used])?;
        self.offset = next;
        Ok(used as u64)
    }
}
