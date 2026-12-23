//! One CPU reconciler. Jobs supply capacity only: no pod event settles a lease.
mod reconcile;
use super::*;
use anyhow::ensure;
use axum::{
    Json, Router,
    extract::{Path as Route, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use infernix_workload::{
    EnqueueOutcome,
    cluster::{Api, Kubernetes, label},
};
pub use reconcile::run;
use reqwest::Method;
use weights::digest;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Controller {
    listen: std::net::SocketAddr,
    kubernetes: Kubernetes,
    storage: Storage,
    profiles: Vec<Profile>,
    principals: Vec<Principal>,
}
#[derive(Deserialize)]
struct Storage {
    staging_pvc: String,
    bucket_pvc: String,
    inputs_pvc: String,
    ledger_secret: String,
    proxy_image: String,
    proxy_secret: String,
    proxy_upstream: std::net::SocketAddr,
    proxy_sni: String,
    staging_root: PathBuf,
    artifact_root: PathBuf,
}
#[derive(Deserialize)]
struct Principal {
    owner: String,
    token_sha256: String,
    profiles: BTreeSet<String>,
    inputs: BTreeSet<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    name: String,
    workload: String,
    queue: String,
    vendor: String,
    min_vram_mib: u32,
    region: String,
    image: String,
    manifest_digest: String,
    config_map: String,
    config_sha256: String,
    max_workers: usize,
    max_attempts: u32,
    weight_storage_gib: u32,
    deadline_seconds: u32,
}
impl Profile {
    fn validate(&self) -> Result<()> {
        ensure!(
            label(&self.name)
                && label(&self.region)
                && label(&self.config_map)
                && !self.workload.is_empty()
                && !self.queue.is_empty()
                && self
                    .image
                    .split_once("@sha256:")
                    .is_some_and(|(image, s)| !image.is_empty() && digest(s))
                && digest(&self.config_sha256)
                && digest(&self.manifest_digest)
                && (1..=128).contains(&self.max_workers)
                && (1..=100).contains(&self.max_attempts)
                && self.weight_storage_gib > 0
                && self.deadline_seconds > 0
                && match self.vendor.as_str() {
                    "cpu" => self.min_vram_mib == 0,
                    "gpu-amd" | "gpu-nvidia" => self.min_vram_mib > 0,
                    _ => false,
                },
            "invalid batch profile"
        );
        Ok(())
    }
    fn requirements(&self) -> BTreeSet<String> {
        [
            "lane-c".into(),
            format!("profile:{}", self.name),
            format!("vendor:{}", self.vendor),
            format!("region:{}", self.region),
            format!("min-vram-mib:{}", self.min_vram_mib),
            format!("manifest:{}", self.manifest_digest),
            format!("adapter:{}", self.image),
            format!("config:{}", self.config_sha256),
        ]
        .into()
    }
    fn job(&self, storage: &Storage) -> Value {
        let name = format!("infx-{}", Uuid::new_v4().simple());
        let labels = json!({"infernix.io/profile":self.name,"app.kubernetes.io/managed-by":"infernix-workerd","canix.io/inference-class":"batch"});
        let restricted = json!({"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"]}});
        let mut resources = json!({});
        let mut affinity = json!({});
        if self.vendor != "cpu" {
            let device = if self.vendor == "gpu-amd" {
                "amd.com/gpu"
            } else {
                "nvidia.com/gpu"
            };
            resources = json!({"limits":{(device):1},"requests":{(device):1}});
            affinity = json!({"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":[{"matchExpressions":[{"key":"infernix.io/vram-mib","operator":"Gt","values":[(self.min_vram_mib-1).to_string()]}]}]}}});
        }
        let worker = json!({"name":"worker","image":self.image,"securityContext":restricted,"command":["infernix-workerd"],"args":["--config","/weights/worker.toml","worker","--once"],"resources":resources,
            "env":[{"name":"INFERNIX_K8S_JOB","value":name},{"name":"INFERNIX_K8S_PROFILE","value":serde_json::to_string(self).expect("serializable profile")},
                {"name":"INFERNIX_WORKLOAD_DATABASE_URL","valueFrom":{"secretKeyRef":{"name":storage.ledger_secret,"key":"url"}}},
                {"name":"HF_HUB_OFFLINE","value":"1"},{"name":"TRANSFORMERS_OFFLINE","value":"1"},{"name":"INFERNIX_MODEL_ROOT","value":format!("/models/{}",self.manifest_digest)}],
            "volumeMounts":[{"name":"tmp","mountPath":"/tmp"},{"name":"weights","mountPath":"/weights","readOnly":true},{"name":"models","mountPath":"/models","readOnly":true},{"name":"staging","mountPath":"/staging"},{"name":"inputs","mountPath":"/inputs","readOnly":true}]});
        let init = json!({"name":"init-weights","image":self.image,"securityContext":restricted,"command":["infernix-workerd"],"args":["--config","/weights/manifest.json","init-weights","--root","/models","--bucket","/bucket","--region",self.region,"--digest",self.manifest_digest],
            "volumeMounts":[{"name":"bucket","mountPath":"/bucket","readOnly":true},{"name":"weights","mountPath":"/weights","readOnly":true},{"name":"models","mountPath":"/models"}]});
        // Native sidecar exits with the worker. Only the proxy sees client keys.
        let proxy = json!({
            "name":"ledger-mtls","image":storage.proxy_image,"restartPolicy":"Always",
            "securityContext":restricted,
            "args":["postgres-proxy","--listen","127.0.0.1:5432",
                "--upstream",storage.proxy_upstream,"--sni",storage.proxy_sni,
                "--ca-der","/etc/ledger/ca.der","--client-cert-der","/etc/ledger/client.der",
                "--client-key-der","/etc/ledger/client.key.der"],
            "volumeMounts":[{"name":"proxy","mountPath":"/etc/ledger","readOnly":true}],
            "startupProbe":{"exec":{"command":["/usr/bin/pg_isready","-h","127.0.0.1"]},"periodSeconds":2,"failureThreshold":30}
        });
        let volumes = json!([{"name":"weights","configMap":{"name":self.config_map}},{"name":"proxy","secret":{"secretName":storage.proxy_secret}},
            {"name":"tmp","emptyDir":{}},
            {"name":"models","ephemeral":{"volumeClaimTemplate":{"spec":{"accessModes":["ReadWriteOnce"],"resources":{"requests":{"storage":format!("{}Gi",self.weight_storage_gib)}}}}}},
            {"name":"bucket","persistentVolumeClaim":{"claimName":storage.bucket_pvc,"readOnly":true}},{"name":"inputs","persistentVolumeClaim":{"claimName":storage.inputs_pvc,"readOnly":true}},
            {"name":"staging","persistentVolumeClaim":{"claimName":storage.staging_pvc}}]);
        json!({"apiVersion":"batch/v1","kind":"Job","metadata":{"name":name,"labels":labels},"spec":{"backoffLimit":0,"parallelism":1,"completions":1,"activeDeadlineSeconds":self.deadline_seconds,
            "template":{"metadata":{"labels":labels},"spec":{"restartPolicy":"Never","automountServiceAccountToken":false,
                "serviceAccountName":"canix-inference-workload",
                "securityContext":{"runAsNonRoot":true,"runAsUser":10003,"runAsGroup":10003,"fsGroup":10003,"seccompProfile":{"type":"RuntimeDefault"}},
                "nodeSelector":{"topology.kubernetes.io/region":self.region},"affinity":affinity,"volumes":volumes,"initContainers":[init,proxy],"containers":[worker]}}}})
    }
}

pub async fn configure_worker(cfg: &mut Config, contents: &[u8]) -> Result<()> {
    let Some(name) = std::env::var_os("INFERNIX_K8S_JOB") else {
        return Ok(());
    };
    let profile: Profile = serde_json::from_str(&std::env::var("INFERNIX_K8S_PROFILE")?)?;
    profile.validate()?;
    ensure!(
        result::sha256_bytes(contents) == profile.config_sha256
            && cfg.database_url_env == default_database_url_env(),
        "mounted worker config mismatch"
    );
    let adapter = adapter_for(cfg, &profile.workload, &profile.queue, Some(&profile.name))
        .context("no matching batch adapter")?;
    ensure!(
        cfg.adapters.len() == 1
            && adapter.queues.len() == 1
            && adapter.profiles.len() == 1
            && adapter.artifacts
            && adapter.delivery_mode == DeliveryMode::Generations
            && adapter.preempt_requeue,
        "cluster worker requires a single artifact adapter"
    );
    let location = weights::Location {
        root: "/models".into(),
        region: profile.region.clone(),
        digest: profile.manifest_digest.clone(),
    };
    location
        .verify_worker(
            Path::new("/weights/manifest.json"),
            &profile.image,
            profile.min_vram_mib,
        )
        .await?;
    cfg.worker.id = name.into_string().map_err(|_| anyhow!("bad job name"))?;
    cfg.worker.boot_id = Some(Uuid::new_v4().to_string());
    cfg.worker.cluster = true;
    cfg.worker.concurrency = 1;
    cfg.worker.capabilities = profile.requirements();
    cfg.worker.gpu_device = None;
    cfg.worker.staging_root = "/staging".into();
    Ok(())
}

struct Gateway {
    db: WorkloadClient,
    profiles: Vec<Profile>,
    principals: Vec<Principal>,
    storage: Storage,
}
impl Gateway {
    fn principal(&self, headers: &HeaderMap) -> Result<&Principal, StatusCode> {
        if headers.get_all("authorization").iter().count() != 1 {
            return Err(StatusCode::FORBIDDEN);
        }
        let bearer = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .filter(|t| !t.is_empty())
            .ok_or(StatusCode::FORBIDDEN)?;
        let hash = result::sha256_bytes(bearer.as_bytes());
        self.principals
            .iter()
            .find(|p| p.token_sha256 == hash)
            .ok_or(StatusCode::FORBIDDEN)
    }
    async fn owned(&self, headers: &HeaderMap, id: &str) -> Result<JobId, StatusCode> {
        let user = self.principal(headers)?;
        let allowed = self
            .db
            .raw()
            .query_opt(
                "select 1 from infernix_workload_jobs where id=$1 and 'lane-c'=any(requirements)
             and payload->>'owner'=$2 and payload->>'profile'=any($3)",
                &[&id, &user.owner, &user.profiles.iter().collect::<Vec<_>>()],
            )
            .await
            .map_err(unavailable)?;
        if allowed.is_none() {
            return Err(StatusCode::NOT_FOUND);
        }
        JobId::new(id.to_owned()).map_err(|_| StatusCode::BAD_REQUEST)
    }
}
fn unavailable(e: impl std::fmt::Display) -> StatusCode {
    warn!(error=%e,"batch operation failed");
    StatusCode::SERVICE_UNAVAILABLE
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    profile: String,
    inputs: Vec<String>,
    seed: u64,
    parameters: BTreeMap<String, Value>,
}

// Workers cannot claim a previous placement's jobs after a profile changes.
fn fingerprint(payload: &Value, requirements: &BTreeSet<String>) -> Result<InputFingerprint> {
    let bytes = serde_json::to_vec(&(payload, requirements))?;
    Ok(InputFingerprint::new(result::sha256_bytes(&bytes))?)
}

async fn enqueue(
    State(g): State<Arc<Gateway>>,
    headers: HeaderMap,
    Json(input): Json<Submission>,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let principal = g.principal(&headers)?;
    let p = g
        .profiles
        .iter()
        .find(|p| p.name == input.profile && principal.profiles.contains(&p.name))
        .ok_or(StatusCode::FORBIDDEN)?;
    if !input
        .inputs
        .iter()
        .all(|d| digest(d) && principal.inputs.contains(d))
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let mut payload = json!({"owner":principal.owner,"profile":p.name,"inputs":input.inputs,"seed":input.seed,"parameters":input.parameters,"manifest":p.manifest_digest,"adapter":p.image,"config":p.config_sha256});
    payload.sort_all_objects();
    let requirements = p.requirements();
    let job = JobSpec {
        id: JobId::new(Uuid::new_v4().to_string()).map_err(unavailable)?,
        workload: p.workload.clone(),
        queue: p.queue.clone(),
        input_fingerprint: fingerprint(&payload, &requirements).map_err(unavailable)?,
        payload,
        requirements,
        priority: 0,
        max_attempts: p.max_attempts,
    };
    let (EnqueueOutcome::Created(id) | EnqueueOutcome::Existing(id)) =
        g.db.enqueue(&job).await.map_err(unavailable)?;
    Ok((StatusCode::ACCEPTED, Json(json!({"id":id.as_str()}))))
}
async fn status(
    State(g): State<Arc<Gateway>>,
    headers: HeaderMap,
    Route(id): Route<String>,
) -> Result<Json<Value>, StatusCode> {
    let id = g.owned(&headers, &id).await?;
    let s =
        g.db.status(&id)
            .await
            .map_err(unavailable)?
            .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(
        json!({"id":s.job_id,"state":s.state,"attempts":s.attempts,"delivered":s.delivered_at.is_some(),"artifacts":s.result.as_ref().and_then(|r|r.get("artifacts"))}),
    ))
}
async fn cancel(
    State(g): State<Arc<Gateway>>,
    headers: HeaderMap,
    Route(id): Route<String>,
) -> Result<Json<Value>, StatusCode> {
    let id = g.owned(&headers, &id).await?;
    Ok(Json(json!(g.db.cancel(&id).await.map_err(unavailable)?)))
}
async fn artifact(
    State(g): State<Arc<Gateway>>,
    headers: HeaderMap,
    Route((id, source)): Route<(String, String)>,
) -> Result<axum::body::Body, StatusCode> {
    let id = g.owned(&headers, &id).await?;
    let s =
        g.db.status(&id)
            .await
            .map_err(unavailable)?
            .ok_or(StatusCode::NOT_FOUND)?;
    if s.state != JobState::Succeeded || s.delivered_at.is_none() {
        return Err(StatusCode::NOT_FOUND);
    }
    let result = s.result.ok_or(StatusCode::NOT_FOUND)?;
    if !result::valid_source(&source) {
        return Err(StatusCode::NOT_FOUND);
    }
    let item = result["artifacts"]
        .as_array()
        .and_then(|items| items.iter().find(|a| a["source"] == source))
        .ok_or(StatusCode::NOT_FOUND)?;
    let path = g.storage.artifact_root.join(id.as_str()).join(&source);
    let (file, hash) = tokio::task::spawn_blocking(move || {
        use std::io::Seek;
        if !std::fs::symlink_metadata(&path)?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "artifact is not a regular file",
            ));
        }
        let mut file = std::fs::File::open(path)?;
        let hash = result::sha256_reader(&mut file)?;
        file.rewind()?;
        Ok::<_, std::io::Error>((file, hash))
    })
    .await
    .map_err(unavailable)?
    .map_err(unavailable)?;
    if item["size"] != file.metadata().map_err(unavailable)?.len()
        || !item["sha256"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(&hash))
    {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let stream = tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(file));
    Ok(axum::body::Body::from_stream(stream))
}
fn router(g: Arc<Gateway>) -> Router {
    Router::new()
        .route("/v1/jobs", post(enqueue))
        .route("/v1/jobs/:id", get(status))
        .route("/v1/jobs/:id/cancel", post(cancel))
        .route("/v1/jobs/:id/artifacts/:source", get(artifact))
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024))
        .with_state(g)
}
