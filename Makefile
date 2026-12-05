.DEFAULT_GOAL := image

CARGO ?= cargo
RUSTC ?= rustc
OBJCOPY ?= objcopy
QEMU ?= qemu-system-x86_64
QEMU_FLAGS ?=
BUILD := build
CARGO_BUILD := $(BUILD)/cargo
COMPOSITOR_BUILD ?= $(BUILD)/compositor-cargo
RUST_HOST := $(shell $(RUSTC) -vV | sed -n 's/^host: //p')
RUST_LLD ?= $(shell $(RUSTC) --print sysroot)/lib/rustlib/$(RUST_HOST)/bin/rust-lld

LINUX := $(BUILD)/hello-linux
WINDOWS := $(BUILD)/hello-windows.exe
MACOS := $(BUILD)/hello-macos
ANDROID := examples/android/hello-android.apk
PACK := $(CARGO_BUILD)/release/span-pack
KERNEL := $(CARGO_BUILD)/x86_64-unknown-none/release/span-kernel
IMAGE := $(BUILD)/span.img

.PHONY: image run android compositor clean
image: $(IMAGE)

compositor:
	$(CARGO) build --locked --release --manifest-path desktop/compositor/Cargo.toml --target-dir "$(COMPOSITOR_BUILD)"

$(BUILD):
	mkdir -p $@

$(BUILD)/boot.o: boot/boot.rs | $(BUILD)
	$(RUSTC) --crate-type lib --emit=obj -C panic=abort $< -o $@

$(BUILD)/boot.elf: $(BUILD)/boot.o boot/boot.ld
	$(LD) -T boot/boot.ld -o $@ $<

$(BUILD)/boot.bin: $(BUILD)/boot.elf
	$(OBJCOPY) -O binary $< $@

$(KERNEL): Cargo.toml Cargo.lock .cargo/config.toml kernel/Cargo.toml kernel/kernel.ld common/archive.rs $(wildcard kernel/src/*.rs)
	$(CARGO) build --locked --release --target-dir $(CARGO_BUILD) -p span-kernel --target x86_64-unknown-none

$(BUILD)/kernel.bin: $(KERNEL)
	$(OBJCOPY) -O binary $< $@

$(PACK): Cargo.toml Cargo.lock pack/Cargo.toml common/archive.rs $(wildcard pack/src/*.rs)
	$(CARGO) build --locked --release --target-dir $(CARGO_BUILD) -p span-pack

$(BUILD)/linux.o: examples/native/linux.rs | $(BUILD)
	$(RUSTC) --crate-type lib --emit=obj -C panic=abort $< -o $@

$(LINUX): $(BUILD)/linux.o
	$(LD) -nostdlib -static -o $@ $<

$(BUILD)/windows.obj: examples/native/windows.rs | $(BUILD)
	$(RUSTC) --target x86_64-pc-windows-msvc --crate-type lib --emit=obj -C panic=abort $< -o $@

$(BUILD)/kernel32.lib: examples/native/kernel32.def | $(BUILD)
	"$(RUST_LLD)" -flavor link /lib /def:$< /machine:x64 /out:$@

$(WINDOWS): $(BUILD)/windows.obj $(BUILD)/kernel32.lib
	"$(RUST_LLD)" -flavor link /entry:start /subsystem:console /nodefaultlib /fixed /Brepro /out:$@ $^

$(BUILD)/macos.o: examples/native/macos.rs | $(BUILD)
	$(RUSTC) --target x86_64-apple-darwin --crate-type lib --emit=obj -C panic=abort $< -o $@

$(MACOS): $(BUILD)/macos.o
	"$(RUST_LLD)" -flavor darwin -arch x86_64 -platform_version macos 10.13 10.13 -e _start -o $@ $<

$(IMAGE): $(BUILD)/boot.bin $(BUILD)/kernel.bin $(PACK) $(LINUX) $(WINDOWS) $(MACOS) $(ANDROID) examples/readme.txt
	$(PACK) create $(BUILD)/boot.bin $(BUILD)/kernel.bin $@ $(LINUX) $(WINDOWS) $(MACOS) $(ANDROID) examples/readme.txt

run: $(IMAGE)
	env TMPDIR="$(abspath $(BUILD))" $(QEMU) $(QEMU_FLAGS) -machine pc,accel=tcg -m 128M \
	    -display none -monitor none -serial stdio -nic none -no-reboot -snapshot \
	    -drive "file=$(IMAGE),format=raw,if=ide" -device isa-debug-exit,iobase=0xf4,iosize=0x04; \
	status=$$?; test "$$status" -eq 0 || test "$$status" -eq 33

ANDROID_JAR ?= $(ANDROID_HOME)/platforms/android-35/android.jar
AAPT2 ?= aapt2
D8 ?= d8
JAVAC ?= javac
ZIPALIGN ?= zipalign
APKSIGNER ?= apksigner

android: | $(BUILD)
	mkdir -p $(BUILD)/android/class $(BUILD)/android/dex
	$(JAVAC) -source 8 -target 8 -proc:none -cp "$(ANDROID_JAR)" -d $(BUILD)/android/class examples/android/SpanActivity.java
	$(D8) --min-api 16 --lib "$(ANDROID_JAR)" --output $(BUILD)/android/dex $(BUILD)/android/class/org/spanos/demo/SpanActivity.class
	$(AAPT2) link --manifest examples/android/AndroidManifest.xml -I "$(ANDROID_JAR)" -o $(BUILD)/android/unsigned.apk
	cd $(BUILD)/android/dex && zip -q -9 ../unsigned.apk classes.dex
	$(ZIPALIGN) -f 4 $(BUILD)/android/unsigned.apk $(BUILD)/android/aligned.apk
	test -f $(BUILD)/android/demo.jks || keytool -genkeypair -keystore $(BUILD)/android/demo.jks \
	    -storepass android -keypass android -alias span-demo -dname "CN=Span OS Demo" \
	    -keyalg RSA -keysize 2048 -validity 10000
	$(APKSIGNER) sign --ks $(BUILD)/android/demo.jks --ks-pass pass:android --key-pass pass:android \
	    --out $(BUILD)/android/checked.apk $(BUILD)/android/aligned.apk
	$(APKSIGNER) verify $(BUILD)/android/checked.apk
	cp $(BUILD)/android/checked.apk $(ANDROID)

clean:
	rm -rf $(BUILD)

SGDISK ?= sgdisk
MFORMAT ?= mformat
MMD ?= mmd
MCOPY ?= mcopy
LOADER := $(BUILD)/loader-cargo/x86_64-unknown-uefi/release/span-loader.efi
UEFI_KERNEL := $(BUILD)/uefi-cargo/x86_64-unknown-none/release/span-kernel
UEFI_ARCHIVE ?= $(BUILD)/apps.bin
UEFI_IMAGE ?= $(BUILD)/span-desktop.img
# Expand when writing the image, after the archive prerequisite exists.
UEFI_IMAGE_MIB ?= $(shell bytes=$$(stat -c %s "$(UEFI_ARCHIVE)") &&     mib=$$(( (bytes + 1048575) / 1048576 + 32 )) &&     if [ "$$mib" -lt 64 ]; then mib=64; fi && printf '%s' "$$mib")
UEFI_PARTITION_FIRST := 2048
UEFI_PARTITION_SECTORS = $(shell expr $(UEFI_IMAGE_MIB) '*' 2048 - 4096)
UEFI_PARTITION_LAST = $(shell expr $(UEFI_PARTITION_FIRST) + $(UEFI_PARTITION_SECTORS) - 1)
UEFI_PARTITION := $(shell expr $(UEFI_PARTITION_FIRST) '*' 512)

.PHONY: uefi
uefi: $(UEFI_IMAGE)

$(LOADER): .cargo/config.toml boot/uefi/Cargo.toml boot/uefi/Cargo.lock $(wildcard boot/uefi/src/*.rs) common/boot.rs common/archive.rs
	$(CARGO) build --locked --release --manifest-path boot/uefi/Cargo.toml --target x86_64-unknown-uefi --target-dir $(BUILD)/loader-cargo

$(UEFI_KERNEL): Cargo.toml Cargo.lock .cargo/config.toml kernel/Cargo.toml kernel/kernel.ld common/boot.rs common/archive.rs common/desktop_input.rs $(wildcard kernel/src/*.rs) $(wildcard kernel/assets/*)
	$(CARGO) rustc --locked --release -p span-kernel --features desktop --target x86_64-unknown-none \
	    --target-dir $(BUILD)/uefi-cargo -- -C code-model=kernel -C link-arg=--defsym=UEFI_KERNEL=1

$(BUILD)/uefi-kernel.bin: $(UEFI_KERNEL)
	$(OBJCOPY) -O binary $< $@

$(BUILD)/apps.bin: $(IMAGE) $(PACK)
	$(PACK) archive $(IMAGE) $@

$(UEFI_IMAGE): $(LOADER) $(BUILD)/uefi-kernel.bin $(UEFI_ARCHIVE) Makefile
	rm -f "$@.tmp"
	truncate -s $(UEFI_IMAGE_MIB)M "$@.tmp"
	$(SGDISK) --clear --new=1:$(UEFI_PARTITION_FIRST):$(UEFI_PARTITION_LAST) --typecode=1:ef00 --change-name=1:BLOODVIOLET "$@.tmp"
	$(MFORMAT) -i "$@.tmp@@$(UEFI_PARTITION)" -T $(UEFI_PARTITION_SECTORS) -H $(UEFI_PARTITION_FIRST) -F -v BLOODVIOLET ::
	$(MMD) -i "$@.tmp@@$(UEFI_PARTITION)" ::/EFI ::/EFI/BOOT ::/SPAN
	$(MCOPY) -i "$@.tmp@@$(UEFI_PARTITION)" $(LOADER) ::/EFI/BOOT/BOOTX64.EFI
	$(MCOPY) -i "$@.tmp@@$(UEFI_PARTITION)" $(BUILD)/uefi-kernel.bin ::/SPAN/KERNEL.BIN
	$(MCOPY) -i "$@.tmp@@$(UEFI_PARTITION)" $(UEFI_ARCHIVE) ::/SPAN/APPS.BIN
	mv "$@.tmp" "$@"
