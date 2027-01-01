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
    ca: Option<PathBuf>,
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

// Keep standalone TOML usable without embedding cluster URLs in Nix outputs.
pub(super) fn resolve_endpoints(config: &mut Config) -> Result<()> {
    fn resolve(value: &mut String) -> Result<()> {
        if let Some(name) = value.strip_prefix("credential:") {
            ensure!(
                !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'),
                "invalid endpoint credential name"
            );
            let dir = std::env::var_os("CREDENTIALS_DIRECTORY")
                .context("missing service credentials directory")?;
            let text = std::fs::read_to_string(PathBuf::from(dir).join(name))?;
            let url = reqwest::Url::parse(text.trim())?;
            ensure!(
                matches!(url.scheme(), "https" | "http")
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none()
                    && url.query().is_none(),
                "invalid endpoint credential"
            );
            *value = text.trim().to_owned();
        }
        Ok(())
    }

    if let Some(hub) = &mut config.hub {
        resolve(&mut hub.url)?;
        resolve(&mut hub.kubernetes.server)?;
    }
    for backend in &mut config.backends {
        if backend.cluster.is_some() {
            resolve(&mut backend.base_url)?;
            resolve(&mut backend.health_url)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(super) enum VisionMode {
    #[default]
    ExternalMmproj,
    Native,
}

impl ModelConfig {
    fn vision_mode(&self) -> VisionMode {
        self.vision_mode.unwrap_or_default()
    }

    pub(super) fn qualified_vision(&self) -> bool {
        self.supports_vision_input
            && match self.vision_mode() {
                VisionMode::ExternalMmproj => {
                    self.pinned_projector_sha256.as_deref().is_some_and(digest)
                }
                VisionMode::Native => self.pinned_projector_sha256.is_none(),
            }
    }

    fn validate_backend(&self, deployed: Option<&str>) -> Result<()> {
        let backend = self
            .backend
            .as_deref()
            .or(deployed)
            .unwrap_or("llama-server");
        let vision = self.capabilities.contains(&Capability::Vision);
        ensure!(
            deployed.is_none_or(|kind| kind == backend),
            "model {} backend conflicts with deployment",
            self.id
        );
        ensure!(
            match (backend, self.vision_mode()) {
                ("llama-server", VisionMode::ExternalMmproj) => true,
                ("vllm", VisionMode::Native) => self.pinned_projector_sha256.is_none(),
                // Legacy text-only deployments specified only cluster.backend_kind.
                ("vllm", VisionMode::ExternalMmproj) => {
                    self.backend.is_none() && self.vision_mode.is_none() && !vision
                }
                _ => false,
            },
            "model {} has incompatible backend, vision_mode or projector",
            self.id
        );
        ensure!(
            !vision || self.qualified_vision(),
            "model {} requires supports_vision_input and, for llama-server, a 64-hex pinned_projector_sha256",
            self.id
        );
        Ok(())
    }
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
            m.validate_backend(b.cluster.as_ref().map(|d| d.backend_kind.as_str()))?;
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
    client: Client,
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
        let mut builder = Client::builder()
            .https_only(true)
            .timeout(Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none());
        if let Some(path) = config.ca {
            let pem = std::fs::read(path)?;
            builder = builder
                .tls_built_in_root_certs(false)
                .add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
        }
        let client = builder.build()?;
        let hub = Self::sender(url.clone(), token, client.clone());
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
                    let targets: Vec<_> = backends
                        .iter()
                        .filter_map(|b| b.cfg.cluster.as_ref().map(|d| (b, d)))
                        .collect();
                    let tasks = targets.iter().map(|(b, d)| {
                        let wake = pending.iter().find(|w| {
                            w.provider_id == b.cfg.id
                                && w.model_id == b.cfg.models[0].id
                                && w.revision == b.cfg.models[0].revision
                        });
                        reconcile(&api, b, d, wake)
                    });
                    for ((b, _), outcome) in targets
                        .iter()
                        .zip(futures_util::future::join_all(tasks).await)
                    {
                        match outcome {
                            Ok(Action::Settle(id, ready)) => {
                                if let Err(error) = client
                                    .post(format!("{url}/wakes/{id}/settle"))
                                    .header(header::AUTHORIZATION, &controller)
                                    .json(&json!({"ready":ready}))
                                    .send()
                                    .await
                                    .and_then(|r| r.error_for_status())
                                {
                                    warn!(%error, provider = b.cfg.id, wake = id, "wake settlement failed");
                                }
                            }
                            Ok(Action::Idle(wake_id)) => {
                                let m = &b.cfg.models[0];
                                match client
                                    .post(format!("{url}/wakes/idle"))
                                    .header(header::AUTHORIZATION, &controller)
                                    .json(&json!({
                                        "wakeId": wake_id,
                                        "providerId": b.cfg.id,
                                        "modelId": m.id,
                                        "revision": m.revision,
                                    }))
                                    .send()
                                    .await
                                    .and_then(|r| r.error_for_status())
                                {
                                    Ok(_) => {
                                        let mut s = b.snapshot.lock().unwrap();
                                        if s.pending_idle_wake_id.as_deref()
                                            == Some(wake_id.as_str())
                                        {
                                            s.pending_idle_wake_id = None;
                                        }
                                    }
                                    Err(error) => {
                                        warn!(%error, provider = b.cfg.id, wake = wake_id, "wake idle transition failed");
                                    }
                                }
                            }
                            Ok(Action::None) => {}
                            Err(error) => {
                                warn!(%error, provider = b.cfg.id, "deployment reconciliation failed")
                            }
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
    fn sender(url: String, token: HeaderValue, client: Client) -> Arc<Self> {
        let (tx, mut rx) = mpsc::channel::<Hint>(64);
        let hub = Arc::new(Self {
            client: client.clone(),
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
                if sent.is_ok_and(|r| r.status() == StatusCode::ACCEPTED) {
                    let mut s = hint.backend.snapshot.lock().unwrap();
                    if !s.scaling_down {
                        s.draining = false;
                    }
                    s.last_used = Instant::now();
                    s.failed = None;
                } else {
                    let mut s = hint.backend.snapshot.lock().unwrap();
                    s.failed = Some(Instant::now());
                    s.hinted = None;
                }
            }
        });
        hub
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
        s.hinted = Some(Instant::now());
        true
    }
    pub async fn permit(
        &self,
        b: &Backend,
        d: &Deployment,
        m: &ModelConfig,
        cap: Capability,
    ) -> Access {
        let Ok(response) = self
            .client
            .post(format!("{}/permit", self.url))
            .timeout(Duration::from_millis(1200))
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
            && v["validForMs"]
                .as_u64()
                .is_some_and(|ms| Duration::from_millis(ms) >= TTL)
            && v["revision"] == m.revision
            && v["quantization"] == m.quantization
            && v["region"] == d.region
            && v["backend_kind"] == d.backend_kind
            && v["gpu_feature"] == d.gpu_feature
            && match cap {
                Capability::Chat => true,
                Capability::Vision => {
                    v["supports_vision_input"] == true
                        && match &m.pinned_projector_sha256 {
                            Some(pin) => v["pinned_projector_sha256"] == *pin,
                            None => v["pinned_projector_sha256"].is_null(),
                        }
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
    async fn status(&self, d: &Deployment, m: &ModelConfig) -> Result<Status>;
    async fn patch(&self, d: &Deployment, version: &str, replicas: u8) -> Result<()>;
}
impl Scale for Api {
    async fn status(&self, d: &Deployment, m: &ModelConfig) -> Result<Status> {
        let doc: Value = self
            .request(Method::GET, "apps", &format!("deployments/{}", d.name))?
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let replicas = doc["spec"]["replicas"].as_u64().context("missing scale")?;
        ensure!(
            replicas <= 1 && verified_template(&doc["spec"]["template"]["spec"], d, m),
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
fn pinned_args(args: &[&str], d: &Deployment, m: &ModelConfig) -> bool {
    let root = format!("/models/{}", d.manifest_digest);
    let local = |s: &str| {
        s == root
            || s.strip_prefix(&root)
                .and_then(|tail| tail.strip_prefix('/'))
                .is_some_and(|path| path.split('/').all(|c| !matches!(c, "" | "." | "..")))
    };
    let expected_served = format!("{}@{}", m.name, m.revision);
    let projector = |path: &str| {
        let basename = path.rsplit('/').next().unwrap_or_default();
        basename.starts_with("mmproj") && basename.ends_with(".gguf")
    };
    let mut has_projector = false;
    let mut model = false;
    let mut served_count = 0usize;
    for (i, &arg) in args.iter().enumerate() {
        let (key, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        let next = inline.or_else(|| args.get(i + 1).copied());
        match key {
            "--trust-remote-code"
            | "--hf-repo"
            | "--hf-repo-v"
            | "-hf"
            | "--model-url"
            | "-mu"
            | "--mmproj-url"
            | "--hf-file"
            | "--hf-token"
            | "--models-preset"
            | "--model-dir"
            | "--revision" => return false,
            "--mmproj" | "-mm" => {
                if d.backend_kind != "llama-server"
                    || has_projector
                    || !next.is_some_and(|p| local(p) && projector(p))
                {
                    return false;
                }
                has_projector = true;
            }
            "--tokenizer" | "--lora" if !next.is_some_and(local) => return false,
            "--alias" if d.backend_kind == "llama-server" => {
                if next != Some(expected_served.as_str()) {
                    return false;
                }
                served_count += 1;
            }
            "--served-model-name" if d.backend_kind == "vllm" => {
                if next != Some(expected_served.as_str()) {
                    return false;
                }
                served_count += 1;
            }
            "--model" | "-m" | "serve" => {
                if model
                    || !next.is_some_and(local)
                    || (key == "serve" && d.backend_kind != "vllm")
                    || (d.backend_kind == "llama-server"
                        && !next.is_some_and(|p| p.ends_with(".gguf") && !projector(p)))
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
        && served_count == 1
        && (d.backend_kind != "llama-server"
            || !m.capabilities.contains(&Capability::Vision)
            || has_projector)
}

fn init_weights_valid(init: &Value, d: &Deployment) -> bool {
    if init.get("restartPolicy").is_some()
        || init.get("envFrom").is_some()
        || init["image"] != d.verifier_image
        || init["command"] != json!(["infernix-workerd"])
    {
        return false;
    }
    // Kubernetes expands the argument from the same trusted Secret as the CA.
    // No literal override, second binding, envFrom or alternate secret is admitted.
    if init["env"]
        != json!([{
            "name": "INFERNIX_STORE_ORIGIN",
            "valueFrom": {"secretKeyRef": {
                "name": "canix-inference-object-store-ca", "key": "origin"
            }}
        }])
    {
        return false;
    }
    let Some(args) = init["args"].as_array() else {
        return false;
    };
    // Exact argv: no alternate origin, redirector, local bucket or extra flags.
    let expected = [
        "--config",
        "/weights/manifest.json",
        "init-weights",
        "--root",
        "/models",
        "--bucket-url",
        "$(INFERNIX_STORE_ORIGIN)",
        "--s3-credentials-file",
        "/run/secrets/s3/credentials.json",
        "--ca-cert",
        "/run/secrets/s3-ca/ca.crt",
        "--bucket",
        "weights",
        "--region",
        &d.region,
        "--digest",
        &d.manifest_digest,
    ];
    let core_ok = args.iter().map(Value::as_str).eq(expected.map(Some));
    let models_mount_ok = init["volumeMounts"].as_array().is_some_and(|v| {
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
                    && m.get("subPath").is_none()
                    && m.get("subPathExpr").is_none()
            })
    });
    core_ok && models_mount_ok
}
// Kubernetes runs the pinned verifier against this pod's own RWO volume before
// starting the server. The controller must never mount that PVC on another node.
fn verified_template(spec: &Value, d: &Deployment, m: &ModelConfig) -> bool {
    let Some(containers) = spec["containers"].as_array() else {
        return false;
    };
    if containers.len() != 1 {
        return false;
    }
    let server = &containers[0];
    let Some(inits) = spec["initContainers"].as_array() else {
        return false;
    };
    if !(inits.len() == 1 || inits.len() == 2) {
        return false;
    }
    if inits.len() == 2 && !init_weights_valid(&inits[0], d) {
        return false;
    }
    let init = inits.last().unwrap();
    let mounted_ro = |c: &Value| {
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
    let mut effective_args: Vec<&str> = Vec::new();
    if let Some(cmd) = server.get("command") {
        let Some(cmd_arr) = cmd.as_array() else {
            return false;
        };
        let Some(cmd_strs) = cmd_arr
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        let Some(&exe) = cmd_strs.first() else {
            return false;
        };
        let expected_bin = match d.backend_kind.as_str() {
            "llama-server" => "llama-server",
            "vllm" => "vllm",
            _ => return false,
        };
        if exe != expected_bin && !exe.ends_with(&format!("/{expected_bin}")) {
            return false;
        }
        effective_args.extend_from_slice(&cmd_strs[1..]);
    }
    let Some(args_arr) = server["args"].as_array() else {
        return false;
    };
    let Some(arg_strs) = args_arr
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    effective_args.extend(arg_strs);
    let init_env_ok = init.get("env").is_none_or(|env| {
        env.as_array().is_some_and(|vars| {
            vars.iter().all(|v| {
                !matches!(
                    v["name"].as_str(),
                    Some("HF_TOKEN" | "HUGGING_FACE_HUB_TOKEN")
                )
            })
        })
    });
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
                            | "LLAMA_ARG_HF_FILE"
                            | "LLAMA_ARG_HF_TOKEN"
                            | "LLAMA_ARG_MODEL_URL"
                            | "LLAMA_ARG_MMPROJ_URL"
                            | "LLAMA_ARG_MMPROJ"
                            | "LLAMA_ARG_MODEL"
                            | "LLAMA_ARG_MODELS_PRESET"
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
        && pinned_args(&effective_args, d, m)
        && server["readinessProbe"].is_object()
        && init.get("restartPolicy").is_none()
        && init.get("envFrom").is_none()
        && init_env_ok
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
        && mounted_ro(server)
        && mounted_ro(init)
        && offline("HF_HUB_OFFLINE")
        && offline("TRANSFORMERS_OFFLINE")
        && spec["volumes"].as_array().is_some_and(|v| {
            v.iter().any(|m| {
                m["name"] == "models"
                    && m["persistentVolumeClaim"]["claimName"] == format!("{}-models", d.name)
            })
        })
}
#[derive(Debug, Clone, PartialEq, Eq)]
enum Action<'a> {
    None,
    Settle(&'a str, bool),
    Idle(String),
}
struct ScalingDownGuard<'a>(&'a Backend);
impl Drop for ScalingDownGuard<'_> {
    fn drop(&mut self) {
        self.0.snapshot.lock().unwrap().scaling_down = false;
    }
}
async fn reconcile<'a>(
    api: &impl Scale,
    b: &Backend,
    d: &Deployment,
    wake: Option<&'a Pending>,
) -> Result<Action<'a>> {
    let m = &b.cfg.models[0];
    let status = match api.status(d, m).await {
        Ok(status) => status,
        Err(err) => {
            let mut s = b.snapshot.lock().unwrap();
            s.pod_unobserved();
            if let Some(w) = wake.filter(|w| w.remaining_ms <= 0) {
                s.hinted = None;
                s.failed = Some(Instant::now());
                s.draining = true;
                return Ok(Action::Settle(&w.id, false));
            }
            return Err(err);
        }
    };
    let mut scale = None;
    let mut settle = None;
    let mut idle_wake = None;
    let mut _scale_guard = None;
    {
        let mut s = b.snapshot.lock().unwrap();
        s.pod_status(status.ready);
        let was_starting = std::mem::take(&mut s.starting);
        if let Some(w) = wake {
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
                } else if status.ready && s.decision(m, w.capability, true) == Decision::Ready {
                    s.hinted = None;
                    s.active_wake_id = Some(w.id.clone());
                    s.pending_idle_wake_id = None;
                    settle = Some((w.id.as_str(), true));
                }
                s.starting = settle.is_none();
            }
        } else if status.replicas == 0 {
            s.draining = false;
            if let Some(wake_id) = s.active_wake_id.take() {
                s.pending_idle_wake_id = Some(wake_id);
            }
            idle_wake = s.pending_idle_wake_id.clone();
        } else if status.replicas == 1
            && !s.draining
            && (was_starting || s.last_used.elapsed() >= Duration::from_secs(900))
        {
            // Hub omits expired and revoked starts. Drain those without waiting for idle.
            s.draining = true;
            // One full poll to observe a racing durable wake before scale-down.
            return Ok(Action::None);
        }
        if s.draining && b.in_flight.load(Ordering::SeqCst) == 0 && status.replicas == 1 {
            s.scaling_down = true;
            _scale_guard = Some(ScalingDownGuard(b));
            scale = Some(0);
        }
    }
    if let Some(replicas) = scale {
        api.patch(d, &status.version, replicas).await?;
        if replicas == 0 {
            let mut s = b.snapshot.lock().unwrap();
            s.draining = false;
            s.scaling_down = false;
            if let Some(wake_id) = s.active_wake_id.take() {
                s.pending_idle_wake_id = Some(wake_id);
            }
            idle_wake = s.pending_idle_wake_id.clone();
            s.pod_status(false);
        }
    }
    drop(_scale_guard);
    if let Some((id, ready)) = settle {
        Ok(Action::Settle(id, ready))
    } else if let Some(wake_id) = idle_wake {
        Ok(Action::Idle(wake_id))
    } else {
        Ok(Action::None)
    }
}

#[cfg(test)]
mod vision_tests {
    use super::*;

    fn config(fields: &str) -> Config {
        toml::from_str(&format!(
            r#"
            [listen]
            host = "127.0.0.1"
            port = 8014
            [[backends]]
            id = "local"
            base_url = "http://localhost:8013"
            health_url = "http://localhost:8020/healthz"
            [[backends.models]]
            id = "vl"
            name = "vl"
            capabilities = ["vision"]
            supports_vision_input = true
            {fields}
            "#
        ))
        .unwrap()
    }

    #[test]
    fn native_vllm_vision_needs_no_projector() {
        let mut cfg = config("backend = 'vllm'\nvision_mode = 'native'");
        validate(&cfg).unwrap();
        let m = &mut cfg.backends[0].models[0];
        assert!(m.accepts(Capability::Vision, &json!({"images":["data:..."]})));
        assert!(!m.accepts(Capability::Vision, &json!({"revision":"wrong"})));
        m.supports_vision_input = false;
        assert!(validate(&cfg).is_err());
    }

    #[test]
    fn reject_mismatched_modes_and_projectors() {
        for fields in [
            "backend = 'llama-server'",
            "backend = 'llama-server'\nvision_mode = 'native'",
            "backend = 'vllm'\nvision_mode = 'external-mmproj'",
            "backend = 'vllm'\nvision_mode = 'native'\npinned_projector_sha256 = 'invalid'",
            "pinned_projector_sha256 = 'invalid'",
        ] {
            assert!(validate(&config(fields)).is_err(), "{fields}");
        }
    }

    #[test]
    fn legacy_text_deployment_does_not_allow_explicit_external_mode() {
        let mut cfg = config("");
        let m = &mut cfg.backends[0].models[0];
        m.capabilities = BTreeSet::from([Capability::Chat]);
        m.supports_vision_input = false;
        m.validate_backend(Some("vllm")).unwrap();
        m.vision_mode = Some(VisionMode::ExternalMmproj);
        assert!(m.validate_backend(Some("vllm")).is_err());
    }

    #[test]
    fn legacy_toml_defaults_to_external_mmproj() {
        let cfg = config(&format!("pinned_projector_sha256 = '{}'", "a".repeat(64)));
        validate(&cfg).unwrap();
        let m = &cfg.backends[0].models[0];
        assert_eq!(m.vision_mode(), VisionMode::ExternalMmproj);
        assert!(m.accepts(Capability::Vision, &Value::Null));
        assert!(validate(&config("")).is_err());
    }
}
