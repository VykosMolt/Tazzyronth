#!/usr/bin/env python3
"""socks5.py PORT LOG [slow SECONDS | mute]  -- minimal SOCKS5 proxy (CONNECT, no auth) for the route tests.
Appends "host:port" to LOG for every connection it relays. `slow` waits before opening
each connection; `mute` accepts connections and never answers."""
import select, socket, struct, sys, threading, time

port, log = int(sys.argv[1]), sys.argv[2]
mode, delay = (sys.argv[3] if len(sys.argv) > 3 else ""), float(sys.argv[4]) if len(sys.argv) > 4 else 0


def exact(s, n):
    data = b""
    while len(data) < n:
        chunk = s.recv(n - len(data))
        if not chunk:
            raise ConnectionError
        data += chunk
    return data


def serve(c):
    try:
        if mode == "mute":
            time.sleep(3600)
        exact(c, exact(c, 2)[1])
        c.sendall(b"\x05\x00")
        kind = exact(c, 4)[3]
        if kind == 1:
            host = socket.inet_ntoa(exact(c, 4))
        elif kind == 3:
            host = exact(c, exact(c, 1)[0]).decode()
        else:
            host = socket.inet_ntop(socket.AF_INET6, exact(c, 16))
        dest = struct.unpack(">H", exact(c, 2))[0]
        if mode == "slow":
            time.sleep(delay)
        with open(log, "a") as f:
            f.write(f"{host}:{dest}\n")
        u = socket.create_connection((host, dest))
        c.sendall(b"\x05\x00\x00\x01" + bytes(6))
        while True:
            for s in select.select([c, u], [], [])[0]:
                data = s.recv(65536)
                if not data:
                    return
                (u if s is c else c).sendall(data)
    except OSError:
        pass
    finally:
        c.close()


srv = socket.socket()
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", port))
srv.listen()
while True:
    threading.Thread(target=serve, args=(srv.accept()[0],), daemon=True).start()
