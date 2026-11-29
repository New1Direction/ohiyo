#!/usr/bin/env bash
# Deploy the web app (client/) to Fly.io behind app.ohiyo.gg, then tell the
# reliability check which build to expect.
#
#   scripts/deploy-web.sh
#
# Needs `fly` logged in with access to the app, and `gh` for the last step.
set -euo pipefail

FLY_WEB_APP="${FLY_WEB_APP:-ohiyo-web}"
APP_URL="${APP_URL:-https://app.ohiyo.gg}"
REPO="${GITHUB_REPOSITORY:-New1Direction/ohiyo}"
root="$(cd "$(dirname "$0")/.." && pwd)"

# Build from the repository root: the client imports shared brand assets outside client/.
fly deploy "$root" --config "$root/client/fly.toml" --app "$FLY_WEB_APP"

# Validate the live graph before updating freshness. Vite may load all CSS from JS.
workdir="$(mktemp -d)"
trap 'rm -rf "$workdir"' EXIT
curl -fsS --max-time 20 "${APP_URL%/}/" > "$workdir/app.html"
if ! assets="$(python3 "$root/scripts/app-bundle-assets.py" "$APP_URL" "$workdir/app.html")"; then
  echo "Could not validate the bundles at $APP_URL; expected bundle variable was not updated." >&2
  exit 1
fi
js="$(grep -E '^assets/index-[A-Za-z0-9_-]+\.js$' <<<"$assets" | head -1)"
echo "Live bundle: $js (JS/CSS graph validated)"

# The entry JS hash identifies the build, including its lazy CSS dependencies.
gh variable set OHIYO_EXPECTED_APP_BUNDLE --repo "$REPO" --body "$js"
echo "OHIYO_EXPECTED_APP_BUNDLE updated."
