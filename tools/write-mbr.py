#!/usr/bin/env python3
"""Write an MBR partition table to a disk image, replacing sector 0.

Usage: write-mbr.py IMAGE TYPE:START:SECTORS ...   (TYPE in hex; the first
partition is marked active). A small, portable stand-in for sfdisk.
"""
import struct
import sys


def main():
    if not 3 <= len(sys.argv) <= 6:
        sys.exit(__doc__)
    mbr = bytearray(512)
    mbr[440:444] = b"OXDE"  # disk signature
    for i, spec in enumerate(sys.argv[2:]):
        ptype, start, sectors = spec.split(":")
        mbr[446 + 16 * i:462 + 16 * i] = struct.pack(
            "<B3sB3sII", 0x80 if i == 0 else 0, b"\xfe\xff\xff",
            int(ptype, 16), b"\xfe\xff\xff", int(start), int(sectors))
    mbr[510:] = b"\x55\xaa"
    with open(sys.argv[1], "r+b") as f:
        f.write(mbr)


if __name__ == "__main__":
    main()
