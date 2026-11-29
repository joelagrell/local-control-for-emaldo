#!/usr/bin/env python3
"""Serve Bmtp frames on a PTY for the emulator.

Creates a PTY pair, writes the slave path to --slave-file, and answers frames
read from the master using the same framing as mcu_responder.py. The driver is
pointed at the slave path with `--mcu-port`, so this exercises the real
protocol code rather than the FIFO stub that never replies.

    python3 mcu_pty_server.py --slave-file /root/mcu_slave.txt \
                              --log /root/mcu.log
"""
import argparse
import os
import pty
import struct
import time

import mcu_responder as R


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--slave-file", default="/root/mcu_slave.txt")
    ap.add_argument("--log", default="/root/mcu.log")
    args = ap.parse_args()

    master, slave = pty.openpty()
    name = os.ttyname(slave)
    with open(args.slave_file, "w") as f:
        f.write(name)
    log = open(args.log, "ab", buffering=0)
    log.write(f"# serving {name}\n".encode())

    os.set_blocking(master, False)
    buf = b""
    while True:
        try:
            chunk = os.read(master, 256)
        except BlockingIOError:
            chunk = b""
        except OSError:
            time.sleep(0.2)
            continue
        if chunk:
            buf += chunk
            log.write(b"RX " + chunk.hex().encode() + b"\n")
        while True:
            frame, consumed = R.parse(buf)
            if consumed == 0:
                break
            buf = buf[consumed:]
            if frame is None:
                continue
            seq = struct.unpack("<H", frame[5:7])[0]
            cmd = struct.unpack("<H", frame[7:9])[0]
            reply = R.encode(R.TYPE_RESPONSE, seq, cmd, R.response_for(cmd))
            try:
                os.write(master, reply)
                log.write(b"TX " + reply.hex().encode() + b"\n")
            except OSError as e:
                log.write(f"# write: {e}\n".encode())
        time.sleep(0.02)


if __name__ == "__main__":
    main()
