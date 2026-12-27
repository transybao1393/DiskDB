#!/usr/bin/env python3
"""Connection churn for the DiskDB soak test (see run.sh).

Opens and closes many short connections, one after another, in three
flavours:

  0. AUTH (when a password is given) and PING, read until the PONG arrives,
     then close;
  1. send bytes that are not a request, then reset the connection;
  2. connect and close without sending anything.

Flavours 0 and 1 close with SO_LINGER 0, which resets the connection and
leaves no socket in TIME_WAIT, so the client does not run out of ephemeral
ports (macOS has about 16,000 of them and keeps a closed one for 30 s).
Only flavour 2 closes the ordinary way.

Exit status: 0 when every PING was answered with PONG, 1 otherwise.
"""

import argparse
import errno
import os
import socket
import struct
import sys
import time


def open_connection(host, port, timeout):
    """Connect, waiting out a client that is briefly out of local ports."""
    for attempt in range(60):
        try:
            return socket.create_connection((host, port), timeout=timeout)
        except OSError as e:
            if e.errno not in (errno.EADDRNOTAVAIL, errno.EADDRINUSE) or attempt == 59:
                raise
            time.sleep(0.5)


def reset(sock):
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
    sock.close()


def ping(sock, password):
    """Send AUTH and PING on the line protocol; True once PONG has arrived."""
    request = b"PING\r\n"
    if password:
        request = b"AUTH " + password.encode() + b"\r\n" + request
    sock.sendall(request)
    received = b""
    while b"PONG" not in received:
        try:
            chunk = sock.recv(4096)
        except socket.timeout:
            return False, received
        if not chunk:
            return False, received
        received += chunk
    return True, received


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--password", default=os.environ.get("SOAK_PASSWORD", ""))
    ap.add_argument("--connections", type=int, default=3000)
    ap.add_argument("--timeout", type=float, default=10.0, help="seconds to wait for a connection or a reply")
    args = ap.parse_args()

    started = time.time()
    pings = answered = 0
    failures = []
    for i in range(args.connections):
        sock = open_connection(args.host, args.port, args.timeout)
        flavour = i % 3
        if flavour == 0:
            pings += 1
            try:
                ok, received = ping(sock, args.password)
            except OSError as e:
                ok, received = False, repr(e).encode()
            if ok:
                answered += 1
            elif len(failures) < 5:
                failures.append("connection %d: no PONG, received %r" % (i, received[:200]))
            reset(sock)
        elif flavour == 1:
            try:
                sock.sendall(b"garbage\x00\xff half")
            except OSError:
                pass
            reset(sock)
        else:
            sock.close()

    print("churn: %d connections in %.1fs, pings answered %d of %d" % (
        args.connections, time.time() - started, answered, pings))
    for failure in failures:
        print("   FAIL " + failure)
    sys.stdout.flush()
    return 0 if answered == pings else 1


if __name__ == "__main__":
    sys.exit(main())
