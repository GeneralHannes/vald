#!/usr/bin/env bash
# Starts mosh against this machine with a delayed network in between:
# mosh-client -> udpdelay.py (DELAY each way) -> mosh-server -> bash
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
delay=${MOSH_DELAY:-0.25}
server_port=${MOSH_SERVER_PORT:-60151}
relay_port=${MOSH_RELAY_PORT:-60152}
bin=${MOSH_BIN:+$MOSH_BIN/}   # MOSH_BIN=dir to use a particular mosh build
line=$(${bin}mosh-server new -i 127.0.0.1 -p "$server_port" -c 256 -l LANG=C.UTF-8 -- /bin/bash -l 2>/dev/null | grep 'MOSH CONNECT')
read -r _ _ port key <<<"$line"
python3 "$here/udpdelay.py" "$relay_port" "$port" "$delay" &
relay=$!
trap 'kill $relay 2>/dev/null' EXIT
MOSH_KEY=$key ${bin}mosh-client 127.0.0.1 "$relay_port"
