use crate::bytes::Result;
use core::{arch::asm, ptr, slice};

pub const DIRECT: usize = 0xffff_8000_0000_0000;
pub const PAGE: usize = 4096;
pub const STACK_TOP: usize = 0x0000_7ffe_0000_0000;
pub const STACK_BYTES: usize = 64 * PAGE;
pub const TRAMPOLINE: usize = 0x0000_7ffd_0000_0000;
const USER_MIN: usize = 0x20_0000;
const USER_END: usize = 0x0000_7fff_0000_0000;
const PRESENT: u64 = 1;
const WRITE: u64 = 2;
const USER: u64 = 4;
const LARGE: u64 = 1 << 7;
const NX: u64 = 1 << 63;
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
#[cfg(feature = "desktop")]
const RESERVED: u64 = 1 << 9; // Software bit in a non-present page entry.
#[cfg(feature = "desktop")]
const SHARED: u64 = 1 << 10;
#[cfg(feature = "desktop")]
const SHARED_MAY_WRITE: u64 = 1 << 11;
#[cfg(feature = "desktop")]
const COPY_ON_WRITE: u64 = SHARED | RESERVED;
// Bit 52 is available to software in an x86-64 4 KiB leaf entry.
#[cfg(feature = "desktop")]
const JIT: u64 = 1 << 52;

static mut PAGE_ROOT: usize = 0x1000;
static mut DEX_SCRATCH: usize = DIRECT + 0x300_0000;
#[cfg(feature = "desktop")]
static mut DEVICE_TABLES: (usize, usize) = (0, 0);
#[cfg(feature = "desktop")]
static mut KERNEL_ROOT: usize = 0;
#[cfg(feature = "desktop")]
static mut USER_POOL: PagePool = PagePool::new();

#[cfg(feature = "desktop")]
pub fn configure(info: &crate::handoff::BootInfo) {
    unsafe {
        PAGE_ROOT = info.page_root;
        KERNEL_ROOT = info.page_root;
        let pool = &mut *(&raw mut USER_POOL);
        for range in &info.ram[..info.ram_count] {
            pool.add_range(*range);
        }
        DEX_SCRATCH = info.dex_scratch;
        DEVICE_TABLES = (info.tables_begin, info.tables_end);
    }
    clear_user();
}

pub fn dex_scratch() -> usize {
    unsafe { DEX_SCRATCH }
}

#[cfg(feature = "desktop")]
pub fn map_mmio(start: usize, length: usize) -> Result<usize> {
    map_device(start, length, WRITE)
}

#[cfg(feature = "desktop")]
pub fn map_mmio_read_only(start: usize, length: usize) -> Result<usize> {
    map_device(start, length, 0)
}

#[cfg(feature = "desktop")]
fn map_device(start: usize, length: usize, permissions: u64) -> Result<usize> {
    const LARGE_SIZE: usize = 2 * 1024 * 1024;
    const UNCACHED: u64 = (1 << 3) | (1 << 4);
    let end = start.checked_add(length).ok_or("invalid MMIO range")?;
    if end >= 0x4000_0000_0000 {
        return Err("MMIO address exceeds direct map");
    }
    unsafe {
        for physical in (start & !(LARGE_SIZE - 1)..end).step_by(LARGE_SIZE) {
            let [pml4, pdpt, pd, _] = indexes(DIRECT + physical);
            let mut table = KERNEL_ROOT;
            for index in [pml4, pdpt] {
                let entry = &mut *slot(table, index);
                if *entry == 0 {
                    if DEVICE_TABLES.0 == DEVICE_TABLES.1 {
                        return Err("MMIO page tables exhausted");
                    }
                    *entry = DEVICE_TABLES.0 as u64 | PRESENT | WRITE;
                    DEVICE_TABLES.0 += PAGE;
                }
                table = (*entry & ADDRESS) as usize;
            }
            *slot(table, pd) = physical as u64 | PRESENT | permissions | LARGE | NX | UNCACHED;
        }
        if PAGE_ROOT != KERNEL_ROOT {
            copy_kernel_slots(PAGE_ROOT);
        }
    }
    invalidate();
    Ok(DIRECT + start)
}

fn slot(table: usize, index: usize) -> *mut u64 {
    (DIRECT + table + index * 8) as *mut u64
}

fn invalidate() {
    unsafe {
        asm!("mov cr3, {}", in(reg) PAGE_ROOT, options(nostack, preserves_flags));
    }
}

fn clear_user() {
    unsafe {
        if PAGE_ROOT == 0x1000 {
            ptr::write_bytes(slot(0x1000, 1), 0, 255);
            ptr::write_bytes(slot(0x2000, 1), 0, 511);
            ptr::write_bytes(slot(0x3000, 1), 0, 511);
            *slot(0x1000, 0) = 0x2000 | PRESENT | WRITE | USER;
            *slot(0x2000, 0) = 0x3000 | PRESENT | WRITE | USER;
        } else {
            ptr::write_bytes(slot(PAGE_ROOT, 0), 0, 256);
        }
    }
    invalidate();
}

#[cfg(feature = "desktop")]
unsafe fn copy_kernel_slots(root: usize) {
    ptr::copy_nonoverlapping(slot(KERNEL_ROOT, 256), slot(root, 256), 256);
}

pub fn user_addr(addr: usize) -> bool {
    (USER_MIN..USER_END).contains(&addr)
}

#[cfg(feature = "desktop")]
pub fn pool_bytes() -> (usize, usize) {
    let pool = unsafe { &*(&raw const USER_POOL) };
    (pool.total_pages * PAGE, pool.available() * PAGE)
}

fn indexes(addr: usize) -> [usize; 4] {
    [39, 30, 21, 12].map(|shift| (addr >> shift) & 511)
}

fn lookup(root: usize, addr: usize) -> Option<u64> {
    if !user_addr(addr) {
        return None;
    }
    let mut value = root as u64;
    for (level, index) in indexes(addr).into_iter().enumerate() {
        // SAFETY: The root belongs to the kernel. Each preceding entry
        // names a present, kernel-managed page table in the direct map.
        value = unsafe { *slot((value & ADDRESS) as usize, index) };
        if value & (PRESENT | USER) != PRESENT | USER {
            return None;
        }
        // User mappings use only 4 KiB pages. At the final level bit 7
        // is PAT, so it must only be checked in the upper levels.
        if level < 3 && value & LARGE != 0 {
            return None;
        }
    }
    Some(value)
}

#[cfg(feature = "desktop")]
pub fn executable(addr: usize) -> bool {
    lookup(unsafe { PAGE_ROOT }, addr).is_some_and(|entry| entry & NX == 0)
}

fn visit(
    addr: usize,
    length: usize,
    writable: bool,
    visit_page: impl FnMut(usize, usize),
) -> Result<()> {
    visit_in(unsafe { PAGE_ROOT }, addr, length, writable, visit_page)
}

fn visit_in(
    root: usize,
    addr: usize,
    length: usize,
    writable: bool,
    mut visit_page: impl FnMut(usize, usize),
) -> Result<()> {
    let end = addr.checked_add(length).ok_or("invalid user range")?;
    let mut current = addr;
    while current < end {
        let entry = lookup(root, current).ok_or("unmapped user address")?;
        #[cfg(feature = "desktop")]
        let entry = if writable && entry & WRITE == 0 {
            if entry & COPY_ON_WRITE == COPY_ON_WRITE {
                make_writable(root, current)?
            } else if entry & JIT != 0 {
                jit_mode(root, current, true).ok_or("unmapped generated code")?
            } else {
                entry
            }
        } else { entry };
        if writable && entry & WRITE == 0 {
            return Err("user address is read-only");
        }
        let within = current % PAGE;
        let count = (end - current).min(PAGE - within);
        // Access the checked backing frame through its supervisor mapping.
        visit_page(DIRECT + (entry & ADDRESS) as usize + within, count);
        current += count;
    }
    Ok(())
}

pub fn user_text(addr: usize, length: usize) -> Result<()> {
    visit(addr, length, false, |_, _| {})?;
    visit(addr, length, false, |address, size| unsafe {
        crate::console::safe_text(slice::from_raw_parts(address as *const u8, size));
    })
}

pub fn user_read(addr: usize, bytes: &mut [u8]) -> Result<()> {
    let mut offset = 0;
    visit(addr, bytes.len(), false, |address, size| unsafe {
        ptr::copy_nonoverlapping(address as *const u8, bytes.as_mut_ptr().add(offset), size);
        offset += size;
    })
}

#[cfg(feature = "desktop")]
pub fn check_user(addr: usize, length: usize, writable: bool) -> Result<()> {
    visit(addr, length, writable, |_, _| {})
}

pub fn user_write(addr: usize, bytes: &[u8], apply: bool) -> Result<()> {
    visit(addr, bytes.len(), true, |_, _| {})?;
    if apply {
        let mut offset = 0;
        visit(addr, bytes.len(), true, |address, size| unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr().add(offset), address as *mut u8, size);
            offset += size;
        })?;
    }
    Ok(())
}

#[cfg(feature = "desktop")]
#[derive(Clone, Copy)]
struct FrameRange {
    begin: usize,
    references: usize,
    next: usize,
    end: usize,
}

#[cfg(feature = "desktop")]
struct PagePool {
    ranges: [FrameRange; crate::handoff::RAM_RANGES],
    count: usize,
    active: usize,
    total_pages: usize,
    unused_pages: usize,
    free: usize,
    free_pages: usize,
}

#[cfg(feature = "desktop")]
impl PagePool {
    const fn new() -> Self {
        Self {
            ranges: [FrameRange { begin: 0, references: 0, next: 0, end: 0 };
                crate::handoff::RAM_RANGES],
            count: 0,
            active: 0,
            total_pages: 0,
            unused_pages: 0,
            free: 0,
            free_pages: 0,
        }
    }

    fn add_range(&mut self, range: crate::handoff::RamRange) {
        let pages = (range.end - range.begin) / PAGE;
        let metadata = (pages * size_of::<u32>()).next_multiple_of(PAGE);
        let begin = range.begin + metadata;
        if begin >= range.end {
            return;
        }
        let references = DIRECT + range.begin;
        unsafe { ptr::write_bytes(references as *mut u8, 0, metadata) };
        self.ranges[self.count] = FrameRange { begin, references, next: begin, end: range.end };
        self.count += 1;
        self.active = self.count;
        let usable = (range.end - begin) / PAGE;
        self.total_pages += usable;
        self.unused_pages += usable;
    }

    fn page(&mut self) -> Result<usize> {
        let page = if self.free != 0 {
            let page = self.free;
            self.free = unsafe { ((DIRECT + page) as *const usize).read() };
            self.free_pages -= 1;
            page
        } else {
            // Prefer high RAM. The boot arena reserves low memory for DMA separately.
            if self.active == 0 {
                return Err("application memory exhausted");
            }
            let range = &mut self.ranges[self.active - 1];
            let page = range.next;
            range.next += PAGE;
            if range.next == range.end {
                self.active -= 1;
            }
            self.unused_pages -= 1;
            page
        };
        unsafe { ptr::write_bytes((DIRECT + page) as *mut u8, 0, PAGE) };
        Ok(page)
    }

    fn recycle(&mut self, page: usize) {
        unsafe { ((DIRECT + page) as *mut usize).write(self.free) };
        self.free = page;
        self.free_pages += 1;
    }

    fn available(&self) -> usize {
        self.unused_pages + self.free_pages
    }

    fn shared_refs(&mut self, page: usize) -> &mut u32 {
        let ranges = &self.ranges[..self.count];
        let index = ranges.partition_point(|range| range.begin <= page);
        let range = &ranges[index.checked_sub(1).expect("frame belongs to a RAM range")];
        assert!(page < range.next && page % PAGE == 0);
        let index = (page - range.begin) / PAGE;
        unsafe { &mut *((range.references as *mut u32).add(index)) }
    }

    fn release_shared(&mut self, page: usize) {
        let references = self.shared_refs(page);
        *references -= 1;
        if *references == 0 {
            self.recycle(page);
        }
    }

    fn release_entry(&mut self, entry: u64) {
        let page = (entry & ADDRESS) as usize;
        if page != 0 {
            if entry & SHARED != 0 {
                self.release_shared(page);
            } else {
                self.recycle(page);
            }
        }
    }

    fn recycle_tree(&mut self, root: usize, levels: usize, slots: usize) {
        if levels != 0 {
            for index in 0..slots {
                let entry = unsafe { slot(root, index).read() };
                if levels == 1 {
                    self.release_entry(entry);
                } else if entry & ADDRESS != 0 {
                    self.recycle_tree((entry & ADDRESS) as usize, levels - 1, 512);
                }
            }
        }
        self.recycle(root);
    }

    fn copy_tables(
        &mut self,
        source: usize,
        target: usize,
        levels: usize,
        slots: usize,
    ) -> Result<()> {
        for index in 0..slots {
            let parent = slot(source, index);
            let mut entry = unsafe { parent.read() };
            if entry == 0 {
                continue;
            }
            let frame = (entry & ADDRESS) as usize;
            if levels == 1 {
                if frame != 0 {
                    let refs = self.shared_refs(frame);
                    if entry & SHARED == 0 {
                        *refs = 1;
                        if entry & (WRITE | JIT) != 0 {
                            entry |= SHARED_MAY_WRITE;
                        }
                        entry = (entry | COPY_ON_WRITE) & !WRITE;
                        unsafe { parent.write(entry) };
                    }
                    *refs += 1;
                }
                unsafe { slot(target, index).write(entry) };
            } else {
                let table = self.page()?;
                unsafe { slot(target, index).write(table as u64 | (entry & !ADDRESS)) };
                self.copy_tables(frame, table, levels - 1, 512)?;
            }
        }
        Ok(())
    }
}

#[cfg(feature = "desktop")]
fn count_tables(root: usize, levels: usize, slots: usize) -> usize {
    1 + if levels == 1 {
        0
    } else {
        (0..slots)
            .map(|index| (unsafe { slot(root, index).read() } & ADDRESS) as usize)
            .filter(|&table| table != 0)
            .map(|table| count_tables(table, levels - 1, 512))
            .sum()
    }
}

#[cfg(feature = "desktop")]
#[derive(Clone, Copy)]
pub struct SharedFrame(core::num::NonZeroU32);

#[cfg(feature = "desktop")]
impl SharedFrame {
    pub fn new() -> Result<Self> {
        let pool = unsafe { &mut *(&raw mut USER_POOL) };
        let page = pool.page()?;
        let number = u32::try_from(page / PAGE).ok()
            .and_then(core::num::NonZeroU32::new)
            .expect("frame number fits in shared storage");
        *pool.shared_refs(page) = 1;
        Ok(Self(number))
    }

    fn physical(self) -> usize {
        self.0.get() as usize * PAGE
    }

    pub(crate) fn as_ptr(self) -> *mut u8 {
        (DIRECT + self.physical()) as *mut u8
    }

    pub fn mapped(self) -> bool {
        unsafe { *(&mut *(&raw mut USER_POOL)).shared_refs(self.physical()) > 1 }
    }

    pub fn release(self) {
        unsafe { (&mut *(&raw mut USER_POOL)).release_shared(self.physical()) };
    }

    pub fn read(self, offset: usize, destination: &mut [u8]) {
        assert!(offset <= PAGE && destination.len() <= PAGE - offset);
        let source = (DIRECT + self.physical() + offset) as *const u8;
        unsafe { ptr::copy_nonoverlapping(source, destination.as_mut_ptr(), destination.len()) };
    }

    pub fn write(self, offset: usize, source: &[u8]) {
        assert!(offset <= PAGE && source.len() <= PAGE - offset);
        let destination = (DIRECT + self.physical() + offset) as *mut u8;
        unsafe { ptr::copy_nonoverlapping(source.as_ptr(), destination, source.len()) };
    }
}

#[cfg(feature = "desktop")]
const FRAME_WORDS: usize = PAGE / size_of::<u32>();
#[cfg(feature = "desktop")]
const FRAME_LEVELS: u32 = 3;

#[cfg(feature = "desktop")]
impl SharedFrame {
    fn entry(self, index: usize) -> Option<Self> {
        let mut word = [0; size_of::<u32>()];
        self.read(index * word.len(), &mut word);
        core::num::NonZeroU32::new(u32::from_ne_bytes(word)).map(Self)
    }

    fn set_entry(self, index: usize, frame: Option<Self>) {
        let word = frame.map_or(0, |frame| frame.0.get()).to_ne_bytes();
        self.write(index * word.len(), &word);
    }
}

#[cfg(feature = "desktop")]
pub struct FrameIndex {
    root: Option<SharedFrame>,
}

#[cfg(feature = "desktop")]
impl FrameIndex {
    pub const CAPACITY: usize = FRAME_WORDS.pow(FRAME_LEVELS);

    pub const fn new() -> Self {
        Self { root: None }
    }

    pub fn get(&self, index: usize) -> Option<SharedFrame> {
        assert!(index < Self::CAPACITY);
        let mut frame = self.root?;
        for level in (0..FRAME_LEVELS).rev() {
            let slot = (index / FRAME_WORDS.pow(level)) % FRAME_WORDS;
            frame = frame.entry(slot)?;
        }
        Some(frame)
    }

    pub fn ensure(&mut self, index: usize) -> Result<SharedFrame> {
        assert!(index < Self::CAPACITY);
        let existing = self.root;
        let root = match existing {
            Some(frame) => frame,
            None => SharedFrame::new()?,
        };
        match Self::insert(root, FRAME_LEVELS, index) {
            Ok(frame) => {
                self.root = Some(root);
                Ok(frame)
            }
            Err(error) => {
                if existing.is_none() {
                    root.release();
                }
                Err(error)
            }
        }
    }

    fn insert(table: SharedFrame, levels: u32, index: usize) -> Result<SharedFrame> {
        let span = FRAME_WORDS.pow(levels - 1);
        let slot = (index / span) % FRAME_WORDS;
        let existing = table.entry(slot);
        let child = match existing {
            Some(frame) => frame,
            None => SharedFrame::new()?,
        };
        let result = if levels == 1 { Ok(child) } else { Self::insert(child, levels - 1, index) };
        if existing.is_none() {
            if result.is_ok() {
                table.set_entry(slot, Some(child));
            } else {
                child.release();
            }
        }
        result
    }

    pub fn discard_from(&mut self, first: usize) {
        if let Some(root) = self.root {
            if Self::discard(root, FRAME_LEVELS, first) {
                root.release();
                self.root = None;
            }
        }
    }

    // Returns true when the table has no children left.
    fn discard(table: SharedFrame, levels: u32, first: usize) -> bool {
        let span = FRAME_WORDS.pow(levels - 1);
        let skip = first / span;
        let remain = first % span;
        let mut occupied = false;
        for slot in 0..FRAME_WORDS {
            let Some(child) = table.entry(slot) else { continue };
            if slot < skip {
                occupied = true;
                continue;
            }
            let keep = if slot == skip { remain } else { 0 };
            if levels > 1 && !Self::discard(child, levels - 1, keep) {
                occupied = true;
                continue;
            }
            child.release();
            table.set_entry(slot, None);
        }
        !occupied
    }

    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    pub fn reclaim_unused(&mut self) -> usize {
        let Some(root) = self.root else { return 0 };
        let mut reclaimed = 0;
        if Self::reclaim_table(root, FRAME_LEVELS, &mut reclaimed) {
            root.release();
            self.root = None;
            reclaimed += 1;
        }
        reclaimed
    }

    fn reclaim_table(table: SharedFrame, levels: u32, reclaimed: &mut usize) -> bool {
        let mut empty = true;
        for slot in 0..FRAME_WORDS {
            let Some(child) = table.entry(slot) else { continue };
            let release = if levels == 1 {
                !child.mapped()
            } else {
                Self::reclaim_table(child, levels - 1, reclaimed)
            };
            if release {
                child.release();
                table.set_entry(slot, None);
                *reclaimed += 1;
            } else {
                empty = false;
            }
        }
        empty
    }

    pub fn read_user(&self, offset: usize, address: usize, length: usize) -> Result<()> {
        let mut scratch = [0; PAGE];
        let mut done = 0;
        while done < length {
            let position = offset + done;
            let within = position % PAGE;
            let count = (PAGE - within).min(length - done);
            let bytes = &mut scratch[..count];
            if let Some(frame) = self.get(position / PAGE) {
                frame.read(within, bytes);
            } else {
                bytes.fill(0);
            }
            user_write(address + done, bytes, true)?;
            done += count;
        }
        Ok(())
    }
}

#[cfg(feature = "desktop")]
impl Drop for FrameIndex {
    fn drop(&mut self) {
        self.discard_from(0);
    }
}

#[cfg(feature = "desktop")]
pub struct SharedFrames {
    data: FrameIndex,
    len: usize,
}

#[cfg(feature = "desktop")]
impl SharedFrames {
    pub const CAPACITY: usize = FrameIndex::CAPACITY;

    pub const fn new() -> Self {
        Self { data: FrameIndex::new(), len: 0 }
    }

    pub fn resize(&mut self, count: usize) -> Result<()> {
        if count > Self::CAPACITY {
            return Err("shared file page count exceeds capacity");
        }
        if count <= self.len {
            self.data.discard_from(count);
        } else {
            let pool = unsafe { &*(&raw const USER_POOL) };
            if count - self.len > pool.available() {
                return Err("shared file exceeds available memory");
            }
            for index in self.len..count {
                if let Err(error) = self.data.ensure(index) {
                    self.data.discard_from(self.len);
                    return Err(error);
                }
            }
        }
        self.len = count;
        Ok(())
    }

    pub fn frame(&self, index: usize) -> SharedFrame {
        assert!(index < self.len);
        self.data.get(index).unwrap()
    }

    pub fn range(
        &self,
        start: usize,
        end: usize,
    ) -> impl ExactSizeIterator<Item = SharedFrame> + '_ {
        assert!(start <= end && end <= self.len);
        (start..end).map(|index| self.frame(index))
    }

    pub fn read_user(&self, offset: usize, address: usize, length: usize) -> Result<()> {
        self.data.read_user(offset, address, length)
    }

    pub fn write_user(&self, offset: usize, address: usize, length: usize) -> Result<()> {
        let mut scratch = [0; PAGE];
        let mut done = 0;
        while done < length {
            let position = offset + done;
            let within = position % PAGE;
            let count = (PAGE - within).min(length - done);
            user_read(address + done, &mut scratch[..count])?;
            self.frame(position / PAGE).write(within, &scratch[..count]);
            done += count;
        }
        Ok(())
    }
}

pub struct Memory {
    #[cfg(not(feature = "desktop"))]
    next: usize,
    #[cfg(not(feature = "desktop"))]
    end: usize,
    #[cfg(feature = "desktop")]
    root: usize,
}

impl Memory {
    pub fn new() -> Result<Self> {
        #[cfg(feature = "desktop")]
        {
            let root = unsafe { (&mut *(&raw mut USER_POOL)).page()? };
            Ok(Self { root })
        }
        #[cfg(not(feature = "desktop"))]
        {
            clear_user();
            Ok(Self {
                next: 0x20_0000,
                end: 0x200_0000,
            })
        }
    }

    fn root(&self) -> usize {
        #[cfg(feature = "desktop")]
        {
            self.root
        }
        #[cfg(not(feature = "desktop"))]
        unsafe {
            PAGE_ROOT
        }
    }

    #[cfg(feature = "desktop")]
    pub fn activate(&self) {
        unsafe {
            if PAGE_ROOT != self.root {
                copy_kernel_slots(self.root);
                PAGE_ROOT = self.root;
                invalidate();
            }
        }
    }

    #[cfg(feature = "desktop")]
    fn page(&mut self) -> Result<usize> {
        // The bootstrap CPU owns the frame pool. Interrupts never allocate pages.
        unsafe { (&mut *(&raw mut USER_POOL)).page() }
    }

    #[cfg(not(feature = "desktop"))]
    fn page(&mut self) -> Result<usize> {
        if self.next >= self.end {
            return Err("application memory limit reached");
        }
        let page = self.next;
        self.next += PAGE;
        unsafe {
            ptr::write_bytes((DIRECT + page) as *mut u8, 0, PAGE);
        }
        Ok(page)
    }

    pub fn map(&mut self, start: usize, size: usize, writable: bool, execute: bool) -> Result<()> {
        if size == 0 {
            return Ok(());
        }
        let last = start
            .checked_add(size - 1)
            .ok_or("segment address overflow")?;
        if !user_addr(start) || !user_addr(last) {
            return Err("segment outside user address space");
        }
        for page in ((start & !(PAGE - 1))..=last).step_by(PAGE) {
            let entry = unsafe { &mut *self.ensure_leaf(page)? };
            let write = writable || (*entry & WRITE != 0);
            let exec = execute || (*entry & PRESENT != 0 && *entry & NX == 0);
            if write && exec {
                return Err("writable executable pages are unsupported");
            }
            if *entry & ADDRESS == 0 {
                *entry = self.page()? as u64 | PRESENT | USER | NX;
            }
            if write {
                *entry |= WRITE;
            }
            if exec {
                *entry &= !NX;
            }
        }
        Ok(())
    }

    fn ensure_leaf(&mut self, address: usize) -> Result<*mut u64> {
        let [pml4, pdpt, pd, pt] = indexes(address);
        let mut table = self.root();
        for index in [pml4, pdpt, pd] {
            let entry = unsafe { &mut *slot(table, index) };
            if *entry == 0 {
                *entry = self.page()? as u64 | PRESENT | WRITE | USER;
            }
            table = (*entry & ADDRESS) as usize;
        }
        Ok(slot(table, pt))
    }

    pub fn executable(&self, addr: usize) -> bool {
        lookup(self.root(), addr).is_some_and(|entry| entry & NX == 0)
    }

    pub fn put(&self, addr: usize, bytes: &[u8]) -> Result<()> {
        let mut cursor = 0;
        visit_in(self.root(), addr, bytes.len(), false, |dest, size| unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr().add(cursor), dest as *mut u8, size);
            cursor += size;
        })
    }
}

#[cfg(feature = "desktop")]
fn leaf(address: usize) -> Option<*mut u64> {
    leaf_in(unsafe { PAGE_ROOT }, address)
}

#[cfg(feature = "desktop")]
fn leaf_in(root: usize, address: usize) -> Option<*mut u64> {
    if !user_addr(address) {
        return None;
    }
    let [pml4, pdpt, pd, pt] = indexes(address);
    let mut table = root;
    for index in [pml4, pdpt, pd] {
        let entry = unsafe { slot(table, index).read() };
        if entry & (PRESENT | USER) != (PRESENT | USER) {
            return None;
        }
        table = (entry & ADDRESS) as usize;
    }
    Some(slot(table, pt))
}

#[cfg(feature = "desktop")]
fn make_writable(root: usize, address: usize) -> Result<u64> {
    let target = leaf_in(root, address).ok_or("unmapped copy-on-write page")?;
    let entry = unsafe { target.read() };
    let flags = PRESENT | USER | COPY_ON_WRITE | SHARED_MAY_WRITE;
    if entry & flags != flags {
        return Err("user address is read-only");
    }
    let old = (entry & ADDRESS) as usize;
    let pool = unsafe { &mut *(&raw mut USER_POOL) };
    let new = if *pool.shared_refs(old) == 1 {
        *pool.shared_refs(old) = 0;
        old
    } else {
        let new = pool.page()?;
        unsafe { ptr::copy_nonoverlapping((DIRECT + old) as *const u8, (DIRECT + new) as *mut u8, PAGE) };
        pool.release_shared(old);
        new
    };
    let mut entry = new as u64 | (entry & !(ADDRESS | COPY_ON_WRITE | SHARED_MAY_WRITE)) | WRITE;
    if entry & JIT != 0 {
        entry |= NX;
    }
    update_leaf(root, address, target, entry);
    Ok(entry)
}

#[cfg(feature = "desktop")]
fn update_leaf(root: usize, address: usize, target: *mut u64, entry: u64) {
    unsafe {
        target.write(entry);
        if PAGE_ROOT == root {
            asm!("invlpg [{}]", in(reg) address, options(nostack, preserves_flags));
        }
    }
}

#[cfg(feature = "desktop")]
fn jit_mode(root: usize, address: usize, writable: bool) -> Option<u64> {
    let target = leaf_in(root, address)?;
    let old = unsafe { target.read() };
    let required = PRESENT | USER | JIT;
    if old & required != required || (writable && old & COPY_ON_WRITE == COPY_ON_WRITE) {
        return None;
    }
    let flags = if writable { WRITE | NX } else { 0 };
    let entry = (old & !(WRITE | NX)) | flags;
    if entry == old {
        return None;
    }
    update_leaf(root, address, target, entry);
    Some(entry)
}

#[cfg(feature = "desktop")]
pub fn writable_code_fault(address: usize, error: u64) -> bool {
    let root = unsafe { PAGE_ROOT };
    match error & 0x1f {
        7 => make_writable(root, address).is_ok() || jit_mode(root, address, true).is_some(),
        0x15 => jit_mode(root, address, false).is_some(),
        _ => false,
    }
}

#[cfg(feature = "desktop")]
pub struct Protection(u64);

#[cfg(feature = "desktop")]
impl Protection {
    pub fn new(flags: u64) -> Option<Self> {
        if flags & !7 != 0 || flags & 6 == 6 {
            return None;
        }
        let mut entry = USER;
        if flags != 0 {
            entry |= PRESENT;
        }
        if flags & 2 != 0 {
            entry |= WRITE;
        }
        if flags & 4 == 0 {
            entry |= NX;
        }
        Some(Self(entry))
    }

    pub fn writable(&self) -> bool {
        self.0 & WRITE != 0
    }

    pub fn anonymous(flags: u64) -> Option<Self> {
        match flags {
            6 | 7 => Some(Self(PRESENT | USER | WRITE | NX | JIT)),
            _ => Self::new(flags),
        }
    }

    pub fn executable(&self) -> bool {
        self.0 & NX == 0
    }
}

#[cfg(feature = "desktop")]
impl Memory {
    pub fn fork(&self) -> Result<Self> {
        self.check_capacity(count_tables(self.root, 4, 256))?;
        let child = Self::new()?;
        let result =
            unsafe { (&mut *(&raw mut USER_POOL)).copy_tables(self.root, child.root, 4, 256) };
        if unsafe { PAGE_ROOT } == self.root {
            invalidate();
        }
        result?;
        Ok(child)
    }

    pub fn reserved(address: usize) -> bool {
        leaf(address).is_some_and(|entry| unsafe { entry.read() & (ADDRESS | RESERVED) != 0 })
    }

    pub fn find_unused(mut start: usize, end: usize, length: usize) -> Option<usize> {
        let mut candidate = start;
        while start < end {
            let mut table = unsafe { PAGE_ROOT };
            let mut skip_to = start + PAGE;
            let mut occupied = true;
            for (index, shift) in indexes(start).into_iter().zip([39, 30, 21, 12]) {
                let entry = unsafe { slot(table, index).read() };
                if shift == 12 {
                    occupied = entry & (ADDRESS | RESERVED) != 0;
                } else if entry & (PRESENT | USER) != (PRESENT | USER) {
                    occupied = false;
                    skip_to = ((start >> shift) + 1) << shift;
                    break;
                } else {
                    table = (entry & ADDRESS) as usize;
                }
            }
            start = skip_to.min(end);
            if occupied {
                candidate = start;
            } else if start - candidate >= length {
                return Some(candidate);
            }
        }
        None
    }

    fn check_capacity(&self, pages: usize) -> Result<()> {
        if pages > unsafe { (&*(&raw const USER_POOL)).available() } {
            return Err("application memory limit reached");
        }
        Ok(())
    }

    fn missing_table_budget(start: usize, end: usize) -> usize {
        let pages = (end - start) / PAGE;
        if (start..end)
            .step_by(PAGE)
            .any(|address| leaf(address).is_none())
        {
            // Include the crossed boundary at each user page-table level.
            pages.div_ceil(512) + pages.div_ceil(512 * 512) + 4
        } else {
            0
        }
    }

    fn release_entry(entry: u64) {
        unsafe { (&mut *(&raw mut USER_POOL)).release_entry(entry) };
    }

    // An inaccessible anonymous mapping needs page tables but no data pages.
    pub fn reserve(&mut self, start: usize, end: usize) -> Result<()> {
        self.check_capacity(Self::missing_table_budget(start, end))?;
        for address in (start..end).step_by(PAGE) {
            let entry = self.ensure_leaf(address)?;
            let previous = unsafe { entry.replace(RESERVED) };
            Self::release_entry(previous);
        }
        invalidate();
        Ok(())
    }

    // All callers validate the aligned user range and its end before entering.
    pub fn replace(
        &mut self,
        start: usize,
        end: usize,
        protection: Protection,
        data: &[u8],
    ) -> Result<()> {
        let missing = (start..end)
            .step_by(PAGE)
            .filter(|&address| {
                leaf(address).is_none_or(|entry| {
                    let flags = unsafe { entry.read() };
                    flags & ADDRESS == 0 || flags & SHARED != 0
                })
            })
            .count();
        if missing != 0 {
            self.check_capacity(missing + Self::missing_table_budget(start, end))?;
        }
        for (index, address) in (start..end).step_by(PAGE).enumerate() {
            let entry = self.ensure_leaf(address)?;
            unsafe {
                let previous = entry.read();
                let page = if previous & ADDRESS == 0 || previous & SHARED != 0 {
                    self.page()? as u64
                } else {
                    previous & ADDRESS
                };
                let target = (DIRECT + page as usize) as *mut u8;
                ptr::write_bytes(target, 0, PAGE);
                let offset = index * PAGE;
                if offset < data.len() {
                    ptr::copy_nonoverlapping(
                        data.as_ptr().add(offset),
                        target,
                        PAGE.min(data.len() - offset),
                    );
                }
                entry.write(page | protection.0);
                if previous & SHARED != 0 {
                    Self::release_entry(previous);
                }
            }
        }
        invalidate();
        Ok(())
    }

    pub fn map_immutable(
        &mut self,
        start: usize,
        length: usize,
        protection: Protection,
        data: &[u8],
    ) -> Result<()> {
        let mut frames = SharedFrames::new();
        let count = length / PAGE;
        frames.resize(count)?;
        for (frame, bytes) in frames.range(0, count).zip(data.chunks(PAGE)) {
            frame.write(0, bytes);
        }
        self.map_shared(start, frames.range(0, count), protection, false)
    }

    pub fn map_shared(
        &mut self,
        start: usize,
        frames: impl ExactSizeIterator<Item = SharedFrame>,
        protection: Protection,
        may_write: bool,
    ) -> Result<()> {
        if protection.executable() || (protection.writable() && !may_write) {
            return Err("invalid shared mapping protection");
        }
        let flags = protection.0 | SHARED | if may_write { SHARED_MAY_WRITE } else { 0 };
        self.install_shared(start, frames, flags)
    }

    pub fn map_cached_private(
        &mut self,
        start: usize,
        frames: impl ExactSizeIterator<Item = SharedFrame>,
        protection: Protection,
    ) -> Result<()> {
        let writable = if protection.writable() { SHARED_MAY_WRITE } else { 0 };
        self.install_shared(start, frames, (protection.0 & !WRITE) | COPY_ON_WRITE | writable)
    }

    fn install_shared(
        &mut self,
        start: usize,
        frames: impl ExactSizeIterator<Item = SharedFrame>,
        flags: u64,
    ) -> Result<()> {
        let end = start + frames.len() * PAGE;
        self.check_capacity(Self::missing_table_budget(start, end))?;
        for (address, frame) in (start..end).step_by(PAGE).zip(frames) {
            let target = self.ensure_leaf(address)?;
            let page = frame.physical();
            unsafe {
                *(&mut *(&raw mut USER_POOL)).shared_refs(page) += 1;
                Self::release_entry(target.replace(page as u64 | flags));
            }
        }
        invalidate();
        Ok(())
    }

    pub fn protect(&mut self, start: usize, end: usize, protection: Protection) -> Result<()> {
        if !(start..end).step_by(PAGE).all(Self::reserved) {
            return Err("unmapped user range");
        }
        if (start..end).step_by(PAGE).any(|address| {
            let entry = unsafe { leaf(address).unwrap().read() };
            entry & COPY_ON_WRITE == SHARED
                && (protection.executable() || (protection.writable() && entry & SHARED_MAY_WRITE == 0))
        }) {
            return Err("invalid shared mapping protection");
        }
        if protection.0 & PRESENT != 0 {
            let missing = (start..end)
                .step_by(PAGE)
                .filter(|&address| unsafe { leaf(address).unwrap().read() & ADDRESS == 0 })
                .count();
            self.check_capacity(missing)?;
        }
        for address in (start..end).step_by(PAGE) {
            let entry = leaf(address).unwrap();
            let previous = unsafe { entry.read() };
            let page = if previous & ADDRESS == 0 {
                if protection.0 & PRESENT == 0 {
                    continue;
                }
                self.page()? as u64
            } else {
                previous & ADDRESS
            };
            let flags = if previous & COPY_ON_WRITE == COPY_ON_WRITE {
                let write = if protection.writable() { SHARED_MAY_WRITE } else { 0 };
                (protection.0 & !WRITE) | COPY_ON_WRITE | write
            } else {
                (previous & (SHARED | SHARED_MAY_WRITE)) | protection.0
            };
            unsafe { entry.write(page | flags) };
        }
        invalidate();
        Ok(())
    }

    pub fn release(&mut self, start: usize, end: usize) {
        for address in (start..end).step_by(PAGE) {
            if let Some(entry) = leaf(address) {
                let previous = unsafe { entry.replace(0) };
                Self::release_entry(previous);
            }
        }
        invalidate();
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        #[cfg(feature = "desktop")]
        unsafe {
            if PAGE_ROOT == self.root {
                PAGE_ROOT = KERNEL_ROOT;
                invalidate();
            }
            // Only user slots and their frames belong to this address space.
            (&mut *(&raw mut USER_POOL)).recycle_tree(self.root, 4, 256);
        }
        #[cfg(not(feature = "desktop"))]
        clear_user();
    }
}
