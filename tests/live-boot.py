"""Check Span's live USB menu and RAM-backed session with QEMU and OVMF."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import selectors
import socket
import subprocess
import tempfile
import time


class Guest:
    def __init__(self, process, monitor, serial, log):
        self.process = process
        self.monitor = monitor
        self.serial = serial
        self.log = log
        self.cursor = 0
        self.events = []

    def wait_for(self, text, seconds=12):
        needle = text.encode()
        deadline = time.monotonic() + seconds
        while (position := self.log.find(needle, self.cursor)) < 0:
            if not self.serial.select(max(0, deadline - time.monotonic())):
                raise TimeoutError(text)
            data = os.read(self.process.stdout.fileno(), 4096)
            if not data:
                raise RuntimeError(f"Guest exited before reporting {text!r}")
            self.log.extend(data)
        self.cursor = position + len(needle)

    def qmp(self, name, **args):
        self.monitor.write(json.dumps({"execute": name, "arguments": args}).encode() + b"\n")
        self.monitor.flush()
        while True:
            reply = json.loads(self.monitor.readline())
            if "event" in reply:
                self.events.append(reply)
            elif "error" in reply:
                raise RuntimeError(reply)
            else:
                return reply["return"]

    def key(self, name):
        self.qmp("send-key", keys=[{"type": "qcode", "data": name}])

    def command(self, line):
        self.process.stdin.write((line + "\n").encode())
        self.process.stdin.flush()
        self.wait_for(f"bv> {line}")

    def unplug(self, device):
        self.qmp("device_del", id=device)
        while not any(
            event["event"] == "DEVICE_DELETED" and event["data"].get("device") == device
            for event in self.events
        ):
            self.events.append(json.loads(self.monitor.readline()))

    def halt(self):
        self.command("halt")
        self.wait_for("System halted.")
        assert self.process.wait(5) == 33


def check_disks(guest, names):
    devices = {entry["device"]: entry["stats"] for entry in guest.qmp("query-blockstats")}
    for name in names:
        stats = devices[name]
        if name != "sata":
            assert stats["rd_operations"] > 0, (name, stats)
        for counter in ("wr_operations", "wr_bytes", "failed_wr_operations", "invalid_wr_operations"):
            assert stats.get(counter, 0) == 0, (name, counter, stats)
        print(f"{name}: {stats['rd_operations']} reads, zero writes (QMP)")


def exercise(guest, mode, output):
    guest.wait_for("Enter   Try BloodvioletOS", 35)
    guest.wait_for("Esc     Exit to firmware")
    guest.wait_for("Live mode starts automatically in 5 seconds.")
    if mode == "escape":
        guest.key("esc")
        guest.wait_for("Returning to firmware.")
        guest.wait_for("Aborted")
        assert b"BloodvioletOS desktop ready." not in guest.log
        return
    if mode == "timeout":
        armed = time.monotonic()
        guest.wait_for("Starting BloodvioletOS Live automatically.")
        assert time.monotonic() - armed >= 4, "live session started before the menu timeout"
        guest.wait_for("BloodvioletOS desktop ready.")
        guest.halt()
        return

    guest.qmp("screendump", filename=str(output / "live-menu.ppm"))
    guest.key("ret")
    guest.wait_for("Starting BloodvioletOS Live.")
    guest.wait_for("Input: USB keyboards 1, pointers 0")
    guest.wait_for("BloodvioletOS desktop ready.")
    guest.command("nvme 0 17")
    guest.wait_for("53 50 41 4e 2d 4c 49 56 45 2d 4e 56 4d 45")
    check_disks(guest, ("bootmedia", "sata", "nvme"))
    guest.unplug("liveusb")
    guest.command("cat readme.txt")
    guest.wait_for("This file is stored on the BloodvioletOS boot disk.")
    guest.command("demo")
    for name in ("hello-linux", "hello-windows.exe", "hello-macos", "hello-android.apk"):
        guest.wait_for(f"{name} exited with 0")
    guest.key("f1")
    # Allow xHCI polling and a desktop repaint before capturing Overview.
    time.sleep(0.4)
    guest.qmp("screendump", filename=str(output / "live-desktop.ppm"))
    check_disks(guest, ("sata", "nvme"))
    guest.halt()
    print("The file preview and all four demos worked after unplugging the boot USB.")


def boot(config, mode, output):
    variables = output / f"{mode}-vars.fd"
    variables.write_bytes(config.ovmf_vars.read_bytes())
    disks = {}
    for name in ("sata", "nvme") if mode == "enter" else ():
        disk = output / f"{name}.img"
        with disk.open("wb") as stream:
            stream.truncate(8 << 20)
            stream.seek(17 * 512)
            stream.write(f"SPAN-LIVE-{name.upper()}".encode())
        disks[name] = disk

    def digest(path):
        with path.open("rb") as stream:
            return hashlib.file_digest(stream, "sha256").digest()

    images = (config.image, *disks.values())
    refs = [digest(path) for path in images]
    with tempfile.TemporaryDirectory(prefix="span-live-") as tmp:
        qmp = Path(tmp) / "monitor"
        args = [config.qemu]
        if config.firmware_dir:
            args += ["-L", str(config.firmware_dir)]
        args += [
            "-machine", "q35,accel=tcg,i8042=off", "-m", "512M", "-vga", "std",
            "-display", "none", "-serial", "stdio", "-monitor", "none", "-nic", "none",
            "-qmp", f"unix:{qmp},server=on,wait=off",
            "-drive", f"if=pflash,format=raw,readonly=on,file={config.ovmf_code}",
            "-drive", f"if=pflash,format=raw,file={variables}",
            "-device", "qemu-xhci,id=xhci",
            "-device", "usb-kbd,bus=xhci.0,port=1",
            "-drive", f"if=none,id=bootmedia,format=raw,readonly=on,file={config.image}",
            "-device", "usb-storage,id=liveusb,drive=bootmedia,bus=xhci.0,port=2,bootindex=1",
            "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
        ]
        if disks:
            args += [
                "-drive", f"if=none,id=sata,format=raw,file={disks['sata']}",
                "-device", "ide-hd,bus=ide.0,drive=sata,model=Span live SATA",
                "-drive", f"if=none,id=nvme,format=raw,file={disks['nvme']}",
                "-device", "nvme,drive=nvme,serial=span-live",
            ]
        log = bytearray()
        process = subprocess.Popen(
            args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )
        with process, selectors.DefaultSelector() as serial, socket.socket(socket.AF_UNIX) as client:
            serial.register(process.stdout, selectors.EVENT_READ)
            try:
                deadline = time.monotonic() + 10
                while not qmp.exists() and time.monotonic() < deadline and process.poll() is None:
                    time.sleep(0.05)
                client.settimeout(8)
                client.connect(str(qmp))
                with client.makefile("rwb") as monitor:
                    assert "QMP" in json.loads(monitor.readline())
                    guest = Guest(process, monitor, serial, log)
                    guest.qmp("qmp_capabilities")
                    exercise(guest, mode, output)
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(4)
                    except subprocess.TimeoutExpired:
                        process.kill()
                log.extend(process.stdout.read())
                (output / f"{mode}.log").write_text(log.decode(errors="replace"))
    assert [digest(path) for path in images] == refs
    print(f"Live USB {mode} check passed. Disk image hashes unchanged.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", type=Path)
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--firmware-dir", type=Path)
    parser.add_argument("--ovmf-code", type=Path, default=Path("/usr/share/OVMF/OVMF_CODE_4M.fd"))
    parser.add_argument("--ovmf-vars", type=Path, default=Path("/usr/share/OVMF/OVMF_VARS_4M.fd"))
    parser.add_argument("--output", type=Path, default=Path("build/live-test"))
    config = parser.parse_args()
    output = config.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    for mode in ("enter", "timeout", "escape"):
        boot(config, mode, output)
    print("LIVE USB VERIFICATION PASSED")


if __name__ == "__main__":
    main()
