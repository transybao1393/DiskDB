#!/usr/bin/env python3
"""Check the commands DiskDB added for Redis compatibility through redis-py.

Each command is called the way an application calls it, through redis-py's
own method, alone and in a transactional pipeline (MULTI/EXEC), and what
redis-py returns is compared with what it returns from Redis. The commands:
HINCRBY, HKEYS, HVALS, ZINCRBY, ZRANGEBYSCORE, ZREVRANGEBYSCORE, ZREVRANGE,
ZCOUNT, ZRANK, LTRIM, LINDEX, UNLINK, GETRANGE and XREVRANGE. Also checked:
the lock recipe of the README (SET NX PX, released under WATCH), and that
redis-py's own Lock, which needs Lua scripting, fails on release.

    scripts/compat/redis_py_check.py --bin target/release/diskdb
    scripts/compat/redis_py_check.py --bin target/release/diskdb --port 6399
    scripts/compat/redis_py_check.py --connect 127.0.0.1:6380 --format 2

With --bin the script starts a server of its own on a new, empty database
in a temporary directory, once per storage format, and stops it afterwards.
With --connect it uses a running server and only keys that begin with
"compat:", which it deletes first and last.

Exit status: 0 when every check passed, 1 when one failed, 2 when the
script could not run (no redis-py, the server did not start).
"""

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
import time
import uuid

try:
    import redis
except ImportError:
    print("redis_py_check: cannot import redis (pip install redis)", file=sys.stderr)
    sys.exit(2)

P = "compat:"
FAILED = []
CHECKS = [0]


def check(what, got, want):
    CHECKS[0] += 1
    if got != want:
        FAILED.append(what)
        print("FAILED %s\n    got  %r\n    want %r" % (what, got, want))


def raises(what, error, text, call):
    CHECKS[0] += 1
    try:
        got = call()
    except error as e:
        if text not in str(e):
            FAILED.append(what)
            print("FAILED %s\n    got the error %r\n    want one with %r" % (what, str(e), text))
        return
    FAILED.append(what)
    print("FAILED %s\n    got %r\n    want an error with %r" % (what, got, text))


def client(host, port):
    return redis.Redis(host=host, port=port, decode_responses=True, protocol=2, socket_timeout=30)


def clean(r):
    keys = list(r.scan_iter(match=P + "*", count=1000))
    if keys:
        r.unlink(*keys)


def fill(r):
    """The values every part of the check starts from."""
    r.set(P + "s", "Hello World")
    r.rpush(P + "l", "a", "b", "c", "d", "e")
    r.hset(P + "h", mapping={"name": "ada", "visits": "41"})
    r.zadd(P + "z", {"a": 1, "b": 2, "c": 3, "d": 4})
    for entry_id in ("1-1", "2-1", "3-1"):
        r.xadd(P + "x", {"n": entry_id}, id=entry_id)
    # Collections large enough to be stored per element in format 2.
    r.rpush(P + "long", *["i%03d" % i for i in range(300)])
    r.zadd(P + "big", {"m%03d" % i: i for i in range(300)})
    r.hset(P + "wide", mapping={"f%03d" % i: i for i in range(300)})


# What each call returns, in the order `calls` makes them.
EXPECTED = [
    ("getrange 0 4", "Hello"),
    ("getrange -5 -1", "World"),
    ("getrange missing", ""),
    ("lindex 0", "a"),
    ("lindex -1", "e"),
    ("lindex 9", None),
    ("lindex long 150", "i150"),
    ("ltrim", True),
    ("lrange after ltrim", ["b", "c", "d"]),
    ("ltrim long", True),
    ("llen long", 100),
    ("lindex long 0", "i100"),
    ("ltrim to nothing", True),
    ("exists after ltrim to nothing", 0),
    ("hincrby", 42),
    ("hincrby new field", -7),
    ("hincrby wide", 107),
    ("hkeys", ["balance", "name", "visits"]),
    ("hvals", ["-7", "ada", "42"]),
    ("hkeys wide", 300),
    ("zincrby", 3.5),
    ("zincrby new member", 1.0),
    ("zincrby big", 1000.0),
    ("zrevrange", ["d", "a"]),
    ("zrevrange withscores", [("d", 4.0), ("a", 3.5)]),
    ("zrange desc", ["d", "a", "c"]),
    ("zrangebyscore", ["b", "c", "a"]),
    ("zrangebyscore exclusive", ["c"]),
    ("zrangebyscore limit withscores", [("b", 2.0), ("c", 3.0)]),
    ("zrevrangebyscore limit", ["d", "a"]),
    ("zrevrangebyscore withscores", [("b", 2.0), ("new", 1.0)]),
    ("zrangebyscore big", ["m100", "m101", "m102"]),
    ("zrevrangebyscore big", ["m000", "m299"]),
    ("zcount", 3),
    ("zcount all", 5),
    ("zcount big", 51),
    ("zrank", 0),
    ("zrank last", 4),
    ("zrank big", 149),
    ("zrank moved", 299),
    ("zrank missing", None),
    ("xrevrange", [("3-1", {"n": "3-1"}), ("2-1", {"n": "2-1"}), ("1-1", {"n": "1-1"})]),
    ("xrevrange count 1", [("3-1", {"n": "3-1"})]),
    ("xrevrange bounds", [("2-1", {"n": "2-1"}), ("1-1", {"n": "1-1"})]),
    ("unlink", 2),
    ("exists after unlink", 0),
]


def calls(r):
    """Make every call on `r`, a client or a pipeline, and return the
    results in order. A pipeline returns itself from each call."""
    return [
        r.getrange(P + "s", 0, 4),
        r.getrange(P + "s", -5, -1),
        r.getrange(P + "missing", 0, -1),
        r.lindex(P + "l", 0),
        r.lindex(P + "l", -1),
        r.lindex(P + "l", 9),
        r.lindex(P + "long", 150),
        r.ltrim(P + "l", 1, 3),
        r.lrange(P + "l", 0, -1),
        r.ltrim(P + "long", 100, 199),
        r.llen(P + "long"),
        r.lindex(P + "long", 0),
        r.ltrim(P + "long", 5, 1),
        r.exists(P + "long"),
        r.hincrby(P + "h", "visits"),
        r.hincrby(P + "h", "balance", -7),
        r.hincrby(P + "wide", "f007", 100),
        r.hkeys(P + "h"),
        r.hvals(P + "h"),
        r.hkeys(P + "wide"),
        r.zincrby(P + "z", 2.5, "a"),
        r.zincrby(P + "z", 1, "new"),
        r.zincrby(P + "big", 1000, "m000"),
        r.zrevrange(P + "z", 0, 1),
        r.zrevrange(P + "z", 0, 1, withscores=True),
        r.zrange(P + "z", 0, 2, desc=True),
        r.zrangebyscore(P + "z", 2, 3.5),
        r.zrangebyscore(P + "z", "(2", "(3.5"),
        r.zrangebyscore(P + "z", "-inf", "+inf", start=1, num=2, withscores=True),
        r.zrevrangebyscore(P + "z", "+inf", "(2", start=0, num=2),
        r.zrevrangebyscore(P + "z", 2, 1, withscores=True),
        r.zrangebyscore(P + "big", 100, "(103"),
        r.zrevrangebyscore(P + "big", "+inf", 299),
        r.zcount(P + "z", 2, "(4"),
        r.zcount(P + "z", "-inf", "+inf"),
        r.zcount(P + "big", 100, 150),
        r.zrank(P + "z", "new"),
        r.zrank(P + "z", "d"),
        r.zrank(P + "big", "m150"),
        r.zrank(P + "big", "m000"),
        r.zrank(P + "z", "nobody"),
        r.xrevrange(P + "x"),
        r.xrevrange(P + "x", count=1),
        r.xrevrange(P + "x", max="2", min="1"),
        r.unlink(P + "s", P + "h", P + "missing"),
        r.exists(P + "s", P + "h"),
    ]


def compare(where, results):
    check("%s: number of replies" % where, len(results), len(EXPECTED))
    for (what, want), got in zip(EXPECTED, results):
        if what == "hkeys wide":
            got = len(got)
        check("%s: %s" % (where, what), got, want)


def errors(r, where):
    r.hset(P + "h", "name", "ada")
    r.hset(P + "h", "max", str(2**63 - 1))
    raises(where + ": hincrby on text", redis.ResponseError, "hash value is not an integer",
           lambda: r.hincrby(P + "h", "name", 1))
    raises(where + ": hincrby overflow", redis.ResponseError, "increment or decrement would overflow",
           lambda: r.hincrby(P + "h", "max", 1))
    raises(where + ": zrangebyscore bound", redis.ResponseError, "min or max is not a float",
           lambda: r.zrangebyscore(P + "z", "low", "high"))
    raises(where + ": zincrby to NaN", redis.ResponseError, "resulting score is not a number",
           lambda: (r.zadd(P + "nan", {"m": float("inf")}), r.zincrby(P + "nan", float("-inf"), "m")))
    r.set(P + "text", "x")
    for name, call in [
        ("lindex", lambda: r.lindex(P + "text", 0)),
        ("ltrim", lambda: r.ltrim(P + "text", 0, 1)),
        ("hincrby", lambda: r.hincrby(P + "text", "f", 1)),
        ("hkeys", lambda: r.hkeys(P + "text")),
        ("hvals", lambda: r.hvals(P + "text")),
        ("zincrby", lambda: r.zincrby(P + "text", 1, "m")),
        ("zrangebyscore", lambda: r.zrangebyscore(P + "text", 0, 1)),
        ("zrevrangebyscore", lambda: r.zrevrangebyscore(P + "text", 1, 0)),
        ("zrevrange", lambda: r.zrevrange(P + "text", 0, -1)),
        ("zcount", lambda: r.zcount(P + "text", 0, 1)),
        ("zrank", lambda: r.zrank(P + "text", "m")),
        ("xrevrange", lambda: r.xrevrange(P + "text")),
        ("getrange", lambda: r.getrange(P + "z", 0, 1)),
    ]:
        raises("%s: %s on a key of another type" % (where, name), redis.ResponseError, "WRONGTYPE", call)


def locks(r, where):
    """The lock recipe of the README, and redis-py's own Lock."""
    key = P + "lock"
    token, other = uuid.uuid4().hex, uuid.uuid4().hex
    check(where + ": lock acquired", r.set(key, token, nx=True, px=30000), True)
    check(where + ": lock held against another", r.set(key, other, nx=True, px=30000), None)
    check(where + ": the lock expires", 0 < r.pttl(key) <= 30000, True)

    def release(owner):
        def body(pipe):
            if pipe.get(key) == owner:
                pipe.multi()
                pipe.delete(key)
        return r.transaction(body, key)

    check(where + ": another cannot release", (release(other), r.get(key)), ([], token))
    check(where + ": the owner releases", (release(token), r.exists(key)), ([1], 0))

    # redis-py's Lock acquires with SET NX PX and releases with a Lua
    # script, which DiskDB does not run.
    lock = r.lock(P + "pylock", timeout=30)
    check(where + ": redis-py Lock.acquire", lock.acquire(blocking=False), True)
    raises(where + ": redis-py Lock.release", redis.RedisError, "", lock.release)
    r.delete(P + "pylock")


def run(r, storage_format):
    where = "format %s" % storage_format
    clean(r)
    fill(r)
    compare(where, calls(r))
    errors(r, where)
    clean(r)
    if storage_format == 2:
        # The same calls as one transaction: each sees what those before
        # it did.
        fill(r)
        pipe = r.pipeline(transaction=True)
        calls(pipe)
        compare(where + ", MULTI", pipe.execute())
        clean(r)
        locks(r, where)
        clean(r)
    check(where + ": nothing left behind", list(r.scan_iter(match=P + "*")), [])


def start(binary, port, storage_format, directory):
    env = dict(os.environ)
    for name in list(env):
        if name.startswith("DISKDB_"):
            del env[name]
    env.update(
        DISKDB_BIND="127.0.0.1",
        DISKDB_PORT=str(port),
        DISKDB_PATH=os.path.join(directory, "db%s" % storage_format),
        DISKDB_BACKUP_PATH=os.path.join(directory, "backups%s" % storage_format),
        DISKDB_STORAGE_FORMAT=str(storage_format),
    )
    log = open(os.path.join(directory, "server%s.log" % storage_format), "w")
    server = subprocess.Popen([binary], env=env, stdout=subprocess.PIPE, stderr=log, text=True)
    # The server prints where it listens once it does.
    line = server.stdout.readline()
    if not line.startswith("listening tcp "):
        server.kill()
        print("redis_py_check: the server did not start (it printed %r); see %s" % (line, log.name), file=sys.stderr)
        return None, None
    return server, int(line.rsplit(":", 1)[1])


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--bin", help="server binary to start, once per storage format")
    parser.add_argument("--port", type=int, default=0, help="port for --bin [one the system picks]")
    parser.add_argument("--connect", metavar="HOST:PORT", help="use a running server instead")
    parser.add_argument("--format", type=int, choices=(1, 2), default=2, help="storage format of the --connect server")
    args = parser.parse_args()
    if bool(args.bin) == bool(args.connect):
        parser.error("give --bin or --connect")

    print("redis-py %s" % redis.__version__)
    if args.connect:
        host, port = args.connect.rsplit(":", 1)
        run(client(host, int(port)), args.format)
    else:
        directory = tempfile.mkdtemp(prefix="diskdb-compat.")
        try:
            for storage_format in (1, 2):
                server, port = start(args.bin, args.port, storage_format, directory)
                if server is None:
                    return 2
                try:
                    run(client("127.0.0.1", port), storage_format)
                finally:
                    server.terminate()
                    try:
                        server.wait(timeout=60)
                    except subprocess.TimeoutExpired:
                        server.kill()
                        FAILED.append("the server did not stop")
                time.sleep(0.2)
        finally:
            if not FAILED:
                shutil.rmtree(directory, ignore_errors=True)
            else:
                print("redis_py_check: server logs kept in %s" % directory)

    if FAILED:
        print("redis_py_check: %d of %d checks FAILED" % (len(FAILED), CHECKS[0]))
        return 1
    print("redis_py_check: all %d checks passed" % CHECKS[0])
    return 0


if __name__ == "__main__":
    sys.exit(main())
