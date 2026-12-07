# Hosted Community Cost Model

Ohiyo's Instant Servers pricing target is simple: free servers can sleep or share pooled SQLite-per-tenant hosts; paid servers stay on dedicated VMs for less than one Discord Nitro for the whole community.

The paid plan is billed through Stripe at the price in `STRIPE_PRICE_ID` (planned: $8/month per community) and is only sold where Instant Servers really run; see `GO-LIVE.md` §3b. "Stays on" means Ohiyo never puts a paid server to sleep; there is no uptime SLA yet.

Live model endpoint:

```text
GET /api/v1/reliability/cost-model?communities=100&paid=20&free_active_ratio=0.15&architecture=pooled
```

## Public assumptions (pooled default vs dedicated)

| Line item | Pooled (`architecture=pooled`, default) | Dedicated (`architecture=dedicated`) |
|---|---:|---:|
| Shared control plane (Fly API; web UI on Cloudflare Pages `$0`) | `$6.00/mo` | `$6.00/mo` |
| Shared push/status relay + CF Worker cron monitor | `$2.00/mo` | `$2.00/mo` |
| Paid always-on instance (VM + 1 GB volume) | `$3.45/mo` per paid | `$3.45/mo` per paid |
| Free tier compute + storage | `$6.50/mo` per 100 free communities | `$0.45/mo` 3 GB volume + `$0.65 × active_ratio` per free |
| Payment processing (Stripe `2.9% + $0.30` on `$8`) | `$0.532/mo` per paid | `$0.532/mo` per paid |
| R2 object storage + Litestream WAL backups | `$0.04/mo` per community | `$0.04/mo` per community |
| Observability + alerts | `$0.02/mo` per community | `$0.02/mo` per community |
| Paid tier gross revenue | `$8.00/mo` per paid | `$8.00/mo` per paid |

These are planning numbers, not invoices. Always update from live Fly, Cloudflare, Stripe, push, and observability bills.

## Pooled free tier & Fly autostop/autostart

- Enable `OHIYO_POOLED_FREE_TIER=1` to place new free communities on isolated SQLite databases (`OHIYO_TENANT_DATA_DIR/<instance_id>/ohiyo.db`) managed by an LRU router pool (`OHIYO_TENANT_POOL_MAX`, default 64 open communities).
- Dedicated Fly machines enable `autostop = "stop"` and `autostart = true`, and automatically destroy newly created volumes if machine launch fails.
- Export/graduate (`/instances/{id}/export` and `/api/v1/server-pack`) stays available for free and paid servers alike so communities never face lock-in.

## Examples

1,000 communities (50 paid, 950 free):

```bash
curl 'https://api.ohiyo.gg/api/v1/reliability/cost-model?communities=1000&paid=50&architecture=pooled' | jq
curl 'https://api.ohiyo.gg/api/v1/reliability/cost-model?communities=1000&paid=50&architecture=dedicated' | jq
```
