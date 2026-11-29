#!/usr/bin/env python3
"""Answer Bmtp frames on an emulator pseudo-terminal.

The emulator's /dev/mcu1 is a FIFO that only logs traffic, so the driver
opens it, writes a request and never hears back. This script is the other
end: it reads frames, replies with correctly framed responses, and records
both directions so the driver's parsing can be checked offline.

Run inside the guest:

    python3 mcu_responder.py --port /dev/mcu1 --log /sandbox/mcu.log

Frame layout (see app/src/mcu_proto.rs::encode):

    0  protocol version
    1  type (1 request, 2 response, 3 error)
    2  platform (1 = MCU)
    3  length, u16 LE  = 6 + len(data)
    5  seq, u16 LE
    7  command, u16 LE
    9  command version
   10  encryption
   11.. data
    .. xor checksum over bytes[3..] (everything after the length field's start)
"""

import argparse
import struct
import sys
import time

PROTOCOL_VERSION = 0x00
TYPE_REQUEST = 0x00
TYPE_RESPONSE = 0x01
TYPE_ERROR = 0x02
PLATFORM_MCU = 0x01


def xor_checksum(buf):
    x = 0
    for b in buf:
        x ^= b
    return x


def encode(typ, seq, command, data):
    body = struct.pack("<HHBB", seq, command, 0, 0) + data
    frame = bytes([PROTOCOL_VERSION, typ, PLATFORM_MCU]) + struct.pack("<H", 6 + len(data)) + body
    return frame + bytes([xor_checksum(frame[3:])])


def soc_payload():
    """Battery info: SOC in tenths of a percent, then power in watts."""
    return struct.pack("<Hh", 773, 201)


def power_payload():
    return struct.pack("<h", 201)


def response_for(command):
    # Unknown commands still get a reply: the driver treats a missing answer
    # as a dead link, and an explicit empty response is the useful signal.
    if command == 0x1006:
        return soc_payload()
    if command == 0x1007:
        return power_payload()
    return b""


def parse(buf):
    """Yield (frame, consumed) for each complete frame at the head of buf."""
    while len(buf) >= 12:
        if buf[0] != PROTOCOL_VERSION:
            # Resynchronise one byte at a time rather than losing the stream.
            return None, 1
        ln = struct.unpack("<H", buf[3:5])[0]
        total = 11 + ln + 1
        if len(buf) < total:
            return None, 0
        yield_frame = buf[:total]
        return yield_frame, total
    return None, 0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", default="/dev/mcu1")
    ap.add_argument("--log", default="/sandbox/mcu.log")
    ap.add_argument("--master-fd", type=int, default=None,
                    help="use an open PTY master fd instead of opening --port twice")
    args = ap.parse_args()

    import os
    if args.master_fd is not None:
        # A PTY master is one bidirectional descriptor: read and write the
        # same fd, which is what the driver sees on its end of the pair.
        rfd = wfd = args.master_fd
    else:
        rfd = os.open(args.port, os.O_RDONLY | os.O_NONBLOCK)
        wfd = os.open(args.port, os.O_WRONLY | os.O_NONBLOCK)
    log = open(args.log, "ab", buffering=0)
    log.write(b"# mcu_responder started\n")

    buf = b""
    while True:
        try:
            chunk = os.read(rfd, 256)
        except BlockingIOError:
            chunk = b""
        except OSError:
            time.sleep(0.2)
            continue
        if chunk:
            buf += chunk
            log.write(b"RX " + chunk.hex().encode() + b"\n")
        while True:
            frame, consumed = parse(buf)
            if consumed == 0:
                break
            buf = buf[consumed:]
            if frame is None:
                log.write(b"# resync\n")
                continue
            seq = struct.unpack("<H", frame[5:7])[0]
            cmd = struct.unpack("<H", frame[7:9])[0]
            reply = encode(TYPE_RESPONSE, seq, cmd, response_for(cmd))
            try:
                os.write(wfd, reply)
                log.write(b"TX " + reply.hex().encode() + b"\n")
            except OSError as e:
                log.write(f"# write failed: {e}\n".encode())
        time.sleep(0.02)


if __name__ == "__main__":
    sys.exit(main())
