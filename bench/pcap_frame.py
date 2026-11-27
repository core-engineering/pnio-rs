#!/usr/bin/env python3
"""Print one frame of a capture as a golden hex file (`testdata/*/*.hex` format).

    pcap_frame.py CAPTURE FRAME [--skip N] [--comment TEXT]

FRAME is the 1-based frame number, as Wireshark and tshark show it. `--skip N`
drops the first N bytes (for a golden that starts at the PNIO blocks). Reads
classic pcap and pcapng, standard library only, so it runs on the edge too.
"""

import argparse
import struct
import sys


def frames_pcap(data, endian):
    pos = 24
    while pos + 16 <= len(data):
        _, _, incl, _ = struct.unpack_from(endian + "IIII", data, pos)
        pos += 16
        yield data[pos : pos + incl]
        pos += incl


def frames_pcapng(data):
    pos = 0
    endian = "<"
    while pos + 12 <= len(data):
        block_type = struct.unpack_from(endian + "I", data, pos)[0]
        if block_type == 0x0A0D0D0A:  # section header: carries the byte order
            magic = struct.unpack_from("<I", data, pos + 8)[0]
            endian = "<" if magic == 0x1A2B3C4D else ">"
        total = struct.unpack_from(endian + "I", data, pos + 4)[0]
        if total < 12:
            return
        if block_type == 6:  # enhanced packet block
            caplen = struct.unpack_from(endian + "I", data, pos + 20)[0]
            yield data[pos + 28 : pos + 28 + caplen]
        elif block_type == 3:  # simple packet block
            yield data[pos + 12 : pos + total - 4]
        pos += total


def frames(data):
    magic = data[:4]
    if magic in (b"\xd4\xc3\xb2\xa1", b"\x4d\x3c\xb2\xa1"):
        return frames_pcap(data, "<")
    if magic in (b"\xa1\xb2\xc3\xd4", b"\xa1\xb2\x3c\x4d"):
        return frames_pcap(data, ">")
    if magic == b"\x0a\x0d\x0d\x0a":
        return frames_pcapng(data)
    sys.exit("not a pcap or pcapng file")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("capture")
    parser.add_argument("frame", type=int, help="1-based frame number")
    parser.add_argument("--skip", type=int, default=0, help="bytes to drop at the start")
    parser.add_argument("--comment", help="first line of the output, after '# '")
    args = parser.parse_args()

    with open(args.capture, "rb") as f:
        data = f.read()
    for number, frame in enumerate(frames(data), start=1):
        if number == args.frame:
            break
    else:
        sys.exit(f"frame {args.frame} not found")

    payload = frame[args.skip :]
    if args.comment:
        print(f"# {args.comment}")
    for i in range(0, len(payload), 16):
        print(" ".join(f"{b:02x}" for b in payload[i : i + 16]))


if __name__ == "__main__":
    main()
