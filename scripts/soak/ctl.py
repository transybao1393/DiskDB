#!/usr/bin/env python3
"""Small helpers for the DiskDB soak test (see run.sh).

  ctl.py --port P wait [--pid PID] [--timeout S]
      Wait until the server answers PING. Fails early if PID has exited.
  ctl.py --port P backup NAME
      Run BACKUP NAME and print the directory the server reports.
  ctl.py --port P corrupt --state-dir DIR
      Self-test of the harness: overwrite one string that worker 0's model
      holds, behind the model's back. The next load phase must report a
      mismatch and fail.

Exit status: 0 on success, 1 on failure.
"""

import argparse
import json
import os
import sys
import time

import redis


def client(args):
    c = redis.Redis(host=args.host, port=args.port, password=args.password or None,
                    decode_responses=True, protocol=2, socket_timeout=120, socket_connect_timeout=5)
    c.response_callbacks.clear()
    return c


def pid_alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--password", default=os.environ.get("SOAK_PASSWORD", ""))
    sub = ap.add_subparsers(dest="command", required=True)
    w = sub.add_parser("wait")
    w.add_argument("--pid", type=int)
    w.add_argument("--timeout", type=float, default=60.0)
    b = sub.add_parser("backup")
    b.add_argument("name")
    c = sub.add_parser("corrupt")
    c.add_argument("--state-dir", required=True)
    args = ap.parse_args()

    if args.command == "wait":
        deadline = time.time() + args.timeout
        last = None
        while time.time() < deadline:
            if args.pid and not pid_alive(args.pid):
                print("ctl: the server (pid %d) exited before it answered PING" % args.pid, file=sys.stderr)
                return 1
            try:
                if client(args).execute_command("PING") in ("PONG", b"PONG"):
                    return 0
            except (redis.RedisError, OSError) as e:
                last = e
            time.sleep(0.1)
        print("ctl: no PONG from port %d within %.0fs (last error: %r)" % (args.port, args.timeout, last), file=sys.stderr)
        return 1

    if args.command == "backup":
        try:
            print(client(args).execute_command("BACKUP", args.name))
        except (redis.RedisError, OSError) as e:
            print("ctl: BACKUP failed: %r" % (e,), file=sys.stderr)
            return 1
        return 0

    if args.command == "corrupt":
        with open(os.path.join(args.state_dir, "w0.model.json")) as f:
            model = json.load(f)
        if not model["s"]:
            print("ctl: worker 0's model holds no string to overwrite", file=sys.stderr)
            return 1
        key = sorted(model["s"])[0]
        client(args).execute_command("SET", "w0:s" + key, "changed-behind-the-model")
        print("ctl: overwrote w0:s%s behind the model (self-test)" % key)
        return 0

    return 1


if __name__ == "__main__":
    sys.exit(main())
