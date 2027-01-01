mod control;
mod health;
use control::{Deployment, Hub, HubConfig, VisionMode};
use health::{Decision, Snapshot};
use std::sync::Mutex;
use std::{
    collections::BTreeSet,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use clap::Parser;
use futures_util::TryStreamExt;
use infernix_workload::Capability;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tracing::{debug, info, warn};

#[derive(Parser, Debug)]
struct Args {
    #[arg(long, env = "INFERNIX_LB_CONFIG")]
    config: PathBuf,
}

#[derive(Debug, Deserialize)]
struct Config {
    listen: Listen,
    #[serde(default)]
    request_timeout_secs: Option<u64>,
    backends: Vec<BackendConfig>,
    hub: Option<HubConfig>,
}

#[derive(Debug, Deserialize)]
struct Listen {
    host: String,
    port: u16,
}

#[derive(Debug, Deserialize)]
struct BackendConfig {
    id: String,
    base_url: String,
    health_url: String,
    #[serde(default = "default_priority")]
    priority: u32,
    #[serde(default = "default_weight")]
    weight: u32,
    #[serde(default = "default_max_in_flight")]
    max_in_flight: usize,
    models: Vec<ModelConfig>,
    cluster: Option<Deployment>,
}

#[derive(Debug, Deserialize, Clone)]
struct ModelConfig {
    id: String,
    name: String,
    backend: Option<String>,
    #[serde(default)]
    vision_mode: Option<VisionMode>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    capabilities: BTreeSet<Capability>,
    #[serde(default)]
    revision: String,
    #[serde(default)]
    quantization: String,
    #[serde(default)]
    supports_vision_input: bool,
    pinned_projector_sha256: Option<String>,
    embedding_dimensions: Option<u32>,
    #[serde(default)]
    rerank_supported: bool,
}

struct Backend {
    cfg: BackendConfig,
    in_flight: AtomicUsize,
    snapshot: Mutex<Snapshot>,
}

#[derive(Clone)]
struct AppState {
    client: Client,
    backends: Arc<Vec<Arc<Backend>>>,
    hub: Option<Arc<Hub>>,
}

struct SelectedBackend {
    backend: Arc<Backend>,
    model_name: String,
    guard: InFlightGuard,
}

struct InFlightGuard {
    backend: Arc<Backend>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.backend.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        // Default to info: without RUST_LOG, EnvFilter keeps only errors.
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let config_text = std::fs::read_to_string(&args.config)
        .with_context(|| format!("read config {}", args.config.display()))?;
    let mut config: Config = toml::from_str(&config_text)
        .with_context(|| format!("parse config {}", args.config.display()))?;
    control::resolve_endpoints(&mut config)?;
    let addr: SocketAddr = format!("{}:{}", config.listen.host, config.listen.port)
        .parse()
        .context("parse listen address")?;
    let timeout = Duration::from_secs(config.request_timeout_secs.unwrap_or(300));
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .context("build reqwest client")?;
    control::validate(&config)?;
    let backends: Arc<Vec<_>> = Arc::new(
        config
            .backends
            .into_iter()
            .map(|cfg| {
                Arc::new(Backend {
                    cfg,
                    in_flight: AtomicUsize::new(0),
                    snapshot: Mutex::default(),
                })
            })
            .collect(),
    );

    let hub = config
        .hub
        .map(|cfg| Hub::start(cfg, &backends))
        .transpose()?;
    let state = AppState {
        client,
        backends,
        hub,
    };
    health::start(&state)?;
    let app = router(state);
    let listener = TcpListener::bind(addr).await?;
    info!("infernix-lb listening on {addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/health", get(readiness))
        .route("/v1/models", get(models))
        .route("/v1/embeddings", post(embeddings))
        .route(
            "/v1/chat/completions",
            post(chat_completions).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/v1/rerank", post(rerank))
        .with_state(state)
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

async fn healthz() -> impl IntoResponse {
    Json(json!({"status": "ok"}))
}

// A cold target is routable: requests can enqueue a wake. Do not send traffic
// to a balancer with no current routing observations.
async fn readiness(State(state): State<AppState>) -> StatusCode {
    let routable = state.backends.iter().any(|backend| {
        let snapshot = backend.snapshot.lock().unwrap();
        backend.cfg.models.iter().any(|model| {
            model.capabilities.iter().any(|cap| {
                matches!(
                    snapshot.decision(model, *cap, backend.cfg.cluster.is_some()),
                    Decision::Ready | Decision::Cold
                )
            })
        })
    });
    if routable {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

async fn models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut ids = BTreeSet::new();
    for backend in state.backends.iter() {
        let snapshot = backend.snapshot.lock().unwrap();
        for model in &backend.cfg.models {
            if model.capabilities.iter().any(|&cap| {
                snapshot.decision(model, cap, backend.cfg.cluster.is_some()) == Decision::Ready
            }) {
                ids.insert(model.id.clone());
                ids.insert(model.name.clone());
                ids.extend(model.aliases.iter().cloned());
            }
        }
    }

    Json(json!({
        "object": "list",
        "data": ids.into_iter().map(|id| json!({
            "id": id,
            "object": "model",
            "owned_by": "infernix"
        })).collect::<Vec<_>>()
    }))
    .into_response()
}

fn authorized(state: &AppState, headers: &HeaderMap) -> bool {
    state.hub.as_ref().is_none_or(|hub| hub.authorized(headers))
}

async fn embeddings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorized(&state, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    retrying_buffered_json(state, body, Capability::Embeddings, "/v1/embeddings").await
}

async fn rerank(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorized(&state, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    retrying_buffered_json(state, body, Capability::Rerank, "/v1/rerank").await
}

async fn retrying_buffered_json(
    state: AppState,
    mut body: Value,
    capability: Capability,
    path: &str,
) -> Response {
    let requested = match requested_model(&body) {
        Ok(model) => model,
        Err(response) => return *response,
    };

    let mut outcome = Outcome::default();
    let mut attempted = BTreeSet::new();
    for attempt in 0..2 {
        match select_backend(
            &state,
            &requested,
            &body,
            capability,
            &attempted,
            &mut outcome,
        ) {
            Some(selected) => {
                attempted.insert(selected.backend.cfg.id.clone());
                let _guard = selected.guard;
                rewrite_model(&mut body, &selected.model_name);
                let response =
                    forward_json_buffered(&state.client, &selected.backend, path, &body).await;
                if attempt == 1 || !retryable(response.status()) || no_retry(response.headers()) {
                    return response;
                }
                warn!(
                    backend = selected.backend.cfg.id,
                    status = %response.status(),
                    path,
                    "retrying request on another backend"
                );
            }
            None => break,
        }
    }

    outcome.response()
}

async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    if !authorized(&state, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let requested = match requested_model(&body) {
        Ok(model) => model,
        Err(response) => return *response,
    };
    let mut outcome = Outcome::default();
    let capability = if has_image(&body) {
        Capability::Vision
    } else {
        Capability::Chat
    };
    let Some(selected) = select_backend(
        &state,
        &requested,
        &body,
        capability,
        &BTreeSet::new(),
        &mut outcome,
    ) else {
        return outcome.response();
    };
    let guard = selected.guard;
    rewrite_model(&mut body, &selected.model_name);
    let streaming = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    if streaming {
        forward_json_streaming(
            &state.client,
            selected.backend,
            "/v1/chat/completions",
            &body,
            guard,
        )
        .await
    } else {
        let _guard = guard;
        forward_json_buffered(
            &state.client,
            &selected.backend,
            "/v1/chat/completions",
            &body,
        )
        .await
    }
}

fn has_image(body: &Value) -> bool {
    let Some(root) = body.as_object() else {
        return false;
    };
    if ["images", "image_data", "pixel_values"]
        .into_iter()
        .any(|key| root.get(key).is_some_and(has_non_empty_payload))
    {
        return true;
    }
    root.get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| messages.iter().any(message_has_image))
}

fn message_has_image(message: &Value) -> bool {
    let Some(map) = message.as_object() else {
        return false;
    };
    if ["images", "image_data", "pixel_values"]
        .into_iter()
        .any(|key| map.get(key).is_some_and(has_non_empty_payload))
    {
        return true;
    }
    match map.get("content") {
        Some(Value::Array(parts)) => parts.iter().any(content_part_has_image),
        Some(Value::Object(part)) => content_part_object_has_image(part),
        _ => false,
    }
}

fn content_part_has_image(part: &Value) -> bool {
    part.as_object().is_some_and(content_part_object_has_image)
}

fn content_part_object_has_image(part: &serde_json::Map<String, Value>) -> bool {
    if part
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.contains("image"))
    {
        return true;
    }
    if [
        "image",
        "images",
        "image_url",
        "input_image",
        "image_data",
        "pixel_values",
    ]
    .into_iter()
    .any(|key| part.get(key).is_some_and(has_non_empty_payload))
    {
        return true;
    }
    match part.get("content") {
        Some(Value::Array(parts)) => parts.iter().any(content_part_has_image),
        Some(Value::Object(nested)) => content_part_object_has_image(nested),
        _ => false,
    }
}

fn has_non_empty_payload(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        _ => true,
    }
}

#[derive(Default)]
struct Outcome {
    denied: bool,
    allowed: bool,
    warming: bool,
}
impl Outcome {
    fn response(self) -> Response {
        if self.denied && !self.allowed {
            StatusCode::FORBIDDEN.into_response()
        } else {
            service_unavailable(self.warming)
        }
    }
}
fn select_backend(
    state: &AppState,
    requested: &str,
    body: &Value,
    capability: Capability,
    attempted: &BTreeSet<String>,
    outcome: &mut Outcome,
) -> Option<SelectedBackend> {
    let mut candidates = Vec::new();
    for backend in state.backends.iter() {
        if attempted.contains(&backend.cfg.id) {
            continue;
        }
        let Some(model) = backend
            .cfg
            .models
            .iter()
            .find(|m| model_matches(m, requested))
        else {
            continue;
        };
        if !model.accepts(capability, body) {
            outcome.denied = true;
            continue;
        }
        let snapshot = backend.snapshot.lock().unwrap();
        match snapshot.decision(model, capability, backend.cfg.cluster.is_some()) {
            Decision::Denied => outcome.denied = true,
            Decision::Unavailable => {}
            decision @ (Decision::Cold | Decision::Ready) => {
                outcome.allowed = true;
                candidates.push((
                    (backend.cfg.cluster.is_some(), backend.cfg.priority),
                    decision != Decision::Ready,
                    backend.in_flight.load(Ordering::SeqCst),
                    std::cmp::Reverse(backend.cfg.weight),
                    backend,
                    model,
                ));
            }
        }
    }
    candidates.sort_by_key(|(priority, cold, n, weight, _, _)| (*priority, *cold, *n, *weight));
    for (_, _, _, _, backend, model) in candidates {
        // Reservation and the transition to draining share one linearization point.
        let mut snapshot = backend.snapshot.lock().unwrap();
        match snapshot.decision(model, capability, backend.cfg.cluster.is_some()) {
            Decision::Ready => {}
            Decision::Cold => {
                // Local capacity always precedes cluster startup. Within
                // the cluster, wake at most the preferred cold target.
                outcome.warming = outcome.warming
                    || state
                        .hub
                        .as_ref()
                        .is_some_and(|hub| hub.hint(backend, model, capability, &mut snapshot));
                continue;
            }
            Decision::Denied | Decision::Unavailable => continue,
        }
        if let Some(guard) = try_reserve_in_flight(backend) {
            snapshot.last_used = tokio::time::Instant::now();
            return Some(SelectedBackend {
                backend: Arc::clone(backend),
                model_name: snapshot.served_model(model, capability),
                guard,
            });
        }
    }
    None
}

async fn forward_json_buffered(
    client: &Client,
    backend: &Backend,
    path: &str,
    body: &Value,
) -> Response {
    let url = format!("{}{}", backend.cfg.base_url.trim_end_matches('/'), path);
    match client.post(url).json(body).send().await {
        Ok(response) => buffered_response(response).await,
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": {
                    "message": format!("backend {} request failed: {error}", backend.cfg.id),
                    "type": "backend_error"
                }
            })),
        )
            .into_response(),
    }
}

async fn forward_json_streaming(
    client: &Client,
    backend: Arc<Backend>,
    path: &str,
    body: &Value,
    guard: InFlightGuard,
) -> Response {
    let url = format!("{}{}", backend.cfg.base_url.trim_end_matches('/'), path);
    match client.post(url).json(body).send().await {
        Ok(response) => stream_response(response, guard),
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": {
                    "message": format!("backend {} request failed: {error}", backend.cfg.id),
                    "type": "backend_error"
                }
            })),
        )
            .into_response(),
    }
}

fn stream_response(response: reqwest::Response, guard: InFlightGuard) -> Response {
    let status = response.status();
    let headers = filtered_headers(response.headers());
    let guard = Some(guard);
    let stream = response
        .bytes_stream()
        .map_ok(move |bytes| {
            let _keep_alive = &guard;
            bytes
        })
        .map_err(std::io::Error::other);
    let mut out = Body::from_stream(stream).into_response();
    *out.status_mut() = status;
    *out.headers_mut() = headers;
    out
}

async fn buffered_response(response: reqwest::Response) -> Response {
    let status = response.status();
    let headers = filtered_headers(response.headers());
    match response.bytes().await {
        Ok(bytes) => {
            let mut out = Body::from(bytes).into_response();
            *out.status_mut() = status;
            *out.headers_mut() = headers;
            out
        }
        Err(error) => {
            let mut out = (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "error": {
                        "message": format!("backend response read failed: {error}"),
                        "type": "backend_error"
                    }
                })),
            )
                .into_response();
            if no_retry(&headers) {
                out.headers_mut()
                    .insert("x-should-retry", HeaderValue::from_static("false"));
            }
            out
        }
    }
}

fn filtered_headers(headers: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        if name == header::CONTENT_TYPE || name == header::CACHE_CONTROL || name == "x-should-retry"
        {
            out.append(name, value.clone());
        }
    }
    if !out.contains_key(header::CONTENT_TYPE) {
        out.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    out
}

fn requested_model(body: &Value) -> std::result::Result<String, Box<Response>> {
    body.get("model")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "message": "request body must include string field `model`",
                        "type": "invalid_request_error"
                    }
                })),
            )
                .into_response()
                .into()
        })
}

fn rewrite_model(body: &mut Value, model_name: &str) {
    if let Some(obj) = body.as_object_mut() {
        obj.insert("model".to_string(), Value::String(model_name.to_string()));
    }
}

fn model_matches(model: &ModelConfig, requested: &str) -> bool {
    model.id == requested
        || model.name == requested
        || model.aliases.iter().any(|alias| alias == requested)
}

/// Atomically takes one slot below `max_in_flight`, or none. A refused
/// increment is undone when its guard drops.
fn try_reserve_in_flight(backend: &Arc<Backend>) -> Option<InFlightGuard> {
    let guard = InFlightGuard {
        backend: Arc::clone(backend),
    };
    let previous = backend.in_flight.fetch_add(1, Ordering::SeqCst);
    (previous < backend.cfg.max_in_flight).then_some(guard)
}

fn retryable(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

fn no_retry(headers: &HeaderMap) -> bool {
    headers
        .get_all("x-should-retry")
        .iter()
        .any(|v| v.as_bytes().eq_ignore_ascii_case(b"false"))
}

fn service_unavailable(warming: bool) -> Response {
    let (kind, message) = if warming {
        ("model_warming", "Model is warming")
    } else {
        ("no_backend", "No healthy backend")
    };
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [("x-should-retry", "false")],
        Json(json!({"error":{"type":kind,"message":message}})),
    )
        .into_response()
}

fn default_priority() -> u32 {
    100
}

fn default_weight() -> u32 {
    1
}

fn default_max_in_flight() -> usize {
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Mutex;

    fn model() -> ModelConfig {
        ModelConfig {
            id: "embed".to_string(),
            name: "qwen3-embedding-8b".to_string(),
            backend: None,
            vision_mode: None,
            aliases: vec!["qwen3-embedding".to_string()],
            capabilities: BTreeSet::from([Capability::Embeddings]),
            revision: String::new(),
            quantization: String::new(),
            supports_vision_input: false,
            pinned_projector_sha256: None,
            embedding_dimensions: Some(1),
            rerank_supported: false,
        }
    }

    #[test]
    fn model_match_accepts_only_declared_names() {
        let model = model();
        assert!(model_matches(&model, "embed"));
        assert!(model_matches(&model, "qwen3-embedding-8b"));
        assert!(model_matches(&model, "qwen3-embedding"));
        assert!(!model_matches(&model, "different-model"));
    }

    #[test]
    fn retryable_statuses_are_narrow() {
        assert!(retryable(StatusCode::TOO_MANY_REQUESTS));
        assert!(retryable(StatusCode::BAD_GATEWAY));
        assert!(retryable(StatusCode::SERVICE_UNAVAILABLE));
        assert!(!retryable(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(!retryable(StatusCode::OK));
    }

    #[derive(Clone)]
    struct MockBackend {
        health_status: StatusCode,
        status: StatusCode,
        delay_millis: u64,
        requests: Arc<Mutex<Vec<Value>>>,
    }

    async fn mock_healthz(State(state): State<MockBackend>) -> impl IntoResponse {
        state.health_status
    }

    async fn mock_rerank(State(state): State<MockBackend>, Json(body): Json<Value>) -> Response {
        state.requests.lock().await.push(body);
        if state.delay_millis != 0 {
            tokio::time::sleep(Duration::from_millis(state.delay_millis)).await;
        }
        (
            state.status,
            Json(json!({
                "results": [
                    {"index": 0, "relevance_score": 1.0}
                ]
            })),
        )
            .into_response()
    }

    async fn spawn_mock_backend(status: StatusCode) -> (String, Arc<Mutex<Vec<Value>>>) {
        spawn_mock_backend_with_health(StatusCode::OK, status, 0).await
    }

    async fn spawn_mock_backend_with_health(
        health_status: StatusCode,
        status: StatusCode,
        delay_millis: u64,
    ) -> (String, Arc<Mutex<Vec<Value>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let state = MockBackend {
            health_status,
            status,
            delay_millis,
            requests: Arc::clone(&requests),
        };
        let app = Router::new()
            .route("/healthz", get(mock_healthz))
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data":[{"id":"jina-reranker-v3"}]})) }),
            )
            .route("/v1/rerank", post(mock_rerank))
            .with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), requests)
    }

    fn test_backend(id: &str, base_url: String, priority: u32, model: ModelConfig) -> Arc<Backend> {
        Arc::new(Backend {
            cfg: BackendConfig {
                id: id.to_string(),
                health_url: format!("{base_url}/healthz"),
                base_url,
                priority,
                weight: 1,
                max_in_flight: 1,
                models: vec![model],
                cluster: None,
            },
            in_flight: AtomicUsize::new(0),
            snapshot: std::sync::Mutex::default(),
        })
    }

    fn rerank_model(name: &str) -> ModelConfig {
        ModelConfig {
            id: "reranker".to_string(),
            name: name.to_string(),
            backend: None,
            vision_mode: None,
            aliases: vec!["rerank".to_string()],
            capabilities: BTreeSet::from([Capability::Rerank]),
            revision: String::new(),
            quantization: String::new(),
            supports_vision_input: false,
            pinned_projector_sha256: None,
            embedding_dimensions: None,
            rerank_supported: true,
        }
    }

    #[test]
    fn concurrent_requests_never_exceed_max_in_flight() {
        let backend = test_backend(
            "atlas",
            "http://127.0.0.1:9".to_string(),
            10,
            rerank_model("jina-reranker-v3"),
        );
        let first = try_reserve_in_flight(&backend).expect("first slot");
        assert!(try_reserve_in_flight(&backend).is_none());
        assert_eq!(backend.in_flight.load(Ordering::SeqCst), 1);
        drop(first);

        let reservations = (0..64)
            .map(|_| {
                let backend = Arc::clone(&backend);
                std::thread::spawn(move || try_reserve_in_flight(&backend))
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(reservations.iter().flatten().count(), 1);
        assert_eq!(backend.in_flight.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn rerank_rewrites_only_exact_declared_model() {
        let (base_url, requests) = spawn_mock_backend(StatusCode::OK).await;
        let state = AppState {
            hub: None,
            client: Client::new(),
            backends: Arc::new(vec![test_backend(
                "atlas",
                base_url,
                10,
                rerank_model("jina-reranker-v3"),
            )]),
        };
        health::refresh(&state, &Client::new()).await;

        let response = retrying_buffered_json(
            state,
            json!({"model": "rerank", "query": "bay", "documents": ["window"]}),
            Capability::Rerank,
            "/v1/rerank",
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let requests = requests.lock().await;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["model"], "jina-reranker-v3");
    }

    #[tokio::test]
    async fn rerank_retry_skips_failed_backend() {
        let (bad_url, bad_requests) = spawn_mock_backend(StatusCode::SERVICE_UNAVAILABLE).await;
        let (good_url, good_requests) = spawn_mock_backend(StatusCode::OK).await;
        let state = AppState {
            hub: None,
            client: Client::new(),
            backends: Arc::new(vec![
                test_backend("atlas", bad_url, 10, rerank_model("jina-reranker-v3")),
                test_backend("nomad", good_url, 20, rerank_model("jina-reranker-v3")),
            ]),
        };
        health::refresh(&state, &Client::new()).await;

        let response = retrying_buffered_json(
            state,
            json!({"model": "jina-reranker-v3", "query": "bay", "documents": ["window"]}),
            Capability::Rerank,
            "/v1/rerank",
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(bad_requests.lock().await.len(), 1);
        assert_eq!(good_requests.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn unhealthy_backend_is_excluded_before_forwarding() {
        let (base_url, requests) =
            spawn_mock_backend_with_health(StatusCode::SERVICE_UNAVAILABLE, StatusCode::OK, 0)
                .await;
        let state = AppState {
            hub: None,
            client: Client::new(),
            backends: Arc::new(vec![test_backend(
                "atlas",
                base_url,
                10,
                rerank_model("jina-reranker-v3"),
            )]),
        };
        health::refresh(&state, &Client::new()).await;

        let response = retrying_buffered_json(
            state,
            json!({"model": "jina-reranker-v3", "query": "bay", "documents": ["window"]}),
            Capability::Rerank,
            "/v1/rerank",
        )
        .await;

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(requests.lock().await.is_empty());
    }

    #[tokio::test]
    async fn fallback_is_selected_when_primary_health_fails() {
        let (primary_url, primary_requests) =
            spawn_mock_backend_with_health(StatusCode::SERVICE_UNAVAILABLE, StatusCode::OK, 0)
                .await;
        let (fallback_url, fallback_requests) = spawn_mock_backend(StatusCode::OK).await;
        let state = AppState {
            hub: None,
            client: Client::new(),
            backends: Arc::new(vec![
                test_backend("atlas", primary_url, 10, rerank_model("jina-reranker-v3")),
                test_backend("nomad", fallback_url, 20, rerank_model("jina-reranker-v3")),
            ]),
        };
        health::refresh(&state, &Client::new()).await;

        let response = retrying_buffered_json(
            state,
            json!({"model": "jina-reranker-v3", "query": "bay", "documents": ["window"]}),
            Capability::Rerank,
            "/v1/rerank",
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert!(primary_requests.lock().await.is_empty());
        assert_eq!(fallback_requests.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn request_timeout_fails_closed_without_leaking_backend_data() {
        let (base_url, requests) =
            spawn_mock_backend_with_health(StatusCode::OK, StatusCode::OK, 300).await;
        let client = Client::builder()
            .timeout(Duration::from_millis(100))
            .build()
            .unwrap();
        let state = AppState {
            hub: None,
            client,
            backends: Arc::new(vec![test_backend(
                "atlas",
                base_url,
                10,
                rerank_model("jina-reranker-v3"),
            )]),
        };
        health::refresh(&state, &Client::new()).await;

        let response = retrying_buffered_json(
            state,
            json!({"model": "jina-reranker-v3", "query": "bay", "documents": ["window"]}),
            Capability::Rerank,
            "/v1/rerank",
        )
        .await;

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(requests.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn rerank_mismatch_returns_exclusion_without_substitution() {
        let (base_url, requests) = spawn_mock_backend(StatusCode::OK).await;
        let state = AppState {
            hub: None,
            client: Client::new(),
            backends: Arc::new(vec![test_backend(
                "atlas",
                base_url,
                10,
                rerank_model("jina-reranker-v3"),
            )]),
        };
        health::refresh(&state, &Client::new()).await;

        let response = retrying_buffered_json(
            state,
            json!({"model": "other-reranker", "query": "bay", "documents": ["window"]}),
            Capability::Rerank,
            "/v1/rerank",
        )
        .await;

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(requests.lock().await.is_empty());
    }

    async fn vision_state(fields: &str) -> (AppState, Arc<Mutex<Vec<Value>>>) {
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured = Arc::clone(&requests);
        let app = Router::new()
            .route("/healthz", get(|| async { StatusCode::OK }))
            .route(
                "/v1/models",
                get(|| async {
                    Json(json!({"data":[
                        {"id":"qwen3-vl-8b"},
                        {"id":"qwen3-vl-8b@r1","infernix_aliases":["vlm"]}
                    ]}))
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let captured = Arc::clone(&captured);
                    async move {
                        captured.lock().await.push(body);
                        Json(json!({"choices":[{"message":{"content":"ok"}}]}))
                    }
                })
                .layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let base_url = format!("http://{addr}");
        let toml_cfg = format!(
            r#"
request_timeout_secs = 30

[listen]
host = "127.0.0.1"
port = 8014

[[backends]]
id = "atlas"
base_url = "{base_url}"
health_url = "{base_url}/healthz"
priority = 30
weight = 1
max_in_flight = 1

[[backends.models]]
id = "qwen3-vl-8b"
name = "qwen3-vl-8b"
aliases = ["vlm"]
capabilities = ["chat", "vision"]
supports_vision_input = true
{fields}
"#
        );
        let cfg: Config = toml::from_str(&toml_cfg).expect("parse generated TOML");
        control::validate(&cfg).expect("validate generated TOML");
        let backends: Arc<Vec<_>> = Arc::new(
            cfg.backends
                .into_iter()
                .map(|b| {
                    Arc::new(Backend {
                        cfg: b,
                        in_flight: AtomicUsize::new(0),
                        snapshot: std::sync::Mutex::default(),
                    })
                })
                .collect(),
        );
        let state = AppState {
            hub: None,
            client: Client::new(),
            backends,
        };
        health::refresh(&state, &Client::new()).await;
        (state, requests)
    }

    #[tokio::test]
    async fn only_chat_accepts_vision_payloads_up_to_32_mib() {
        use axum::http::Request;
        use tower::ServiceExt;

        let (state, requests) =
            vision_state("backend = 'vllm'\nvision_mode = 'native'\nrevision = 'r1'").await;
        let app = router(state);
        const MIB: usize = 1024 * 1024;
        let post = |path: &str, body: Vec<u8>| {
            app.clone().oneshot(
                Request::post(path)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        let chat = "/v1/chat/completions";
        // Whitespace would disappear during serialization and hide model expansion.
        let mut body = Vec::with_capacity(32 * MIB);
        body.extend_from_slice(br#"{"model":"vlm","images":[""#);
        let suffix = br#""]}"#;
        let image_len = 32 * MIB - body.len() - suffix.len();
        body.resize(body.len() + image_len, b'A');
        body.extend_from_slice(suffix);
        assert_eq!(post(chat, body).await.unwrap().status(), StatusCode::OK);
        let received = requests.lock().await;
        assert_eq!(received[0]["model"], "vlm");
        assert_eq!(received[0]["images"][0].as_str().unwrap().len(), image_len);
        drop(received);

        for (path, limit) in [
            (chat, 32 * MIB),
            ("/v1/embeddings", 2 * MIB),
            ("/v1/rerank", 2 * MIB),
        ] {
            let mut body = vec![b' '; limit + 1];
            body[..2].copy_from_slice(b"{}");
            assert_eq!(
                post(path, body).await.unwrap().status(),
                StatusCode::PAYLOAD_TOO_LARGE,
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn nix_generated_vision_config_accepts_image_chat_requests() {
        let (state, requests) =
            vision_state(&format!("pinned_projector_sha256 = '{}'", "a".repeat(64))).await;

        let response = chat_completions(
            State(state),
            HeaderMap::new(),
            Json(json!({
                "model": "qwen3-vl-8b",
                "messages": [{
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "describe"},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}}
                    ]
                }]
            })),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(requests.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn tool_and_schema_image_keys_do_not_require_vision_capability() {
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured = Arc::clone(&requests);
        let app = Router::new()
            .route("/healthz", get(|| async { StatusCode::OK }))
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data":[{"id":"chat-only"}]})) }),
            )
            .route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let captured = Arc::clone(&captured);
                    async move {
                        captured.lock().await.push(body);
                        Json(json!({"choices":[{"message":{"content":"ok"}}]}))
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let base_url = format!("http://{addr}");
        let cfg: Config = toml::from_str(&format!(
            r#"
request_timeout_secs = 30

[listen]
host = "127.0.0.1"
port = 8014

[[backends]]
id = "atlas"
base_url = "{base_url}"
health_url = "{base_url}/healthz"
priority = 30
weight = 1
max_in_flight = 1

[[backends.models]]
id = "chat-only"
name = "chat-only"
capabilities = ["chat"]
"#
        ))
        .expect("parse TOML");
        let backends: Arc<Vec<_>> = Arc::new(
            cfg.backends
                .into_iter()
                .map(|b| {
                    Arc::new(Backend {
                        cfg: b,
                        in_flight: AtomicUsize::new(0),
                        snapshot: std::sync::Mutex::default(),
                    })
                })
                .collect(),
        );
        let state = AppState {
            hub: None,
            client: Client::new(),
            backends,
        };
        health::refresh(&state, &Client::new()).await;

        let text_with_schemas = json!({
            "model": "chat-only",
            "messages": [{"role": "user", "content": "describe tool arguments"}],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "render_card",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "image": {"type": "string"},
                            "images": {"type": "array"},
                            "image_url": {"type": "string"}
                        }
                    }
                }
            }],
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "card",
                    "schema": {
                        "type": "object",
                        "properties": {
                            "image_url": {"type": "string"},
                            "type": {"const": "image"}
                        }
                    }
                }
            }
        });
        assert!(!has_image(&text_with_schemas));

        let response = chat_completions(
            State(state.clone()),
            HeaderMap::new(),
            Json(text_with_schemas),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(requests.lock().await.len(), 1);

        let image_request = json!({
            "model": "chat-only",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "describe"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}}
                ]
            }]
        });
        assert!(has_image(&image_request));
        assert!(has_image(&json!({
            "messages": [{"role": "user", "content": "describe", "images": ["AA=="]}]
        })));
        assert!(!has_image(&json!({
            "messages": [{"role": "user", "content": "describe", "images": []}]
        })));

        let rejected = chat_completions(State(state), HeaderMap::new(), Json(image_request)).await;
        assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
        assert_eq!(requests.lock().await.len(), 1);
    }
}
