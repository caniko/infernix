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
}
pub struct Snapshot {
    observations: BTreeMap<String, BTreeMap<Capability, Observation>>,
    pub last_used: Instant,
    pub draining: bool,
    pub pod: Option<(Instant, bool)>,
    pub hinted: Option<Instant>,
    pub failed: Option<Instant>,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            observations: BTreeMap::new(),
            last_used: Instant::now(),
            draining: false,
            pod: None,
            hinted: None,
            failed: None,
        }
    }
}
impl Snapshot {
    pub fn decision(&self, model: &ModelConfig, cap: Capability) -> Decision {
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
        if self.draining {
            return Decision::Cold;
        }
        match obs.health {
            ProviderHealth::Healthy
                if self
                    .pod
                    .is_none_or(|(time, ready)| ready && time.elapsed() < TTL) =>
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
        self.pod = Some((Instant::now(), ready));
        if !ready {
            for obs in self.observations.values_mut() {
                for entry in obs.values_mut() {
                    entry.health = ProviderHealth::Offline;
                }
            }
        }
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
                Capability::Vision => {
                    self.supports_vision_input
                        && self
                            .pinned_projector_sha256
                            .as_deref()
                            .is_some_and(control::digest)
                }
                Capability::Embeddings => match self.embedding_dimensions {
                    Some(d) => d > 0 && body.get("dimensions").is_none_or(|v| v == d),
                    None => self.revision.is_empty() && body.get("dimensions").is_none(),
                },
                Capability::Rerank => self.rerank_supported || self.revision.is_empty(),
            }
    }
}

pub fn start(state: &AppState) -> Result<()> {
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(1200))
        .build()?;
    let state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            refresh(&state, &client).await;
        }
    });
    Ok(())
}
pub async fn refresh(state: &AppState, client: &Client) {
    let mut tasks = Vec::new();
    for backend in state.backends.iter() {
        for model in &backend.cfg.models {
            for &cap in &model.capabilities {
                tasks.push(observe(state, client, backend, model, cap));
            }
        }
    }
    join_all(tasks).await;
}
async fn observe(state: &AppState, client: &Client, b: &Backend, m: &ModelConfig, cap: Capability) {
    let at = Instant::now();
    let access = match (&b.cfg.cluster, &state.hub) {
        (Some(d), Some(hub)) => hub.permit(client, b, d, m, cap).await,
        (Some(_), None) => Access::Unavailable,
        (None, _) => Access::Granted,
    };
    let eligible = {
        let s = b.snapshot.lock().unwrap();
        if s.draining {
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
        }
    };
    let health = if access != Access::Granted || !m.accepts(cap, &Value::Null) {
        ProviderHealth::Unobserved
    } else if let Err(h) = eligible {
        h
    } else if matches!(
        tokio::time::timeout(Duration::from_millis(1550), probe(client, b, m, cap)).await,
        Ok(Ok(true))
    ) {
        ProviderHealth::Healthy
    } else {
        debug!(provider = b.cfg.id, "backend capability probe failed");
        ProviderHealth::Degraded
    };
    let mut s = b.snapshot.lock().unwrap();
    s.observations
        .entry(m.id.clone())
        .or_default()
        .insert(cap, Observation { at, health, access });
}

// A real PNG (1x1), never caller input.
const IMAGE: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
async fn probe(client: &Client, b: &Backend, m: &ModelConfig, cap: Capability) -> Result<bool> {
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
            return Ok(false);
        }
    }
    let models: Value = client
        .get(format!("{base}/v1/models"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    if !models["data"].as_array().is_some_and(|rows| {
        rows.iter().any(|row| {
            row["id"] == m.name
                && (m.revision.is_empty() || row["revision"] == m.revision)
                && row.get("quantization").is_none_or(|q| q == &m.quantization)
        })
    }) {
        return Ok(false);
    }
    let (path, body) = match cap {
        Capability::Chat | Capability::Vision => {
            let content = if cap == Capability::Vision {
                json!([{"type":"text","text":"color?"},{"type":"image_url","image_url":{"url":IMAGE}}])
            } else {
                json!("ping")
            };
            (
                "chat/completions",
                json!({"model":m.name,"messages":[{"role":"user","content":content}],"max_tokens":1,"stream":false}),
            )
        }
        Capability::Embeddings => (
            "embeddings",
            json!({"model":m.name,"input":"infernix probe"}),
        ),
        Capability::Rerank => (
            "rerank",
            json!({"model":m.name,"query":"infernix probe","documents":["probe"]}),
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
