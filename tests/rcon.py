#!/usr/bin/env python3
"""rcon.py CMD...  -> runs each command on the local test server, prints replies."""
import socket, struct, sys

def pkt(i, t, body):
    b = struct.pack("<ii", i, t) + body.encode() + b"\0\0"
    return struct.pack("<i", len(b)) + b

def read(s):
    n = struct.unpack("<i", s.recv(4, socket.MSG_WAITALL))[0]
    d = s.recv(n, socket.MSG_WAITALL)
    return struct.unpack("<ii", d[:8]) + (d[8:-2].decode(errors="replace"),)

def run(cmds, host="127.0.0.1", port=25598, pw="tazzyronth-local-test"):
    with socket.create_connection((host, port), timeout=10) as s:
        s.sendall(pkt(1, 3, pw))
        if read(s)[0] == -1:
            sys.exit("rcon auth failed")
        out = []
        for c in cmds:
            s.sendall(pkt(2, 2, c))
            out.append(read(s)[2])
        return out

if __name__ == "__main__":
    for r in run(sys.argv[1:]):
        print(r)
