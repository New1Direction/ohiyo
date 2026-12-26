# Ohiyo Self-Hosting Stack

Single-host Docker Compose v2 baseline (`server` + `web` + Caddy TLS `proxy`).

See the full operator guide at [docs/self-hosting.md](../../docs/self-hosting.md) for prerequisites, upgrade steps, and off-host recovery drills.

## Quickstart

```bash
cd infra/selfhost
umask 077
cp .env.example .env
# Generate JWT_SECRET and OHIYO_TOTP_KEY in .env (at least 32 chars each)
# Set OHIYO_DOMAIN and OHIYO_VERSION in .env

# The server container runs as non-root UID 10001 and bind-mounts ./data
sudo install -d -o 10001 -g 10001 -m 0700 data

docker compose config --quiet
docker compose build server web
docker compose up -d
```

To run it at home without opening ports, add `compose.tunnel.yaml`: see
[At home, behind a Cloudflare Tunnel](../../docs/self-hosting.md#at-home-behind-a-cloudflare-tunnel).

## Backups

Use `backup.sh` to stop the `server` container cleanly, archive all of `data/` (SQLite + WAL + uploads), and generate a `.sha256` checksum:

```bash
sudo bash backup.sh /var/backups/ohiyo/backup-$(date +%Y-%m-%d).tar.gz
docker compose start server
```
