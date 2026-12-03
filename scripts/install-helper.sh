#!/usr/bin/env bash
# Install (or repair) a home-video-helper on this box and push the shared
# token into the home video website.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/JugglerMaster/home-video/main/scripts/install-helper.sh \
#     | bash -s -- --nas-url http://<nas-host>:8080 [--worker-id <name>]
#
# Runs with root via sudo where needed. Prompts for the NAS admin password
# (or skip the prompt by setting HOME_VIDEO_ADMIN_PASSWORD).
set -euo pipefail

NAS_URL=""
WORKER_ID="$(hostname -s)"
while [ $# -gt 0 ]; do
    case "$1" in
        --nas-url)   NAS_URL="$2"; shift 2 ;;
        --worker-id) WORKER_ID="$2"; shift 2 ;;
        --help|-h)
            echo "Usage: install-helper.sh --nas-url URL [--worker-id NAME]"
            exit 0 ;;
        *) echo "unknown argument: $1 (use --help)" >&2; exit 1
            ;;
    esac
done
if [ -z "$NAS_URL" ]; then
    echo "error: --nas-url is required (e.g. --nas-url http://192.168.1.33:8080)" >&2
    exit 1
fi
NAS_DISPLAY="${NAS_URL#http://}"
NAS_DISPLAY="${NAS_DISPLAY#https://}"
NAS_DISPLAY="${NAS_DISPLAY%/}"

SUDO=""
[ "$(id -u)" != "0" ] && SUDO="sudo"

HELPER_DIR="/opt/home-video-helper"
BIN_DIR="$HELPER_DIR/bin"
SOURCE_DIR="$HELPER_DIR/src"
ENV_FILE="/etc/home-video-helper.env"
SERVICE_FILE="/etc/systemd/system/home-video-helper.service"

# ── token: persistent per-box ──────────────────────────────────────────────
TOKEN=""
if [ -f "$ENV_FILE" ] && grep -q '^HOME_VIDEO_HELPER_TOKEN=' "$ENV_FILE"; then
    TOKEN="$(grep '^HOME_VIDEO_HELPER_TOKEN=' "$ENV_FILE" | head -1 | cut -d= -f2- | tr -d '\r')"
fi
if [ -z "$TOKEN" ]; then
    TOKEN="$(openssl rand -hex 24)"
    echo "==> Generated token (stored in $ENV_FILE)"
fi

# ── authenticate to the NAS website + push remote_compute settings ─────────
# Single python process: cookiejar handles session cookies, password
# passed through an environment variable.
PASSWORD="${HOME_VIDEO_ADMIN_PASSWORD:-}"
if [ -z "$PASSWORD" ]; then
    # stdin is the curl pipe when this runs via "curl | bash -s" — the
    # script's own input. The password must come from the terminal instead.
    if [ -t 0 ]; then
        read -r -s -p "NAS admin password: " PASSWORD; echo
    else
        read -r -s -p "NAS admin password: " PASSWORD < /dev/tty; echo > /dev/tty
    fi
fi

export HOME_VIDEO_ADMIN_PASSWORD="$PASSWORD"

python3 - "$NAS_URL" "$TOKEN" <<'PY'
import json, sys, os, urllib.request, urllib.error, http.cookiejar

nas_url = sys.argv[1].rstrip("/")
token = sys.argv[2]
password = os.environ["HOME_VIDEO_ADMIN_PASSWORD"]
jar = http.cookiejar.CookieJar()

def opener_factory():
    return urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar))

def request(url, method="GET", body=None):
    opener = opener_factory()
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Content-Type": "application/json"},
        method=method,
    )
    return opener.open(req).read()

try:
    login_body = request(nas_url + "/admin/login", "POST", {"password": password})
except Exception:
    try:
        # try without cookiejar — some servers reject jar-less requests
        opener = urllib.request.build_opener()
        opener.open(urllib.request.Request(
            nas_url + "/admin/login",
            data=json.dumps({"password": password}).encode(),
            headers={"Content-Type": "application/json"},
            method="POST"))
    except Exception as e2:
        print(f"error: login to the NAS website failed ({e2})", file=sys.stderr)
        sys.exit(1)

try:
    settings = json.loads(request(nas_url + "/api/settings"))
except Exception as e:
    print(f"error: GET /api/settings failed ({e})", file=sys.stderr)
    sys.exit(1)

current = settings.get("remote_compute") or {}
settings["remote_compute"] = {
    "enabled": True,
    "token": token,
    "local_fallback_seconds": current.get("local_fallback_seconds") or 60,
    "lease_seconds": current.get("lease_seconds") or 600,
    "max_jobs": current.get("max_jobs") or 1,
    "local_conversion_allowed": current.get("local_conversion_allowed", True),
}

try:
    resp_body = request(nas_url + "/api/settings", "POST", settings)
    resp = json.loads(resp_body)
except Exception as e:
    print(f"error: POST /api/settings failed ({e})", file=sys.stderr)
    sys.exit(1)

print("==> Remote compute enabled on the NAS website — token pushed")
PY

echo "==> Token written to $ENV_FILE (this box)"
TOKEN_MASKED="…${TOKEN: -6}"

# ── ensure the helper binary ─────────────────────────────────────────────────
echo "==> Ensuring the helper binary ($BIN_DIR/home-video-helper)"
if [ ! -x "$BIN_DIR/home-video-helper" ]; then
    if [ ! -d "$SOURCE_DIR" ]; then
        echo "==> Cloning home-video into $SOURCE_DIR"
        $SUDO git clone --depth 1 https://github.com/JugglerMaster/home-video "$SOURCE_DIR"
    else
        $SUDO git -C "$SOURCE_DIR" fetch origin
        $SUDO git -C "$SOURCE_DIR" merge --ff-only origin/main
    fi

    # ffmpeg + ffprobe required
    missing=false
    command -v ffmpeg >/dev/null 2>&1 || missing=true
    command -v ffprobe >/dev/null 2>&1 || missing=true
    if [ "$missing" = "true" ]; then
        echo "==> Installing ffmpeg"
        $SUDO apt-get update
        $SUDO apt-get install -y ffmpeg
    fi

    if ! command -v cargo >/dev/null 2>&1; then
        echo "==> Installing cargo via apt-get"
        $SUDO apt-get update
        $SUDO apt-get install -y cargo
    fi

    echo "==> Building home-video-helper"
    $SUDO bash -c "cd '$SOURCE_DIR' && cargo build --release --bin home-video-helper"

    $SUDO mkdir -p "$BIN_DIR"
    $SUDO cp "$SOURCE_DIR/target/release/home-video-helper" "$BIN_DIR/home-video-helper"
    $SUDO chmod +x "$BIN_DIR/home-video-helper"
    echo "==> Built and installed the helper binary"
else
    echo "==> Helper binary already present — not rebuilding"
fi

# ── environment file ────────────────────────────────────────────────────────
echo "==> Writing $ENV_FILE"
$SUDO tee "$ENV_FILE" >/dev/null <<EOF
HOME_VIDEO_HELPER_TOKEN=$TOKEN
HOME_VIDEO_HELPER_NAS_URL=$NAS_URL
HOME_VIDEO_HELPER_WORKER_ID=$WORKER_ID
EOF
$SUDO chown root:root "$ENV_FILE"
$SUDO chmod 600 "$ENV_FILE"

# ── systemd unit ────────────────────────────────────────────────────────────
echo "==> Writing $SERVICE_FILE"
$SUDO tee "$SERVICE_FILE" >/dev/null <<EOF
[Unit]
Description=Home Video remote-compute helper
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=root
EnvironmentFile=/etc/home-video-helper.env
ExecStart=/opt/home-video-helper/bin/home-video-helper --nas-url \${HOME_VIDEO_HELPER_NAS_URL} --worker-id \${HOME_VIDEO_HELPER_WORKER_ID}
Restart=always
RestartSec=10
NoNewPrivileges=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
EOF

$SUDO systemctl daemon-reload
$SUDO systemctl enable --now home-video-helper

echo ""
echo "==> Done."
echo "  NAS:        ${NAS_DISPLAY}"
echo "  Worker id:  $WORKER_ID"
echo "  Token:      masked (…${TOKEN: -6}) — also visible in the website Admin tab"
echo "  Service:    $SUDO systemctl status home-video-helper --no-pager"
echo "  Logs:       $SUDO journalctl -u home-video-helper -f"
