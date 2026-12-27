#!/usr/bin/env python3
"""Load generator and verifier for the DiskDB soak test (see run.sh).

Each worker process owns the keys under its own prefix (w<i>:) and keeps a
model of what the server must hold for them: strings, a counter, a hash, a
set, a sorted set, the length of a list and the length of a stream. Every
read is compared with the model. Each worker also runs transactions
(MULTI ... EXEC) that add an amount to one counter, take it from a second
and push it on a list: the two counters must always sum to zero and the
list hold one item per transaction, also after a kill in the middle of one. The model is saved to the state directory
when the phase ends, together with the one write that was in flight if the
connection was lost, so the next phase (after a restart or a kill) can

  1. read back everything the model holds and compare it, and
  2. reconcile the in-flight write, which the server may or may not have
     applied before it died.

Exit status: 0 when every check passed, 1 on any mismatch, on a worker
error, or on a lost connection in a phase started without
--expect-disconnect; 2 for a bad command line.

Needs redis-py (pip install redis).
"""

import argparse
import json
import multiprocessing as mp
import os
import random
import sys
import time
import traceback
import zlib

import redis
from redis.backoff import NoBackoff
from redis.retry import Retry

KEYSPACE = 5000
MAX_REPORTED = 5


def connect(args):
    client = redis.Redis(
        host=args.host,
        port=args.port,
        password=args.password or None,
        decode_responses=True,
        protocol=2,
        socket_timeout=30,
        socket_connect_timeout=10,
        # A retried INCR, RPUSH or XADD would be applied twice.
        retry=Retry(NoBackoff(), 0),
    )
    # Compare raw replies, not redis-py's per-command conversions.
    client.response_callbacks.clear()
    return client


def empty_model():
    return dict(s={}, n=0, h={}, st={}, z={}, ll=0, xl=0, ta=0, tl=0)


def read_transfers(x, p):
    """The two counters and the list length the transactions maintain."""
    a, b = x("MGET", p + "ta", p + "tb")
    return int(a or 0), int(b or 0), x("LLEN", p + "tl")


def load_json(path, default):
    if os.path.exists(path):
        with open(path) as f:
            return json.load(f)
    return default


def save_json(path, value):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(value, f)
    os.replace(tmp, path)


def verify_model(x, p, m, unc, chk):
    """Read back everything in the model. `unc` is the write that was in
    flight when the previous phase lost its connection, or None."""
    kind = unc[0] if unc else None
    for k, v in m["s"].items():
        if kind == "s" and unc[1] == k:
            continue
        chk(x("GET", p + "s" + k), v, "verify GET s" + k)
    if kind != "n":
        chk(x("GET", p + "n"), str(m["n"]) if m["n"] else None, "verify counter")

    flat = x("HGETALL", p + "h")
    got_hash = dict(zip(flat[::2], flat[1::2]))
    want_hash = dict(m["h"])
    if kind == "h":
        got_hash.pop(unc[1], None)
        want_hash.pop(unc[1], None)
    chk(got_hash == want_hash, True, "verify hash (%d fields, model %d)" % (len(got_hash), len(want_hash)))

    got_set = set(x("SMEMBERS", p + "st"))
    want_set = set(m["st"])
    if kind == "st":
        got_set.discard(unc[1])
        want_set.discard(unc[1])
    chk(got_set == want_set, True, "verify set (%d members, model %d)" % (len(got_set), len(want_set)))

    flat = x("ZRANGE", p + "z", 0, -1, "WITHSCORES")
    got_z = {member: int(float(score)) for member, score in zip(flat[::2], flat[1::2])}
    want_z = dict(m["z"])
    if kind == "z":
        got_z.pop(unc[1], None)
        want_z.pop(unc[1], None)
    chk(got_z == want_z, True, "verify sorted set (%d members, model %d)" % (len(got_z), len(want_z)))

    llen = x("LLEN", p + "l")
    ok = llen in (m["ll"], m["ll"] + 1) if kind == "l" else llen == m["ll"]
    chk(ok, True, "verify LLEN %s, model %s" % (llen, m["ll"]))
    xlen = x("XLEN", p + "x")
    ok = xlen in (m["xl"], m["xl"] + 1) if kind == "x" else xlen == m["xl"]
    chk(ok, True, "verify XLEN %s, model %s" % (xlen, m["xl"]))
    if kind != "t":
        chk(read_transfers(x, p), (m["ta"], -m["ta"], m["tl"]), "verify transaction counters and list")


def reconcile(x, p, m, unc, chk):
    """Bring the model in line with whatever became of the in-flight write."""
    kind = unc[0]
    if kind == "s":
        # ["s", key, new value] for SET, ["s", key] for DEL.
        got = x("GET", p + "s" + unc[1])
        allowed = (m["s"].get(unc[1]), unc[2] if len(unc) > 2 else None)
        chk(got in allowed, True, "in-flight SET/DEL of s%s is neither the old nor the new value" % unc[1])
        if got is None:
            m["s"].pop(unc[1], None)
        else:
            m["s"][unc[1]] = got
    elif kind == "h":
        got = x("HGET", p + "h", unc[1])
        chk(got in (m["h"].get(unc[1]), unc[2]), True, "in-flight HSET of %s is neither the old nor the new value" % unc[1])
        if got is not None:
            m["h"][unc[1]] = got
    elif kind == "st":
        if x("SISMEMBER", p + "st", unc[1]):
            m["st"][unc[1]] = 1
        else:
            m["st"].pop(unc[1], None)
    elif kind == "n":
        got = int(x("GET", p + "n") or 0)
        chk(got in (m["n"], m["n"] + 1), True, "in-flight INCR: counter is %s, model %s" % (got, m["n"]))
        m["n"] = got
    elif kind == "l":
        m["ll"] = x("LLEN", p + "l")
    elif kind == "t":
        # ["t", amount]: all three writes of the transaction, or none.
        got = read_transfers(x, p)
        before = (m["ta"], -m["ta"], m["tl"])
        after = (m["ta"] + unc[1], -m["ta"] - unc[1], m["tl"] + 1)
        chk(got in (before, after), True,
            "in-flight transaction of %s was applied in part: %r, before it %r, after it %r" % (unc[1], got, before, after))
        if got == after:
            m["ta"], m["tl"] = after[0], after[2]
    elif kind == "x":
        m["xl"] = x("XLEN", p + "x")
    elif kind == "z":
        got = x("ZSCORE", p + "z", unc[1])
        allowed = (m["z"].get(unc[1]), unc[2])
        got = None if got is None else int(float(got))
        chk(got in allowed, True, "in-flight ZADD of %s is neither the old nor the new score" % unc[1])
        if got is not None:
            m["z"][unc[1]] = got


def worker(i, args, q):
    result = dict(worker=i, ops=0, disconnects=0, bad=[], lat=[], max=0.0, slow=0, error=None)
    try:
        run_worker(i, args, result)
    except Exception:
        result["error"] = traceback.format_exc()
    q.put(result)


def run_worker(i, args, result):
    rnd = random.Random(i * 7919 + zlib.crc32(args.phase.encode()) + args.seed)
    p = "w%d:" % i
    model_file = os.path.join(args.state_dir, "w%d.model.json" % i)
    unc_file = model_file + ".unc"
    m = load_json(model_file, None)
    resumed = m is not None
    if m is None:
        m = empty_model()
    # A model saved before the transactions were added.
    m.setdefault("ta", 0)
    m.setdefault("tl", 0)
    unc = load_json(unc_file, None)
    bad = result["bad"]
    lat = []

    def chk(got, want, what):
        if got != want:
            result["mismatches"] = result.get("mismatches", 0) + 1
            if len(bad) < MAX_REPORTED:
                bad.append("worker %d: %s: got %r, expected %r" % (i, what, got, want))

    client = connect(args)
    x = client.execute_command
    lost = (redis.ConnectionError, redis.TimeoutError, OSError)

    # The connection must not be lost while the model is verified and
    # reconciled: run.sh only kills the server later in the phase. If it is
    # lost here anyway, the model and the in-flight write stay as they were.
    try:
        if resumed:
            verify_model(x, p, m, unc, chk)
        if unc:
            reconcile(x, p, m, unc, chk)
    except lost:
        result["disconnects"] += 1
        result["early_disconnect"] = True
        return
    unc = None
    save_json(model_file, m)
    save_json(unc_file, None)
    # Tells run.sh that this worker is past verification, so that it only
    # stops or kills the server while ordinary commands are in flight.
    open(os.path.join(args.state_dir, "w%d.ready" % i), "w").close()

    end = time.time() + args.seconds
    ops = 0
    try:
        while time.time() < end:
            c = rnd.random()
            k = str(rnd.randrange(KEYSPACE))
            t = time.perf_counter()
            if c < .03:
                amount = rnd.randrange(1, 1000)
                unc = ["t", amount]
                pipe = client.pipeline(transaction=True)
                pipe.execute_command("INCRBY", p + "ta", amount)
                pipe.execute_command("DECRBY", p + "tb", amount)
                pipe.execute_command("RPUSH", p + "tl", amount)
                pipe.execute_command("MGET", p + "ta", p + "tb")
                want = [m["ta"] + amount, -m["ta"] - amount, m["tl"] + 1,
                        [str(m["ta"] + amount), str(-m["ta"] - amount)]]
                chk(pipe.execute(), want, "MULTI/EXEC")
                m["ta"] += amount
                m["tl"] += 1
            elif c < .20:
                v = "v%d" % rnd.randrange(1 << 30) + "x" * rnd.randrange(100)
                unc = ["s", k, v]
                x("SET", p + "s" + k, v)
                m["s"][k] = v
            elif c < .40:
                chk(x("GET", p + "s" + k), m["s"].get(k), "GET s" + k)
            elif c < .45:
                unc = ["n"]
                chk(x("INCR", p + "n"), m["n"] + 1, "INCR")
                m["n"] += 1
            elif c < .55:
                v = str(rnd.randrange(1 << 30))
                unc = ["h", k, v]
                x("HSET", p + "h", k, v)
                m["h"][k] = v
            elif c < .63:
                chk(x("HGET", p + "h", k), m["h"].get(k), "HGET " + k)
            elif c < .70:
                unc = ["st", k]
                chk(x("SADD", p + "st", k), 0 if k in m["st"] else 1, "SADD " + k)
                m["st"][k] = 1
            elif c < .74:
                unc = ["st", k]
                chk(x("SREM", p + "st", k), 1 if k in m["st"] else 0, "SREM " + k)
                m["st"].pop(k, None)
            elif c < .80:
                chk(x("SISMEMBER", p + "st", k), 1 if k in m["st"] else 0, "SISMEMBER " + k)
            elif c < .87:
                score = rnd.randrange(100000)
                unc = ["z", k, score]
                x("ZADD", p + "z", score, k)
                m["z"][k] = score
            elif c < .92:
                got = x("ZSCORE", p + "z", k)
                chk(None if got is None else int(float(got)), m["z"].get(k), "ZSCORE " + k)
            elif c < .95:
                unc = ["l"]
                chk(x("RPUSH", p + "l", k), m["ll"] + 1, "RPUSH")
                m["ll"] += 1
            elif c < .97:
                unc = ["x"]
                x("XADD", p + "x", "*", "f", k)
                m["xl"] += 1
            elif c < .98:
                chk(len(x("LRANGE", p + "l", 0, 9)), min(10, m["ll"]), "LRANGE")
            elif c < .99:
                unc = ["s", k]
                chk(x("DEL", p + "s" + k), 1 if k in m["s"] else 0, "DEL s" + k)
                m["s"].pop(k, None)
            else:
                _cursor, items = x("HSCAN", p + "h", "0", "COUNT", 50)
                chk(len(items) % 2, 0, "HSCAN item count")
            unc = None
            lat.append(time.perf_counter() - t)
            ops += 1
    except lost:
        # `unc` is the write whose fate is unknown; the model does not
        # include it yet (every branch updates the model after the reply).
        result["disconnects"] += 1
    finally:
        save_json(model_file, m)
        save_json(unc_file, unc)

    lat.sort()
    result["ops"] = ops
    result["lat"] = lat[::max(1, len(lat) // 20000)]
    result["max"] = lat[-1] if lat else 0.0
    result["slow"] = sum(1 for l in lat if l > 0.05)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--password", default=os.environ.get("SOAK_PASSWORD", ""))
    ap.add_argument("--seconds", type=float, required=True, help="how long each worker sends commands")
    ap.add_argument("--workers", type=int, default=12)
    ap.add_argument("--phase", required=True, help="a name for the report; also varies the random sequence")
    ap.add_argument("--state-dir", required=True, help="directory holding the workers' models between phases")
    ap.add_argument("--seed", type=int, default=0)
    ap.add_argument("--expect-disconnect", action="store_true",
                    help="the server is stopped or killed during this phase: a lost connection is not a failure")
    args = ap.parse_args()
    os.makedirs(args.state_dir, exist_ok=True)
    for i in range(args.workers):
        try:
            os.remove(os.path.join(args.state_dir, "w%d.ready" % i))
        except FileNotFoundError:
            pass

    q = mp.Queue()
    procs = [mp.Process(target=worker, args=(i, args, q)) for i in range(args.workers)]
    started = time.time()
    for proc in procs:
        proc.start()
    results = []
    while len(results) < len(procs):
        try:
            results.append(q.get(timeout=5))
        except Exception:
            # A worker that died without reporting (killed, out of memory)
            # must not leave this loop waiting for ever.
            if not any(proc.is_alive() for proc in procs) and q.empty():
                break
    for proc in procs:
        proc.join()
    elapsed = time.time() - started

    ops = sum(r["ops"] for r in results)
    lat = sorted(l for r in results for l in r["lat"])
    mismatches = sum(r.get("mismatches", 0) for r in results)
    disconnects = sum(r["disconnects"] for r in results)
    errors = [r["error"] for r in results if r["error"]]
    early = sum(1 for r in results if r.get("early_disconnect"))
    missing = len(procs) - len(results)

    def pc(f):
        return lat[min(len(lat) - 1, int(len(lat) * f))] * 1000 if lat else 0.0

    print("%s: ops=%d (%.0f/s) disconnects=%d mismatches=%d  p50=%.2fms p99=%.2fms p99.9=%.2fms max=%.0fms over50ms=%d" % (
        args.phase, ops, ops / max(elapsed, 1e-9), disconnects, mismatches, pc(.5), pc(.99), pc(.999),
        max([r["max"] for r in results] or [0]) * 1000, sum(r["slow"] for r in results)))

    failed = False
    for r in results:
        for line in r["bad"]:
            print("   MISMATCH " + line)
    if mismatches:
        failed = True
    for error in errors:
        print("   WORKER ERROR\n" + error)
        failed = True
    if missing:
        print("   FAIL: %d worker(s) ended without a result" % missing)
        failed = True
    if early:
        print("   FAIL: %d worker(s) lost the connection while verifying the model" % early)
        failed = True
    if disconnects and not args.expect_disconnect:
        print("   FAIL: %d worker(s) lost the connection in a phase that does not stop the server" % disconnects)
        failed = True
    sys.stdout.flush()
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
