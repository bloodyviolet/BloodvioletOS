# Linux driver ports in BloodvioletOS

BloodvioletOS uses its own Rust kernel, PCI enumeration, supervisor MMIO mappings, DMA memory and local APIC timer. The ports adapt hardware-facing parts of Linux v6.18 into those interfaces. Linux kernel modules require Linux kernel services.

## AHCI SATA

`kernel/src/ahci.rs` adapts the engine and FIS receive sequencing in `ahci_stop_engine`, `ahci_start_fis_rx`, and `ahci_start_engine`. The command header, PRD, and command-issue paths follow `ahci_qc_prep` and `ahci_qc_issue`. BloodvioletOS builds the register FIS for its two commands using the ATA task-file format. DMA allocations come from BloodvioletOS's reserved, below-4-GiB arena. [Linux libahci](https://github.com/torvalds/linux/blob/v6.18/drivers/ata/libahci.c) · [Linux libata SATA](https://github.com/torvalds/linux/blob/v6.18/drivers/ata/libata-sata.c)

The port claims a firmware-configured AHCI host, polls existing active links, and sends ATA IDENTIFY DEVICE and 48-bit READ DMA EXT. The driver can inspect up to eight drives. Each has a single outstanding command, with bounded waits for the engine and the drive. A timed-out or failed transfer takes its port offline until reboot. The preview has no port reset or recovery path. SATA write commands, ATAPI, NCQ, hot plugging, Linux's board-specific workarounds, mounting a filesystem, and SATA RAID are outside this build.

`disks` lists the detected drives. `sata DISK LBA` reads one logical sector and shows its first 128 bytes. Both arguments use decimal, and SATA disk indices start at zero. The GPT or MBR label comes from partition signatures.

## HD Audio

`kernel/src/hda.rs` adapts `snd_hdac_bus_init_cmd_io`, `snd_hdac_bus_send_cmd_corb`, and `snd_hdac_bus_update_rirb` for polling the command and response rings. The codec path reads widget connection lists, finds an analog output pin and stereo converter, and configures the route. The stream programs a BDL, a stream tag, and a shared PCM format following `snd_hdac_stream_setup` and `snd_hdac_stream_start`. [Linux HDA controller](https://github.com/torvalds/linux/blob/v6.18/sound/hda/core/controller.c) · [Linux HDA codec connections](https://github.com/torvalds/linux/blob/v6.18/sound/hda/core/device.c) · [Linux HDA stream](https://github.com/torvalds/linux/blob/v6.18/sound/hda/core/stream.c)

`sound` plays a short 48 kHz, 16-bit stereo test tone when the driver finds an analog route. The driver selects one analog output. Capture, mixer controls, jack events, streaming application audio, and vendor-specific codec fixups require additional support. HDMI and DisplayPort audio require display-driver integration. The Realtek ALC897 and AMD SATA controller in the MSI system still need a physical test.

## USB hubs and USB storage

`kernel/src/usb_hub.rs` configures the xHCI hub slot and traverses USB 2 hubs at boot. It powers ports, resets connected devices, assigns xHCI routes, and associates lower-speed children with their high-speed hub's transaction translator. The default hub interface is used. Boot-protocol keyboards and mice and supported USB disks can share the same tree. USB 3 hubs, alternate multi-TT configurations, and hot plugging are outside this version. [Linux hub core](https://github.com/torvalds/linux/blob/v6.18/drivers/usb/core/hub.c) · [Linux xHCI hub slot setup](https://github.com/torvalds/linux/blob/v6.18/drivers/usb/host/xhci.c)

`kernel/src/usb_storage.rs` uses the SCSI Bulk-Only Transport command, data and status phases. It supports direct-access disks on LUN 0 and logical blocks from 512 to 4096 bytes. `usb DISK LBA` reads a sector and previews its first 128 bytes. UAS and multi-LUN access require additional support. A transport failure marks the device offline. [Linux USB storage transport](https://github.com/torvalds/linux/blob/v6.18/drivers/usb/storage/transport.c)

## NVMe

`kernel/src/nvme.rs` keeps a live I/O queue pair to issue single-sector reads from the first active namespace. `nvme DISK LBA` previews the sector, including ranges above 32-bit LBA when the namespace has that capacity. Filesystem mounting and write commands are outside this version. [Linux NVMe PCI driver](https://github.com/torvalds/linux/blob/v6.18/drivers/nvme/host/pci.c)

## RTL8139 C+ Ethernet

`kernel/src/rtl8139.rs` adapts the DMA ring setup and descriptor ownership protocol in `8139cp`. The single attached adapter uses polled transmit and receive rings, with DMA buffers allocated below 4 GiB. The development kernel uses smoltcp for Ethernet, ARP, ICMP, IPv4 routing, DHCP, DNS, and TCP. The IPv4 services have been tested on QEMU's PCI `10ec:8139` device. The MSI B550 validation system has an RTL8168 PCI `10ec:8168`. This device needs a separate MAC and PHY driver before the target machine can use its onboard Ethernet. [Linux RTL8139 C+ driver](https://github.com/torvalds/linux/blob/v6.18/drivers/net/ethernet/realtek/8139cp.c) · [Linux RTL8168 family driver](https://github.com/torvalds/linux/blob/v6.18/drivers/net/ethernet/realtek/r8169_main.c) · [smoltcp](https://github.com/smoltcp-rs/smoltcp)

## Reproduce the driver check

Build the UEFI image as described in the README, then run the integration test on a Linux host with QEMU, OVMF, and Python 3.11 or later.

```sh
python3 tests/driver-ports.py build/span-desktop.img
python3 tests/driver-ports.py build/span-desktop.img --suite io --output build/driver-test/io
python3 tests/driver-ports.py build/span-desktop.img --suite fat --output build/driver-test/fat
```

Use `--ovmf-code` and `--ovmf-vars` if your firmware files live elsewhere. The test boots from an AHCI disk and reads its GPT signature and a known sector on a second 512e disk. It checks invalid-LBA recovery, QEMU's per-drive read and write counters, and the existence of stereo PCM samples in a captured WAV file. The I/O suite boots from USB with PS/2 disabled, reads known data from a disk behind two USB hubs and from NVMe, reads beyond the queue depth to exercise wraparound, and confirms ARP and ICMP frames over an isolated Ethernet network. Both suites run the four application demos and check that their disk counters report zero writes.

## FAT32 and repository reuse

BloodvioletOS adapted the BitsOS FAT32 boot-sector field and geometry checks and its GPT header and entry-array validation. The BloodvioletOS reader uses fixed-size buffers and the existing read-only block drivers. Its GPT parser validates the primary table and streams the checksum without allocating the full array. The FAT test verifies nested long filenames, reads that cross a cluster boundary, native ELF, PE, and Mach-O sample launches, rejection of a corrupt GPT header, and zero disk writes over SATA, NVMe, and USB. It also reads the image's own boot partition. The image builder now supplies the same exact sector count to GPT and FAT32. [BitsOS FAT32 source](https://github.com/georgwinter89-cloud/BitsOS/blob/d0fcec197384c8b00c5a820e9950cad144fa89cd/crates/fs-fat/src/bpb.rs) · [BitsOS partition source](https://github.com/georgwinter89-cloud/BitsOS/blob/d0fcec197384c8b00c5a820e9950cad144fa89cd/crates/block/src/table.rs) · [BitsOS MIT notice](licenses/BitsOS-MIT.txt)

The shared block reader follows the architecture idea described by myOS of sharing kernel mechanisms across application environments. The public myOS repository provides documentation and expressly reserves the rights to its source code and binaries. BloodvioletOS independently implemented its block reader. [myOS VFS design](https://github.com/aslomp/myOS-public/blob/4659f40027ae9fa13c9cd53e09fa12dc1af73759/docs/15-vfs-interception-and-file-notifications.md) · [myOS copyright and permissions](https://github.com/aslomp/myOS-public/blob/4659f40027ae9fa13c9cd53e09fa12dc1af73759/COPYRIGHT.md)

## Arc B580

`kernel/src/xe.rs` ports the early graphics and media identification reads from Linux Xe and the display identification read shared with i915. The UEFI loader records the assigned register range (BAR0) and CPU-visible VRAM aperture (BAR2) through EFI PCI I/O. The kernel matches those addresses against live PCI config and reports whether the active GOP framebuffer falls inside BAR2. The BAR2 length measures the CPU-visible aperture. The physical VRAM capacity requires a separate probe. [Linux Xe PCI probe](https://github.com/torvalds/linux/blob/v6.18/drivers/gpu/drm/xe/xe_pci.c) · [Linux display probe](https://github.com/torvalds/linux/blob/v6.18/drivers/gpu/drm/i915/display/intel_display_device.c) · [UEFI PCI I/O protocol](https://uefi.org/specs/UEFI/2.11/14_Protocols_PCI_Bus_Support.html#efi-pci-i-o-protocol)

Run `arc` from BloodvioletOS Terminal to probe the card. The kernel requires a verified BAR0 range, PCI memory decode, and D0 power state. It maps the first 4 MiB of BAR0 read-only and uncached, then reads the graphics, media, and display `GMD_ID` registers. Media and display queries can report unavailable independently. The probe issues no PCI configuration or GPU register writes. BloodvioletOS continues drawing to the UEFI framebuffer. Physical Arc B580 verification, GT forcewake, GGTT setup, GuC firmware loading, and native modesetting remain pending. [Linux Xe architecture](https://docs.kernel.org/gpu/xe/index.html)

The synthetic endpoint test boots the same image and checks that the probe makes exactly the expected register reads, makes zero PCI configuration or MMIO writes after boot, and refuses MMIO when memory decode is disabled, the card is in D3, or BAR0 disagrees with the firmware handoff. It also tests repeated reads and unavailable IDs. QEMU's experimental PCI proxy requires a Linux x86-64 host and a QEMU 10.x build with `x-pci-proxy-dev`. Use KVM for the standard QEMU proxy. This release was verified using TCG with the KVM-only IRQ registration calls disabled in a separate test copy of QEMU. The test endpoint never signals interrupts. [QEMU PCI proxy source](https://gitlab.com/qemu-project/qemu/-/blob/v10.0.0/hw/remote/proxy.c)

```sh
python3 tests/arc-b580.py build/span-desktop.img
```

To reproduce the original TCG test binary, extract `usr/bin/qemu-system-x86_64` from Debian amd64 `qemu-system-x86` version `1:10.0.13+ds-0+deb13u1`. Use the matching QEMU data, firmware and libraries. The fixture script checks the original and patched hashes. It suppresses the KVM IRQFD callbacks in a separate executable intended for this polling-only test.

```sh
dpkg-deb -x qemu-system-x86_10.0.13+ds-0+deb13u1_amd64.deb build/debian-qemu
python3 tests/arc-qemu-tcg-fixture.py build/debian-qemu/usr/bin/qemu-system-x86_64 build/qemu-arc-tcg
python3 tests/arc-b580.py build/span-desktop.img --accel tcg --qemu build/qemu-arc-tcg
```
