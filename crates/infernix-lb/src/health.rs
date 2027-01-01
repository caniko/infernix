use super::*;
use futures_util::future::join_all;
use std::collections::BTreeMap;
use tokio::time::{Instant, MissedTickBehavior};

pub const TTL: Duration = Duration::from_secs(5);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Ready,
    Cold,
    Denied,
    Unavailable,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderHealth {
    Healthy,
    Degraded,
    Offline,
    Unobserved,
    Warming,
    Draining,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Granted,
    Denied,
    Unavailable,
}
struct Observation {
    at: Instant,
    health: ProviderHealth,
    access: Access,
    served_model: String,
    verified_epoch: Option<u64>,
}
pub struct Snapshot {
    observations: BTreeMap<String, BTreeMap<Capability, Observation>>,
    pub last_used: Instant,
    pub starting: bool,
    pub draining: bool,
    pub scaling_down: bool,
    pub active_wake_id: Option<String>,
    pub pending_idle_wake_id: Option<String>,
    pub pod: Option<(Instant, bool)>,
    pub hinted: Option<Instant>,
    pub failed: Option<Instant>,
    ready_epoch: u64,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            observations: BTreeMap::new(),
            last_used: Instant::now(),
            starting: false,
            draining: false,
            scaling_down: false,
            active_wake_id: None,
            pending_idle_wake_id: None,
            pod: None,
            hinted: None,
            failed: None,
            ready_epoch: 0,
        }
    }
}
impl Snapshot {
    pub fn decision(&self, model: &ModelConfig, cap: Capability, is_cluster: bool) -> Decision {
        let Some(obs) = self
            .observations
            .get(&model.id)
            .and_then(|caps| caps.get(&cap))
        else {
            return Decision::Unavailable;
        };
        if obs.at.elapsed() >= TTL {
            return Decision::Unavailable;
        }
        match obs.access {
            Access::Denied => return Decision::Denied,
            Access::Unavailable => return Decision::Unavailable,
            Access::Granted => {}
        }
        if is_cluster && self.pod.is_none_or(|(time, _)| time.elapsed() >= TTL) {
            return Decision::Unavailable;
        }
        if matches!(
            obs.health,
            ProviderHealth::Unobserved | ProviderHealth::Degraded
        ) {
            return Decision::Unavailable;
        }
        if self.draining || self.scaling_down {
            return Decision::Cold;
        }
        match obs.health {
            ProviderHealth::Healthy
                if !is_cluster
                    || (obs.verified_epoch == Some(self.ready_epoch)
                        && self.pod.is_some_and(|(_, ready)| ready)) =>
            {
                Decision::Ready
            }
            ProviderHealth::Offline | ProviderHealth::Warming | ProviderHealth::Draining => {
                Decision::Cold
            }
            _ => Decision::Unavailable,
        }
    }
    pub fn pod_status(&mut self, ready: bool) {
        let was_ready = self.pod.is_some_and(|(_, r)| r);
        if ready {
            if !was_ready {
                self.ready_epoch = self.ready_epoch.wrapping_add(1).max(1);
            }
            self.pod = Some((Instant::now(), true));
        } else {
            self.pod = Some((Instant::now(), false));
            for obs in self.observations.values_mut() {
                for entry in obs.values_mut() {
                    entry.health = ProviderHealth::Offline;
                    entry.verified_epoch = None;
                }
            }
        }
    }
    pub fn pod_unobserved(&mut self) {
        self.pod = None;
        for obs in self.observations.values_mut() {
            for entry in obs.values_mut() {
                entry.health = ProviderHealth::Unobserved;
                entry.verified_epoch = None;
            }
        }
    }
    pub fn served_model(&self, model: &ModelConfig, cap: Capability) -> String {
        self.observations
            .get(&model.id)
            .and_then(|caps| caps.get(&cap))
            .map(|o| o.served_model.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| model.name.clone())
    }
}
impl ModelConfig {
    pub fn accepts(&self, cap: Capability, body: &Value) -> bool {
        self.capabilities.contains(&cap)
            && body.get("revision").is_none_or(|v| v == &self.revision)
            && body
                .get("quantization")
                .is_none_or(|v| v == &self.quantization)
            && (!has_image(body) || cap == Capability::Vision)
            && match cap {
                Capability::Chat => true,
                Capability::Vision => self.qualified_vision(),
                Capability::Embeddings => match self.embedding_dimensions {
                    Some(d) => d > 0 && body.get("dimensions").is_none_or(|v| v == d),
                    None => self.revision.is_empty() && body.get("dimensions").is_none(),
                },
                Capability::Rerank => self.rerank_supported || self.revision.is_empty(),
            }
    }
}

pub fn start(state: &AppState) -> Result<()> {
    let liveness_client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(1200))
        .build()?;
    let probe_client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()?;
    for backend in state.backends.iter() {
        let backend = Arc::clone(backend);
        let state = state.clone();
        let liveness_client = liveness_client.clone();
        let probe_client = probe_client.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                refresh_backend(&state, &liveness_client, &probe_client, &backend).await;
            }
        });
    }
    Ok(())
}
async fn refresh_backend(
    state: &AppState,
    liveness_client: &Client,
    probe_client: &Client,
    backend: &Backend,
) {
    let mut tasks = Vec::new();
    for model in &backend.cfg.models {
        for &cap in &model.capabilities {
            tasks.push(observe(
                state,
                liveness_client,
                probe_client,
                backend,
                model,
                cap,
            ));
        }
    }
    join_all(tasks).await;
}
#[cfg(test)]
pub async fn refresh(state: &AppState, client: &Client) {
    let tasks = state
        .backends
        .iter()
        .map(|backend| refresh_backend(state, client, client, backend));
    join_all(tasks).await;
}
async fn observe(
    state: &AppState,
    liveness_client: &Client,
    probe_client: &Client,
    b: &Backend,
    m: &ModelConfig,
    cap: Capability,
) {
    // Hub grants cover at least TTL. Network and probe time consume that
    // same window; a successful probe must never renew a permit.
    let started = Instant::now();
    let access = match (&b.cfg.cluster, &state.hub) {
        (Some(d), Some(hub)) => hub.permit(b, d, m, cap).await,
        (Some(_), None) => Access::Unavailable,
        (None, _) => Access::Granted,
    };
    let (eligible, epoch, already_verified) = {
        let s = b.snapshot.lock().unwrap();
        let eligible = if s.draining || s.scaling_down {
            Err(ProviderHealth::Draining)
        } else if b.cfg.cluster.is_none() {
            Ok(())
        } else {
            match s.pod {
                Some((time, ready)) if time.elapsed() < TTL => {
                    if ready {
                        Ok(())
                    } else {
                        Err(ProviderHealth::Warming)
                    }
                }
                _ => Err(ProviderHealth::Unobserved),
            }
        };
        let verified = s
            .observations
            .get(&m.id)
            .and_then(|caps| caps.get(&cap))
            .is_some_and(|obs| obs.verified_epoch == Some(s.ready_epoch));
        (eligible, s.ready_epoch, verified)
    };
    let mut served_model = m.name.clone();
    let health = if access != Access::Granted || !m.accepts(cap, &Value::Null) {
        ProviderHealth::Unobserved
    } else if let Err(h) = eligible {
        h
    } else {
        match tokio::time::timeout(
            Duration::from_millis(1550),
            probe_liveness(liveness_client, b, m),
        )
        .await
        {
            Ok(Ok(Some(served))) => {
                served_model = served.clone();
                if b.cfg.cluster.is_none()
                    || already_verified
                    || matches!(
                        tokio::time::timeout(
                            Duration::from_secs(5),
                            probe_capability(probe_client, b, &served, m, cap),
                        )
                        .await,
                        Ok(Ok(true))
                    )
                {
                    ProviderHealth::Healthy
                } else {
                    debug!(provider = b.cfg.id, "backend capability probe failed");
                    ProviderHealth::Degraded
                }
            }
            _ => {
                debug!(provider = b.cfg.id, "backend liveness probe failed");
                ProviderHealth::Degraded
            }
        }
    };
    let cluster = b.cfg.cluster.is_some();
    let mut s = b.snapshot.lock().unwrap();
    if cluster
        && (s.ready_epoch != epoch || (eligible.is_ok() && !s.pod.is_some_and(|(_, ready)| ready)))
    {
        return;
    }
    s.observations.entry(m.id.clone()).or_default().insert(
        cap,
        Observation {
            at: if cluster { started } else { Instant::now() },
            verified_epoch: (cluster && health == ProviderHealth::Healthy).then_some(epoch),
            health,
            access,
            served_model,
        },
    );
}

// A real PNG (1x1), never caller input.
const IMAGE: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
async fn probe_liveness(client: &Client, b: &Backend, m: &ModelConfig) -> Result<Option<String>> {
    let base = b.cfg.base_url.trim_end_matches('/');
    let health = client
        .get(&b.cfg.health_url)
        .send()
        .await?
        .error_for_status()?;
    if let Ok(doc) = health.json::<Value>().await {
        if doc
            .get("status")
            .or_else(|| doc.get("health"))
            .is_some_and(|v| !matches!(v.as_str(), Some("ok" | "healthy" | "Healthy" | "ready")))
        {
            return Ok(None);
        }
    }
    let models: Value = client
        .get(format!("{base}/v1/models"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let expected_at_rev = format!("{}@{}", m.name, m.revision);
    let matched = models["data"].as_array().and_then(|rows| {
        rows.iter().find_map(|row| {
            let id = row["id"].as_str()?;
            let quant_ok = row
                .get("quantization")
                .is_none_or(|q| m.quantization.is_empty() || q == &m.quantization);
            if !quant_ok {
                return None;
            }
            let matches = if m.revision.is_empty() {
                id == m.name
            } else if let Some(rev) = row.get("revision") {
                id == m.name && rev == &m.revision
            } else {
                id == expected_at_rev
            };
            if !matches {
                return None;
            }
            // A compact request can already fill the public body limit. Use
            // the shortest shared selector; the supervisor expands it after
            // admission. Other backends still receive the discovered ID.
            let selector = if b.cfg.cluster.is_none() && m.backend.as_deref() == Some("vllm") {
                row["infernix_aliases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty() && s.len() < id.len() && model_matches(m, s))
                    .min_by_key(|s| s.len())
                    .unwrap_or(id)
            } else {
                id
            };
            Some(selector.to_owned())
        })
    });
    Ok(matched)
}
async fn probe_capability(
    client: &Client,
    b: &Backend,
    served_model: &str,
    m: &ModelConfig,
    cap: Capability,
) -> Result<bool> {
    let base = b.cfg.base_url.trim_end_matches('/');
    let (path, body) = match cap {
        Capability::Chat | Capability::Vision => {
            let content = if cap == Capability::Vision {
                json!([{"type":"text","text":"color?"},{"type":"image_url","image_url":{"url":IMAGE}}])
            } else {
                json!("ping")
            };
            (
                "chat/completions",
                json!({"model":served_model,"messages":[{"role":"user","content":content}],"max_tokens":1,"stream":false}),
            )
        }
        Capability::Embeddings => (
            "embeddings",
            json!({"model":served_model,"input":"infernix probe"}),
        ),
        Capability::Rerank => (
            "rerank",
            json!({"model":served_model,"query":"infernix probe","documents":["probe"]}),
        ),
    };
    let result: Value = client
        .post(format!("{base}/v1/{path}"))
        .json(&body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(match cap {
        Capability::Chat | Capability::Vision => {
            result["choices"][0]["message"]["content"].is_string()
        }
        Capability::Embeddings => result["data"][0]["embedding"].as_array().is_some_and(|v| {
            !v.is_empty()
                && m.embedding_dimensions.is_none_or(|d| v.len() == d as usize)
                && v.iter().all(Value::is_number)
        }),
        Capability::Rerank => {
            result["results"][0]["index"] == 0
                && result["results"][0]["relevance_score"].is_number()
        }
    })
}
