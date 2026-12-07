# Ohiyo Cloudflare Worker Uptime Monitor

Lightweight Cron Trigger worker checking public endpoints (`/healthz`, `/api/v1/reliability/status`, web app, and landing site) every 5 minutes on Cloudflare Workers' free tier instead of burning ~1,440 GitHub Actions jobs/month.

## Deploy

```bash
cd infra/monitoring
npx wrangler secret put ALERT_WEBHOOK_URL
npx wrangler deploy
```

`.github/workflows/reliability-alerts.yml` remains as a 6-hour backup sweep and manual trigger for the authenticated Instant Server create/health/delete smoke test.
