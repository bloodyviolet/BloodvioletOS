# BloodvioletOS

BloodvioletOS is an experimental x86-64 operating system with a standalone Rust kernel, a UEFI live desktop, and a Rust Wayland compositor. Its compatibility goal is to run x86-64 applications directly on the processor, with the platform APIs those programs require.

**Status:** Development preview 0.7. The live environment and the Linux Firefox milestones below were verified in QEMU. The V1 release gate is still open. See the [security policy](SECURITY.md) for Firefox containment and preview limitations.

## Live preview

![Firefox renders the JavaScript fetch fixture on BloodvioletOS](docs/firefox-preview.png)

The preview image is `BloodvioletOS-0.7-dev-x86_64-uefi-live.img` (384 MiB). It includes the themed desktop, a software Wayland compositor, and an unmodified Debian Firefox ESR 153.8.0 runtime. Download the image and its SHA-256 file from the [0.7 development preview release](https://github.com/bloodyviolet/BloodvioletOS/releases/tag/v0.7.0-dev).

The image boots through x86-64 UEFI. It loads its live files into RAM, and session changes disappear on reboot. BloodvioletOS's disk tools expose read-only access. The EFI loader is unsigned. Start with QEMU to evaluate the preview. For USB boot, write the raw image to the entire USB device with an image writer. This overwrites the selected USB device. Select **Try BloodvioletOS** in the boot menu.

### Run in QEMU

On Linux, install QEMU and OVMF. Adjust the firmware paths for your distribution.

```sh
cp /usr/share/OVMF/OVMF_VARS_4M.fd ./bloodviolet-vars.fd
qemu-system-x86_64 \
  -machine q35 -cpu max -m 3G -vga std -serial stdio \
  -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
  -drive if=pflash,format=raw,file=bloodviolet-vars.fd \
  -drive if=virtio,format=raw,file=BloodvioletOS-0.7-dev-x86_64-uefi-live.img \
  -netdev user,id=net0 -device rtl8139,netdev=net0 -snapshot
```

From BloodvioletOS's **Terminal**, run the following to start Firefox. With QEMU user networking, the guest can reach a service on the host at `10.0.2.2`.

```text
ip 10.0.2.15/24 10.0.2.2 10.0.2.2
display bloodviolet-compositor -- /home/span/w /span/apps/firefox-esr about:blank
```

## What has been verified

| Area | Current evidence |
| --- | --- |
| UEFI live boot | Menu selection, automatic boot, firmware exit, and continued use after the virtual USB was detached. QMP recorded zero writes to attached disks. |
| Linux Firefox | A visible Wayland window rendered controlled HTTP and TLS 1.3 pages. JavaScript fetched a second resource and changed visible page content. The TLS fixture used a temporary test CA. |
| Input and clipboard | Separate PS/2 and USB HID tests verified pointer motion, clicking, and shifted typing in Firefox. A clipboard test verified copy and paste into another field. The Wayland fixture verified cursor hotspot, hiding, clipboard transfer and subsurface rendering. |
| Memory and scheduling | Linux ELF, glibc and IPC regression cases passed, including 256 live threads in one process and copy-on-write mappings of shared library pages. The combined HTTPS, typing and paste workload completed in a 2 GiB QEMU guest. |
| Other platforms | Small x86-64 Windows PE and macOS Mach-O examples ran through limited native interfaces. Android has a separate DEX demo. Native Android execution and the other desktop Firefox editions are future milestones. |

## Roadmap to V1

Linux Firefox is the first qualification target. The goal is feature and stability parity against the corresponding Firefox release on Ubuntu Desktop. Remaining work includes public HTTPS, scrolling and desktop menus, audio and video, accessibility, graphics acceleration, profile and download workflows, and stability testing. The Windows, macOS, and Android Firefox editions follow against their respective reference builds.

V1 also requires UEFI live boot, representative native application workloads, and physical driver validation on MSI B550, Ryzen 5600X, and Intel Arc B580. The onboard Realtek RTL8168 has no driver in this preview and blocks networking on the validation machine. The current Arc path is a read-only identification probe. The hardware accelerated rendering path and physical validation are still open. Driver coverage and known gaps are in [DRIVER-PORTS.md](DRIVER-PORTS.md).

## Build from source

Use an x86-64 Linux host with Rust, GNU Make, binutils, `sgdisk` and mtools. The compositor links against `libxkbcommon.so.0`.

```sh
rustup target add x86_64-unknown-none x86_64-unknown-uefi \
  x86_64-pc-windows-msvc x86_64-apple-darwin
make uefi
make compositor
```

`make uefi` produces the base live desktop at `build/span-desktop.img`. The Firefox preview uses a separate application archive with the distro runtime, fonts, XKB rules, MIME data, and cursor assets. The image builder accepts an application archive through `UEFI_ARCHIVE`.

```sh
build/cargo/release/span-pack archive build/span.img build/custom-apps.bin ./notes.txt
make uefi UEFI_ARCHIVE=build/custom-apps.bin UEFI_IMAGE=build/span-custom.img
```

| Directory | Contents |
| --- | --- |
| `boot/` | UEFI loader and legacy BIOS startup |
| `kernel/` | Kernel, scheduler, memory manager, drivers, and compatibility interfaces |
| `desktop/compositor/` | Rust Wayland compositor |
| `common/` | Shared boot, archive and device definitions |
| `pack/`, `examples/`, `tests/` | Image packaging, sample programs and tests |

## Run the regression suites

Install QEMU, OVMF, and the host C toolchain. The scripts accept explicit firmware and QEMU paths when the distribution defaults differ.

```sh
python3 tests/live-boot.py build/span-desktop.img
python3 tests/native-platform.py --high-memory
python3 tests/driver-ports.py build/span-desktop.img --suite fat
```

## Third-party notices

The [third-party inventory](docs/third-party.md) records upstream driver license declarations, preserved notices, and the byte-checked inventory for the Debian runtime. A project-wide source license has not been selected.

The released image retains the original `span-*` build identifiers and `/span/apps` paths. They are part of the current tooling and guest file layout.
