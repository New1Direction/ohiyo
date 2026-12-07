//! Real Fly Machines provisioner. For each instance it creates a persistent volume,
//! then launches one microVM from the Ohiyo server image mounting that volume at /data.
//!
//! Live provisioning needs `FLY_API_TOKEN`, `FLY_INSTANCES_APP`, and `FLY_IMAGE`. The
//! request-payload builder is unit-tested; the network calls are not exercised in CI.

use super::{
    MachineProvisioner, MachineState, ProvisionError, ProvisionRequest, ProvisionedMachine,
};
use async_trait::async_trait;
use serde_json::{json, Value};

/// Persistent volume size (GiB) for an instance's SQLite DB + uploads. Matches `fly.toml`.
const VOLUME_SIZE_GB: u32 = 3;

pub struct FlyProvisioner {
    token: String,
    app: String,
    image: String,
    api_base: Option<String>,
    client: reqwest::Client,
}

impl FlyProvisioner {
    /// Build from env. Only constructed when `FLY_API_TOKEN` is present (see `build_state`).
    pub fn from_env() -> Self {
        FlyProvisioner {
            token: std::env::var("FLY_API_TOKEN").unwrap_or_default(),
            // NB: `FLY_APP_NAME` is RESERVED — Fly auto-sets it to the host machine's own
            // app, so a secret of that name is ignored. Read `FLY_INSTANCES_APP` for the
            // target app (the same var the edge router uses for fly-replay).
            app: std::env::var("FLY_INSTANCES_APP").unwrap_or_else(|_| "ohiyo-instances".into()),
            image: std::env::var("FLY_IMAGE")
                .unwrap_or_else(|_| "registry.fly.io/ohiyo-instances:latest".into()),
            api_base: None,
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("Fly HTTP client"),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = Some(api_base.into());
        self
    }

    fn base(&self) -> String {
        let root = self
            .api_base
            .as_deref()
            .unwrap_or("https://api.machines.dev/v1")
            .trim_end_matches('/');
        format!("{root}/apps/{}", self.app)
    }

    /// Create a persistent volume for this instance and return its id. A machine without
    /// a volume mounts /data as ephemeral tmpfs — the SQLite DB would be wiped on every
    /// restart — so this MUST succeed before the machine is created.
    async fn create_volume(&self, region: &str) -> Result<String, ProvisionError> {
        let body = json!({ "name": "ohiyo_data", "region": region, "size_gb": VOLUME_SIZE_GB });
        let res = self
            .client
            .post(format!("{}/volumes", self.base()))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(|e| ProvisionError::Upstream(e.to_string()))?;
        if !res.status().is_success() {
            return Err(ProvisionError::Upstream(format!(
                "fly volume create returned {}",
                res.status()
            )));
        }
        let v: Value = res
            .json()
            .await
            .map_err(|e| ProvisionError::Upstream(e.to_string()))?;
        // A missing/non-string id means an empty volume id would mount /data as tmpfs
        // (DB wiped on restart) — fail loudly instead of silently returning "".
        let id = v["id"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
            ProvisionError::Upstream("fly volume create returned no volume id".to_string())
        })?;
        Ok(id.to_string())
    }

    async fn create_machine(&self, body: &Value) -> Result<String, ProvisionError> {
        let res = self
            .client
            .post(format!("{}/machines", self.base()))
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .map_err(|e| ProvisionError::Upstream(e.to_string()))?;
        if !res.status().is_success() {
            return Err(ProvisionError::Upstream(format!(
                "fly create returned {}",
                res.status()
            )));
        }
        let v: Value = res
            .json()
            .await
            .map_err(|e| ProvisionError::Upstream(e.to_string()))?;
        // An empty machine_id would make every later status/destroy call target nothing —
        // treat a missing id as an upstream failure rather than yielding "".
        let machine_id = v["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ProvisionError::Upstream("fly create returned no machine id".to_string())
            })?
            .to_string();
        Ok(machine_id)
    }

    /// The Fly Machines `POST /machines` body for one instance. Pure — unit-tested.
    fn machine_config(&self, req: &ProvisionRequest, volume_id: &str) -> Value {
        json!({
            "name": format!("ohiyo-{}", req.subdomain),
            "region": req.region,
            "config": {
                "image": self.image,
                "env": {
                    "JWT_SECRET": req.jwt_secret,
                    "PUBLIC_BASE_URL": req.public_url,
                    "DATABASE_URL": "sqlite:/data/ohiyo.db",
                    "BIND_ADDR": "0.0.0.0:3000",
                    // The default 5 GiB disk reserve exceeds this 3 GiB volume and
                    // would reject every upload. Keep 256 MiB for SQLite instead.
                    "MIN_FREE_DISK_BYTES": "268435456",
                    "OHIYO_SERVER_PACK_EXPORT": "1"
                },
                "services": [{
                    "ports": [
                        { "port": 443, "handlers": ["tls", "http"] },
                        { "port": 80, "handlers": ["http"] }
                    ],
                    "protocol": "tcp",
                    "internal_port": 3000,
                    "autostop": "stop",
                    "autostart": true
                }],
                "mounts": [{ "volume": volume_id, "path": "/data" }],
                "guest": { "cpu_kind": "shared", "cpus": 1, "memory_mb": 512 },
                "checks": {
                    "health": {
                        "type": "http", "port": 3000, "method": "GET",
                        "path": "/healthz", "interval": "15s", "timeout": "4s"
                    }
                }
            }
        })
    }
}

#[async_trait]
impl MachineProvisioner for FlyProvisioner {
    async fn provision(&self, req: ProvisionRequest) -> Result<ProvisionedMachine, ProvisionError> {
        let volume_id = self.create_volume(&req.region).await?;
        let body = self.machine_config(&req, &volume_id);
        match self.create_machine(&body).await {
            Ok(machine_id) => Ok(ProvisionedMachine {
                machine_id,
                volume_id,
                state: MachineState::Starting,
            }),
            Err(err) => {
                // Destroy the freshly created volume so failed machine creation never leaks
                // billable orphaned storage on Fly.
                if let Err(cleanup_err) = self.destroy_volume(&volume_id).await {
                    tracing::warn!(
                        %volume_id,
                        error = %cleanup_err,
                        "failed to clean up orphaned Fly volume after machine creation error"
                    );
                }
                Err(err)
            }
        }
    }

    async fn status(&self, machine_id: &str) -> Result<MachineState, ProvisionError> {
        let res = self
            .client
            .get(format!("{}/machines/{machine_id}", self.base()))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| ProvisionError::Upstream(e.to_string()))?;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ProvisionError::NotFound);
        }
        if !res.status().is_success() {
            return Err(ProvisionError::Upstream(format!(
                "fly status returned {}",
                res.status()
            )));
        }
        let v: Value = res
            .json()
            .await
            .map_err(|e| ProvisionError::Upstream(e.to_string()))?;
        Ok(match v["state"].as_str().unwrap_or("") {
            "started" => MachineState::Started,
            "stopped" => MachineState::Stopped,
            "starting" | "created" => MachineState::Starting,
            _ => MachineState::Failed,
        })
    }

    async fn start(&self, machine_id: &str) -> Result<(), ProvisionError> {
        let res = self
            .client
            .post(format!("{}/machines/{machine_id}/start", self.base()))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| ProvisionError::Upstream(e.to_string()))?;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ProvisionError::NotFound);
        }
        if !res.status().is_success() {
            return Err(ProvisionError::Upstream(format!(
                "fly start returned {}",
                res.status()
            )));
        }
        Ok(())
    }

    async fn stop(&self, machine_id: &str) -> Result<(), ProvisionError> {
        let res = self
            .client
            .post(format!("{}/machines/{machine_id}/stop", self.base()))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| ProvisionError::Upstream(e.to_string()))?;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ProvisionError::NotFound);
        }
        if !res.status().is_success() {
            return Err(ProvisionError::Upstream(format!(
                "fly stop returned {}",
                res.status()
            )));
        }
        Ok(())
    }

    async fn destroy(&self, machine_id: &str) -> Result<(), ProvisionError> {
        let res = self
            .client
            .delete(format!("{}/machines/{machine_id}?force=true", self.base()))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| ProvisionError::Upstream(e.to_string()))?;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ProvisionError::NotFound);
        }
        if !res.status().is_success() {
            return Err(ProvisionError::Upstream(format!(
                "fly delete returned {}",
                res.status()
            )));
        }
        Ok(())
    }

    async fn destroy_volume(&self, volume_id: &str) -> Result<(), ProvisionError> {
        let res = self
            .client
            .delete(format!("{}/volumes/{volume_id}", self.base()))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| ProvisionError::Upstream(e.to_string()))?;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ProvisionError::NotFound);
        }
        if !res.status().is_success() {
            return Err(ProvisionError::Upstream(format!(
                "fly volume delete returned {}",
                res.status()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> ProvisionRequest {
        ProvisionRequest {
            instance_id: "inst1".into(),
            subdomain: "roost-ab12".into(),
            region: "iad".into(),
            public_url: "https://roost-ab12.ohiyo.gg".into(),
            jwt_secret: "s".repeat(32),
        }
    }

    #[test]
    fn machine_config_carries_required_env_and_real_volume() {
        let p = FlyProvisioner {
            token: "t".into(),
            app: "ohiyo-instances".into(),
            image: "registry.fly.io/ohiyo-instances:latest".into(),
            api_base: None,
            client: reqwest::Client::new(),
        };
        let cfg = p.machine_config(&req(), "vol_abc123");
        assert_eq!(cfg["region"], "iad");
        assert_eq!(
            cfg["config"]["env"]["PUBLIC_BASE_URL"],
            "https://roost-ab12.ohiyo.gg"
        );
        assert_eq!(
            cfg["config"]["env"]["JWT_SECRET"].as_str().unwrap().len(),
            32
        );
        assert_eq!(
            cfg["config"]["env"]["DATABASE_URL"],
            "sqlite:/data/ohiyo.db"
        );
        assert_eq!(cfg["config"]["mounts"][0]["path"], "/data");
        // Regression guard: the mount must reference a real volume id, never "".
        assert_eq!(cfg["config"]["mounts"][0]["volume"], "vol_abc123");
        assert!(!cfg["config"]["mounts"][0]["volume"]
            .as_str()
            .unwrap()
            .is_empty());
        assert_eq!(cfg["config"]["checks"]["health"]["path"], "/healthz");
        assert_eq!(cfg["config"]["env"]["MIN_FREE_DISK_BYTES"], "268435456");
        assert_eq!(cfg["config"]["services"][0]["autostop"], "stop");
        assert_eq!(cfg["config"]["services"][0]["autostart"], true);
    }

    #[tokio::test]
    async fn provision_cleans_up_volume_when_machine_create_fails() {
        use axum::{
            extract::{Path, State},
            http::StatusCode,
            routing::{delete, post},
            Json, Router,
        };
        use std::sync::{Arc, Mutex};

        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(
                "/apps/ohiyo-instances/volumes",
                post(|State(log): State<Arc<Mutex<Vec<String>>>>| async move {
                    log.lock().unwrap().push("create_volume".into());
                    (StatusCode::CREATED, Json(json!({ "id": "vol_orphan_1" })))
                }),
            )
            .route(
                "/apps/ohiyo-instances/machines",
                post(|State(log): State<Arc<Mutex<Vec<String>>>>| async move {
                    log.lock().unwrap().push("create_machine_fail".into());
                    (StatusCode::INTERNAL_SERVER_ERROR, "boom")
                }),
            )
            .route(
                "/apps/ohiyo-instances/volumes/{id}",
                delete(
                    |Path(id): Path<String>, State(log): State<Arc<Mutex<Vec<String>>>>| async move {
                        log.lock().unwrap().push(format!("delete_volume:{id}"));
                        StatusCode::OK
                    },
                ),
            )
            .with_state(events.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let p = FlyProvisioner {
            token: "t".into(),
            app: "ohiyo-instances".into(),
            image: "registry.fly.io/ohiyo-instances:latest".into(),
            api_base: None,
            client: reqwest::Client::new(),
        }
        .with_api_base(format!("http://{addr}"));

        let err = p.provision(req()).await.unwrap_err();
        assert!(matches!(err, ProvisionError::Upstream(_)));
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "create_volume".to_owned(),
                "create_machine_fail".to_owned(),
                "delete_volume:vol_orphan_1".to_owned(),
            ]
        );
    }
}
