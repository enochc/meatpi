#!/usr/bin/env bash
# Build meathandler-server, deploy it to the MeatHandler Pi and restart it.
#
#     scripts/meathandler-deploy.sh               # test, build, deploy, restart
#     scripts/meathandler-deploy.sh --skip-tests  # same, without cargo test
#     scripts/meathandler-deploy.sh --web         # also ship web-dist/ (build it
#                                                 # first with deploy/build-web.sh)
#     scripts/meathandler-deploy.sh --restart     # only restart the service
#     scripts/meathandler-deploy.sh --logs        # only show the recent log
#
# Needs Docker Desktop running (cross builds inside a container) and ssh access
# to the Pi. sudo on the Pi asks for your password once.
#
# Deploying copies the binary and deploy/* to ~/meathandler-install on the Pi
# and runs install.sh there, which keeps the existing certificates, tokens and
# /etc/meathandler/env, adds any new settings, and restarts the service.
#
# Override the target with MH_HOST (default enoch@MeatHandler.local).
# Real addresses and ports come from the repo's gitignored .env (.env.example).
set -euo pipefail

TARGET=armv7-unknown-linux-gnueabihf
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SERVER="$ROOT/meathandler-server"
if [ -f "$ROOT/.env" ]; then set -a; . "$ROOT/.env"; set +a; fi
HOST="${MH_HOST:-enoch@MeatHandler.local}"
: "${MH_LAN_IP:?Set MH_LAN_IP (LAN address of the Pi) in .env}"
: "${MH_HTTP_ADDR:?Set MH_HTTP_ADDR (e.g. 0.0.0.0:<port>) in .env}"
HEALTH="http://$MH_LAN_IP:${MH_HTTP_ADDR##*:}/healthz"

tests=1
web=0
mode=deploy
for arg in "$@"; do
  case "$arg" in
    --skip-tests) tests=0 ;;
    --web) web=1 ;;
    --restart) mode=restart ;;
    --logs) mode=logs ;;
    -h|--help) sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "Unknown option: $arg (try --help)" >&2; exit 2 ;;
  esac
done

step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }

# Wait for the service to answer, then show its last log lines.
check() {
  step "Waiting for the service"
  for _ in $(seq 20); do
    if curl -sf -m 2 "$HEALTH" >/dev/null 2>&1; then
      echo "Up: $HEALTH answers."
      return 0
    fi
    sleep 1
  done
  echo "No answer from $HEALTH after 20 s. Check the log below." >&2
  return 1
}

case "$mode" in
  logs)
    ssh -t "$HOST" 'sudo journalctl -u meathandler -n 40 --no-pager'
    exit 0
    ;;
  restart)
    step "Restarting meathandler on $HOST"
    ssh -t "$HOST" 'sudo systemctl restart meathandler && sleep 2 && sudo journalctl -u meathandler -n 15 --no-pager'
    check
    exit $?
    ;;
esac

cd "$SERVER"

if ! docker info >/dev/null 2>&1; then
  echo "Docker isn't running. Start Docker Desktop (cross builds inside a container) and try again." >&2
  exit 1
fi
command -v cross >/dev/null || { echo "cross isn't installed: cargo install cross" >&2; exit 1; }

COMMIT="$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo unknown)"
if [ -n "$(git -C "$ROOT" status --porcelain -- meathandler-server 2>/dev/null)" ]; then
  COMMIT="$COMMIT + uncommitted changes"
fi

if [ "$tests" = 1 ]; then
  step "cargo test"
  cargo test --quiet
fi

step "Building for the Pi ($TARGET)"
cross build --release --target "$TARGET"
BIN="$SERVER/target/$TARGET/release/meathandler-server"
[ -f "$BIN" ] || { echo "Build finished but $BIN is missing." >&2; exit 1; }

step "Copying to $HOST:~/meathandler-install"
ssh "$HOST" 'mkdir -p ~/meathandler-install'
scp -q "$BIN" "$SERVER"/deploy/* "$HOST:meathandler-install/"
if [ "$web" = 1 ]; then
  [ -f "$SERVER/web-dist/index.html" ] || { echo "No web-dist/ to ship. Build it with deploy/build-web.sh first." >&2; exit 1; }
  ssh "$HOST" 'mkdir -p ~/meathandler-install/web'
  scp -q "$SERVER"/web-dist/* "$HOST:meathandler-install/web/"
  echo "Shipped the web dashboard too."
fi

step "Installing and restarting (sudo asks for your password)"
# SEND_TEST=0: no ntfy test notification on every deploy.
ssh -t "$HOST" "cd ~/meathandler-install && chmod +x install.sh gen-certs.sh && sudo SEND_TEST=0 \
  MH_PUBLIC_HOST='${MH_PUBLIC_HOST:-}' MH_HTTP_ADDR='${MH_HTTP_ADDR:-}' MH_HTTPS_ADDR='${MH_HTTPS_ADDR:-}' \
  MH_HA_UPSTREAM='${MH_HA_UPSTREAM:-}' MH_HA_ADDR='${MH_HA_ADDR:-}' MH_LLM_URL='${MH_LLM_URL:-}' ./install.sh"

check
echo
echo "Deployed $COMMIT to $HOST."
