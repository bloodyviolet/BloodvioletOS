# Security policy

BloodvioletOS 0.7 is a QEMU-tested development preview. Use the preview with controlled sites and disposable test data. General browsing and sensitive workloads require the security controls described below.

## Report a vulnerability

Use **Security → Advisories → Report a vulnerability** if GitHub private vulnerability reporting is enabled. If that option is absent, open a GitHub issue asking the maintainers for a private reporting channel. Keep technical details out of the public issue. Include the release tag or Git commit, your firmware and hardware or QEMU setup, and enough information to identify the affected component.

## Preview boundaries

- **Application privilege.** Native payloads run at x86 privilege level 3. System calls cross into the Rust kernel through a controlled entry path. User buffers are checked against application page tables, including access permissions and copy-on-write state. The kernel uses supervisor mappings to access the backing pages. Kernel traps and panics can halt the preview.
- **Firefox containment.** The Linux compatibility layer lacks seccomp filters and Linux namespace isolation. Firefox’s Linux content-process sandbox therefore lacks those controls. A compromised content process would still be subject to the ring-3 boundary and its supported kernel interfaces. The preview has no verified browser sandbox equivalent to Ubuntu Firefox.
- **DMA.** Drivers use kernel-owned buffers, including a low-memory DMA arena. BloodvioletOS does not configure an IOMMU. The arena limits buffer placement and does not confine device DMA.
- **Boot and image trust.** The EFI loader is unsigned. The v0.7.0-dev app archive has structural validation and size checks. The SHA-256 file verifies image bytes against the release digest when obtained from a trusted source. The image and checksum are currently hosted together on GitHub. There is no signed image manifest or Secure Boot trust chain.
- **TLS.** The visible TLS 1.3 regression used a temporary fixture CA. The stock preview image excludes that test CA. Public-site HTTPS and certificate validation against public roots remain unverified.
- **Storage and scheduling.** The exposed disk paths are read-only, and the QEMU regressions recorded zero writes. The kernel currently schedules work on one CPU. The legacy BIOS demonstration build applies a 200-tick watchdog to applications. The UEFI desktop build excludes that watchdog.
