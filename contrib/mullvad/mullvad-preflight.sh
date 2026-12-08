#!/bin/sh
# Tazzyronth preflight: exit 0 only while Mullvad is in the state every account requires.
# The first line printed is the reason shown in the alert. Add further requirements below.
status=$(mullvad status 2>/dev/null) || { echo "Mullvad is not answering"; exit 1; }
case "$status" in
    Connected*) ;;
    *) echo "Mullvad is not connected"; exit 1 ;;
esac
mullvad lockdown-mode get | grep -qi ': *on' || { echo "Mullvad lockdown mode is off"; exit 1; }
mullvad tunnel get | grep -qi 'quantum resistance: *on' || { echo "Mullvad quantum resistance is off"; exit 1; }
exit 0
