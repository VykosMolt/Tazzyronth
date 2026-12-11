#!/usr/bin/env bash
# server.sh start|stop  -- local Folia test server (127.0.0.1:25599, rcon 25598)
set -euo pipefail
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
cd "$here/../testserver"
case "${1:-}" in
  start)
    setsid nohup java -Xms512M -Xmx2G -jar folia-26.3-28.jar --nogui > server.out 2>&1 &
    for _ in $(seq 60); do grep -q 'Done (' server.out 2>/dev/null && { grep 'Done (' server.out; exit 0; }; sleep 1; done
    echo "server did not start"; tail -5 server.out; exit 1 ;;
  stop) python3 -I "$here/rcon.py" stop ;;
  *) echo "usage: $0 start|stop"; exit 2 ;;
esac
