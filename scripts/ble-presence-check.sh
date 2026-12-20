#!/usr/bin/env bash
# Check HomeVoice BLE room presence end to end: phone beacon, Pi scanner, MeatHandler.
#
#     scripts/ble-presence-check.sh
#
# Before running: open HomeVoice on the phone, on home Wi-Fi, and keep the phone
# near the Office Pi. Output is also saved to scripts/ble-presence-check.log
# (no tokens or passwords are printed). sudo on the Pi asks for your password once.
#
# MH_HOST overrides the Pi (default enoch@MeatHandler.local).
# ANDROID_SERIAL picks the phone if several adb devices are attached.
set -uo pipefail
HOST="${MH_HOST:-enoch@MeatHandler.local}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LOG="$ROOT/scripts/ble-presence-check.log"
PKG=com.enoch.homevoice
# HomeVoice lives in the HomeArbitrator submodule.
HV=home-arbitrator/homevoice
exec > >(tee "$LOG") 2>&1
h() { printf '\n== %s\n' "$*"; }

h "Repo"
cd "$ROOT"
git log --oneline -1
git status --short -- meathandler-server | sed 's/^/  /'
git -C home-arbitrator status --short -- homevoice/pi-ble homevoice/app/src/main | sed 's/^/  home-arbitrator\//'
echo "scanner md5 in repo: $(md5 -q "$HV/pi-ble/ble_scanner.py" 2>/dev/null || md5sum "$HV/pi-ble/ble_scanner.py" | cut -d' ' -f1)"

h "Phone (adb)"
if [ -z "${ANDROID_SERIAL:-}" ]; then
  for s in $(adb devices | awk 'NR>1 && $2=="device"{print $1}'); do
    adb -s "$s" shell pm list packages "$PKG" 2>/dev/null | grep -q "$PKG" || continue
    m=$(adb -s "$s" shell getprop ro.product.manufacturer | tr -d '\r' | tr 'A-Z' 'a-z')
    if [ -z "${ANDROID_SERIAL:-}" ] || [ "$m" = samsung ]; then ANDROID_SERIAL=$s; fi
  done
fi
if [ -z "${ANDROID_SERIAL:-}" ]; then
  echo "No adb device with HomeVoice installed. Plug in the phone (USB debugging on) or set ANDROID_SERIAL."
else
  A() { adb -s "$ANDROID_SERIAL" shell "$@" | tr -d '\r'; }
  echo "device: $ANDROID_SERIAL $(A getprop ro.product.model), Android $(A getprop ro.build.version.release)"
  A dumpsys package $PKG | grep -E 'versionName|lastUpdateTime|BLUETOOTH_ADVERTISE|ACCESS_FINE_LOCATION|ACCESS_BACKGROUND_LOCATION|POST_NOTIFICATIONS' | sort -u | sed 's/^ */  /'
  echo "bluetooth_on: $(A settings get global bluetooth_on)"
  echo "beacon service:"; A dumpsys activity services $PKG | grep -E 'ServiceRecord|isForeground=' | sed 's/^ */  /'
  echo "prefs:"; A run-as $PKG cat shared_prefs/homevoice.xml 2>/dev/null | grep -E 'beacon_|ble_beacon|home_ssid|name="person|name="url' | sed 's/^ */  /'
  echo "beacon log (last 15):"; adb -s "$ANDROID_SERIAL" logcat -d -s HomeVoiceBLE | tail -15 | sed 's/^/  /'
  echo "advertising (bluetooth_manager):"
  A dumpsys bluetooth_manager | sed -n '/GATT Advertiser Map/,/^ *$/p' | head -60 | sed 's/^ */  /'
fi

h "Pi and MeatHandler ($HOST)"
REMOTE=$(mktemp)
cat >"$REMOTE" <<'PI'
echo "model: $(tr -d '\0' </proc/device-tree/model)  arch: $(uname -m)"
echo "-- bluetooth hardware"
ls /sys/class/bluetooth 2>/dev/null || echo "NO bluetooth controller in /sys/class/bluetooth"
rfkill list bluetooth 2>/dev/null
echo "bluetooth.service: $(systemctl is-active bluetooth)"
timeout 5 bluetoothctl show 2>/dev/null | grep -E 'Controller|Powered|Discovering'
echo "other Bluetooth tools running:"; pgrep -a -f 'bluetoothctl|btmgmt|hcitool|hcidump|btmon|ble_scan|bleak' | grep -v -e homevoice-ble-scanner -e hv-ble || echo "  none"
echo "-- scanner service"
echo "homevoice-ble: enabled=$(systemctl is-enabled homevoice-ble 2>&1) active=$(systemctl is-active homevoice-ble 2>&1)"
[ -f /usr/local/bin/homevoice-ble-scanner.py ] && echo "scanner md5 on Pi:  $(md5sum /usr/local/bin/homevoice-ble-scanner.py | cut -d' ' -f1)"
grep -E '^(ROOM|MEATHANDLER_URL|RSSI_OFFSET|POST_INTERVAL)=' /etc/homevoice-ble.env 2>/dev/null
ST=$(grep -E '^MH_VOICE_TOKEN=' /etc/homevoice-ble.env 2>/dev/null | cut -d= -f2- | tr -d '"')
MT=$(grep -E '^MH_VOICE_TOKEN=' /etc/meathandler/env 2>/dev/null | cut -d= -f2- | tr -d '"')
if [ -z "$MT" ]; then echo "MeatHandler has NO MH_VOICE_TOKEN"; elif [ "$ST" = "$MT" ]; then echo "scanner token matches MeatHandler"; else echo "scanner token DOES NOT match MeatHandler (or is missing)"; fi
PY=$(grep -E '^ExecStart=' /etc/systemd/system/homevoice-ble.service 2>/dev/null | cut -d= -f2 | awk '{print $1}')
echo "python: ${PY:-none}"; ${PY:-python3} -c 'import bleak,sys; print("bleak", getattr(bleak,"__version__","?"))' 2>&1 | tail -1
journalctl -u homevoice-ble -n 20 --no-pager 2>&1
echo "-- meathandler"
echo "meathandler: $(systemctl is-active meathandler)  binary: $(ls -l --time-style=+%F_%T $(systemctl show -p ExecStart --value meathandler | sed 's/.*path=\([^ ;]*\).*/\1/') 2>/dev/null | awk '{print $6}')"
# MeatHandler's plain HTTP port comes from its own settings on the Pi.
MP=$(grep -E '^MH_HTTP_ADDR=' /etc/meathandler/env 2>/dev/null | cut -d= -f2- | tr -d '"' | sed 's/.*://')
echo "presence API:"; curl -s -m 5 -w '  [HTTP %{http_code}]\n' -H "Authorization: Bearer $MT" "http://127.0.0.1:$MP/api/voice/presence"
ls -l /var/lib/meathandler/presence-beacons.json 2>/dev/null && cat /var/lib/meathandler/presence-beacons.json
journalctl -u meathandler --since -3h --no-pager | grep -iE 'presence|homevoice_room' | tail -10
echo "-- 15 s live scan with the service stopped (HomeVoice phones show as [HomeVoice phone])"
[ -f "$HOME_PIBLE/ble_scanner.py" ] && install -m 0755 "$HOME_PIBLE/ble_scanner.py" /usr/local/bin/homevoice-ble-scanner.py
systemctl stop homevoice-ble
timeout 30 ${PY:-python3} /usr/local/bin/homevoice-ble-scanner.py --discover 15 2>&1 | tail -15
echo "-- restarting scanner with the current code, then 25 s of reports"
systemctl restart homevoice-ble; sleep 25
journalctl -u homevoice-ble --since -30s --no-pager | tail -8
curl -s -m 5 -w '  [HTTP %{http_code}]\n' -H "Authorization: Bearer $MT" "http://127.0.0.1:$MP/api/voice/presence"
PI
scp -q "$REMOTE" "$HOST:/tmp/hv-ble-check.sh" && scp -q "$ROOT/$HV/pi-ble/ble_scanner.py" "$HOST:/tmp/hv-ble_scanner.py" \
  && ssh -t "$HOST" 'sudo HOME_PIBLE=/tmp bash -c "cp /tmp/hv-ble_scanner.py /tmp/ble_scanner.py; bash /tmp/hv-ble-check.sh; rm -f /tmp/hv-ble-check.sh /tmp/hv-ble_scanner.py /tmp/ble_scanner.py"'
rm -f "$REMOTE"
echo; echo "Saved to $LOG"
