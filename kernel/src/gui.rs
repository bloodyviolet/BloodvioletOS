use core::{fmt::Write, str};

use crate::{
    ahci::Ahci,
    block::Reader,
    bytes::Result,
    console,
    dma::Dma,
    fat::Volume,
    handoff::{BootInfo, DEX_LIMIT},
    hardware::Hardware,
    hda::Audio,
    input::{Event, Input, Key},
    media::{File, Media},
    network::{Buffers as NetworkBuffers, Network},
    nvme::Storage,
    screen::{Rect, Screen, Text, BODY, BUTTON, CAPTION, HEADING, HERO, MONO, TITLE},
    usb::Usb,
    xe::ArcB580,
};

const WHITE: u32 = 0xffefff;
const MUTED: u32 = 0xdab8df;
const DIM: u32 = 0xb496c2;
const VIOLET: u32 = 0xd991ff;
const GARNET: u32 = 0x9e1f59;
const ROSE_EDGE: u32 = 0xeb629d;
const GOLD: u32 = 0xffd58d;
const BAR: u32 = 0x1b0e24;
const WINDOW: u32 = 0x22112d;
const RAIL: u32 = 0x1c0d27;
const CARD: u32 = 0x2b1637;
const STROKE: u32 = 0x593263;
const SELECT: u32 = 0x4c1c45;

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Overview,
    Files,
    Terminal,
    Hardware,
}

const VIEWS: [View; 4] = [View::Overview, View::Files, View::Terminal, View::Hardware];

impl View {
    fn title(self) -> &'static str {
        match self {
            Self::Overview => "Start",
            Self::Files => "Files",
            Self::Terminal => "Terminal",
            Self::Hardware => "Hardware",
        }
    }
    fn index(self) -> i32 {
        match self {
            Self::Overview => 0,
            Self::Files => 1,
            Self::Terminal => 2,
            Self::Hardware => 3,
        }
    }
}

struct Desktop<'a, 'net> {
    media: Option<Media<'a>>,
    hardware: Hardware,
    arc: ArcB580,
    storage: Storage,
    sata: Ahci,
    audio: Audio,
    network: Network<'net>,
    scanout: crate::screen::Scanout,
    usb: Usb,
    show_usb: bool,
    frame: Rect,
    width: i32,
    height: i32,
    view: Option<View>,
    last_view: View,
    maximized: bool,
    file_index: usize,
    file_top: usize,
    device_top: usize,
    scroll: usize,
    line: [u8; 128],
    line_len: usize,
    cursor: (i32, i32),
    left: bool,
    drag: Option<(i32, i32)>,
    input: Input,
    serial_cr: bool,
}

fn text(screen: &mut Screen<'_>, rect: Rect, face: crate::screen::Font, color: u32, text: &str) {
    screen.text(rect.x, rect.y, rect.right(), face, color, text.as_bytes());
}

fn label(
    screen: &mut Screen<'_>,
    x: i32,
    y: i32,
    width: i32,
    face: crate::screen::Font,
    color: u32,
    value: &str,
) {
    text(screen, Rect::new(x, y, width, 0), face, color, value);
}

fn icon(screen: &mut Screen<'_>, x: i32, y: i32, view: View, color: u32, background: u32) {
    match view {
        View::Overview => {
            screen.flower(x - 2, y - 2, 26);
        }
        View::Files => {
            screen.rounded(Rect::new(x + 1, y + 5, 20, 14), 3, color);
            screen.rounded(Rect::new(x + 2, y + 3, 9, 8), 2, color);
            screen.fill(Rect::new(x + 2, y + 9, 18, 1), background);
        }
        View::Terminal => {
            screen.card(Rect::new(x + 1, y + 3, 20, 16), 3, background, color);
            screen.line(x + 5, y + 7, x + 8, y + 10, color);
            screen.line(x + 8, y + 10, x + 5, y + 13, color);
            screen.line(x + 11, y + 13, x + 15, y + 13, color);
        }
        View::Hardware => {
            screen.card(Rect::new(x + 4, y + 4, 14, 14), 3, background, color);
            screen.rounded(Rect::new(x + 8, y + 8, 6, 6), 1, color);
            for offset in [7, 11, 15] {
                screen.line(x + offset, y + 1, x + offset, y + 3, color);
                screen.line(x + offset, y + 18, x + offset, y + 20, color);
                screen.line(x + 1, y + offset, x + 3, y + offset, color);
                screen.line(x + 18, y + offset, x + 20, y + offset, color);
            }
        }
    }
}

fn button(screen: &mut Screen<'_>, rect: Rect, caption: &str, primary: bool) {
    screen.card(
        rect,
        9,
        if primary { GARNET } else { CARD },
        if primary { ROSE_EDGE } else { STROKE },
    );
    label(
        screen,
        rect.x + 14,
        rect.y + (rect.h - 20) / 2,
        rect.w - 23,
        BUTTON,
        if primary { 0xffffff } else { WHITE },
        caption,
    );
}

fn clock() -> (u8, u8) {
    let read = |index| unsafe {
        console::outb(0x70, index);
        console::inb(0x71)
    };
    for _ in 0..16 {
        if read(0x0a) & 0x80 == 0 {
            break;
        }
    }
    let state = read(0x0b);
    let convert = |value: u8| {
        if state & 4 != 0 {
            value
        } else {
            (value >> 4) * 10 + (value & 15)
        }
    };
    let hour = read(4);
    let hour = if state & 2 != 0 {
        convert(hour & 0x7f) % 24
    } else {
        convert(hour & 0x7f) % 12 + if hour & 0x80 != 0 { 12 } else { 0 }
    };
    (hour, convert(read(2)) % 60)
}

fn file_kind(file: &File<'_>) -> &'static str {
    match file.data.get(..4) {
        Some(b"\x7fELF") => "Linux ELF",
        Some(b"\xcf\xfa\xed\xfe") => "macOS Mach-O",
        Some(b"dex\n") => "Android DEX",
        Some(b"PK\x03\x04") if file.name.ends_with(".apk") => "Android APK",
        _ if file.data.starts_with(b"MZ") => "Windows PE",
        _ => crate::mime(file.data),
    }
}

fn executable(file: &File<'_>) -> bool {
    matches!(
        file_kind(file),
        "Linux ELF" | "macOS Mach-O" | "Android DEX" | "Android APK" | "Windows PE"
    )
}

impl<'a, 'net> Desktop<'a, 'net> {
    fn new(
        screen: &Screen<'_>,
        media: Option<Media<'a>>,
        hardware: Hardware,
        storage: Storage,
        sata: Ahci,
        audio: Audio,
        network: Network<'net>,
        input: Input,
        usb: Usb,
        arc: ArcB580,
    ) -> Self {
        let h = (screen.height - 144).min(570);
        let w = (screen.width - 44).min(1000);
        Self {
            media,
            hardware,
            arc,
            storage,
            sata,
            audio,
            network,
            scanout: screen.scanout(),
            usb,
            show_usb: false,
            frame: Rect::new(
                (screen.width - w) / 2,
                53 + (screen.height - 144 - h) / 2,
                w,
                h,
            ),
            width: screen.width,
            height: screen.height,
            view: Some(View::Overview),
            last_view: View::Overview,
            maximized: false,
            file_index: 0,
            file_top: 0,
            device_top: 0,
            scroll: 0,
            line: [0; 128],
            line_len: 0,
            cursor: (screen.width / 2, screen.height / 2),
            left: false,
            drag: None,
            input,
            serial_cr: false,
        }
    }

    fn window(&self) -> Rect {
        if self.maximized {
            Rect::new(14, 53, self.width - 28, self.height - 142)
        } else {
            self.frame
        }
    }

    fn area(&self) -> Rect {
        let win = self.window();
        Rect::new(win.x + 200, win.y + 66, win.w - 224, win.h - 90)
    }

    fn rail(&self, view: View) -> Rect {
        let win = self.window();
        Rect::new(win.x + 13, win.y + 65 + view.index() * 47, 150, 40)
    }

    fn dock(&self, view: View) -> Rect {
        Rect::new(
            (self.width - 368) / 2 + 9 + view.index() * 88,
            self.height - 69,
            87,
            51,
        )
    }

    fn demo_button(&self) -> Rect {
        let area = self.area();
        Rect::new(area.x + 24, area.y + 153, 153, 35)
    }

    fn home_card(&self, index: i32) -> Rect {
        let area = self.area();
        let w = (area.w - 24) / 3;
        Rect::new(area.x + index * (w + 12), area.y + 260, w, 77)
    }

    fn file_list(&self) -> Rect {
        let area = self.area();
        Rect::new(
            area.x,
            area.y + 66,
            (area.w * 43 / 100).clamp(174, 305),
            area.h - 68,
        )
    }

    fn file_preview(&self) -> Rect {
        let area = self.area();
        let list = self.file_list();
        Rect::new(
            list.right() + 14,
            list.y,
            area.right() - list.right() - 14,
            list.h,
        )
    }

    fn file_rows(&self) -> usize {
        ((self.file_list().h - 22) / 49).max(1) as usize
    }
    fn device_rows(&self) -> usize {
        ((self.area().h - 211) / 44).max(1) as usize
    }

    fn max_device_top(&self) -> usize {
        let total = if self.show_usb {
            self.usb.inventory.len()
        } else {
            self.hardware.devices().len()
        };
        total.saturating_sub(self.device_rows())
    }

    fn usb_button(&self) -> Rect {
        let area = self.area();
        Rect::new(area.right() - 183, area.y + 171, 100, 29)
    }

    fn toggle_device_list(&mut self) {
        self.show_usb = !self.show_usb;
        self.device_top = 0;
    }

    fn selected(&self) -> Option<File<'a>> {
        self.media.as_ref()?.file(self.file_index).ok()
    }

    fn open(&mut self, next: View) {
        self.view = Some(next);
        self.last_view = next;
        self.drag = None;
    }

    fn run_demo(&mut self) {
        self.open(View::Terminal);
        self.scroll = 0;
        println!("bv> demo");
        if let Err(error) = crate::execute(self.media.as_ref(), "demo", Some(&mut self.network)) {
            println!("Error: {}", error);
        }
    }

    fn run_file(&mut self) {
        let Some(file) = self.selected().filter(executable) else {
            return;
        };
        self.open(View::Terminal);
        self.scroll = 0;
        println!("bv> run {}", file.name);
        if let Err(error) = crate::run(file, "", self.media.as_ref(), Some(&mut self.network)) {
            println!("Error: {}", error);
        }
    }

    fn command(&mut self) {
        self.scroll = 0;
        let input = self.line;
        let line = str::from_utf8(&input[..self.line_len]).unwrap_or("").trim();
        if !line.is_empty() {
            println!("bv> {}", line);
            if let Err(error) = self.execute(line) {
                println!("Error: {}", error);
            }
        }
        self.line_len = 0;
    }

    fn execute(&mut self, line: &str) -> Result<()> {
        let (command, args) = line.split_once(' ').unwrap_or((line, ""));
        if line == "disks" {
            self.list_disks();
        } else if line == "sound" {
            self.audio.test()?;
        } else if line == "net" {
            self.network.status();
        } else if line == "dhcp" {
            self.network.begin_dhcp()?;
        } else if command == "fetch" {
            crate::http::preview(&mut self.network, args.trim())?;
        } else if line == "arc" {
            if let Some(gpu) = self
                .hardware
                .graphics()
                .filter(|device| device.is_arc_b580())
            {
                self.arc.diagnose(gpu)?;
            } else {
                println!("Intel Arc B580 not detected (8086:e20b).");
            }
        } else if command == "ip" {
            self.network.configure(args.trim())?;
        } else if command == "ping" {
            self.network.ping(args.trim())?;
        } else if command == "display" {
            let media = self.media.as_ref().ok_or("file archive unavailable")?;
            let (name, arguments) = args.trim().split_once(" -- ").unwrap_or((args.trim(), ""));
            let file = media.find(name)?;
            if !matches!(crate::native_abi(file.data), Some(crate::cpu::Abi::Linux)) {
                return Err("display requires a native Linux executable");
            }
            crate::run_app(file, arguments, Some(media), Some(&mut self.network), Some(
                crate::input::Foreground::new(self.scanout, &mut self.input, &mut self.usb)
            ))?;
        } else if command == "fat" {
            self.fat(args)?;
        } else if matches!(command, "sata" | "nvme" | "usb") {
            let mut words = args.split_ascii_whitespace();
            let index = words.next().and_then(|word| word.parse::<usize>().ok());
            let lba = words.next().and_then(|word| word.parse::<u64>().ok());
            let (Some(index), Some(lba), None) = (index, lba, words.next()) else {
                return Err("usage is sata|nvme|usb DISK LBA (decimal)");
            };
            let mut buffer = [0; 4096];
            let mut disk = Reader::open(
                command,
                index,
                &mut self.sata,
                &mut self.storage,
                &mut self.usb,
            )?;
            let block = disk.read(lba, &mut buffer)?;
            let name = match command {
                "sata" => "SATA",
                "nvme" => "NVMe",
                _ => "USB",
            };
            println!("{} {} LBA {}: {} bytes", name, index, lba, block.len());
            crate::dump_hex(block);
        } else {
            crate::execute(self.media.as_ref(), line, Some(&mut self.network))?;
            if line == "help" {
                println!("display NAME    Run a Linux app with foreground framebuffer access");
                println!("disks           List detected storage");
                println!("sata DISK LBA   Read a SATA sector and preview its bytes");
                println!("nvme DISK LBA   Read an NVMe sector and preview its bytes");
                println!("usb DISK LBA    Read a USB storage sector");
                println!("fat ls|cat|run TYPE DISK PARTITION /PATH");
                println!("sound           Play an analog HD Audio test tone");
                println!("arc             Run the read-only Intel Arc B580 probe");
                println!("net             Show the Ethernet controller and address");
                println!("dhcp            Request automatic IPv4 configuration");
                println!("ip ADDRESS[/PREFIX] [GATEWAY [DNS]]");
                println!("ping A.B.C.D    Send an IPv4 echo");
                println!("fetch URL       Preview an HTTP response for network testing");
            }
        }
        Ok(())
    }

    fn fat(&mut self, args: &str) -> Result<()> {
        const USAGE: &str = "usage is fat ls|cat|run sata|nvme|usb DISK PARTITION /PATH";
        fn word<'a>(source: &mut &'a str) -> &'a str {
            let raw = source.trim_start();
            let end = raw.find(char::is_whitespace).unwrap_or(raw.len());
            let (item, rest) = raw.split_at(end);
            *source = rest;
            item
        }
        let mut path = args;
        let operation = word(&mut path);
        let device = word(&mut path);
        let disk = word(&mut path).parse::<usize>().map_err(|_| USAGE)?;
        let partition = word(&mut path).parse::<u32>().map_err(|_| USAGE)?;
        let path = path.trim();
        if !matches!(operation, "cat" | "run" | "ls") || (operation != "ls" && path.is_empty()) {
            return Err(USAGE);
        }
        let mut disk = Reader::open(
            device,
            disk,
            &mut self.sata,
            &mut self.storage,
            &mut self.usb,
        )?;
        let mut fat = Volume::open(&mut disk, partition)?;
        let entry = fat.lookup(path)?;
        match operation {
            "ls" => {
                let mut total = 0;
                fat.entries(entry, |name, alias, item| {
                    if total == 32 {
                        println!("FAT32 directory listing truncated");
                        return true;
                    }
                    if item.directory {
                        println!("DIR  {}", name);
                    } else {
                        println!("{:>7}  {}", item.size, name);
                    }
                    if alias != name {
                        println!("         8.3 alias {}", alias);
                    }
                    total += 1;
                    false
                })?;
                if total == 0 {
                    println!("FAT32 directory is empty");
                }
            }
            "cat" => {
                let mut preview = [0; 1024];
                let size = fat.read_prefix(entry, &mut preview)?;
                console::safe_text(&preview[..size]);
                if !preview[..size].ends_with(b"\n") {
                    println!();
                }
                if size < entry.size as usize {
                    println!("FAT32 preview truncated");
                }
            }
            _ => {
                let size = entry.size as usize;
                if size > DEX_LIMIT {
                    return Err("FAT executable exceeds the 8 MiB staging buffer");
                }
                // The desktop runs one program at a time. This operation borrows the
                // archive decoder's scratch memory for a native executable only.
                let staging = unsafe {
                    core::slice::from_raw_parts_mut(crate::memory::dex_scratch() as *mut u8, size)
                };
                let read = fat.read_prefix(entry, staging)?;
                let data = &staging[..read];
                if crate::native_abi(data).is_none() {
                    return Err("FAT run requires a supported native executable");
                }
                let name = path
                    .rsplit('/')
                    .find(|name| !name.is_empty())
                    .ok_or(USAGE)?;
                crate::run(
                    File { name, data },
                    "",
                    self.media.as_ref(),
                    Some(&mut self.network),
                )?;
            }
        }
        Ok(())
    }

    fn list_disks(&self) {
        let mut found = false;
        for (index, disk) in self.sata.disks().enumerate() {
            found = true;
            let info = &disk.info;
            println!(
                "SATA {}: {} (port {}, {} blocks x {} bytes, {})",
                index,
                info.name(),
                disk.port,
                info.blocks,
                info.block_bytes,
                info.partition_map
            );
        }
        let nvme = self
            .storage
            .disks()
            .enumerate()
            .map(|(index, disk)| ("NVMe", index, disk));
        let usb = self
            .usb
            .disks()
            .enumerate()
            .map(|(index, disk)| ("USB", index, disk));
        for (name, index, disk) in nvme.chain(usb) {
            found = true;
            println!(
                "{} {}: {} ({} blocks x {} bytes, {})",
                name,
                index,
                disk.name(),
                disk.blocks,
                disk.block_bytes,
                disk.partition_map
            );
        }
        if !found {
            println!("No AHCI, NVMe or USB disks detected");
        }
    }

    fn terminal(&mut self, key: Key) -> bool {
        match key {
            Key::Text(value) if self.line_len < self.line.len() => {
                self.line[self.line_len] = value;
                self.line_len += 1;
            }
            Key::Backspace => self.line_len = self.line_len.saturating_sub(1),
            Key::Enter => self.command(),
            Key::Up => self.scroll = (self.scroll + 1).min(95),
            Key::Down => self.scroll = self.scroll.saturating_sub(1),
            _ => return false,
        }
        true
    }

    fn select_file(&mut self, index: usize) {
        let count = self.media.as_ref().map_or(0, Media::len);
        self.file_index = index.min(count.saturating_sub(1));
        let rows = self.file_rows();
        self.file_top = self.file_top.min(self.file_index);
        if self.file_index >= self.file_top + rows {
            self.file_top = self.file_index + 1 - rows;
        }
    }

    fn key(&mut self, key: Key) -> bool {
        match key {
            Key::Function(1..=4) => {
                if let Key::Function(number) = key {
                    self.open(VIEWS[(number - 1) as usize]);
                }
            }
            Key::Tab => {
                let index = self
                    .view
                    .map_or(0, |view| (view.index() + 1) as usize % VIEWS.len());
                self.open(VIEWS[index]);
            }
            Key::Escape => {
                self.view = None;
                self.drag = None;
            }
            Key::Enter if self.view.is_none() => self.open(self.last_view),
            Key::Enter if self.view == Some(View::Files) => self.run_file(),
            Key::Up if self.view == Some(View::Files) => {
                self.select_file(self.file_index.saturating_sub(1))
            }
            Key::Down if self.view == Some(View::Files) => self.select_file(self.file_index + 1),
            Key::Up if self.view == Some(View::Hardware) => {
                self.device_top = self.device_top.saturating_sub(1)
            }
            Key::Down if self.view == Some(View::Hardware) => {
                self.device_top = (self.device_top + 1).min(self.max_device_top());
            }
            Key::Left | Key::Right if self.view == Some(View::Hardware) => {
                self.toggle_device_list()
            }
            _ if self.view == Some(View::Terminal) => return self.terminal(key),
            _ => return false,
        }
        true
    }

    fn serial(&mut self, value: u8) -> bool {
        if value == b'\n' && self.serial_cr {
            self.serial_cr = false;
            return false;
        }
        self.serial_cr = value == b'\r';
        let key = match value {
            b'\r' | b'\n' => Key::Enter,
            8 | 127 => Key::Backspace,
            b' '..=b'~' => Key::Text(value),
            _ => return false,
        };
        if self.view != Some(View::Terminal) {
            self.open(View::Terminal);
        }
        self.terminal(key)
    }

    fn pointer(&mut self, dx: i32, dy: i32, left: bool) -> bool {
        self.cursor.0 = (self.cursor.0 + dx).clamp(0, self.width - 1);
        self.cursor.1 = (self.cursor.1 + dy).clamp(0, self.height - 1);
        let (x, y) = self.cursor;
        let pressed = left && !self.left;
        self.left = left;
        if !left {
            self.drag = None;
        }
        if let Some((offset_x, offset_y)) = self.drag {
            let position = (
                (x - offset_x).clamp(0, (self.width - self.frame.w).max(0)),
                (y - offset_y).clamp(44, (self.height - self.frame.h - 82).max(44)),
            );
            if position != (self.frame.x, self.frame.y) {
                self.frame.x = position.0;
                self.frame.y = position.1;
                return true;
            }
        }
        if !pressed {
            return false;
        }
        self.click(x, y)
    }

    fn click(&mut self, x: i32, y: i32) -> bool {
        if Rect::new(11, 3, 110, 36).contains(x, y) {
            self.open(View::Overview);
            return true;
        }
        for view in VIEWS {
            if self.dock(view).contains(x, y) {
                self.open(view);
                return true;
            }
        }
        let Some(view) = self.view else {
            return false;
        };
        let win = self.window();
        if !win.contains(x, y) {
            return false;
        }
        if y < win.y + 45 {
            if x >= win.right() - 40 {
                self.view = None;
            } else if x >= win.right() - 78 {
                self.maximized = !self.maximized;
                self.select_file(self.file_index);
                self.device_top = self.device_top.min(self.max_device_top());
            } else if x >= win.right() - 116 {
                self.view = None;
            } else if !self.maximized {
                self.drag = Some((x - win.x, y - win.y));
            }
            return true;
        }
        for item in VIEWS {
            if self.rail(item).contains(x, y) {
                self.open(item);
                return true;
            }
        }
        match view {
            View::Overview => {
                if self.demo_button().contains(x, y) {
                    self.run_demo();
                    return true;
                }
                for (index, item) in [View::Files, View::Hardware, View::Terminal]
                    .into_iter()
                    .enumerate()
                {
                    if self.home_card(index as i32).contains(x, y) {
                        self.open(item);
                        return true;
                    }
                }
            }
            View::Files => {
                let list = self.file_list();
                let preview = self.file_preview();
                if list.inset(8).contains(x, y) {
                    self.select_file(self.file_top + ((y - list.y - 8) / 49) as usize);
                    return true;
                }
                if Rect::new(preview.right() - 88, preview.y + 13, 73, 33).contains(x, y) {
                    self.run_file();
                    return true;
                }
            }
            View::Hardware => {
                let area = self.area();
                if self.usb_button().contains(x, y) {
                    self.toggle_device_list();
                    return true;
                }
                if Rect::new(area.right() - 75, area.y + 171, 36, 29).contains(x, y) {
                    return self.key(Key::Up);
                }
                if Rect::new(area.right() - 36, area.y + 171, 36, 29).contains(x, y) {
                    return self.key(Key::Down);
                }
            }
            View::Terminal => {}
        }
        false
    }

    fn paint(&self, screen: &mut Screen<'_>, now: (u8, u8)) {
        screen.art(Rect::new(0, 0, self.width, self.height), false);
        screen.fill(Rect::new(0, 0, self.width, 43), BAR);
        screen.fill(Rect::new(0, 42, self.width, 1), STROKE);
        screen.flower(19, 7, 29);
        label(screen, 57, 11, 185, BUTTON, WHITE, "BloodvioletOS");
        let mut time = Text::<16>::new();
        let _ = write!(time, "{:02}:{:02}", now.0, now.1);
        screen.text(
            self.width - 64,
            13,
            self.width - 13,
            CAPTION,
            WHITE,
            time.bytes(),
        );
        screen.rounded(Rect::new(self.width - 165, 17, 7, 7), 3, GOLD);
        label(
            screen,
            self.width - 151,
            12,
            86,
            CAPTION,
            MUTED,
            "Live session",
        );

        if let Some(view) = self.view {
            self.paint_window(screen, view);
        }

        let dock = Rect::new((self.width - 368) / 2, self.height - 76, 368, 64);
        screen.rounded(
            Rect::new(dock.x + 2, dock.y + 3, dock.w, dock.h),
            16,
            0x100616,
        );
        screen.card(dock, 15, BAR, STROKE);
        for item in VIEWS {
            let tile = self.dock(item);
            let selected = self.view == Some(item);
            let fill = if selected { SELECT } else { BAR };
            if selected {
                screen.rounded(tile.inset(2), 9, fill);
            }
            icon(
                screen,
                tile.x + 32,
                tile.y + 4,
                item,
                if selected { VIOLET } else { MUTED },
                fill,
            );
            let offset = match item {
                View::Overview => 30,
                View::Files => 30,
                View::Terminal => 16,
                View::Hardware => 13,
            };
            label(
                screen,
                tile.x + offset,
                tile.y + 28,
                tile.w - offset - 4,
                CAPTION,
                if selected { WHITE } else { MUTED },
                item.title(),
            );
        }
    }

    fn paint_window(&self, screen: &mut Screen<'_>, view: View) {
        let win = self.window();
        screen.rounded(Rect::new(win.x + 5, win.y + 9, win.w, win.h), 16, 0x100616);
        screen.card(win, 14, WINDOW, STROKE);
        screen.fill(Rect::new(win.x + 1, win.y + 45, win.w - 2, 1), STROKE);
        screen.fill(Rect::new(win.x + 1, win.y + 46, 181, win.h - 57), RAIL);
        screen.fill(Rect::new(win.x + 182, win.y + 46, 1, win.h - 47), STROKE);

        icon(
            screen,
            win.x + 15,
            win.y + 11,
            View::Overview,
            VIOLET,
            WINDOW,
        );
        label(
            screen,
            win.x + 46,
            win.y + 11,
            125,
            BUTTON,
            WHITE,
            "BloodvioletOS",
        );
        let control_y = win.y + 21;
        let control_x = win.right();
        screen.line(
            control_x - 96,
            control_y + 4,
            control_x - 85,
            control_y + 4,
            MUTED,
        );
        screen.card(
            Rect::new(control_x - 59, control_y - 5, 11, 11),
            1,
            WINDOW,
            MUTED,
        );
        screen.line(
            control_x - 27,
            control_y - 5,
            control_x - 17,
            control_y + 5,
            MUTED,
        );
        screen.line(
            control_x - 27,
            control_y + 5,
            control_x - 17,
            control_y - 5,
            MUTED,
        );

        for item in VIEWS {
            let rect = self.rail(item);
            let selection = item == view;
            let fill = if selection { SELECT } else { RAIL };
            if selection {
                screen.rounded(rect, 8, fill);
                screen.rounded(Rect::new(rect.x, rect.y + 10, 3, 20), 1, VIOLET);
            }
            icon(
                screen,
                rect.x + 11,
                rect.y + 9,
                item,
                if selection { VIOLET } else { DIM },
                fill,
            );
            label(
                screen,
                rect.x + 43,
                rect.y + 10,
                101,
                BUTTON,
                if selection { WHITE } else { MUTED },
                item.title(),
            );
        }
        label(
            screen,
            win.x + 24,
            win.bottom() - 44,
            135,
            CAPTION,
            MUTED,
            "0.7-dev",
        );
        label(
            screen,
            win.x + 24,
            win.bottom() - 26,
            135,
            CAPTION,
            DIM,
            "Rust kernel",
        );

        match view {
            View::Overview => self.paint_home(screen),
            View::Files => self.paint_files(screen),
            View::Terminal => self.paint_terminal(screen),
            View::Hardware => self.paint_hardware(screen),
        }
    }

    fn paint_home(&self, screen: &mut Screen<'_>) {
        let area = self.area();
        label(screen, area.x, area.y, area.w, HEADING, WHITE, "Overview");
        let hero = Rect::new(area.x, area.y + 50, area.w, 158);
        screen.card(hero, 12, CARD, STROKE);
        screen.art(hero.inset(2), true);
        let title_font = if area.w >= 650 { HERO } else { HEADING };
        label(
            screen,
            hero.x + 24,
            hero.y + 15,
            hero.w - 32,
            title_font,
            WHITE,
            "BloodvioletOS",
        );
        label(
            screen,
            hero.x + 25,
            hero.y + 69,
            hero.w - 36,
            BODY,
            WHITE,
            "Runs from memory. Disk tools are read-only.",
        );
        button(screen, self.demo_button(), "Run four demos", true);

        label(
            screen,
            area.x,
            area.y + 224,
            area.w,
            TITLE,
            WHITE,
            "Quick access",
        );
        for (index, (view, description)) in [
            (View::Files, "Browse live files"),
            (View::Hardware, "Inspect this PC"),
            (View::Terminal, "Run commands"),
        ]
        .into_iter()
        .enumerate()
        {
            let rect = self.home_card(index as i32);
            screen.card(rect, 10, CARD, STROKE);
            icon(screen, rect.x + 13, rect.y + 11, view, VIOLET, CARD);
            label(
                screen,
                rect.x + 45,
                rect.y + 12,
                rect.w - 52,
                BUTTON,
                WHITE,
                view.title(),
            );
            label(
                screen,
                rect.x + 14,
                rect.y + 46,
                rect.w - 24,
                CAPTION,
                MUTED,
                description,
            );
        }
        if area.h > 390 {
            let mut details = Text::<112>::new();
            let _ = write!(
                details,
                "UEFI  /  {} x {} display  /  {} PCI controllers",
                self.width,
                self.height,
                self.hardware.devices().len()
            );
            screen.text(
                area.x,
                area.y + 367,
                area.right(),
                CAPTION,
                MUTED,
                details.bytes(),
            );
        }
    }

    fn paint_files(&self, screen: &mut Screen<'_>) {
        let area = self.area();
        label(screen, area.x, area.y, area.w, HEADING, WHITE, "Files");
        let mut status = Text::<80>::new();
        let _ = write!(
            status,
            "Live files  /  {} files  /  Read-only",
            self.media.as_ref().map_or(0, Media::len)
        );
        screen.text(
            area.x,
            area.y + 38,
            area.right(),
            CAPTION,
            MUTED,
            status.bytes(),
        );
        let list = self.file_list();
        let preview = self.file_preview();
        screen.card(list, 10, RAIL, STROKE);
        screen.card(preview, 10, RAIL, STROKE);
        if let Some(media) = &self.media {
            for row in 0..self.file_rows() {
                let index = self.file_top + row;
                let Ok(file) = media.file(index) else {
                    break;
                };
                let cell = Rect::new(list.x + 8, list.y + 8 + row as i32 * 49, list.w - 16, 45);
                if index == self.file_index {
                    screen.rounded(cell, 7, SELECT);
                }
                label(
                    screen,
                    cell.x + 10,
                    cell.y + 3,
                    cell.w - 18,
                    BUTTON,
                    WHITE,
                    file.name,
                );
                label(
                    screen,
                    cell.x + 10,
                    cell.y + 25,
                    cell.w - 18,
                    CAPTION,
                    MUTED,
                    file_kind(&file),
                );
            }
        }
        let Some(file) = self.selected() else {
            label(
                screen,
                preview.x + 16,
                preview.y + 16,
                preview.w - 27,
                BODY,
                MUTED,
                "No bundled files",
            );
            return;
        };
        let run = executable(&file);
        label(
            screen,
            preview.x + 15,
            preview.y + 14,
            preview.w - if run { 113 } else { 30 },
            BUTTON,
            WHITE,
            file.name,
        );
        if run {
            button(
                screen,
                Rect::new(preview.right() - 88, preview.y + 13, 73, 33),
                "Run",
                true,
            );
        }
        let mut detail = Text::<80>::new();
        let _ = write!(detail, "{}  /  {} bytes", file_kind(&file), file.data.len());
        screen.text(
            preview.x + 15,
            preview.y + 41,
            preview.right() - 15,
            CAPTION,
            MUTED,
            detail.bytes(),
        );
        screen.fill(
            Rect::new(preview.x + 15, preview.y + 67, preview.w - 30, 1),
            STROKE,
        );
        let columns = ((preview.w - 30) / 9).max(10) as usize;
        let rows = ((preview.h - 89) / 20).max(0) as usize;
        if file_kind(&file) == "ASCII text" {
            let mut row = 0;
            for line in file.data[..file.data.len().min(4096)].split(|&byte| byte == b'\n') {
                for chunk in line.chunks(columns) {
                    if row == rows {
                        return;
                    }
                    screen.text(
                        preview.x + 15,
                        preview.y + 80 + row as i32 * 20,
                        preview.right() - 15,
                        MONO,
                        MUTED,
                        chunk,
                    );
                    row += 1;
                }
            }
        } else {
            let bytes_per_line = ((columns.saturating_sub(6)) / 3).clamp(2, 16);
            for (row, data) in file.data[..file.data.len().min(128)]
                .chunks(bytes_per_line)
                .take(rows)
                .enumerate()
            {
                let mut hex = Text::<64>::new();
                let _ = write!(hex, "{:04x} ", row * bytes_per_line);
                for byte in data {
                    let _ = write!(hex, " {:02x}", byte);
                }
                screen.text(
                    preview.x + 15,
                    preview.y + 80 + row as i32 * 20,
                    preview.right() - 15,
                    MONO,
                    MUTED,
                    hex.bytes(),
                );
            }
        }
    }

    fn paint_terminal(&self, screen: &mut Screen<'_>) {
        let area = self.area();
        label(screen, area.x, area.y, area.w, HEADING, WHITE, "Terminal");
        label(
            screen,
            area.x,
            area.y + 38,
            area.w,
            CAPTION,
            MUTED,
            "Type help for commands. Use the arrow keys to scroll.",
        );
        let pane = Rect::new(area.x, area.y + 67, area.w, area.h - 68);
        screen.card(pane, 11, 0x170a20, STROKE);
        let input = Rect::new(pane.x + 10, pane.bottom() - 41, pane.w - 20, 32);
        screen.rounded(input, 6, CARD);
        label(screen, input.x + 9, input.y + 6, 51, MONO, VIOLET, "bv>");
        screen.text(
            input.x + 47,
            input.y + 6,
            input.right() - 13,
            MONO,
            WHITE,
            &self.line[..self.line_len],
        );
        let cursor = (input.x + 47 + self.line_len as i32 * 8).min(input.right() - 12);
        screen.fill(Rect::new(cursor, input.y + 7, 2, 16), VIOLET);
        let count = ((pane.h - 69) / 19).max(1) as usize;
        console::recent_lines(count, self.scroll, |row, bytes| {
            screen.text(
                pane.x + 14,
                pane.y + 13 + row as i32 * 19,
                pane.right() - 15,
                MONO,
                if bytes.starts_with(b"bv>") {
                    VIOLET
                } else {
                    WHITE
                },
                bytes,
            );
        });
    }

    fn paint_hardware(&self, screen: &mut Screen<'_>) {
        let area = self.area();
        label(screen, area.x, area.y, area.w, HEADING, WHITE, "Hardware");
        label(
            screen,
            area.x,
            area.y + 38,
            area.w,
            CAPTION,
            MUTED,
            "Detected devices and active input paths",
        );
        let summary = Rect::new(area.x, area.y + 67, area.w, 88);
        screen.card(summary, 10, CARD, STROKE);
        let title = self
            .hardware
            .graphics()
            .map_or("UEFI display", |gpu| gpu.name());
        label(
            screen,
            summary.x + 15,
            summary.y + 11,
            summary.w - 30,
            TITLE,
            WHITE,
            title,
        );
        let mut path = Text::<96>::new();
        let source = |usb, ps2| match (usb, ps2) {
            (true, true) => "USB + PS/2",
            (true, false) => "USB",
            (false, true) => "PS/2",
            _ => "unavailable",
        };
        let _ = write!(
            path,
            "{} x {}  /  UEFI framebuffer  /  Keyboard {}  /  Pointer {}",
            self.width,
            self.height,
            source(self.usb.keyboards != 0, self.input.available),
            source(self.usb.pointers != 0, self.input.pointer)
        );
        screen.text(
            summary.x + 15,
            summary.y + 50,
            summary.right() - 14,
            CAPTION,
            MUTED,
            path.bytes(),
        );
        label(
            screen,
            area.x,
            area.y + 176,
            area.w - 90,
            TITLE,
            WHITE,
            if self.show_usb {
                "USB devices"
            } else {
                "PCI devices"
            },
        );
        let drive_count =
            self.storage.count() + self.sata.disks().count() + self.usb.disks().count();
        if !self.show_usb && drive_count != 0 && area.w >= 530 {
            let mut info = Text::<64>::new();
            let _ = write!(info, "{} drive(s) inspected", drive_count);
            screen.text(
                area.x + 144,
                area.y + 182,
                area.right() - 198,
                CAPTION,
                MUTED,
                info.bytes(),
            );
        }
        button(
            screen,
            self.usb_button(),
            if self.show_usb {
                "Show PCI"
            } else {
                "Show USB"
            },
            false,
        );
        button(
            screen,
            Rect::new(area.right() - 75, area.y + 171, 36, 29),
            "^",
            false,
        );
        button(
            screen,
            Rect::new(area.right() - 36, area.y + 171, 36, 29),
            "v",
            false,
        );
        let list = Rect::new(area.x, area.y + 211, area.w, self.device_rows() as i32 * 44);
        screen.card(list, 9, RAIL, STROKE);
        if self.show_usb {
            self.paint_usb_devices(screen, list);
            return;
        }
        for (index, device) in self
            .hardware
            .devices()
            .iter()
            .skip(self.device_top)
            .take(self.device_rows())
            .enumerate()
        {
            let y = list.y + index as i32 * 44;
            if index != 0 {
                screen.fill(Rect::new(list.x + 10, y, list.w - 20, 1), STROKE);
            }
            let sata = self
                .sata
                .disks()
                .find(|disk| disk.info.address == device.address());
            let disk = self
                .storage
                .at(device)
                .or_else(|| sata.map(|disk| &disk.info));
            if let Some(disk) = disk {
                label(
                    screen,
                    list.x + 14,
                    y + 3,
                    list.w - 173,
                    BUTTON,
                    WHITE,
                    disk.name(),
                );
                let mut info = Text::<96>::new();
                let interface = if sata.is_some() { "AHCI SATA" } else { "NVMe" };
                let _ = write!(
                    info,
                    "{}  /  {} MiB  /  {}",
                    interface,
                    disk.capacity() / (1024 * 1024),
                    disk.partition_map
                );
                screen.text(
                    list.x + 14,
                    y + 24,
                    list.right() - 173,
                    CAPTION,
                    MUTED,
                    info.bytes(),
                );
            } else if device.is_arc_b580() {
                label(
                    screen,
                    list.x + 14,
                    y + 3,
                    list.w - 173,
                    BUTTON,
                    WHITE,
                    device.name(),
                );
                label(
                    screen,
                    list.x + 14,
                    y + 24,
                    list.w - 173,
                    CAPTION,
                    MUTED,
                    "Read-only probe in Terminal: arc",
                );
            } else if self.network.active(device) {
                label(
                    screen,
                    list.x + 14,
                    y + 3,
                    list.w - 173,
                    BUTTON,
                    WHITE,
                    "Realtek RTL8139 C+",
                );
                label(
                    screen,
                    list.x + 14,
                    y + 24,
                    list.w - 173,
                    CAPTION,
                    MUTED,
                    "Ethernet driver active",
                );
            } else if let Some(codec) = self.audio.codec_at(device) {
                let mut info = Text::<64>::new();
                let _ = write!(info, "Codec {:08x}  /  analog playback ready", codec);
                let name = if codec == 0x10ec_0897 {
                    "Realtek ALC897"
                } else {
                    "HD Audio"
                };
                label(
                    screen,
                    list.x + 14,
                    y + 3,
                    list.w - 173,
                    BUTTON,
                    WHITE,
                    name,
                );
                screen.text(
                    list.x + 14,
                    y + 24,
                    list.right() - 173,
                    CAPTION,
                    MUTED,
                    info.bytes(),
                );
            } else {
                label(
                    screen,
                    list.x + 14,
                    y + 11,
                    list.w - 173,
                    BUTTON,
                    WHITE,
                    device.name(),
                );
            }
            let mut id = Text::<40>::new();
            let _ = write!(
                id,
                "{:04x}:{:04x}  {:02x}:{:02x}.{}",
                device.vendor, device.device, device.bus, device.slot, device.function
            );
            screen.text(
                list.right() - 162,
                y + 13,
                list.right() - 10,
                CAPTION,
                MUTED,
                id.bytes(),
            );
        }
    }

    fn paint_usb_devices(&self, screen: &mut Screen<'_>, list: Rect) {
        if self.usb.inventory.len() == 0 {
            label(
                screen,
                list.x + 14,
                list.y + 11,
                list.w - 28,
                BODY,
                MUTED,
                "No USB devices detected",
            );
        }
        for (row, device) in self
            .usb
            .inventory
            .devices()
            .skip(self.device_top)
            .take(self.device_rows())
            .enumerate()
        {
            let y = list.y + row as i32 * 44;
            if row != 0 {
                screen.fill(Rect::new(list.x + 10, y, list.w - 20, 1), STROKE);
            }
            label(
                screen,
                list.x + 14,
                y + 3,
                list.w - 183,
                BUTTON,
                WHITE,
                device.name(),
            );
            label(
                screen,
                list.x + 14,
                y + 24,
                list.w - 183,
                CAPTION,
                MUTED,
                if device.storage {
                    "Read-only disk active"
                } else if device.hub {
                    "Hub"
                } else if device.keyboard || device.pointer {
                    "Input driver active"
                } else {
                    "Detected"
                },
            );
            let [bus, slot, function] = device.controller;
            let mut id = Text::<65>::new();
            let _ = write!(
                id,
                "{:04x}:{:04x}  {:02x}:{:02x}.{} port {}",
                device.vendor, device.product, bus, slot, function, device.port
            );
            let mut route = device.route;
            while route != 0 {
                let _ = write!(id, ".{}", route & 15);
                route >>= 4;
            }
            screen.text(
                list.right() - 188,
                y + 13,
                list.right() - 8,
                CAPTION,
                MUTED,
                id.bytes(),
            );
        }
    }
}

pub fn run(info: &BootInfo, media: Option<Media<'_>>) -> ! {
    let Some(mut screen) = Screen::new(info) else {
        println!("No usable UEFI framebuffer");
        crate::halt();
    };
    let input = Input::new();
    let hardware = Hardware::scan();
    let audio_dma = info.dma_end - 256 * 1024;
    let sata_dma = audio_dma - 256 * 1024;
    let nvme_dma = sata_dma - 256 * 1024;
    let network_dma = nvme_dma - 128 * 1024;
    let usb = Usb::new(&hardware, info.dma_begin, network_dma);
    let mut buffers = NetworkBuffers::new();
    let network = Network::scan(&hardware, Dma::new(network_dma, nvme_dma), &mut buffers);
    let storage = Storage::scan(&hardware, Dma::new(nvme_dma, sata_dma));
    let sata = Ahci::scan(&hardware, Dma::new(sata_dma, audio_dma));
    let audio = Audio::scan(&hardware, Dma::new(audio_dma, info.dma_end));
    let arc = ArcB580::new(info.arc, info.display);
    if let Some(gpu) = hardware.graphics() {
        println!(
            "Graphics: {} ({:04x}:{:04x})",
            gpu.name(),
            gpu.vendor,
            gpu.device
        );
    }
    println!(
        "Display: {}x{} UEFI framebuffer",
        screen.width, screen.height
    );
    println!(
        "Input: PS/2 keyboard {}, pointer {}",
        input.available, input.pointer
    );
    println!(
        "Input: USB keyboards {}, pointers {}",
        usb.keyboards, usb.pointers
    );
    println!("BloodvioletOS desktop ready.");
    let mut desktop = Desktop::new(
        &screen, media, hardware, storage, sata, audio, network, input, usb, arc,
    );
    let mut now = clock();
    desktop.paint(&mut screen, now);
    screen.present();
    screen.cursor(desktop.cursor.0, desktop.cursor.1, false);
    let mut next_clock = crate::cpu::ticks() + 100;
    let mut fallback = 0u32;
    loop {
        let previous = desktop.cursor;
        let mut dirty = false;
        for _ in 0..48 {
            let Some(event) = desktop.input.poll().or_else(|| desktop.usb.poll()) else {
                break;
            };
            match desktop.input.for_shell(event) {
                Some(Event::Key(key)) => dirty |= desktop.key(key),
                Some(Event::Pointer { dx, dy, left }) => dirty |= desktop.pointer(dx, dy, left),
                None => {}
            }
        }
        for _ in 0..128 {
            let Some(value) = console::read_byte() else {
                break;
            };
            dirty |= desktop.serial(value);
        }
        desktop.network.poll();
        let ticks = crate::cpu::ticks();
        fallback = fallback.wrapping_add(1);
        if ticks >= next_clock || (ticks == 0 && fallback % 8192 == 0) {
            let updated = clock();
            dirty |= now != updated;
            now = updated;
            next_clock = ticks + 100;
        }
        if dirty {
            desktop.paint(&mut screen, now);
            screen.present();
        } else if previous != desktop.cursor {
            screen.cursor(previous.0, previous.1, true);
        }
        if dirty || previous != desktop.cursor {
            screen.cursor(desktop.cursor.0, desktop.cursor.1, false);
        }
        crate::cpu::idle();
    }
}
