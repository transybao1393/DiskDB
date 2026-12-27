#!/usr/bin/env bash
# Smoke test of the DiskDB Docker image.
#
#   scripts/docker/smoke-test.sh IMAGE
#
# Needs docker and redis-cli. Starts containers named diskdb-smoke-<pid> with
# a volume of the same name, publishes the server on 127.0.0.1:SMOKE_PORT
# (default 6640), and removes both at the end.
#
# Checks, in order:
#   1. without a password the container refuses to start (protected mode)
#   2. with a password it starts, runs as a non-root user and answers
#      PING, SET/GET, a 3000-field hash and BACKUP from outside the container
#   3. the image's health check reports healthy
#   4. `docker stop` ends it with exit status 0, well inside the stop timeout
#   5. a new container on the same volume serves the same data
#   6. `diskdb check` in the container passes for the database and the backup
#
# Exit status: 0 when every check passed, 1 otherwise, 2 for bad usage.

set -u

IMAGE=${1:-}
if [ -z "$IMAGE" ]; then
    echo "usage: $0 IMAGE" >&2
    exit 2
fi
for tool in docker redis-cli; do
    command -v "$tool" >/dev/null || { echo "smoke: $tool is not installed" >&2; exit 2; }
done

PORT=${SMOKE_PORT:-6640}
NAME=diskdb-smoke-$$
VOLUME=$NAME
FIELDS=3000
# docker stop sends SIGKILL after 10 s by default; a clean stop must be
# well under that.
STOP_LIMIT_SECS=${SMOKE_STOP_LIMIT_SECS:-8}
export DISKDB_PASSWORD=smoke-test-password
# redis-cli reads its password from here, so it is on no command line.
export REDISCLI_AUTH=$DISKDB_PASSWORD

cleanup() {
    status=$?
    docker rm -f "$NAME" >/dev/null 2>&1
    docker volume rm "$VOLUME" >/dev/null 2>&1
    exit "$status"
}
trap cleanup EXIT

fail() {
    echo "SMOKE TEST FAILED: $*" >&2
    echo "--- container log" >&2
    docker logs "$NAME" 2>&1 | tail -n 40 >&2
    exit 1
}

ok() { echo "ok: $*"; }

cli() { redis-cli -h 127.0.0.1 -p "$PORT" "$@"; }

# expect <expected> <what> <command...>: the reply must be exactly <expected>.
expect() {
    expected=$1; what=$2; shift 2
    got=$(cli "$@" 2>&1)
    [ "$got" = "$expected" ] || fail "$what: expected '$expected', got '$got'"
    ok "$what"
}

start_container() {
    docker run -d --name "$NAME" -p "127.0.0.1:$PORT:6380" -e DISKDB_PASSWORD \
        -v "$VOLUME:/data" "$IMAGE" >/dev/null || fail "docker run"
    tries=0
    until [ "$(cli PING 2>/dev/null)" = PONG ]; do
        tries=$(( tries + 1 ))
        [ "$tries" -lt 150 ] || fail "no PONG from 127.0.0.1:$PORT within 30 s"
        [ "$(docker inspect -f '{{.State.Running}}' "$NAME" 2>/dev/null)" = true ] \
            || fail "the container exited while starting"
        sleep 0.2
    done
}

# Stop the container and require exit status 0 within the limit.
stop_container() {
    begin=$(date +%s)
    docker stop "$NAME" >/dev/null || fail "docker stop"
    took=$(( $(date +%s) - begin ))
    code=$(docker inspect -f '{{.State.ExitCode}}' "$NAME")
    [ "$code" = 0 ] || fail "after docker stop the exit status is $code, expected 0 ($1)"
    [ "$took" -le "$STOP_LIMIT_SECS" ] || fail "docker stop took $took s, more than $STOP_LIMIT_SECS s ($1)"
    ok "docker stop: exit status 0 after $took s ($1)"
    docker rm "$NAME" >/dev/null || fail "docker rm"
}

docker volume create "$VOLUME" >/dev/null || { echo "smoke: cannot create a volume" >&2; exit 1; }

# 1. no password: protected mode must refuse to start.
output=$(docker run --rm -e DISKDB_PASSWORD= "$IMAGE" 2>&1)
code=$?
[ "$code" = 2 ] || { echo "$output" >&2; fail "without a password the container exited with status $code, expected 2"; }
case $output in
    *"Protected mode"*) ok "without a password the container refuses to start (status 2)" ;;
    *) echo "$output" >&2; fail "without a password the message does not mention protected mode" ;;
esac

# 2. with a password
start_container
ok "the container answers PING on the published port"

uid=$(docker exec "$NAME" id -u) || fail "docker exec id"
[ "$uid" != 0 ] || fail "the server runs as root"
ok "the server runs as uid $uid"

got=$(env -u REDISCLI_AUTH redis-cli -h 127.0.0.1 -p "$PORT" PING 2>&1)
case $got in
    *NOAUTH*) ok "a connection without the password is refused" ;;
    *) fail "PING without the password: expected NOAUTH, got '$got'" ;;
esac

expect OK "SET" SET smoke:key "a value with spaces"
expect "a value with spaces" "GET" GET smoke:key

replies=$(seq 1 "$FIELDS" | sed 's/.*/HSET smoke:hash field& value&/' | cli | sort | uniq -c | tr -s ' ' | sed 's/^ //')
[ "$replies" = "$FIELDS 1" ] || fail "HSET of $FIELDS fields: expected $FIELDS replies of 1, got '$replies'"
ok "HSET of $FIELDS fields"
lines=$(cli HGETALL smoke:hash | wc -l | tr -d ' ')
[ "$lines" = $(( FIELDS * 2 )) ] || fail "HGETALL: expected $(( FIELDS * 2 )) lines, got $lines"
ok "HGETALL returns $FIELDS fields"
expect "value$FIELDS" "HGET of the last field" HGET smoke:hash "field$FIELDS"

expect /data/backups/smoke "BACKUP" BACKUP smoke
docker exec "$NAME" test -d /data/backups/smoke || fail "the backup directory is not in the volume"
ok "the backup is in the volume"

# 3. health check
tries=0
until [ "$(docker inspect -f '{{.State.Health.Status}}' "$NAME")" = healthy ]; do
    tries=$(( tries + 1 ))
    [ "$tries" -lt 60 ] || fail "the health check is '$(docker inspect -f '{{.State.Health.Status}}' "$NAME")' after 60 s"
    sleep 1
done
ok "the health check reports healthy"

# 4. stop
stop_container "first run"

# 5. same volume, new container
start_container
expect "a value with spaces" "GET after restart" GET smoke:key
lines=$(cli HGETALL smoke:hash | wc -l | tr -d ' ')
[ "$lines" = $(( FIELDS * 2 )) ] || fail "HGETALL after restart: expected $(( FIELDS * 2 )) lines, got $lines"
ok "HGETALL after restart returns $FIELDS fields"
expect value1 "HGET after restart" HGET smoke:hash field1
stop_container "second run"

# 6. offline checks, with the server stopped
docker run --rm -v "$VOLUME:/data" "$IMAGE" check || fail "diskdb check of the database"
ok "diskdb check of the database"
docker run --rm -v "$VOLUME:/data" "$IMAGE" check --path /data/backups/smoke || fail "diskdb check of the backup"
ok "diskdb check of the backup"

echo "SMOKE TEST PASSED"
exit 0
