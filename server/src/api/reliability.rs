//! Public reliability/status primitives and hosted-community cost model.
//! These endpoints expose operational health without leaking user content or secrets.

use axum::{
    extract::{Query, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};

use crate::{types::now_unix, AppState};

#[derive(Debug, Serialize)]
pub struct ComponentStatus {
    pub name: &'static str,
    pub status: &'static str,
    pub detail: String,
}

#[derive(Debug, Serialize)]
pub struct StatusSummary {
    pub ok: bool,
    pub generated_at: i64,
    pub uptime_seconds: i64,
    pub components: Vec<ComponentStatus>,
}

#[derive(Debug, Deserialize)]
pub struct CostQuery {
    pub communities: Option<u32>,
    pub paid: Option<u32>,
    pub free_active_ratio: Option<f64>,
    pub architecture: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CostLine {
    pub label: &'static str,
    pub monthly_usd: f64,
    pub note: &'static str,
}

#[derive(Debug, Serialize)]
pub struct CostModel {
    pub architecture: &'static str,
    pub communities: u32,
    pub paid: u32,
    pub free: u32,
    pub estimated_monthly_usd: f64,
    pub estimated_revenue_usd: f64,
    pub stripe_fees_usd: f64,
    pub gross_margin_usd: f64,
    pub assumptions: Vec<CostLine>,
    pub note: &'static str,
}

fn round2(n: f64) -> f64 {
    (n * 100.0).round() / 100.0
}

/// GET /api/v1/reliability/status — public, content-free status summary.
pub async fn status_summary(
    State(state): State<AppState>,
) -> Result<Json<StatusSummary>, (StatusCode, String)> {
    let now = now_unix();
    let mut components = Vec::new();
    let mut ok = true;

    match sqlx::query("SELECT 1").execute(&state.db).await {
        Ok(_) => components.push(ComponentStatus {
            name: "database",
            status: "ok",
            detail: "SQLite query succeeded".into(),
        }),
        Err(e) => {
            ok = false;
            tracing::error!("reliability db check failed: {e}");
            components.push(ComponentStatus {
                name: "database",
                status: "degraded",
                detail: "SQLite query failed".into(),
            });
        }
    }

    let (connected_users, gateway_connections) = {
        let sessions = state.sessions.read().unwrap_or_else(|e| e.into_inner());
        let connected_users = sessions.len();
        let gateway_connections: usize = sessions.values().map(|m| m.len()).sum();
        (connected_users, gateway_connections)
    };
    components.push(ComponentStatus {
        name: "gateway",
        status: "ok",
        detail: format!(
            "{connected_users} connected users / {gateway_connections} websocket connections"
        ),
    });

    let voice_rooms = { state.voice.read().unwrap_or_else(|e| e.into_inner()).len() };
    components.push(ComponentStatus {
        name: "voice",
        status: "ok",
        detail: format!("{voice_rooms} active voice rooms"),
    });

    let hosted: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM hosted_instances WHERE status != 'failed'")
            .fetch_one(&state.db)
            .await
            .unwrap_or(0);
    components.push(ComponentStatus {
        name: "instant_servers",
        status: "ok",
        detail: format!("{hosted} managed instances registered"),
    });

    let push_queued: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_deliveries WHERE status = 'queued'")
            .fetch_one(&state.db)
            .await
            .unwrap_or(0);
    components.push(ComponentStatus {
        name: "push_relay",
        status: "ok",
        detail: format!("{push_queued} content-free push deliveries queued"),
    });

    Ok(Json(StatusSummary {
        ok,
        generated_at: now,
        uptime_seconds: now.saturating_sub(state.started_at),
        components,
    }))
}

/// GET /api/v1/reliability/cost-model — rough per-community hosting model.
pub async fn cost_model(Query(q): Query<CostQuery>) -> Json<CostModel> {
    let communities = q.communities.unwrap_or(100).max(1);
    let paid = q.paid.unwrap_or(10).min(communities);
    let free = communities - paid;
    let free_active_ratio = q.free_active_ratio.unwrap_or(0.15).clamp(0.0, 1.0);
    let dedicated = q
        .architecture
        .as_deref()
        .is_some_and(|a| a.eq_ignore_ascii_case("dedicated"));
    let architecture = if dedicated { "dedicated" } else { "pooled" };

    // Honest baseline assumptions: Cloudflare Pages hosts the static client ($0), Stripe
    // charges 2.9% + $0.30 per $8 paid subscription ($0.532 = 6.65%; ~$0.53/paid), and the
    // pooled free tier packs ~100 SQLite-per-tenant communities onto one $6.50 shared VM + volume.
    let control_plane = 6.0;
    let relay = 2.0;
    let paid_instance = 3.45; // 1 shared-cpu-1x 512MB VM ($3.30) + 1 GB volume ($0.15)
    let revenue_per_paid = 8.0;
    let stripe_fees = paid as f64 * (revenue_per_paid * 0.029 + 0.30);
    let (free_cost, free_note) = if dedicated {
        let vm_plus_vol = 0.45 + 0.65 * free_active_ratio;
        (
            free as f64 * vm_plus_vol,
            "dedicated Fly 3 GB volume ($0.45/mo) + autostop active compute",
        )
    } else {
        let host_vms = if free == 0 {
            0.0
        } else {
            (free as f64 / 100.0).ceil()
        };
        (
            host_vms * 6.50,
            "pooled SQLite-per-tenant hosts (~100 free communities per 1 GB VM + volume)",
        )
    };
    let storage_backup = communities as f64 * 0.04;
    let observability = communities as f64 * 0.02;

    let costs = vec![
        CostLine {
            label: "shared control plane",
            monthly_usd: control_plane,
            note:
                "single always-on API/gateway machine baseline (Cloudflare Pages static UI is $0)",
        },
        CostLine {
            label: "shared push/status relay",
            monthly_usd: relay,
            note: "content-free push relay + Cloudflare Worker cron monitor baseline",
        },
        CostLine {
            label: "paid always-on instances",
            monthly_usd: paid as f64 * paid_instance,
            note: "per paid hosted community (dedicated VM + 1 GB volume)",
        },
        CostLine {
            label: "free tier compute + storage",
            monthly_usd: free_cost,
            note: free_note,
        },
        CostLine {
            label: "payment processing (Stripe)",
            monthly_usd: stripe_fees,
            note: "2.9% + $0.30 per $8 paid subscription",
        },
        CostLine {
            label: "R2 object storage + backups",
            monthly_usd: storage_backup,
            note: "Litestream WAL replicas + R2 media storage allowance",
        },
        CostLine {
            label: "observability + alerts",
            monthly_usd: observability,
            note: "logs, status checks, alerting overhead",
        },
    ];
    let total: f64 = costs.iter().map(|c| c.monthly_usd).sum();
    let revenue = paid as f64 * revenue_per_paid;

    Json(CostModel {
        architecture,
        communities,
        paid,
        free,
        estimated_monthly_usd: round2(total),
        estimated_revenue_usd: round2(revenue),
        stripe_fees_usd: round2(stripe_fees),
        gross_margin_usd: round2(revenue - total),
        assumptions: costs
            .into_iter()
            .map(|mut c| {
                c.monthly_usd = round2(c.monthly_usd);
                c
            })
            .collect(),
        note: "Planning model, not an invoice. Compare ?architecture=pooled vs ?architecture=dedicated.",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_model_rounding_is_stable() {
        assert_eq!(round2(1.234), 1.23);
        assert_eq!(round2(1.235), 1.24);
    }
}
