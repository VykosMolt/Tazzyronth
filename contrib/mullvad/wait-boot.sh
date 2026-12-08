#!/bin/sh
# On early boot (user linger starts before Wi-Fi and Mullvad finish coming up),
# wait briefly for the Mullvad preflight so startup does not raise a false
# preflight failure alert/alarm. Always exits 0 so Tazzyronth still starts if offline.
uptime_secs=$(cut -d. -f1 /proc/uptime 2>/dev/null)
case "$uptime_secs" in
    ''|*[!0-9]*) exit 0 ;;
esac
[ "$uptime_secs" -lt 90 ] || exit 0

preflight="$(dirname "$(readlink -f "$0")")/mullvad-preflight.sh"
[ -x "$preflight" ] || exit 0

i=0
while [ "$i" -lt 30 ]; do
    "$preflight" >/dev/null 2>&1 && exit 0
    sleep 1
    i=$((i + 1))
done
exit 0
