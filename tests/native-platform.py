"""Check native glibc startup, local sockets, and IPv4 transport on a disposable image."""
import argparse
import contextlib
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import selectors
import shutil
import socket
import subprocess
import tempfile
from threading import Thread
import time

ROOT = Path(__file__).resolve().parents[1]
MARKER = "Native glibc and shared library ready"
PAGE = b"Span native TCP and HTTP test response.\n"
HOST = "span.fixture.test"
RTC = datetime(2024, 2, 29, 12, 34, 56, tzinfo=timezone.utc)


def command(*args):
    subprocess.run(args, cwd=ROOT, check=True)


def fixture(directory, compiler, port, closed_port):
    kernel_image = ROOT / "build/span.img"
    pack = ROOT / "build/cargo/release/span-pack"
    command("make", "-j4", "uefi")
    library = directory / "libspan-probe++.so"
    source = directory / "probe-lib.c"
    source.write_text("int span_probe(void) { return 1234; }\n")
    command(compiler, "-shared", "-fPIC", "-o", library, source)
    probe = directory / "hello-glibc"
    source = directory / "probe.c"
    source.write_text(
        '#include <errno.h>\n'
        '#include <fcntl.h>\n'
        '#include <stdio.h>\n'
        '#include <stdlib.h>\n'
        '#include <string.h>\n'
        '#include <sys/mman.h>\n'
        '#include <sys/sysinfo.h>\n'
        '#include <unistd.h>\n'
        'extern int span_probe(void);\n'
        'int main(int argc, char **argv) {\n'
        '    if (argc != 3 || strcmp(argv[0], "hello-glibc") || strcmp(argv[1], "--alpha") || strcmp(argv[2], "beta") || argv[3]) return 26;\n'
        '    if (!getenv("HOME") || strcmp(getenv("HOME"), "/home/span")) return 27;\n'
        '    if (span_probe() != 1234) return 10;\n'
        '    volatile unsigned char *heap = malloc(65536);\n'
        '    if (!heap) return 11;\n'
        '    heap[65535] = 12;\n'
        '    if (heap[65535] != 12) return 12;\n'
        '    for (int i = 0; i < 32; i++) {\n'
        '        void *page = mmap(0, 2 * 1024 * 1024, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);\n'
        '        if (page == MAP_FAILED) return 13;\n'
        '        if (mprotect(page, 4096, PROT_READ | PROT_WRITE)) return 14;\n'
        '        volatile unsigned char *bytes = page;\n'
        '        if (bytes[0] != 0) return 15;\n'
        '        bytes[0] = 17;\n'
        '        if (mprotect(page, 4096, PROT_READ | PROT_WRITE | PROT_EXEC) != -1) return 16;\n'
        '        if (mprotect(page, 4096, PROT_READ)) return 17;\n'
        '        if (bytes[0] != 17 || munmap(page, 2 * 1024 * 1024)) return 18;\n'
        '    }\n'
        '    size_t big = 0x7fc00000;\n'
        '    unsigned char *reservation = mmap(0, big, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);\n'
        '    if (reservation == MAP_FAILED) return 19;\n'
        '    unsigned char *last = reservation + big - 4096;\n'
        '    if (mprotect(last, 4096, PROT_READ | PROT_WRITE) || last[0]) return 20;\n'
        '    last[0] = 42;\n'
        '    if (mprotect(reservation, big, PROT_READ) != -1 || errno != ENOMEM || last[0] != 42) return 21;\n'
        '    if (mprotect(last, 4096, PROT_NONE) || mprotect(last, 4096, PROT_READ) || last[0] != 42) return 22;\n'
        '    if (mmap(last, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) != last) return 23;\n'
        '    if (mprotect(last, 4096, PROT_READ) || last[0]) return 24;\n'
        '    if (munmap(reservation, big)) return 25;\n'
        '    void *hint = (void *)0x6006fffff000;\n'
        '    void *reserved = mmap(hint, 8192, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);\n'
        '    if (reserved != hint) return 28;\n'
        '    void *other = mmap(hint, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);\n'
        '    if (other == MAP_FAILED || other == reserved || munmap(other, 8192) || munmap(reserved, 8192)) return 29;\n'
        '    volatile unsigned char *code = mmap(NULL, 4096, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);\n'
        '    if (code == MAP_FAILED) return 30;\n'
        '    const unsigned char bytes[] = {0xb8, 40, 0, 0, 0, 0xc3};\n'
        '    for (size_t i = 0; i < sizeof(bytes); ++i) code[i] = bytes[i];\n'
        '    int (*generated)(void) = (int (*)(void))code;\n'
        '    if (generated() != 40) return 31;\n'
        '    code[1] = 41;\n'
        '    if (generated() != 41 || munmap((void *)code, 4096)) return 32;\n'
        '    int archive = open("/span//apps///readme.txt", O_RDONLY);\n'
        '    if (archive < 0) return 37;\n'
        '    if (mmap(0, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, archive, 0) != MAP_FAILED || errno != EACCES) return 38;\n'
        '    const char *shared = mmap(0, 4096, PROT_READ, MAP_SHARED, archive, 0);\n'
        '    if (shared == MAP_FAILED || close(archive) || strncmp(shared, "This file is stored", 19) || shared[4095]) return 39;\n'
        '    if (mprotect((void *)shared, 4096, PROT_READ | PROT_WRITE) != -1 || errno != EACCES ||\n'
        '        mprotect((void *)shared, 4096, PROT_NONE) || mprotect((void *)shared, 4096, PROT_READ) ||\n'
        '        strncmp(shared, "This file is stored", 19) || munmap((void *)shared, 4096)) return 40;\n'
        '    const size_t mapped_bytes = 1024 * 1024;\n'
        '    int lib = open("/lib/x86_64-linux-gnu/libc.so.6", O_RDONLY);\n'
        '    if (lib < 0) return 41;\n'
        '    unsigned char *one = mmap(NULL, mapped_bytes, PROT_READ, MAP_PRIVATE, lib, 0);\n'
        '    struct sysinfo first_map, second_map;\n'
        '    if (one == MAP_FAILED || one[0] != 0x7f || sysinfo(&first_map)) return 42;\n'
        '    unsigned char *two = mmap(NULL, mapped_bytes, PROT_READ | PROT_WRITE, MAP_PRIVATE, lib, 0);\n'
        '    if (two == MAP_FAILED || sysinfo(&second_map) || close(lib) ||\n'
        '        second_map.freeram + 256 * 1024 < first_map.freeram || memcmp(one, two, mapped_bytes)) return 43;\n'
        '    two[0] = 42;\n'
        '    if (one[0] != 0x7f || mprotect(one, 4096, PROT_READ | PROT_WRITE)) return 44;\n'
        '    one[0] = 21;\n'
        '    if (two[0] != 42 || munmap(one, mapped_bytes) || munmap(two, mapped_bytes)) return 45;\n'
        '    puts("Native archive mappings shared immutable pages and isolated writes");\n'
        '    struct sysinfo memory;\n'
        '    if (sysinfo(&memory) || memory.totalram * memory.mem_unit < 256UL * 1024 * 1024) return 33;\n'
        '    if (memory.totalram * memory.mem_unit > 1024UL * 1024 * 1024) {\n'
        '        size_t length = 400UL * 1024 * 1024;\n'
        '        volatile unsigned char *large = mmap(0, length, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);\n'
        '        if (large == MAP_FAILED || large[0] || large[length - 1]) return 34;\n'
        '        large[0] = 123; large[length - 1] = 45;\n'
        '        if (large[0] != 123 || large[length - 1] != 45 || munmap((void *)large, length)) return 35;\n'
        '        puts("Native Linux mapped 400 MiB");\n'
        '    }\n'
        '    free((void *)heap);\n'
        f'    puts("{MARKER}");\n'
        '    return 0;\n'
        '}\n'
    )
    command(compiler, "-fPIE", "-pie", "-o", probe, source, "-L", directory, "-lspan-probe++")
    tcp_probe = directory / "hello-tcp"
    command(compiler, "-fPIE", "-pie", f"-DTEST_PORT={port}", f"-DCLOSED_PORT={closed_port}",
            "-o", tcp_probe, ROOT / "tests/native-tcp.c")
    local_probe = directory / "hello-local"
    command(compiler, "-fPIE", "-pie", "-o", local_probe, ROOT / "tests/native-local.c")
    thread_probe = directory / "hello-thread"
    command(compiler, "-fPIE", "-pie", "-O2", "-fno-stack-protector", "-o", thread_probe,
            ROOT / "tests/native-thread.c")
    pthread_probe = directory / "hello-pthread"
    command(compiler, "-fPIE", "-pie", "-O2", "-pthread", "-o", pthread_probe, ROOT / "tests/native-pthread.c")
    clock_probe = directory / "hello-clock"
    command(compiler, "-fPIE", "-pie", "-O2", "-pthread", f"-DTEST_EPOCH={int(RTC.timestamp())}",
            "-o", clock_probe, ROOT / "tests/native-clock.c")
    exec_probe = directory / "hello-exec"
    command(compiler, "-fPIE", "-pie", "-O2", "-o", exec_probe, ROOT / "tests/native-exec.c")
    spawn_probe = directory / "hello-spawn"
    command(compiler, "-fPIE", "-pie", "-O2", "-o", spawn_probe, ROOT / "tests/native-spawn.c")
    fork_probe = directory / "hello-fork"
    command(compiler, "-fPIE", "-pie", "-O2", "-pthread", "-o", fork_probe, ROOT / "tests/native-fork.c")
    system = []
    for name in ("ld-linux-x86-64.so.2", "libc.so.6"):
        reported = subprocess.check_output([compiler, f"-print-file-name={name}"], text=True).strip()
        source = Path(reported)
        if not source.is_file():
            raise RuntimeError(f"Cannot locate x86-64 glibc file {name!r}")
        output = directory / name
        shutil.copyfile(source, output)
        system.append(output)
    base = directory / "base.img"
    archive = directory / "apps.bin"
    image = directory / "linux.img"
    command(pack, "bundle", kernel_image, base, probe, tcp_probe, local_probe, thread_probe, pthread_probe,
            clock_probe, exec_probe, spawn_probe, fork_probe, library, *system)
    command(pack, "archive", base, archive, f"@browser/resource.txt={library}")
    command("make", "uefi", f"UEFI_ARCHIVE={archive}", f"UEFI_IMAGE={image}")
    return image


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.server.requests.append((self.path, self.headers.get("Host")))
        data = PAGE + b"A" * 9000 if self.path == "/by-ip" else PAGE
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def answer_dns(sock, observed):
    question = b"\x04span\x07fixture\x04test\x00\x00\x01\x00\x01"
    while True:
        query, peer = sock.recvfrom(4096)
        if query == b"span-udp":
            sock.sendto(query, peer)
        if len(query) >= 12 and query[12:12 + len(question)] == question:
            answer = bytes.fromhex("c00c 0001 0001 0000003c 0004 0a000202")
            header = query[:2] + bytes.fromhex("8180 0001 0001 0000 0000")
            sock.sendto(header + question + answer, peer)
            observed.append(HOST)


def boot(config, directory, image, port):
    variables = directory / "vars.fd"
    shutil.copyfile(config.ovmf_vars, variables)
    args = [config.qemu]
    if config.firmware_dir:
        args += ["-L", str(config.firmware_dir)]
    machine = "q35,accel=tcg"
    if config.high_memory:
        machine += ",max-ram-below-4g=1G"
    args += [
        "-machine", machine, "-cpu", "max",
        "-m", "1792M" if config.high_memory else "512M", "-vga", "std",
        "-rtc", f"base={RTC.replace(tzinfo=None).isoformat()},clock=vm",
        "-display", "none", "-serial", "stdio", "-monitor", "none", "-nic", "none",
        "-snapshot", "-no-reboot",
        "-drive", f"if=pflash,format=raw,readonly=on,file={config.ovmf_code}",
        "-drive", f"if=pflash,format=raw,file={variables}",
        "-drive", f"if=virtio,format=raw,file={image}",
        "-netdev", "user,id=local", "-device", "rtl8139,netdev=local",
        "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
    ]
    with subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT) as guest, selectors.DefaultSelector() as selector:
        selector.register(guest.stdout, selectors.EVENT_READ)
        log = bytearray()
        cursor = 0

        def wait_for(message, timeout=12):
            nonlocal cursor
            needle = message.encode() if isinstance(message, str) else message
            deadline = time.monotonic() + timeout
            while (position := log.find(needle, cursor)) < 0:
                if not selector.select(max(0, deadline - time.monotonic())):
                    raise TimeoutError(message)
                received = os.read(guest.stdout.fileno(), 4096)
                if not received:
                    raise RuntimeError(f"Guest stopped before {message!r}")
                log.extend(received)
            cursor = position + len(needle)

        def send(line):
            guest.stdin.write((line + "\n").encode())
            guest.stdin.flush()
            wait_for(f"bv> {line}")

        try:
            wait_for("BloodvioletOS desktop ready.", 40)
            for _ in range(2):
                send("run hello-glibc -- --alpha beta")
                if config.high_memory:
                    wait_for("Native Linux mapped 400 MiB")
                wait_for(MARKER)
                wait_for("hello-glibc exited with 0")
                send("run hello-local")
                wait_for("Native Unix socket pairs completed IPC")
                wait_for("hello-local exited with 0")
                send("run hello-thread")
                wait_for("Native Linux threads resumed with isolated TLS and registers")
                wait_for("hello-thread exited with 0")
                send("run hello-pthread")
                wait_for("Native pthread create, mutex, condition, and join passed")
                wait_for("hello-pthread exited with 0")
                send("run hello-clock")
                wait_for("Native clocks, futex deadlines, timed conditions, and sleep passed")
                wait_for("hello-clock exited with 0")
                send("run hello-exec")
                wait_for("Native execve replaced the image and preserved only inherited descriptors")
                wait_for("hello-exec exited with 0")
                send("run hello-spawn")
                wait_for("Native posix_spawn, inherited IPC, and waitpid passed")
                wait_for("hello-spawn exited with 0")
                send("run hello-fork")
                wait_for("Native fork preserved copy-on-write, shared frames, TID stores, and nested waits")
                wait_for("hello-fork exited with 0")
            send(f"fetch http://10.0.2.2:{port}/by-ip")
            wait_for("DHCP IPv4 10.0.2.15/24")
            wait_for("HTTP 200")
            wait_for(PAGE.rstrip())
            wait_for("HTTP preview truncated")
            for _ in range(2):
                send("run hello-tcp")
                wait_for("Native glibc sockets completed HTTP")
                wait_for("hello-tcp exited with 0")
            if config.dns:
                send("ip 10.0.2.15/24 10.0.2.2 10.0.2.2")
                wait_for("Static IPv4 10.0.2.15")
                send(f"fetch http://{HOST}:{port}/by-name")
                wait_for("HTTP 200")
                wait_for(PAGE.rstrip())
                send(f"run hello-tcp -- {HOST}")
                wait_for("Native UDP verified unconnected and connected I/O")
                wait_for("Native UDP reported ICMP port unreachable")
                wait_for("Native glibc resolved the DNS fixture")
                wait_for("hello-tcp exited with 0")
            send("halt")
            wait_for("System halted.")
            assert guest.wait(5) == 33
        finally:
            if guest.poll() is None:
                guest.kill()
            print(log.decode(errors="replace"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", default="gcc")
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--firmware-dir", type=Path)
    parser.add_argument("--ovmf-code", type=Path, default=Path("/usr/share/OVMF/OVMF_CODE_4M.fd"))
    parser.add_argument("--ovmf-vars", type=Path, default=Path("/usr/share/OVMF/OVMF_VARS_4M.fd"))
    parser.add_argument("--high-memory", action="store_true", help="place part of guest RAM above 4 GiB")
    parser.add_argument("--dns", action="store_true", help="also test DNS using free loopback UDP port 53")
    config = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="span-native-") as name, contextlib.ExitStack() as stack:
        directory = Path(name)
        server = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), Handler))
        server.requests = []
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        stack.callback(server.shutdown)
        observed = []
        if config.dns:
            dns = stack.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
            dns.bind(("127.0.0.1", 53))
            Thread(target=answer_dns, args=(dns, observed), daemon=True).start()
        port = server.server_port
        closed = stack.enter_context(socket.socket(socket.AF_INET, socket.SOCK_STREAM))
        closed.bind(("127.0.0.1", 0))
        image = fixture(directory, config.compiler, port, closed.getsockname()[1])
        boot(config, directory, image, port)
        requests = [("/by-ip", f"10.0.2.2:{port}")]
        requests.extend([("/native-http", "span-app")] * 4)
        if config.dns:
            requests.append(("/by-name", f"{HOST}:{port}"))
            assert observed == [HOST, HOST], observed
        assert server.requests == requests, server.requests
    print("NATIVE PLATFORM VERIFICATION PASSED")


if __name__ == "__main__":
    main()
