#!/bin/bash
# Container health check for the DiskDB image, with no tool but bash.
#
# Healthy means the server answers on its TCP port: the script connects to
# the loopback address, sends PING on the line protocol and waits for one
# reply line. Any reply counts, including the error a server with a
# password gives to an unauthenticated PING, so the check needs no
# password. With TLS on, a plain PING gets no reply, and with DISKDB_TCP=off
# there is no port: the check is then a successful TCP connection, or the
# presence of the Unix socket.
#
# Exit status: 0 healthy, 1 not.

port=${DISKDB_PORT:-6380}

case $(printf '%s' "${DISKDB_TCP:-on}" | tr '[:upper:]' '[:lower:]') in
    off|false|0)
        [ -n "${DISKDB_UNIX_SOCKET:-}" ] && [ -S "$DISKDB_UNIX_SOCKET" ]
        exit $?
        ;;
esac

# The server listens on DISKDB_BIND; 0.0.0.0 and :: include loopback.
host=127.0.0.1
case ${DISKDB_BIND:-127.0.0.1} in
    0.0.0.0|127.*) ;;
    ::|::1) host=::1 ;;
    *) host=$DISKDB_BIND ;;
esac

exec 3<>"/dev/tcp/$host/$port" || exit 1

case $(printf '%s' "${DISKDB_USE_TLS:-}" | tr '[:upper:]' '[:lower:]') in
    true|1|on|yes) exit 0 ;;
esac

printf 'PING\r\n' >&3 || exit 1
IFS= read -r -t 3 reply <&3 || exit 1
[ -n "$reply" ]
