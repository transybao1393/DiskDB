#!/usr/bin/env bash
# Soak test: load a DiskDB server, kill it, stop it, churn its connections,
# back it up, and verify the data after every step.
#
#   scripts/soak/run.sh
#
# Sequence (every load phase first reads back all the data its workers wrote
# in earlier phases and compares it with their models):
#
#   1. steady load
#   2. SOAK_KILLS times: SIGKILL the server under load, `diskdb check`,
#      restart, verify
#   3. SIGTERM under load: the server must exit with status 0 within
#      SOAK_STOP_TIMEOUT seconds; `diskdb check`, restart, verify
#   4. connection churn beside the load
#   5. BACKUP, then steady load
#   6. SIGTERM (idle), `diskdb check` on the database and on the backup
#
# The script exits with status 1, naming the reason, when
#   - a read does not match a worker's model, or a worker fails;
#   - a connection is lost in a phase that does not stop the server;
#   - `diskdb check` does not exit with status 0;
#   - the server exits with a status other than 0 after SIGTERM, does not
#     exit in time, or exits by itself at any other moment;
#   - a churn PING gets no PONG;
#   - the server's resident memory is above SOAK_MAX_RSS_MB at the end, or
#     its count of open file descriptors, measured idle, grew by more than
#     SOAK_MAX_FD_GROWTH across the churn, the backup and the final load.
# It exits with status 2 when it cannot start (no binary, no redis-py).
#
# Settings (environment variables):
#   SOAK_BIN             server binary               [target/release/diskdb]
#   SOAK_PYTHON          Python with redis-py        [python3]
#   SOAK_PORT            TCP port on 127.0.0.1       [6630]
#   SOAK_DIR             work directory; removed at the end unless given
#                        or SOAK_KEEP=1              [a new temporary one]
#   SOAK_WORKERS         load processes              [12]
#   SOAK_STEADY_SECS     length of phase 1           [60]
#   SOAK_KILLS           number of SIGKILLs          [5]
#   SOAK_KILL_AFTER_SECS load before the first kill; each later kill waits
#                        one second longer           [5]
#   SOAK_TERM_AFTER_SECS load before the SIGTERM     [8]
#   SOAK_STOP_TIMEOUT    seconds the server may take to exit on SIGTERM [30]
#   SOAK_CHURN_CONNS     connections opened by the churn [3000]
#   SOAK_CHURN_SECS      load beside the churn       [20]
#   SOAK_FINAL_SECS      length of the last load     [60]
#   SOAK_MAX_RSS_MB      bound on resident memory    [512]
#   SOAK_MAX_FD_GROWTH   bound on descriptor growth  [64]
#   SOAK_SELFTEST_CORRUPT=1  change a value behind the harness's back after
#                        phase 1; the run must then FAIL (checks the checker)
#
# Works on Linux and macOS (bash 3.2 or later).

set -u

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)

BIN=${SOAK_BIN:-$root/target/release/diskdb}
PY=${SOAK_PYTHON:-python3}
PORT=${SOAK_PORT:-6630}
WORKERS=${SOAK_WORKERS:-12}
STEADY_SECS=${SOAK_STEADY_SECS:-60}
KILLS=${SOAK_KILLS:-5}
KILL_AFTER_SECS=${SOAK_KILL_AFTER_SECS:-5}
TERM_AFTER_SECS=${SOAK_TERM_AFTER_SECS:-8}
STOP_TIMEOUT=${SOAK_STOP_TIMEOUT:-30}
CHURN_CONNS=${SOAK_CHURN_CONNS:-3000}
CHURN_SECS=${SOAK_CHURN_SECS:-20}
FINAL_SECS=${SOAK_FINAL_SECS:-60}
MAX_RSS_MB=${SOAK_MAX_RSS_MB:-512}
MAX_FD_GROWTH=${SOAK_MAX_FD_GROWTH:-64}
export SOAK_PASSWORD=${SOAK_PASSWORD:-soak-password}

if [ ! -x "$BIN" ]; then
    echo "soak: no server binary at $BIN (build it, or set SOAK_BIN)" >&2
    exit 2
fi
BIN=$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")
if ! "$PY" -c 'import redis' 2>/dev/null; then
    echo "soak: $PY cannot import redis (pip install redis, or set SOAK_PYTHON)" >&2
    exit 2
fi

remove_dir=0
if [ -n "${SOAK_DIR:-}" ]; then
    mkdir -p "$SOAK_DIR" || exit 2
    DIR=$(cd "$SOAK_DIR" && pwd)
else
    DIR=$(mktemp -d "${TMPDIR:-/tmp}/diskdb-soak.XXXXXX") || exit 2
    [ "${SOAK_KEEP:-0}" = 1 ] || remove_dir=1
fi
DB=$DIR/db
BACKUPS=$DIR/backups
STATE=$DIR/state
LOG=$DIR/server.log
if [ -e "$DB" ] || [ -e "$STATE" ] || [ -e "$BACKUPS" ]; then
    echo "soak: $DIR already holds a soak run (db, state or backups); use an empty directory" >&2
    exit 2
fi
mkdir -p "$STATE"

SERVER_PID=
HELPER_PID=

cleanup() {
    status=$?
    if [ -n "$HELPER_PID" ]; then kill "$HELPER_PID" 2>/dev/null; fi
    if [ -n "$SERVER_PID" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
        kill -KILL "$SERVER_PID" 2>/dev/null
        wait "$SERVER_PID" 2>/dev/null
    fi
    if [ "$remove_dir" = 1 ] && [ "$status" = 0 ]; then
        rm -rf "$DIR"
    elif [ "$status" != 0 ]; then
        echo "soak: work directory kept at $DIR" >&2
    fi
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

fail() {
    echo "SOAK FAILED: $*" >&2
    if [ -s "$LOG" ]; then
        echo "--- last lines of $LOG" >&2
        tail -n 40 "$LOG" >&2
    fi
    exit 1
}

note() { echo "soak: $*"; }

start_server() {
    DISKDB_BIND=127.0.0.1 DISKDB_PORT=$PORT DISKDB_PATH=$DB DISKDB_BACKUP_PATH=$BACKUPS \
        DISKDB_PASSWORD=$SOAK_PASSWORD DISKDB_PASSWORD_FILE= DISKDB_UNIX_SOCKET= DISKDB_USE_TLS= \
        "$BIN" >>"$LOG" 2>&1 &
    SERVER_PID=$!
    "$PY" "$here/ctl.py" --port "$PORT" wait --pid "$SERVER_PID" --timeout 60 \
        || fail "the server did not start"
}

# The server must still be running: it is only ever stopped by this script.
require_server() {
    kill -0 "$SERVER_PID" 2>/dev/null || {
        wait "$SERVER_PID"
        fail "the server exited by itself (status $?) $1"
    }
}

# Wait for the server to exit and set SERVER_STATUS; fails after $1 seconds.
wait_server_exit() {
    waited=0
    while kill -0 "$SERVER_PID" 2>/dev/null; do
        if [ "$waited" -ge $(( $1 * 10 )) ]; then
            fail "the server (pid $SERVER_PID) was still running $1 s after the signal"
        fi
        sleep 0.1
        waited=$(( waited + 1 ))
    done
    wait "$SERVER_PID"
    SERVER_STATUS=$?
    SERVER_PID=
}

load() { # load <phase> <seconds> [--expect-disconnect]
    phase=$1; seconds=$2; shift 2
    "$PY" "$here/load.py" --port "$PORT" --workers "$WORKERS" --state-dir "$STATE" \
        --phase "$phase" --seconds "$seconds" "$@"
}

# In the background: once every worker has verified its model, wait $2
# seconds and send signal $1 to the server.
signal_when_loaded() {
    rm -f "$STATE"/*.ready
    (
        waited=0
        while [ "$(ls "$STATE" | grep -c '\.ready$')" -lt "$WORKERS" ]; do
            sleep 0.2
            waited=$(( waited + 1 ))
            # No signal is sent if the workers never get there; the load
            # then runs to its end and the caller reports what happened.
            [ "$waited" -lt 1500 ] || exit 1
        done
        sleep "$2"
        kill "-$1" "$SERVER_PID"
    ) &
    HELPER_PID=$!
}

check_db() { # check_db <directory> <what>
    "$BIN" check --path "$1" >"$DIR/check.out" 2>"$DIR/check.err"
    status=$?
    if [ "$status" != 0 ]; then
        cat "$DIR/check.out" "$DIR/check.err" >&2
        fail "diskdb check of $2 exited with status $status"
    fi
    note "check of $2: $(tail -n 2 "$DIR/check.err" | tr '\n' ' ')"
}

fd_count() {
    if [ -d "/proc/$1/fd" ]; then
        ls "/proc/$1/fd" | wc -l | tr -d ' '
    else
        lsof -p "$1" 2>/dev/null | tail -n +2 | wc -l | tr -d ' '
    fi
}

rss_mb() { echo $(( $(ps -o rss= -p "$1" | tr -d ' ') / 1024 )); }

# The count of descriptors once the clients of the last phase are gone.
idle_fds() {
    sleep 2
    fd_count "$SERVER_PID"
}

started_at=$(date +%s)
note "binary $BIN, port $PORT, work directory $DIR"

# 1. steady load
start_server
load steady "$STEADY_SECS" || fail "steady load"
require_server "during the steady load"
note "after steady load: rss_mb=$(rss_mb "$SERVER_PID") fds=$(idle_fds)"

if [ "${SOAK_SELFTEST_CORRUPT:-0}" = 1 ]; then
    "$PY" "$here/ctl.py" --port "$PORT" corrupt --state-dir "$STATE" || fail "self-test: could not change a value"
fi

# 2. SIGKILL under load
n=1
while [ "$n" -le "$KILLS" ]; do
    after=$(( KILL_AFTER_SECS + n - 1 ))
    signal_when_loaded KILL "$after"
    load "kill$n" $(( after + 60 )) --expect-disconnect || fail "load before SIGKILL $n"
    wait "$HELPER_PID" || fail "SIGKILL $n was not sent: the workers did not all finish verifying"
    HELPER_PID=
    wait_server_exit 10
    [ "$SERVER_STATUS" = 137 ] || fail "the server ended with status $SERVER_STATUS, not by SIGKILL $n (137)"
    note "SIGKILL $n delivered (the 'Killed' line above is bash reporting it)"
    check_db "$DB" "the database after SIGKILL $n"
    start_server
    n=$(( n + 1 ))
done
load afterkills 5 || fail "load after the SIGKILLs"
require_server "after the SIGKILLs"

# 3. SIGTERM under load
signal_when_loaded TERM "$TERM_AFTER_SECS"
load sigterm $(( TERM_AFTER_SECS + 60 )) --expect-disconnect || fail "load before SIGTERM"
wait "$HELPER_PID" || fail "SIGTERM was not sent: the workers did not all finish verifying"
HELPER_PID=
wait_server_exit "$STOP_TIMEOUT"
[ "$SERVER_STATUS" = 0 ] || fail "the server exited with status $SERVER_STATUS after SIGTERM under load (expected 0)"
note "SIGTERM under load: exit status 0"
check_db "$DB" "the database after SIGTERM"
start_server

# 4. connection churn beside the load
load warm 5 || fail "load after SIGTERM"
fds_before=$(idle_fds)
"$PY" "$here/churn.py" --port "$PORT" --connections "$CHURN_CONNS" &
HELPER_PID=$!
load churn "$CHURN_SECS" || fail "load beside the connection churn"
wait "$HELPER_PID" || fail "connection churn"
HELPER_PID=
require_server "during the connection churn"

# 5. BACKUP, then steady load
backup_dir=$("$PY" "$here/ctl.py" --port "$PORT" backup final) || fail "BACKUP"
[ -d "$backup_dir" ] || fail "BACKUP replied '$backup_dir', which is not a directory"
note "backup written to $backup_dir"
load final "$FINAL_SECS" || fail "final load"
require_server "during the final load"

fds_after=$(idle_fds)
rss=$(rss_mb "$SERVER_PID")
fd_growth=$(( fds_after - fds_before ))
note "at the end: rss_mb=$rss (bound $MAX_RSS_MB) fds=$fds_after, $fd_growth more than before the churn (bound $MAX_FD_GROWTH) db_mb=$(du -sm "$DB" | cut -f1)"
[ "$rss" -le "$MAX_RSS_MB" ] || fail "resident memory is $rss MB, above the bound of $MAX_RSS_MB MB"
[ "$fd_growth" -le "$MAX_FD_GROWTH" ] || fail "open file descriptors grew from $fds_before to $fds_after, more than the bound of $MAX_FD_GROWTH"

# 6. SIGTERM (idle) and checks
kill -TERM "$SERVER_PID"
wait_server_exit "$STOP_TIMEOUT"
[ "$SERVER_STATUS" = 0 ] || fail "the server exited with status $SERVER_STATUS after the final SIGTERM (expected 0)"
check_db "$DB" "the database"
check_db "$backup_dir" "the backup"

echo "SOAK PASSED in $(( $(date +%s) - started_at )) s"
exit 0
