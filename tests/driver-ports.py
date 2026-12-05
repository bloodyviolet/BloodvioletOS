"""Exercise Span disk, FAT32, USB, Ethernet and HD Audio under QEMU."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import selectors
import shutil
import socket
import struct
import subprocess
import tempfile
import time
import wave


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def show_log(log, output):
    cleaned = log.decode(errors="replace").replace("\r\n", "\n")
    (output / "serial.log").write_text(cleaned)
    print(cleaned, end="")


def verify_disk_counters(path, names):
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(5)
        client.connect(str(path))
        with client.makefile("rwb") as stream:
            assert "QMP" in json.loads(stream.readline())
            for command in ("qmp_capabilities", "query-blockstats"):
                stream.write(json.dumps({"execute": command}).encode() + b"\n")
                stream.flush()
                while True:
                    response = json.loads(stream.readline())
                    if "error" in response:
                        raise RuntimeError(response)
                    if "return" in response:
                        stats = response["return"]
                        break
    disks = {entry["device"]: entry["stats"] for entry in stats}
    for name in names:
        disk = disks[name]
        assert disk["wr_operations"] == 0 and disk["wr_bytes"] == 0, disk
        assert disk["rd_operations"] > 0 and disk["rd_bytes"] > 0, disk
        print(f"{name}: {disk['rd_operations']} reads, {disk['wr_operations']} writes (QMP)")


def check_sata_audio(send, wait_for):
    wait_for("Span SATA boot test")
    wait_for("Span SATA 512e test")
    wait_for("analog PCM ready")
    wait_for("SATA 1: Span SATA 512e test", start=send("disks"))
    start = send("sata 0 1")
    wait_for("SATA 0 LBA 1: 512 bytes", start=start)
    wait_for("0000  45 46 49 20 50 41 52 54", start=start)
    wait_for("0070 ", start=start)
    start = send("sata 1 37")
    wait_for("SATA 1 LBA 37: 512 bytes", start=start)
    wait_for("0000  53 50 41 4e 2d 35 31 32 45 2d 44 4d 41 2d 52 45", start=start)
    wait_for("0070 ", start=start)
    start = send("sata 1 16384")
    wait_for("Error: SATA sector is outside the drive", start=start)
    start = send("sata 0 0")
    wait_for("SATA 0 LBA 0: 512 bytes", start=start)
    wait_for("0070 ", start=start)
    wait_for("HD Audio test tone completed.", start=send("sound"))
    time.sleep(0.25)
    wait_for("HD Audio test tone completed.", start=send("sound"))


def check_fat(send, wait_for):
    wait_for("APPS.BIN", start=send("fat ls sata 0 1 /SPAN"))
    for kind in ("sata 1", "nvme 0", "usb 0", "usb 1", "usb 2"):
        partition = 0 if kind == "usb 2" else 1
        target = f"{kind} {partition}"
        wait_for("Long Test Page.txt", start=send(f"fat ls {target} /apps/tools"))
        start = send(f"fat cat {target} /APPS/TOOLS/long test page.txt")
        wait_for("SPAN FAT first sector", start=start)
        wait_for("SPAN FAT second sector", start=start)

    start = send("fat run usb 0 1 /APPS/TOOLS/Linux Demo")
    wait_for("Hello from a Linux ELF process.", start=start)
    wait_for("Linux Demo exited with 0", start=start)
    start = send("fat run nvme 0 1 /APPS/TOOLS/hello-windows.exe")
    wait_for("Hello from a Windows PE process.", start=start)
    wait_for("hello-windows.exe exited with 0", start=start)
    start = send("fat run sata 1 1 /APPS/TOOLS/hello-macos")
    wait_for("Hello from a macOS Mach-O process.", start=start)
    wait_for("hello-macos exited with 0", start=start)
    wait_for("FAT run requires a supported native executable",
             start=send("fat run usb 0 1 /APPS/TOOLS/Long Test Page.txt"))
    wait_for("FAT path not found", start=send("fat cat usb 0 1 /APPS/missing.txt"))
    wait_for("GPT partition slot is empty", start=send("fat ls usb 0 2 /"))
    wait_for("GPT header checksum mismatch", start=send("fat ls nvme 1 1 /"))


def boot(args, qmp, output, exercise, disk_names):
    child = subprocess.Popen(
        args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
    )
    log = bytearray()
    with child, selectors.DefaultSelector() as selector:
        selector.register(child.stdout, selectors.EVENT_READ)

        def wait_for(text, seconds=10, start=0):
            deadline = time.monotonic() + seconds
            marker = text.encode()
            while marker not in log[start:]:
                if not selector.select(max(0, deadline - time.monotonic())):
                    raise TimeoutError(text)
                data = os.read(child.stdout.fileno(), 4096)
                if not data:
                    raise RuntimeError(f"Guest exited before reporting {text!r}")
                log.extend(data)

        def send(line):
            start = len(log)
            child.stdin.write((line + "\n").encode())
            child.stdin.flush()
            return start

        try:
            wait_for("BloodvioletOS desktop ready.", 35)
            exercise(send, wait_for)
            start = send("demo")
            for name in ("hello-linux", "hello-windows.exe", "hello-macos", "hello-android.apk"):
                wait_for(f"{name} exited with 0", start=start)
            verify_disk_counters(qmp, disk_names)
            wait_for("System halted.", start=send("halt"))
            assert child.wait(5) == 33
        finally:
            if child.poll() is None:
                child.kill()
            show_log(log, output)


def sector(send, wait_for, command, expected_status, prefix=None):
    start = send(command)
    wait_for(expected_status, start=start)
    if prefix:
        wait_for(f"0000  {prefix}", start=start)
    wait_for("0070 ", start=start)


def check_usb_nvme_ethernet(send, wait_for):
    wait_for("route 0x00011:")
    wait_for("Input: USB keyboards 1, pointers 1")
    wait_for("RTL8139 C+ DMA ready")
    start = send("help")
    wait_for("Run the read-only Intel Arc B580 probe", start=start)
    start = send("arc")
    wait_for("Intel Arc B580 not detected (8086:e20b).", start=start)
    wait_for("USB 1:", start=send("disks"))
    gpt = "45 46 49 20 50 41 52 54"
    nested = "53 50 41 4e 2d 4e 45 53 54 45 44 2d 55 53 42"
    sector(send, wait_for, "usb 0 1", "USB 0 LBA 1: 512 bytes", gpt)
    wait_for("USB sector is outside the drive", start=send("usb 1 16384"))
    wait_for("NVMe sector is outside the drive", start=send("nvme 0 131072"))
    # More transfers than the hardware queues can hold, so wraps are exercised.
    for _ in range(66):
        sector(send, wait_for, "usb 1 33", "USB 1 LBA 33: 512 bytes", nested)
    for _ in range(35):
        sector(send, wait_for, "nvme 0 1", "NVMe 0 LBA 1: 512 bytes", gpt)
    print("Repeated reads passed across USB and NVMe queue wraparound.")
    wait_for("set a static IPv4 address", start=send("ping 10.0.2.2"))
    wait_for("Static IPv4 10.0.2.15", start=send("ip 10.0.2.15"))
    wait_for("expected a unicast IPv4 address", start=send("ip 224.0.0.1"))
    for _ in range(18):
        wait_for("ICMP reply from 10.0.2.2", start=send("ping 10.0.2.2"))


def verify_packets(path):
    trace = path.read_bytes()
    order = {b"\xd4\xc3\xb2\xa1": "<", b"\xa1\xb2\xc3\xd4": ">"}[trace[:4]]
    assert struct.unpack_from(order + "I", trace, 20)[0] == 1, "expected Ethernet PCAP"
    pos = 24
    arp = set()
    request = set()
    response = set()
    while pos < len(trace):
        _, _, size, _ = struct.unpack_from(order + "4I", trace, pos)
        pos += 16
        frame = trace[pos:pos + size]
        assert len(frame) == size
        pos += size
        if frame[12:14] == b"\x08\x06" and len(frame) >= 42:
            arp.add(frame[20:22])
        elif frame[12:14] == b"\x08\x00" and len(frame) >= 42 and frame[23] == 1:
            header = 14 + (frame[14] & 15) * 4
            if frame[header:header + 2] == b"\x08\x00":
                request.add(frame[header + 6:header + 8])
            elif frame[header:header + 2] == b"\x00\x00":
                response.add(frame[header + 6:header + 8])
    assert arp == {b"\x00\x01", b"\x00\x02"}
    assert len(request & response) == 18
    print("Ethernet capture contains ARP exchange and 18 matched ICMP echo requests and replies.")


def sata_audio_devices(image, disk, capture):
    with disk.open("wb") as sample:
        sample.truncate(8 * 1024 * 1024)
        sample.seek(510)
        sample.write(bytes([0x55, 0xaa]))
        sample.seek(37 * 512)
        sample.write(b"SPAN-512E-DMA-READ")
    return [
        "-drive", f"if=none,id=system,format=raw,file={image}",
        "-device", "ide-hd,bus=ide.0,drive=system,model=Span SATA boot test,bootindex=1",
        "-drive", f"if=none,id=sample,format=raw,file={disk}",
        "-device", "ide-hd,bus=ide.1,drive=sample,model=Span SATA 512e test,"
        "logical_block_size=512,physical_block_size=4096",
        "-audiodev", f"wav,id=span_sound,path={capture},out.frequency=48000",
        "-device", "intel-hda", "-device", "hda-output,audiodev=span_sound",
    ]


def usb_nvme_ethernet_devices(image, disk, capture):
    with disk.open("wb") as sample:
        sample.truncate(8 * 1024 * 1024)
        sample.seek(33 * 512)
        sample.write(b"SPAN-NESTED-USB")
    return [
        "-device", "qemu-xhci,id=xhci",
        "-device", "usb-hub,bus=xhci.0,port=1",
        "-device", "usb-hub,bus=xhci.0,port=1.1",
        "-device", "usb-kbd,bus=xhci.0,port=1.2",
        "-device", "usb-mouse,bus=xhci.0,port=1.3",
        "-drive", f"if=none,id=system,format=raw,file={image}",
        "-device", "usb-storage,bus=xhci.0,port=2,drive=system,bootindex=1",
        "-drive", f"if=none,id=sample,format=raw,file={disk}",
        "-device", "usb-storage,bus=xhci.0,port=1.1.1,drive=sample",
        "-drive", f"if=none,id=nvmedisk,format=raw,file={image}",
        "-device", "nvme,drive=nvmedisk,serial=span-nvme-test",
        "-netdev", "user,id=isolated,restrict=on",
        "-device", "rtl8139,netdev=isolated",
        "-object", f"filter-dump,id=wire,netdev=isolated,file={capture}",
    ]


def fat_devices(image, disk, samples):
    first, last = 2048, 129023
    with disk.open("wb") as sample:
        sample.truncate(64 << 20)
    subprocess.run(["sgdisk", "--clear", f"--new=1:{first}:{last}", "--typecode=1:0700",
                    str(disk)], check=True, stdout=subprocess.DEVNULL)
    offset = first * 512
    fat = f"{disk}@@{offset}"
    subprocess.run(["mformat", "-i", fat, "-T", str(last - first + 1),
                    "-H", str(first), "-F", "-v", "SPAN_TEST", "::"], check=True)
    subprocess.run(["mmd", "-i", fat, "::/APPS", "::/APPS/TOOLS"], check=True)
    text = disk.with_name("Long Test Page.txt")
    text.write_bytes(b"SPAN FAT first sector\n".ljust(512, b" ") + b"\nSPAN FAT second sector\n")
    sources = [(text, text.name), (samples / "hello-linux", "Linux Demo"),
               (samples / "hello-windows.exe", "hello-windows.exe"),
               (samples / "hello-macos", "hello-macos")]
    for source, dest in sources:
        subprocess.run(["mcopy", "-i", fat, str(source), f"::/APPS/TOOLS/{dest}"], check=True)

    bad = disk.with_name("bad-gpt.img")
    shutil.copyfile(disk, bad)
    with bad.open("r+b") as sample:
        sample.seek(512 + 16)
        old = sample.read(1)
        sample.seek(512 + 16)
        sample.write(bytes([old[0] ^ 1]))

    mbr = disk.with_name("mbr.img")
    shutil.copyfile(disk, mbr)
    with mbr.open("r+b") as sample:
        header = bytearray(1024)
        struct.pack_into("<B3xB3xII", header, 446, 0x80, 0x0C, first, last - first + 1)
        header[510:512] = b"\x55\xaa"
        sample.write(header)

    whole = disk.with_name("whole-fat.img")
    with disk.open("rb") as source, whole.open("wb") as destination:
        source.seek(offset)
        destination.write(source.read((last - first + 1) * 512))
        destination.seek(28)
        destination.write(bytes(4))
    return [
        "-drive", f"if=none,id=system,format=raw,file={image}",
        "-device", "ide-hd,bus=ide.0,drive=system,bootindex=1",
        "-drive", f"if=none,id=satafat,format=raw,file={disk}",
        "-device", "ide-hd,bus=ide.1,drive=satafat",
        "-drive", f"if=none,id=nvmefat,format=raw,file={disk}",
        "-device", "nvme,addr=07.0,drive=nvmefat,serial=span-fat",
        "-drive", f"if=none,id=nvmebad,format=raw,file={bad}",
        "-device", "nvme,addr=08.0,drive=nvmebad,serial=span-bad",
        "-device", "qemu-xhci,id=xhci",
        "-drive", f"if=none,id=usbfat,format=raw,file={disk}",
        "-device", "usb-storage,bus=xhci.0,port=1,drive=usbfat",
        "-drive", f"if=none,id=usbmbr,format=raw,file={mbr}",
        "-device", "usb-storage,bus=xhci.0,port=2,drive=usbmbr",
        "-drive", f"if=none,id=usbwhole,format=raw,file={whole}",
        "-device", "usb-storage,bus=xhci.0,port=3,drive=usbwhole",
    ], (bad, mbr, whole)


def verify_sound(capture):
    with wave.open(str(capture), "rb") as wav:
        assert (wav.getframerate(), wav.getsampwidth(), wav.getnchannels()) == (48000, 2, 2)
        frames = wav.readframes(wav.getnframes())
    samples = [sample for (sample,) in struct.iter_unpack("<h", frames)]
    nonzero = sum(abs(sample) > 100 for sample in samples)
    assert nonzero > 2000, (nonzero, len(samples))
    print(
        f"HDA recording: 48 kHz stereo PCM, {len(samples) // 2} captured frames, "
        f"{nonzero} non-silent samples, peak {max(map(abs, samples))}."
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", type=Path)
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--firmware-dir", type=Path)
    parser.add_argument("--ovmf-code", type=Path, default=Path("/usr/share/OVMF/OVMF_CODE_4M.fd"))
    parser.add_argument("--ovmf-vars", type=Path, default=Path("/usr/share/OVMF/OVMF_VARS_4M.fd"))
    parser.add_argument("--output", type=Path, default=Path("build/driver-test"))
    parser.add_argument("--suite", choices=("sata-audio", "io", "fat"), default="sata-audio")
    parser.add_argument("--native-samples", type=Path, default=Path("build"))
    config = parser.parse_args()
    image = config.image.resolve()
    output = config.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    variables = output / "OVMF_VARS.fd"
    variables.write_bytes(config.ovmf_vars.read_bytes())
    disk = output / "sample.img"
    machine = "q35,accel=tcg"
    extras = ()
    capture = None
    verify_capture = None
    if config.suite == "io":
        capture = output / "wire.pcap"
        devices = usb_nvme_ethernet_devices(image, disk, capture)
        exercise = check_usb_nvme_ethernet
        verify_capture = verify_packets
        disk_names = ("system", "sample", "nvmedisk")
        machine += ",i8042=off"
    elif config.suite == "fat":
        devices, extras = fat_devices(image, disk, config.native_samples.resolve())
        exercise = check_fat
        disk_names = ("system", "satafat", "nvmefat", "nvmebad", "usbfat", "usbmbr", "usbwhole")
    else:
        capture = output / "sound-test.wav"
        devices = sata_audio_devices(image, disk, capture)
        exercise = check_sata_audio
        verify_capture = verify_sound
        disk_names = ("system", "sample")
    if capture is not None:
        capture.unlink(missing_ok=True)
    original = {path: sha256(path) for path in (image, disk, *extras)}
    with tempfile.TemporaryDirectory(prefix="span-qmp-") as tmp:
        qmp = Path(tmp) / "monitor"
        args = [config.qemu]
        if config.firmware_dir:
            args += ["-L", str(config.firmware_dir)]
        args += [
            "-machine", machine, "-m", "512M", "-vga", "std", "-display", "none",
            "-serial", "stdio", "-monitor", "none", "-qmp", f"unix:{qmp},server=on,wait=off",
            "-nic", "none", "-no-reboot", "-snapshot",
            "-drive", f"if=pflash,format=raw,readonly=on,file={config.ovmf_code}",
            "-drive", f"if=pflash,format=raw,file={variables}",
            *devices,
            "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
        ]
        boot(args, qmp, output, exercise, disk_names)
    assert original == {path: sha256(path) for path in original}
    print("Backing disk SHA256 hashes unchanged.")
    if verify_capture is not None:
        verify_capture(capture)
    print("DRIVER PORT VERIFICATION PASSED")


if __name__ == "__main__":
    main()
