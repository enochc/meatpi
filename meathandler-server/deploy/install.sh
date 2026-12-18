#!/usr/bin/env bash
# Run on the Pi from the folder holding the binary and these files:
#   sudo ./install.sh
# Safe to re-run: keeps the existing CA, token and dashboard password.
set -euo pipefail
cd "$(dirname "$0")"
HOST_IP="${HOST_IP:-$(hostname -I | awk '{print $1}')}"
# Real hostnames and ports are never committed. scripts/meathandler-deploy.sh
# passes them in from the local .env; otherwise they come from $ENV.
ENV=/etc/meathandler/env
PUBLIC_HOST="${MH_PUBLIC_HOST:-$(grep '^MH_PUBLIC_HOST=' "$ENV" 2>/dev/null | cut -d= -f2- || true)}"
USER_HOME="$(getent passwd "${SUDO_USER:-root}" | cut -d: -f6)"
SSL_DIR="${SSL_DIR:-$USER_HOME/meathandler-ssl}"
CERTS=/etc/meathandler/certs

id meathandler >/dev/null 2>&1 || useradd --system --home /var/lib/meathandler --shell /usr/sbin/nologin meathandler
install -d -o meathandler -g meathandler -m 750 /var/lib/meathandler
install -d -m 755 /etc/meathandler
install -m 755 meathandler-server /usr/local/bin/meathandler-server

# The Slint dashboard for the browser (built by build-web.sh), if shipped.
if [ -f web/index.html ]; then
  rm -rf /usr/local/share/meathandler/web
  install -d -m 755 /usr/local/share/meathandler/web
  install -m 644 web/* /usr/local/share/meathandler/web/
  echo "Installed web dashboard"
fi

# Local CA cert, for clients that connect by IP.
if [ ! -f "$CERTS/server.crt" ]; then
  bash ./gen-certs.sh "$HOST_IP" "$CERTS"
fi

# Public No-IP cert, if one has been downloaded next to its key.
PUB_CERT="$(ls "$SSL_DIR"/*.pem 2>/dev/null | head -1 || true)"
if [ -n "$PUB_CERT" ] && [ -n "$PUBLIC_HOST" ] && [ -f "$SSL_DIR/$PUBLIC_HOST.key" ]; then
  install -m 644 "$PUB_CERT" "$CERTS/public.crt"
  install -m 640 "$SSL_DIR/$PUBLIC_HOST.key" "$CERTS/public.key"
  echo "Installed public certificate from $PUB_CERT"
fi
chown -R root:meathandler "$CERTS"
chmod 640 "$CERTS/server.key"
chmod 600 "$CERTS/ca.key"

touch "$ENV"
set_default() { grep -q "^$1=" "$ENV" || echo "$1=$2" >> "$ENV"; }
set_default MH_TOKEN "$(openssl rand -hex 24)"
set_default MH_DASH_USER enoch
set_default MH_DASH_PASS "$(openssl rand -base64 18 | tr -d '/+=' | cut -c1-16)"
set_default MH_DB /var/lib/meathandler/meathandler.db
set_default MH_TLS_CERT "$CERTS/server.crt"
set_default MH_TLS_KEY "$CERTS/server.key"
if [ -f "$CERTS/public.crt" ]; then
  set_default MH_PUBLIC_HOST "$PUBLIC_HOST"
  set_default MH_PUBLIC_CERT "$CERTS/public.crt"
  set_default MH_PUBLIC_KEY "$CERTS/public.key"
fi
set_default MH_WEB_DIR /usr/local/share/meathandler/web
# How often a post is kept in history (latest values always update).
set_default MH_HISTORY_DRIVING_SECS 0
set_default MH_HISTORY_CHARGING_SECS 60
set_default MH_HISTORY_IDLE_SECS 600
# Voice commands from the phone app (POST /api/voice). The LLM is llama-server
# on the EVK. Add MH_HA_TOKEN (a Home Assistant long-lived token) by hand.
set_default MH_VOICE_TOKEN "$(openssl rand -hex 24)"
# To hand voice to Home Arbitrator (and serve its /v1 API through this TLS
# port), add by hand: MH_ARBITRATOR_URL=http://<ARB_LISTEN> and
# MH_ARBITRATOR_TOKEN=<token from `arbitrator client add meathandler`>.
# Remove them to go back to MeatHandler's own voice pipeline.
# House facts the voice assistant remembers, and its command log. The log
# rotates at MH_VOICE_LOG_MAX_MB per file, keeping MH_VOICE_LOG_KEEP old files
# (default at most ~20 MB in all); MH_VOICE_LOG_MAX_MB=0 turns it off.
set_default MH_FACTS_FILE /var/lib/meathandler/house-facts.md
set_default MH_VOICE_LOG /var/lib/meathandler/voice-log.jsonl
set_default MH_VOICE_LOG_MAX_MB 5
set_default MH_VOICE_LOG_KEEP 3
# Which of the LLM's spoken answers voice uses; written with the defaults on
# first start, edit it any time (see house.rs).
set_default MH_ANSWER_RULES /var/lib/meathandler/answer-rules.json
set_default RUST_LOG info
# Addresses and ports (listeners, Home Assistant upstream, the LLM). They come
# from the deploy machine's .env on a first install; see .env.example.
# MH_HA_ADDR is Home Assistant's own HTTPS port: forward it on the router too.
for key in MH_HTTP_ADDR MH_HTTPS_ADDR MH_HA_UPSTREAM MH_HA_ADDR MH_LLM_URL; do
  if [ -n "${!key:-}" ]; then
    set_default "$key" "${!key}"
  elif ! grep -q "^$key=" "$ENV"; then
    echo "No $key in $ENV yet: add $key=... there and re-run."
  fi
done
# Phone alerts via ntfy. The topic name is the secret, so make it unguessable.
set_default MH_NTFY_TOPIC "meathandler-$(openssl rand -hex 12)"
set_default MH_PLUG_ALERT_SECS 120
set_default MH_NOTIFY_CHARGE_START 1
chown root:meathandler "$ENV"
chmod 640 "$ENV"

install -m 644 meathandler.service /etc/systemd/system/meathandler.service
systemctl daemon-reload
systemctl enable meathandler >/dev/null
systemctl restart meathandler
sleep 1
systemctl --no-pager --lines=5 status meathandler || true

echo
port_of() { grep "^$1=" "$ENV" | cut -d= -f2- | sed 's/.*://'; }
echo "Dashboard:  https://${PUBLIC_HOST:-$HOST_IP}:$(port_of MH_HTTPS_ADDR)/  (or http://$HOST_IP:$(port_of MH_HTTP_ADDR)/ at home)"
echo "Login:      $(grep ^MH_DASH_USER= "$ENV" | cut -d= -f2) / $(grep ^MH_DASH_PASS= "$ENV" | cut -d= -f2)"
echo "Home Assistant: https://${PUBLIC_HOST:-$HOST_IP}:$(port_of MH_HA_ADDR)/"
echo "WiCAN token: $(grep ^MH_TOKEN= "$ENV" | cut -d= -f2)"
TOPIC="$(grep ^MH_NTFY_TOPIC= "$ENV" | cut -d= -f2)"
echo "ntfy topic: $TOPIC   (subscribe to this in the ntfy app)"
if [ -n "${SEND_TEST:-1}" ] && [ "${SEND_TEST:-1}" != 0 ]; then
  curl -s -m 10 -H "Title: MeatHandler alerts are set up" -d "You will get a ping here if the EV6 is plugged in but not charging." \
    "https://ntfy.sh/$TOPIC" >/dev/null && echo "Sent a test notification to the topic."
fi
