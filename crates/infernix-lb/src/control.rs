#[cfg(test)]
mod tests;
use super::*;
use crate::health::{Access, TTL};
use anyhow::ensure;
use infernix_workload::cluster::{Api, Kubernetes, label};
use reqwest::Method;
use std::collections::BTreeMap;
use tokio::{sync::mpsc, time::Instant};

#[derive(Debug, Deserialize)]
pub struct HubConfig {
    url: String,
    // One listener per delegated principal. No proxy-supplied identity headers.
    delegated_token_file: PathBuf,
    controller_token_file: PathBuf,
    kubernetes: Kubernetes,
}
#[derive(Debug, Deserialize)]
pub struct Deployment {
    name: String,
    manifest_digest: String,
    region: String,
    backend_kind: String,
    gpu_feature: String,
    image: String,
    verifier_image: String,
}
pub fn digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
fn pinned(s: &str) -> bool {
    s.split_once("@sha256:")
        .is_some_and(|(image, d)| !image.is_empty() && digest(d))
}
pub fn validate(config: &Config) -> Result<()> {
    let mut ids = BTreeSet::new();
    let mut deployments = BTreeSet::new();
    let mut aliases = BTreeMap::new();
    for b in &config.backends {
        ensure!(
            ids.insert(&b.id) && b.max_in_flight > 0,
            "duplicate or disabled backend"
        );
        if let Some(d) = &b.cluster {
            ensure!(
                config.hub.is_some()
                    && b.models.len() == 1
                    && label(&d.name)
                    && deployments.insert(&d.name)
                    && digest(&d.manifest_digest)
                    && pinned(&d.image)
                    && pinned(&d.verifier_image)
                    && matches!(d.backend_kind.as_str(), "llama-server" | "vllm")
                    && matches!(d.gpu_feature.as_str(), "gpu-nvidia" | "gpu-amd" | "cpu"),
                "invalid or shared deployment"
            );
        }
        let mut names = BTreeSet::new();
        for m in &b.models {
            ensure!(names.insert(&m.id), "duplicate model");
            if b.cluster.is_some() {
                ensure!(
                    !m.revision.is_empty()
                        && !m.quantization.is_empty()
                        && !m.capabilities.is_empty()
                        && m.capabilities.iter().all(|c| m.accepts(*c, &Value::Null)),
                    "unqualified cluster model"
                );
            }
            for name in [&m.id, &m.name].into_iter().chain(&m.aliases) {
                let binding = (
                    &m.id,
                    &m.revision,
                    &m.quantization,
                    m.embedding_dimensions,
                    &m.pinned_projector_sha256,
                );
                ensure!(
                    aliases
                        .insert(name, binding)
                        .is_none_or(|old| old == binding),
                    "ambiguous model alias {name}"
                );
            }
        }
    }
    Ok(())
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pending {
    id: String,
    provider_id: String,
    model_id: String,
    revision: String,
    manifest_digest: String,
    capability: Capability,
    remaining_ms: i64,
}
struct Hint {
    backend: Arc<Backend>,
    key: Value,
}
pub struct Hub {
    url: String,
    token: HeaderValue,
    tx: mpsc::Sender<Hint>,
}
fn bearer(path: PathBuf) -> Result<HeaderValue> {
    let token = std::fs::read_to_string(path)?;
    ensure!(!token.trim().is_empty(), "empty bearer token");
    let mut value = HeaderValue::from_str(&format!("Bearer {}", token.trim()))?;
    value.set_sensitive(true);
    Ok(value)
}
fn target(b: &Backend, m: &ModelConfig, cap: Capability) -> Value {
    json!({"providerId":b.cfg.id,"modelId":m.id,"revision":m.revision,"capability":cap})
}
impl Hub {
    pub fn authorized(&self, headers: &HeaderMap) -> bool {
        headers.get(header::AUTHORIZATION) == Some(&self.token)
            && headers.get_all(header::AUTHORIZATION).iter().count() == 1
    }
    pub fn start(config: HubConfig, backends: &Arc<Vec<Arc<Backend>>>) -> Result<Arc<Self>> {
        let api = Api::new(config.kubernetes)?;
        let token = bearer(config.delegated_token_file)?;
        let controller = bearer(config.controller_token_file)?;
        ensure!(
            token != controller && config.url.starts_with("https://"),
            "need separate controller and delegated credentials over HTTPS"
        );
        let url = format!("{}/v1/inference", config.url.trim_end_matches('/'));
        let hub = Self::sender(url.clone(), token)?;
        let client = Client::builder()
            .timeout(Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let backends = backends.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let result = async {
                    let pending: Vec<Pending> = client
                        .get(format!("{url}/wakes/pending"))
                        .header(header::AUTHORIZATION, &controller)
                        .send()
                        .await?
                        .error_for_status()?
                        .json()
                        .await?;
                    let tasks = backends.iter().filter_map(|b| {
                        b.cfg.cluster.as_ref().map(|d| {
                            let wake = pending.iter().find(|w| {
                                w.provider_id == b.cfg.id
                                    && w.model_id == b.cfg.models[0].id
                                    && w.revision == b.cfg.models[0].revision
                            });
                            reconcile(&api, b, d, wake)
                        })
                    });
                    for outcome in futures_util::future::join_all(tasks).await {
                        match outcome {
                            Ok(Some((id, ready))) => {
                                client
                                    .post(format!("{url}/wakes/{id}/settle"))
                                    .header(header::AUTHORIZATION, &controller)
                                    .json(&json!({"ready":ready}))
                                    .send()
                                    .await?
                                    .error_for_status()?;
                            }
                            Ok(None) => {}
                            Err(error) => warn!(%error,"deployment reconciliation failed"),
                        }
                    }
                    Ok::<_, anyhow::Error>(())
                }
                .await;
                if let Err(error) = result {
                    warn!(%error,"Hub wake reconciliation failed");
                }
            }
        });
        Ok(hub)
    }
    fn sender(url: String, token: HeaderValue) -> Result<Arc<Self>> {
        let (tx, mut rx) = mpsc::channel::<Hint>(64);
        let client = Client::builder()
            .timeout(Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let hub = Arc::new(Self {
            url: url.clone(),
            token: token.clone(),
            tx,
        });
        tokio::spawn(async move {
            while let Some(hint) = rx.recv().await {
                let sent = client
                    .post(format!("{url}/wakes"))
                    .header(header::AUTHORIZATION, &token)
                    .json(&hint.key)
                    .send()
                    .await;
                if !sent.is_ok_and(|r| r.status() == StatusCode::ACCEPTED) {
                    let mut s = hint.backend.snapshot.lock().unwrap();
                    s.failed = Some(Instant::now());
                    s.hinted = None;
                }
            }
        });
        Ok(hub)
    }
    pub fn hint(
        &self,
        b: &Arc<Backend>,
        m: &ModelConfig,
        cap: Capability,
        s: &mut Snapshot,
    ) -> bool {
        if b.cfg.cluster.is_none()
            || self.tx.is_closed()
            || s.failed.is_some_and(|t| t.elapsed() < TTL)
        {
            return false;
        }
        if s.hinted
            .is_some_and(|at| at.elapsed() < Duration::from_secs(600))
        {
            return true;
        }
        if self
            .tx
            .try_send(Hint {
                backend: b.clone(),
                key: target(b, m, cap),
            })
            .is_err()
        {
            return false;
        }
        let now = Instant::now();
        s.hinted = Some(now);
        s.last_used = now;
        s.draining = false;
        true
    }
    pub async fn permit(
        &self,
        client: &Client,
        b: &Backend,
        d: &Deployment,
        m: &ModelConfig,
        cap: Capability,
    ) -> Access {
        let Ok(response) = client
            .post(format!("{}/permit", self.url))
            .header(header::AUTHORIZATION, &self.token)
            .json(&target(b, m, cap))
            .send()
            .await
        else {
            return Access::Unavailable;
        };
        if matches!(
            response.status(),
            StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED
        ) {
            return Access::Denied;
        }
        if !response.status().is_success() {
            return Access::Unavailable;
        }
        let Ok(v) = response.json::<Value>().await else {
            return Access::Unavailable;
        };
        if v["manifestDigest"] == d.manifest_digest
            && d.image
                .split_once('@')
                .is_some_and(|(_, digest)| v["backendImageDigest"] == digest)
            && v["validForMs"].as_u64().is_some_and(|ms| ms >= 5000)
            && v["revision"] == m.revision
            && v["quantization"] == m.quantization
            && v["region"] == d.region
            && v["backend_kind"] == d.backend_kind
            && v["gpu_feature"] == d.gpu_feature
            && match cap {
                Capability::Chat => true,
                Capability::Vision => {
                    v["supports_vision_input"] == true
                        && v["pinned_projector_sha256"].as_str()
                            == m.pinned_projector_sha256.as_deref()
                }
                Capability::Rerank => v["rerank_supported"] == true,
                Capability::Embeddings => {
                    v["embedding_dimensions"].as_u64() == m.embedding_dimensions.map(u64::from)
                }
            }
        {
            Access::Granted
        } else {
            Access::Denied
        }
    }
}

struct Status {
    replicas: u64,
    ready: bool,
    version: String,
}
trait Scale {
    async fn status(&self, d: &Deployment) -> Result<Status>;
    async fn patch(&self, d: &Deployment, version: &str, replicas: u8) -> Result<()>;
}
impl Scale for Api {
    async fn status(&self, d: &Deployment) -> Result<Status> {
        let doc: Value = self
            .request(Method::GET, "apps", &format!("deployments/{}", d.name))?
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let replicas = doc["spec"]["replicas"].as_u64().context("missing scale")?;
        ensure!(
            replicas <= 1 && verified_template(&doc["spec"]["template"]["spec"], d),
            "deployment is not single-replica or offline verified"
        );
        let version = doc["metadata"]["resourceVersion"]
            .as_str()
            .context("missing resource version")?
            .to_owned();
        let status = &doc["status"];
        let ready = replicas == 1
            && status["observedGeneration"] == doc["metadata"]["generation"]
            && status["updatedReplicas"] == 1
            && status["replicas"] == 1
            && status["readyReplicas"] == 1;
        Ok(Status {
            replicas,
            ready,
            version,
        })
    }
    async fn patch(&self, d: &Deployment, version: &str, replicas: u8) -> Result<()> {
        self.request(
            Method::PATCH,
            "apps",
            &format!("deployments/{}/scale", d.name),
        )?
        .header(header::CONTENT_TYPE, "application/merge-patch+json")
        .json(&json!({"metadata":{"resourceVersion":version},"spec":{"replicas":replicas}}))
        .send()
        .await?
        .error_for_status()?;
        Ok(())
    }
}
fn pinned_args(args: &[Value], d: &Deployment) -> bool {
    let root = format!("/models/{}", d.manifest_digest);
    let local = |s: &str| {
        s == root
            || s.strip_prefix(&root)
                .and_then(|tail| tail.strip_prefix('/'))
                .is_some_and(|path| path.split('/').all(|c| !matches!(c, "" | "." | "..")))
    };
    let mut model = false;
    for (i, value) in args.iter().enumerate() {
        let Some(arg) = value.as_str() else {
            return false;
        };
        let (key, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        let next = inline.or_else(|| args.get(i + 1).and_then(Value::as_str));
        match key {
            "--trust-remote-code"
            | "--hf-repo"
            | "-hf"
            | "--model-url"
            | "-mu"
            | "--mmproj-url"
            | "--hf-file"
            | "--hf-token"
            | "--models-preset" => return false,
            "--mmproj" | "--tokenizer" | "--lora" if !next.is_some_and(local) => return false,
            "--model" | "-m" | "serve" => {
                if model || !next.is_some_and(local) || (key == "serve" && d.backend_kind != "vllm")
                {
                    return false;
                }
                model = true;
            }
            _ if i == 0 && d.backend_kind == "vllm" && local(arg) => model = true,
            _ => {}
        }
    }
    model
}
// Kubernetes runs the pinned verifier against this pod's own RWO volume before
// starting the server. The controller must never mount that PVC on another node.
fn verified_template(spec: &Value, d: &Deployment) -> bool {
    let server = &spec["containers"][0];
    let Some(init) = spec["initContainers"].as_array().and_then(|v| v.last()) else {
        return false;
    };
    let mounted = |c: &Value| {
        c["volumeMounts"].as_array().is_some_and(|v| {
            v.iter()
                .filter(|m| {
                    m["name"] == "models"
                        || m["mountPath"]
                            .as_str()
                            .is_some_and(|p| p.starts_with("/models"))
                })
                .count()
                == 1
                && v.iter().any(|m| {
                    m["name"] == "models"
                        && m["mountPath"] == "/models"
                        && m["readOnly"] == true
                        && m.get("subPath").is_none()
                        && m.get("subPathExpr").is_none()
                })
        })
    };
    let offline = |name: &str| {
        server["env"]
            .as_array()
            .is_some_and(|v| v.iter().any(|e| e["name"] == name && e["value"] == "1"))
    };
    server["image"] == d.image
        && server.get("envFrom").is_none()
        && server["env"].as_array().is_some_and(|env| {
            env.iter().all(|v| {
                !matches!(
                    v["name"].as_str(),
                    Some(
                        "HF_TOKEN"
                            | "HUGGING_FACE_HUB_TOKEN"
                            | "LLAMA_ARG_HF_REPO"
                            | "LLAMA_ARG_MODEL_URL"
                    )
                )
            })
        })
        && spec["nodeSelector"]["topology.kubernetes.io/region"] == d.region
        && match d.gpu_feature.as_str() {
            "gpu-nvidia" => server["resources"]["limits"]["nvidia.com/gpu"] == "1",
            "gpu-amd" => server["resources"]["limits"]["amd.com/gpu"] == "1",
            "cpu" => ["nvidia.com/gpu", "amd.com/gpu"]
                .iter()
                .all(|device| server["resources"]["limits"].get(device).is_none()),
            _ => false,
        }
        && server["args"]
            .as_array()
            .is_some_and(|args| pinned_args(args, d))
        && server["readinessProbe"].is_object()
        && init.get("restartPolicy").is_none()
        && init["image"] == d.verifier_image
        && init["command"] == json!(["infernix-workerd"])
        && init["args"]
            == json!([
                "--config",
                "/weights/manifest.json",
                "verify-weights",
                "--root",
                "/models",
                "--digest",
                d.manifest_digest,
                "--region",
                d.region
            ])
        && mounted(server)
        && mounted(init)
        && offline("HF_HUB_OFFLINE")
        && offline("TRANSFORMERS_OFFLINE")
        && spec["volumes"].as_array().is_some_and(|v| {
            v.iter().any(|m| {
                m["name"] == "models" && m["persistentVolumeClaim"]["claimName"].is_string()
            })
        })
}
async fn reconcile<'a>(
    api: &impl Scale,
    b: &Backend,
    d: &Deployment,
    wake: Option<&'a Pending>,
) -> Result<Option<(&'a str, bool)>> {
    let status = match api.status(d).await {
        Ok(status) => status,
        Err(err) => {
            let mut s = b.snapshot.lock().unwrap();
            s.pod_status(false);
            if let Some(w) = wake.filter(|w| w.remaining_ms <= 0) {
                s.hinted = None;
                s.failed = Some(Instant::now());
                s.draining = true;
                return Ok(Some((&w.id, false)));
            }
            return Err(err);
        }
    };
    let mut scale = None;
    let mut settle = None;
    {
        let mut s = b.snapshot.lock().unwrap();
        s.pod_status(status.ready);
        if let Some(w) = wake {
            let m = &b.cfg.models[0];
            if w.remaining_ms <= 0
                || w.manifest_digest != d.manifest_digest
                || !m.accepts(w.capability, &Value::Null)
            {
                s.hinted = None;
                s.failed = Some(Instant::now());
                s.draining = true;
                settle = Some((w.id.as_str(), false));
            } else {
                s.last_used = Instant::now();
                s.draining = false;
                if status.replicas == 0 {
                    scale = Some(1);
                } else if status.ready && s.decision(m, w.capability) == Decision::Ready {
                    s.hinted = None;
                    settle = Some((w.id.as_str(), true));
                }
            }
        } else if status.replicas == 1
            && !s.draining
            && s.last_used.elapsed() >= Duration::from_secs(900)
        {
            s.draining = true;
            // One full poll to observe a racing durable wake before scale-down.
            return Ok(None);
        }
        if s.draining && b.in_flight.load(Ordering::SeqCst) == 0 {
            if status.replicas == 1 {
                scale = Some(0);
            }
            s.pod_status(false);
        }
    }
    if let Some(replicas) = scale {
        if replicas == 0 && !b.snapshot.lock().unwrap().draining {
            return Ok(None);
        }
        api.patch(d, &status.version, replicas).await?;
    }
    Ok(settle)
}
