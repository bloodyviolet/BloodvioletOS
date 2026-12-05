# Third-party provenance and licensing

This inventory covers the sources recorded for the driver ports and the known components of the v0.7.0-dev distribution. Upstream identifiers describe the source files referenced by the ports. The extent of adaptation and the licensing of the combined kernel require review before choosing a project-wide license. The initial public commit is a snapshot of earlier local development.

## Linux v6.18 driver sources

| BloodvioletOS module | Upstream license declaration |
| --- | --- |
| `ahci.rs` | `GPL-2.0-or-later` for libahci and libata SATA |
| `hda.rs` | `GPL-2.0-only` for HD Audio controller, codec-device and stream sources |
| `nvme.rs` | `GPL-2.0` for NVMe PCI, the legacy SPDX spelling for `GPL-2.0-only` |
| `usb_hub.rs` | `GPL-2.0` for USB hub core and xHCI hub setup |
| `usb_storage.rs` | `GPL-2.0+` for the USB transport reference, equivalent to `GPL-2.0-or-later` |
| `rtl8139.rs` | GPL prose notice in 8139cp. The upstream notice has no SPDX identifier and expressly addresses derivative drivers and operating-system licensing. |
| `xe.rs` | `MIT` for the Intel Xe PCI file and Intel display identification file |

The original copyright and license notices are preserved alongside the upstream paths. The RTL8139 notice and GPL-linked kernel distribution should be resolved before selecting a project-wide license. [Linux v6.18 notices](../licenses/Linux-v6.18-notices.txt) · [GPL version 2](../licenses/GPL-2.0.txt) · [Intel MIT license](../licenses/Intel-Xe-MIT.txt)

## Other source and assets

- BitsOS GPT and FAT geometry code was adapted from the pinned revision identified in the two modules. Both modules retain their MIT attribution. [BitsOS notice](../licenses/BitsOS-MIT.txt)
- The project recorded the public myOS VFS design as a design reference for shared block access. The myOS source and binaries were reserved by the author. [Recorded provenance](../DRIVER-PORTS.md#fat32-and-repository-reuse)
- Inter and JetBrains Mono font notices ship with the corresponding kernel assets. Cargo dependencies have their own terms and are resolved by the committed lockfiles. [Kernel assets](../kernel/assets)

## v0.7.0-dev binary preview

The release contains unmodified Debian Firefox ESR `153.8.0esr-1~deb13u1`, glibc and supporting shared libraries, plus DejaVu fonts, XKB data, shared MIME data and Adwaita cursor assets. The guest archive contains the asset notices at `licenses/fonts-dejavu.txt`, `xkb/LICENSE`, `mime/LICENSE` and `icons/Adwaita/LICENSE`. The kernel and compositor are built from the release source. The archive includes test applications.

The archive inventory lists the name, size, and SHA-256 of each of its 429 files. The archive bytes matched 69 Debian binary packages or local BloodvioletOS build inputs. The inventory gives the binary and source package versions for each matched Debian file. The accompanying notices collect the copyright files from those packages. [Release archive inventory](v0.7.0-dev-archive-inventory.tsv) · [Debian package notices](../licenses/v0.7.0-dev-Debian-notices.txt)

The corresponding source packages and build material for this binary distribution still need to be collected and made available. The package inventory helps identify the exact source versions, and it does not substitute for those sources. Review the GPL-linked kernel and the release distribution terms before selecting a project-wide license or publishing a new image. [Debian source package index](https://sources.debian.org/)
