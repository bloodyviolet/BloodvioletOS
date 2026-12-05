"""Verify the Arc probe against a synthetic PCI endpoint using QEMU x-pci-proxy-dev."""
import argparse
import os
from pathlib import Path
import selectors
import socket
import struct
import subprocess
import tempfile
from threading import Thread
import time


# QEMU 10 MPQemuMsg on Linux x86-64. The test endpoint models PCI configuration,
# two BAR sizes and three identification registers. It never maps guest RAM.
HEADER = struct.Struct("<i4xQ")
SYNC_RAM, REPLY, CONFIG_WRITE, CONFIG_READ, BAR_WRITE, BAR_READ, IRQFD, RESET = range(8)
GMD_ID, MEDIA_GMD_ID, DISPLAY_GMD_ID = 0xD8C, 0x380D8C, 0x510A0
IDENTIFICATION_REGISTERS = (GMD_ID, MEDIA_GMD_ID, DISPLAY_GMD_ID)


class Endpoint:
    def __init__(self):
        self.config = bytearray(256)
        struct.pack_into("<III", self.config, 0, 0xE20B8086, 0x00100002, 0x03800002)
        self.config[0x34] = 0x50
        self.config[0x50:0x54] = bytes([1, 0, 3, 0])
        self.config[0x18] = 8
        self.bars = {0x10: (16 << 20, 0), 0x18: (64 << 20, 8)}
        self.values = {GMD_ID: 0x05004003, MEDIA_GMD_ID: 0x05000004, DISPLAY_GMD_ID: 0x03804002}
        self.accesses = []

    def write_config(self, offset, value, count):
        self.config[offset:offset + count] = value.to_bytes(count, "little")

    def read_config(self, offset, count):
        return int.from_bytes(self.config[offset:offset + count], "little")

    def reply(self, operation, payload):
        if operation == RESET:
            return b""
        value = 0
        if operation in (CONFIG_READ, CONFIG_WRITE):
            offset, data, count = struct.unpack("<IIi", payload)
            if operation == CONFIG_READ:
                value = self.read_config(offset, count)
            else:
                self.accesses.append(("config write", offset, count))
                if offset in self.bars and count == 4:
                    size, flags = self.bars[offset]
                    self.write_config(offset, (data & -size) | flags, count)
                elif offset in (4, 0x52, 0x54):
                    self.write_config(offset, data & ((1 << (count * 8)) - 1), count)
        elif operation in (BAR_READ, BAR_WRITE):
            address, _, count, memory = struct.unpack("<QQI?3x", payload)
            assert memory
            offset = address - self.read_config(0x10, 4)
            self.accesses.append(("read" if operation == BAR_READ else "write", offset, count))
            value = self.values.get(offset, 0)
        else:
            raise RuntimeError(f"Unknown proxy message {operation}")
        return struct.pack("<Q", value)

    def serve(self, connection):
        # recv discards ancillary file descriptors. Only the byte payload is used.
        with connection, connection.makefile("rb") as stream:
            while header := stream.read(HEADER.size):
                operation, size = HEADER.unpack(header)
                payload = stream.read(size)
                if operation in (SYNC_RAM, IRQFD):
                    continue
                reply = self.reply(operation, payload)
                connection.sendall(HEADER.pack(REPLY, len(reply)) + reply)


def exercise(endpoint, command, wait_for):
    def probe(*messages, reads=()):
        endpoint.accesses.clear()
        command("arc")
        for message in messages:
            wait_for(message)
        assert endpoint.accesses == [("read", offset, 4) for offset in reads], endpoint.accesses

    command("arc")
    wait_for("BAR0 registers: ")
    wait_for(", 16 MiB")
    wait_for(", 64 MiB")
    wait_for("Graphics IP: Xe2 HPG 20.01 step 3")
    wait_for("Media IP: Xe2 LPM 20.00 step 4")
    wait_for("Display IP: Xe2 HPD 14.01 step 2")
    wait_for("Display: UEFI framebuffer")
    expected_reads = [("read", offset, 4) for offset in IDENTIFICATION_REGISTERS]
    assert endpoint.accesses == expected_reads, endpoint.accesses
    probe("Display: UEFI framebuffer", reads=IDENTIFICATION_REGISTERS)

    command_register = endpoint.read_config(4, 2)
    endpoint.write_config(4, command_register & ~2, 2)
    probe("Arc register reads require active PCI memory decode and D0")
    endpoint.write_config(4, command_register, 2)

    endpoint.write_config(0x54, 3, 2)
    probe("Arc register reads require active PCI memory decode and D0")
    endpoint.write_config(0x54, 0, 2)

    bar0 = endpoint.read_config(0x10, 4)
    endpoint.write_config(0x10, bar0 + (16 << 20), 4)
    probe("Arc BAR0 does not cover the identification registers")
    endpoint.write_config(0x10, bar0, 4)

    endpoint.values[GMD_ID] = 0xFFFFFFFF
    probe("Arc graphics IP did not report a recognized Xe2 HPG version", reads=(GMD_ID,))
    endpoint.values[GMD_ID] = 0x05004003
    endpoint.values[MEDIA_GMD_ID] = 0xFFFFFFFF
    endpoint.values[DISPLAY_GMD_ID] = 0
    probe(
        "Media IP unavailable (GMD_ID 0xffffffff)",
        "Display IP unavailable (GMD_ID 0x00000000)",
        "Display: UEFI framebuffer",
        reads=IDENTIFICATION_REGISTERS,
    )
    print("PCI configuration and MMIO writes after boot: 0")


def run(config, variables):
    endpoint = Endpoint()
    connection, proxy_fd = socket.socketpair()
    thread = Thread(target=endpoint.serve, args=(connection,), daemon=True)
    thread.start()
    args = [config.qemu]
    if config.firmware_dir:
        args += ["-L", str(config.firmware_dir)]
    args += [
        "-machine", f"pc,accel={config.accel},memory-backend=mem", "-m", "512M",
        "-object", "memory-backend-memfd,id=mem,size=512M,share=on",
        "-vga", "std", "-display", "none", "-serial", "stdio", "-monitor", "none",
        "-nic", "none", "-snapshot", "-no-reboot",
        "-drive", f"if=pflash,format=raw,readonly=on,file={config.ovmf_code}",
        "-drive", f"if=pflash,format=raw,file={variables}",
        "-drive", f"if=virtio,format=raw,file={config.image}",
        "-device", f"x-pci-proxy-dev,fd={proxy_fd.fileno()},addr=08",
        "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
    ]
    log = bytearray()
    with proxy_fd:
        guest = subprocess.Popen(
            args, pass_fds=[proxy_fd.fileno()], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )
    cursor = 0
    with guest, selectors.DefaultSelector() as selector:
        selector.register(guest.stdout, selectors.EVENT_READ)

        def wait_for(marker, timeout=10):
            nonlocal cursor
            needle = marker.encode()
            deadline = time.monotonic() + timeout
            while (position := log.find(needle, cursor)) < 0:
                if not selector.select(max(0, deadline - time.monotonic())):
                    raise TimeoutError(marker)
                data = os.read(guest.stdout.fileno(), 4096)
                if not data:
                    raise RuntimeError(f"QEMU exited before reporting {marker!r}")
                log.extend(data)
            cursor = position + len(needle)

        def command(line):
            guest.stdin.write((line + "\n").encode())
            guest.stdin.flush()
            wait_for(f"bv> {line}")

        try:
            wait_for("BloodvioletOS desktop ready.", 35)
            assert all(kind == "config write" for kind, _, _ in endpoint.accesses)
            endpoint.accesses.clear()
            exercise(endpoint, command, wait_for)
            command("demo")
            for name in ("hello-linux", "hello-windows.exe", "hello-macos", "hello-android.apk"):
                wait_for(f"{name} exited with 0")
            command("halt")
            wait_for("System halted.")
            assert guest.wait(5) == 33
        finally:
            if guest.poll() is None:
                guest.kill()
            print(log.decode(errors="replace").replace("\r\n", "\n").rstrip("\n"))
    thread.join(5)
    assert not thread.is_alive()
    print("SYNTHETIC ARC PCI VERIFICATION PASSED")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", type=Path)
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--accel", choices=("kvm", "tcg"), default="kvm")
    parser.add_argument("--firmware-dir", type=Path)
    parser.add_argument("--ovmf-code", type=Path, default=Path("/usr/share/OVMF/OVMF_CODE_4M.fd"))
    parser.add_argument("--ovmf-vars", type=Path, default=Path("/usr/share/OVMF/OVMF_VARS_4M.fd"))
    config = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="span-arc-") as tmp:
        variables = Path(tmp) / "OVMF_VARS.fd"
        variables.write_bytes(config.ovmf_vars.read_bytes())
        run(config, variables)


if __name__ == "__main__":
    main()
