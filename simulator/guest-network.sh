#!/bin/sh
set -eu
link=$1
shift
ip link set lo up
ip addr add 192.168.0.1/24 dev lo
ip addr add 192.168.0.2/24 dev lo
# The loopback endpoints represent the instrument AP and phone on the bench.
pids=
trap 'kill $pids 2>/dev/null || true' EXIT
trap 'exit 0' TERM INT
for port in 10086 10950; do
    socat "UNIX-LISTEN:$link/tcp-$port,fork,unlink-early,mode=0600" \
        "TCP4:192.168.0.1:$port,bind=192.168.0.2,nodelay,connect-timeout=2" &
    pids="$pids $!"
done
if [ "${AE5_PROJECTION_RIG_TEST:-}" = 1 ]; then
    for port in 7240 8240 9240 9241 9242 9340; do
        socat "TCP4-LISTEN:$port,bind=192.168.0.2,fork,reuseaddr" "UNIX-CONNECT:$link/phone-$port" &
        pids="$pids $!"
    done
    socat "UNIX-RECV:$link/phone-discovery,unlink-early,mode=0600" \
        "UDP4-SENDTO:192.168.0.1:7999,bind=192.168.0.2" &
    pids="$pids $!"
fi
"$@" &
pids="$pids $!"
wait "$!"
