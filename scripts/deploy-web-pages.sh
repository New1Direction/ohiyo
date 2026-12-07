#!/usr/bin/env bash
# Build and deploy the static web app (client/) to Cloudflare Pages ($0 compute,
# $0 unlimited egress) behind app.ohiyo.gg, verify the live JS/CSS dependency graph,
# and update OHIYO_EXPECTED_APP_BUNDLE.
#
#   scripts/deploy-web-pages.sh
#
# Needs `bun` (or `BUN=/path/to/bun`), `wrangler` logged in to Cloudflare, and `gh`.
set -euo pipefail

CF_PAGES_PROJECT="${CF_PAGES_PROJECT:-ohiyo-app}"
APP_URL="${APP_URL:-https://app.ohiyo.gg}"
REPO="${GITHUB_REPOSITORY:-New1Direction/ohiyo}"
BUN_BIN="${BUN:-bun}"
root="$(cd "$(dirname "$0")/.." && pwd)"

(cd "$root/client" && "$BUN_BIN" run build)
wrangler pages deploy "$root/client/dist" --project-name "$CF_PAGES_PROJECT" --branch main

workdir="$(mktemp -d)"
trap 'rm -rf "$workdir"' EXIT
curl -fsS --max-time 20 "${APP_URL%/}/" > "$workdir/app.html"
if ! assets="$(python3 "$root/scripts/app-bundle-assets.py" "$APP_URL" "$workdir/app.html")"; then
  echo "Could not validate the bundles at $APP_URL; expected bundle variable was not updated." >&2
  exit 1
fi
js="$(grep -E '^assets/index-[A-Za-z0-9_-]+\.js$' <<<"$assets" | head -1)"
echo "Live bundle: $js (JS/CSS graph validated)"

gh variable set OHIYO_EXPECTED_APP_BUNDLE --repo "$REPO" --body "$js"
echo "OHIYO_EXPECTED_APP_BUNDLE updated."
