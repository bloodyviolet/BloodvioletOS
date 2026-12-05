//! Share immutable archive pages across private Linux file mappings.
use crate::{
    bytes::Result,
    memory::{FrameIndex, Memory, PAGE, Protection},
};

const FILES: usize = 48;
// Small files use the ordinary mapping path. The cache targets shared libraries.
pub const MIN_BYTES: usize = 1024 * 1024;

struct FilePages<'a> {
    bytes: &'a [u8],
    frames: FrameIndex,
}

pub(super) struct Cache<'a> {
    files: [Option<FilePages<'a>>; FILES],
}

impl<'a> Cache<'a> {
    pub const fn new() -> Self {
        Self {
            files: [const { None }; FILES],
        }
    }

    pub fn map_private(
        &mut self,
        memory: &mut Memory,
        start: usize,
        end: usize,
        protection: Protection,
        bytes: &'a [u8],
        offset: usize,
    ) -> Result<()> {
        let first = offset / PAGE;
        let count = (end - start) / PAGE;
        let end_page = first + count;
        let slot = self
            .files
            .iter()
            .position(|file| {
                file.as_ref()
                    .is_some_and(|file| core::ptr::eq(file.bytes, bytes))
            })
            .or_else(|| self.files.iter().position(Option::is_none));
        let Some(slot) = slot else {
            let tail = &bytes[offset..];
            return memory.replace(start, end, protection, &tail[..tail.len().min(end - start)]);
        };
        let file = self.files[slot].get_or_insert_with(|| FilePages {
            bytes,
            frames: FrameIndex::new(),
        });
        for index in first..end_page {
            if file.frames.get(index).is_none() {
                let frame = file.frames.ensure(index)?;
                let offset = index * PAGE;
                if let Some(data) = bytes.get(offset..bytes.len().min(offset + PAGE)) {
                    frame.write(0, data);
                }
            }
        }
        memory.map_cached_private(
            start,
            (first..end_page).map(|index| file.frames.get(index).unwrap()),
            protection,
        )
    }

    pub fn reclaim_unused(&mut self) -> usize {
        let mut reclaimed = 0;
        for slot in &mut self.files {
            if let Some(file) = slot {
                reclaimed += file.frames.reclaim_unused();
                if file.frames.is_empty() {
                    *slot = None;
                }
            }
        }
        reclaimed
    }
}
