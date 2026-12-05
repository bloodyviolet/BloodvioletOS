"""Reproduce the exact QEMU fixture for the polling-only Arc proxy test."""
import argparse
import hashlib
from pathlib import Path
import sys

ORIGINAL_SHA256 = "d3c1a558ad220e77a4412048c8d96b44f8c2b41c7ad2a4ecfe522a4b122fe067"
FIXTURE_SHA256 = "3193405389d88c53744601a888616c381573d5055b79e16f5abe19fd97b75b2a"
PATCHES = ((9622388, bytes.fromhex("41b801")), (9622564, bytes.fromhex("89d145")))
RETURN_ZERO = bytes.fromhex("31c0c3")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("original", type=Path)
    parser.add_argument("output", help="new executable path or - for standard output")
    args = parser.parse_args()
    image = bytearray(args.original.read_bytes())
    if hashlib.sha256(image).hexdigest() != ORIGINAL_SHA256:
        parser.error("expected the exact Debian amd64 QEMU binary documented in DRIVER-PORTS.md")
    # Disable IRQFD registration and removal. The fixture never signals INTx.
    for offset, expected in PATCHES:
        end = offset + len(expected)
        if image[offset:end] != expected:
            parser.error("unexpected instruction bytes in the original QEMU binary")
        image[offset:end] = RETURN_ZERO
    if hashlib.sha256(image).hexdigest() != FIXTURE_SHA256:
        parser.error("unexpected modified QEMU digest")
    if args.output == "-":
        sys.stdout.buffer.write(image)
        return
    output = Path(args.output)
    with output.open("xb") as target:
        target.write(image)
    output.chmod(0o755)


if __name__ == "__main__":
    main()
