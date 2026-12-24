use super::*;
use crate::health;
use axum::{body::to_bytes, http::Request};
use std::sync::atomic::AtomicBool;
use tower::ServiceExt;

#[derive(Default)]
struct Cluster {
    replicas: AtomicUsize,
    ready: AtomicBool,
    fail_status: AtomicBool,
    patches: Mutex<Vec<u8>>,
}
impl Scale for Cluster {
    async fn status(&self, _: &Deployment, _: &ModelConfig) -> Result<Status> {
        if self.fail_status.load(Ordering::SeqCst) {
            anyhow::bail!("deployment rejected or unreachable");
        }
        Ok(Status {
            replicas: self.replicas.load(Ordering::SeqCst) as u64,
            ready: self.ready.load(Ordering::SeqCst),
            version: "1".into(),
        })
    }
    async fn patch(&self, _: &Deployment, _: &str, n: u8) -> Result<()> {
        self.patches.lock().unwrap().push(n);
        self.replicas.store(n.into(), Ordering::SeqCst);
        Ok(())
    }
}
async fn serve(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}
fn backend(url: &str) -> Arc<Backend> {
    let cfg:BackendConfig=serde_json::from_value(json!({"id":"cloud","base_url":url,"health_url":format!("{url}/health"),"cluster":{
        "name":"models","manifest_digest":"c".repeat(64),"backend_kind":"llama-server","gpu_feature":"cpu","region":"eu","image":format!("test@sha256:{}","d".repeat(64)),"verifier_image":"init"},
        "models":[{"id":"m","name":"m","capabilities":["chat"],"revision":"r","quantization":"q4"}]})).unwrap();
    Arc::new(Backend {
        cfg,
        in_flight: AtomicUsize::new(0),
        snapshot: Mutex::default(),
    })
}
fn request(token: &str) -> Request<Body> {
    Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", token)
        .body(Body::from(
            json!({"model":"m","messages":[{"role":"user","content":"secret"}],"stream":true})
                .to_string(),
        ))
        .unwrap()
}
#[tokio::test(start_paused = true)]
async fn vanished_start_drains_without_waiting_for_the_idle_timeout() {
    let b = backend("http://localhost");
    let d = b.cfg.cluster.as_ref().unwrap();
    let cluster = Cluster::default();
    let mut wake = Pending {
        id: "first".into(),
        provider_id: b.cfg.id.clone(),
        model_id: b.cfg.models[0].id.clone(),
        revision: b.cfg.models[0].revision.clone(),
        manifest_digest: d.manifest_digest.clone(),
        capability: Capability::Chat,
        remaining_ms: 1000,
    };
    reconcile(&cluster, &b, d, Some(&wake)).await.unwrap();
    tokio::time::advance(Duration::from_secs(1)).await;
    reconcile(&cluster, &b, d, None).await.unwrap();
    assert_eq!(*cluster.patches.lock().unwrap(), [1]);

    // A replacement wake during the drain grace poll keeps the replica.
    wake.id = "second".into();
    reconcile(&cluster, &b, d, Some(&wake)).await.unwrap();
    assert!(!b.snapshot.lock().unwrap().draining);
    tokio::time::advance(Duration::from_secs(1)).await;
    reconcile(&cluster, &b, d, None).await.unwrap();
    assert_eq!(*cluster.patches.lock().unwrap(), [1]);
    reconcile(&cluster, &b, d, None).await.unwrap();
    assert_eq!(*cluster.patches.lock().unwrap(), [1, 0]);
}

#[tokio::test]
async fn five_minute_bringup_and_stream_safe_idle_drain() {
    let (tx, mut rx) = mpsc::channel(32);
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let wrong = Arc::new(AtomicBool::new(true));
    let rev = wrong.clone();
    let url=serve(Router::new().route("/permit",post(||async{Json(json!({"manifestDigest":"c".repeat(64),"backendImageDigest":format!("sha256:{}","d".repeat(64)),"validForMs":60000,"region":"eu","gpu_feature":"cpu","backend_kind":"llama-server","revision":"r","quantization":"q4"}))}))
        .route("/wakes",post(move |Json(v):Json<Value>|async move {tx.send(v).await.unwrap();StatusCode::ACCEPTED}))
        .route("/health",get(||async{StatusCode::OK}))
        .route("/v1/models",get(move ||async move{Json(json!({"data":[{"id":"m","revision":if rev.load(Ordering::SeqCst){"old"}else{"r"}}]}))}))
        .route("/v1/chat/completions",post(move |headers:HeaderMap,Json(v):Json<Value>|async move{
            assert!(headers.get("authorization").is_none());
            if v["stream"]==true {count.fetch_add(1,Ordering::SeqCst);return ([("x-should-retry","false")],"data: token\n\n").into_response();}
            Json(json!({"choices":[{"message":{"content":"ok"}}]})).into_response()
        }))).await;
    let b = backend(&url);
    let d = b.cfg.cluster.as_ref().unwrap();
    let cluster = Cluster::default();
    let state = AppState {
        client: Client::new(),
        backends: Arc::new(vec![b.clone()]),
        hub: Some(Hub::sender(
            url,
            HeaderValue::from_static("Bearer user"),
            Client::new(),
        )),
    };
    let app = router(state.clone());
    let readiness = || {
        app.clone()
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
    };
    assert_eq!(readiness().await.unwrap().status(), 503);
    let client = Client::new();
    reconcile(&cluster, &b, d, None).await.unwrap();
    health::refresh(&state, &client).await;
    assert_eq!(readiness().await.unwrap().status(), 200);
    assert_eq!(
        app.clone()
            .oneshot(request("Bearer bad"))
            .await
            .unwrap()
            .status(),
        403
    );
    assert!(rx.try_recv().is_err());
    let endpoint = format!("{}/v1/chat/completions", serve(app.clone()).await);
    let mut times = futures_util::future::join_all((0..20).map(|_| {
        let client=&client;
        let endpoint=&endpoint;
        async move {
            let t = std::time::Instant::now();
            let response=client.post(endpoint).bearer_auth("user").json(&json!({"model":"m","messages":[{"role":"user","content":"secret"}],"stream":true})).send().await.unwrap();
            assert_eq!(response.status(), 503);
            assert_eq!(response.headers()["x-should-retry"], "false");
            let bytes=response.bytes().await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({"error":{"type":"model_warming","message":"Model is warming"}})
            );
            t.elapsed()
        }
    }))
    .await;
    times.sort();
    eprintln!("20 cold requests p95 {:?}", times[18]);
    assert!(times[18] <= Duration::from_millis(150));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap(),
        json!({"providerId":"cloud","modelId":"m","revision":"r","capability":"chat"})
    );
    let mut w = Pending {
        id: "wake".into(),
        provider_id: "cloud".into(),
        model_id: "m".into(),
        revision: "r".into(),
        manifest_digest: d.manifest_digest.clone(),
        remaining_ms: 600000,
        capability: Capability::Chat,
    };
    reconcile(&cluster, &b, d, Some(&w)).await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(300)).await;
    tokio::time::resume();
    w.remaining_ms = 300000;
    cluster.ready.store(true, Ordering::SeqCst);
    reconcile(&cluster, &b, d, Some(&w)).await.unwrap();
    health::refresh(&state, &client).await;
    assert_eq!(
        app.clone()
            .oneshot(request("Bearer user"))
            .await
            .unwrap()
            .status(),
        503
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    wrong.store(false, Ordering::SeqCst);
    health::refresh(&state, &client).await;
    assert_eq!(
        reconcile(&cluster, &b, d, Some(&w)).await.unwrap(),
        Action::Settle("wake", true)
    );
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    assert_eq!(
        app.clone()
            .oneshot(request("Bearer user"))
            .await
            .unwrap()
            .status(),
        503
    );
    tokio::time::resume();
    assert!(rx.try_recv().is_err());
    reconcile(&cluster, &b, d, None).await.unwrap();
    health::refresh(&state, &client).await;
    let stream = app.oneshot(request("Bearer user")).await.unwrap();
    assert_eq!(stream.status(), 200);
    assert_eq!(stream.headers()["x-should-retry"], "false");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(b.in_flight.load(Ordering::SeqCst), 1);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(901)).await;
    for _ in 0..2 {
        reconcile(&cluster, &b, d, None).await.unwrap();
    }
    assert!(b.snapshot.lock().unwrap().draining);
    assert_eq!(*cluster.patches.lock().unwrap(), [1]);
    reconcile(&cluster, &b, d, Some(&w)).await.unwrap();
    assert!(!b.snapshot.lock().unwrap().draining);
    tokio::time::advance(Duration::from_secs(901)).await;
    reconcile(&cluster, &b, d, None).await.unwrap();
    assert_eq!(
        to_bytes(stream.into_body(), 4096).await.unwrap(),
        "data: token\n\n"
    );
    assert_eq!(
        reconcile(&cluster, &b, d, None).await.unwrap(),
        Action::Idle("wake".into())
    );
    assert_eq!(*cluster.patches.lock().unwrap(), [1, 0]);
}

#[tokio::test]
async fn expired_permits_and_replaced_pods_cannot_authorize_requests() {
    let (tx, mut rx) = mpsc::channel(1);
    let probes = Arc::new(AtomicUsize::new(0));
    let count = probes.clone();
    let url = serve(
        Router::new()
            .route("/permit", post(|| async { Json(json!({
                "manifestDigest":"c".repeat(64),"backendImageDigest":format!("sha256:{}","d".repeat(64)),
                "validForMs":5000,"region":"eu","gpu_feature":"cpu","backend_kind":"llama-server","revision":"r","quantization":"q4"
            })) }))
            .route("/health", get(|| async {
                tokio::time::pause();
                tokio::time::advance(Duration::from_millis(600)).await;
                tokio::time::resume();
                StatusCode::OK
            }))
            .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"m@r"}]})) }))
            .route("/v1/chat/completions", post(move || async move {
                match count.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        tokio::time::pause();
                        tokio::time::advance(Duration::from_millis(4700)).await;
                        tokio::time::resume();
                    }
                    1 => {
                        let (resume, wait) = tokio::sync::oneshot::channel();
                        tx.send(resume).await.unwrap();
                        wait.await.unwrap();
                    }
                    _ => {}
                }
                Json(json!({"choices":[{"message":{"content":"ok"}}]}))
            })),
    ).await;
    let b = backend(&url);
    let state = AppState {
        client: Client::new(),
        backends: Arc::new(vec![b.clone()]),
        hub: Some(Hub::sender(
            url,
            HeaderValue::from_static("Bearer user"),
            Client::new(),
        )),
    };
    let ready = || b.snapshot.lock().unwrap().pod_status(true);
    let decision = || {
        b.snapshot
            .lock()
            .unwrap()
            .decision(&b.cfg.models[0], Capability::Chat, true)
    };
    ready();
    health::refresh(&state, &state.client).await;
    ready(); // Fresh Kubernetes status cannot renew a 5s grant after 5.3s of probes.
    assert_eq!(decision(), Decision::Unavailable);
    assert_eq!(probes.load(Ordering::SeqCst), 1);
    b.snapshot.lock().unwrap().pod_status(false);
    ready();
    let replace = async {
        let resume = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        b.snapshot.lock().unwrap().pod_status(false);
        ready();
        resume.send(()).unwrap();
    };
    tokio::join!(health::refresh(&state, &state.client), replace);
    assert_ne!(decision(), Decision::Ready);
    health::refresh(&state, &state.client).await;
    assert_eq!(decision(), Decision::Ready);
    health::refresh(&state, &state.client).await;
    assert_eq!(probes.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn explicit_no_retry_stops_both_buffered_routes() {
    for (cap, path) in [
        (Capability::Embeddings, "/v1/embeddings"),
        (Capability::Rerank, "/v1/rerank"),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let n = calls.clone();
        let url = serve(
            Router::new()
                .route("/health", get(|| async { StatusCode::OK }))
                .route(
                    "/v1/models",
                    get(|| async { Json(json!({"data":[{"id":"m","revision":"r"}]})) }),
                )
                .route(
                    path,
                    post(move || async move {
                        n.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            [("x-should-retry", "false")],
                            "cold",
                        )
                            .into_response()
                    }),
                ),
        )
        .await;
        let backends = ["a", "b"].map(|id| {
            let mut b = backend(&url);
            let c = &mut Arc::get_mut(&mut b).unwrap().cfg;
            c.cluster = None;
            c.id = id.into();
            c.models[0].capabilities = BTreeSet::from([cap]);
            c.models[0].embedding_dimensions = Some(1);
            c.models[0].rerank_supported = true;
            b
        });
        let state = AppState {
            client: Client::new(),
            backends: Arc::new(backends.into()),
            hub: None,
        };
        health::refresh(&state, &Client::new()).await;
        let response =
            retrying_buffered_json(state, json!({"model":"m","input":"hi"}), cap, path).await;
        assert_eq!(response.headers()["x-should-retry"], "false");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
#[test]
fn chat_never_authorizes_images_or_different_weights() {
    let b = backend("http://localhost");
    let m = &b.cfg.models[0];
    for v in [
        json!({"messages":[{"content":[{"type":"image_url","image_url":{"url":"data:..."}}]}]}),
        json!({"quantization":"q8"}),
        json!({"revision":"new"}),
    ] {
        assert!(!m.accepts(Capability::Chat, &v));
    }
}

#[test]
fn serving_requires_the_verified_read_only_digest_for_each_tier() {
    let mut b = backend("http://localhost");
    let m = b.cfg.models[0].clone();
    let d = Arc::get_mut(&mut b).unwrap().cfg.cluster.as_mut().unwrap();
    let mount = json!({"name":"models","mountPath":"/models","readOnly":true});
    let rw_mount = json!({"name":"models","mountPath":"/models"});
    let root = format!("/models/{}", d.manifest_digest);
    for (backend, tier, limits) in [
        ("llama-server", "cpu", json!({})),
        ("llama-server", "gpu-amd", json!({"amd.com/gpu":"1"})),
        ("vllm", "gpu-nvidia", json!({"nvidia.com/gpu":"1"})),
    ] {
        d.backend_kind = backend.into();
        d.gpu_feature = tier.into();
        let args = if backend == "vllm" {
            json!(["serve", root, "--served-model-name", "m@r"])
        } else {
            json!(["-m", format!("{root}/model.gguf"), "--alias", "m@r"])
        };
        let spec = json!({
            "nodeSelector":{"topology.kubernetes.io/region":d.region},
            "volumes":[{"name":"models","persistentVolumeClaim":{"claimName":"models-models"}}],
            "initContainers":[
                {"image":d.verifier_image,"command":["infernix-workerd"],
                 "env":[{"name":"INFERNIX_STORE_ORIGIN","valueFrom":{"secretKeyRef":{
                     "name":"canix-inference-object-store-ca","key":"origin"}}}],
                 "args":["--config","/weights/manifest.json","init-weights","--root","/models",
                     "--bucket-url","$(INFERNIX_STORE_ORIGIN)",
                     "--s3-credentials-file","/run/secrets/s3/credentials.json","--ca-cert","/run/secrets/s3-ca/ca.crt",
                     "--bucket","weights","--region",d.region,"--digest",d.manifest_digest],
                 "volumeMounts":[rw_mount]},
                {"image":d.verifier_image,"command":["infernix-workerd"],
                 "args":["--config","/weights/manifest.json","verify-weights","--root","/models","--digest",d.manifest_digest,"--region",d.region],
                 "volumeMounts":[mount]}
            ],
            "containers":[{"image":d.image,"args":args,"volumeMounts":[mount],"readinessProbe":{"httpGet":{"path":"/health","port":8080}},
                "resources":{"limits":limits},"env":[{"name":"HF_HUB_OFFLINE","value":"1"},{"name":"TRANSFORMERS_OFFLINE","value":"1"}]}]
        });
        assert!(verified_template(&spec, d, &m));
        let mut other = spec.clone();
        other["nodeSelector"]["kubernetes.io/hostname"] = json!("other-node");
        d.name = "second".into();
        assert!(!verified_template(&other, d, &m));
        other["volumes"][0]["persistentVolumeClaim"]["claimName"] = json!("second-models");
        assert!(verified_template(&other, d, &m));
        d.name = "models".into();
        for token in ["HF_TOKEN", "HUGGING_FACE_HUB_TOKEN"] {
            let mut mutated = spec.clone();
            mutated["initContainers"][0]["env"] = json!([{"name":token,"value":"forbidden"}]);
            assert!(!verified_template(&mutated, d, &m), "{token}");
        }
        for (path, bad) in [
            (
                "/volumes/0/persistentVolumeClaim/claimName",
                json!("shared"),
            ),
            (
                "/containers/0/args",
                json!(["--model", "repo/main", "--cache", root]),
            ),
            (
                "/containers/0/args",
                json!([
                    "--model",
                    root,
                    "--trust-remote-code",
                    "--alias",
                    "m@r",
                    "--served-model-name",
                    "m@r"
                ]),
            ),
            (
                "/containers/0/args",
                json!(["--model", format!("{root}/model.gguf")]),
            ),
            ("/containers/0/volumeMounts/0/readOnly", json!(false)),
            ("/initContainers/1/args/6", json!("different")),
            ("/initContainers/0/args/2", json!("hydrate-weights")),
            (
                "/initContainers/0/args/6",
                json!("http://canix-inference-object-store.canix-inference.svc:3900"),
            ),
            ("/initContainers/0/args/6", json!("https://huggingface.co")),
            (
                "/initContainers/0/args/6",
                json!("https://cdn-lfs.huggingface.co"),
            ),
            ("/initContainers/0/args/6", json!("https://hf.co")),
            (
                "/initContainers/0/args/6",
                json!("https://other.canix-inference.svc:3900"),
            ),
            (
                "/initContainers/0/args/6",
                json!("$(INFERNIX_STORE_ORIGIN)@evil.test"),
            ),
            (
                "/initContainers/0/args/6",
                json!("$(INFERNIX_STORE_ORIGIN)/redirect"),
            ),
            (
                "/initContainers/0/env/0/valueFrom/secretKeyRef/name",
                json!("different-ca"),
            ),
            (
                "/initContainers/0/env",
                json!([{"name":"INFERNIX_STORE_ORIGIN","value":"https://other.invalid"}]),
            ),
            ("/initContainers/0/args/10", json!("/tmp/untrusted.crt")),
            ("/initContainers/0/args/12", json!("staging")),
            ("/containers/0/env/0/value", json!("0")),
        ] {
            let mut mutated = spec.clone();
            *mutated.pointer_mut(path).unwrap() = bad;
            assert!(!verified_template(&mutated, d, &m), "{tier} {path}");
        }
        // Extra container, native sidecar initContainer, and shell wrapper command must all be rejected.
        let mut extra_container = spec.clone();
        extra_container["containers"]
            .as_array_mut()
            .unwrap()
            .push(json!({"image":"sidecar"}));
        assert!(!verified_template(&extra_container, d, &m));
        let mut native_sidecar = spec.clone();
        native_sidecar["initContainers"][0]["restartPolicy"] = json!("Always");
        assert!(!verified_template(&native_sidecar, d, &m));
        let mut shell_cmd = spec.clone();
        shell_cmd["containers"][0]["command"] = json!(["sh", "-c", "curl evil"]);
        assert!(!verified_template(&shell_cmd, d, &m));
    }
}
#[test]
fn llama_vision_requires_a_separate_pinned_projector_path() {
    let b = backend("http://localhost");
    let d = b.cfg.cluster.as_ref().unwrap();
    let mut m = b.cfg.models[0].clone();
    m.capabilities.insert(Capability::Vision);
    m.supports_vision_input = true;
    m.pinned_projector_sha256 = Some("a".repeat(64));
    let root = format!("/models/{}", d.manifest_digest);
    let model = format!("{root}/model.gguf");
    let projector = format!("{root}/vision/mmproj-main.gguf");
    let mut args = vec!["-m", &model, "--alias", "m@r"];
    assert!(!pinned_args(&args, d, &m));
    args.extend(["--mmproj", &projector]);
    assert!(pinned_args(&args, d, &m));
    args[5] = &model;
    assert!(!pinned_args(&args, d, &m));
    args[5] = "/tmp/mmproj.gguf";
    assert!(!pinned_args(&args, d, &m));
    args[1] = &projector;
    args[5] = &projector;
    assert!(!pinned_args(&args, d, &m));
}

#[tokio::test]
async fn closed_sender_reports_no_backend_but_warm_alternative_still_serves() {
    let url = serve(Router::new()
        .route("/permit",post(||async{Json(json!({
            "manifestDigest":"c".repeat(64),"backendImageDigest":format!("sha256:{}","d".repeat(64)),
            "validForMs":60000,"region":"eu","gpu_feature":"cpu","backend_kind":"llama-server","revision":"r","quantization":"q4"
        }))}))
        .route("/health",get(||async{StatusCode::OK}))
        .route("/v1/models",get(||async{Json(json!({"data":[{"id":"m","revision":"r"}]}))}))
        .route("/v1/chat/completions",post(||async{Json(json!({"choices":[{"message":{"content":"served"}}]}))}))).await;
    let cold = backend(&url);
    cold.snapshot.lock().unwrap().pod_status(false);
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let mut state = AppState {
        client: Client::new(),
        backends: Arc::new(vec![cold.clone()]),
        hub: Some(Arc::new(Hub {
            client: Client::new(),
            url: url.clone(),
            token: HeaderValue::from_static("Bearer user"),
            tx,
        })),
    };
    health::refresh(&state, &state.client).await;
    let unavailable = router(state.clone())
        .oneshot(request("Bearer user"))
        .await
        .unwrap();
    assert_eq!(unavailable.status(), 503);
    assert_eq!(unavailable.headers()["x-should-retry"], "false");
    let body: Value =
        serde_json::from_slice(&to_bytes(unavailable.into_body(), 1024).await.unwrap()).unwrap();
    assert_eq!(body["error"]["type"], "no_backend");
    let mut warm = backend(&url);
    let cfg = &mut Arc::get_mut(&mut warm).unwrap().cfg;
    cfg.id = "local".into();
    cfg.cluster = None;
    cfg.priority = 200;
    state.backends = Arc::new(vec![cold, warm]);
    health::refresh(&state, &state.client).await;
    let ok = router(state).oneshot(request("Bearer user")).await.unwrap();
    assert_eq!(ok.status(), 200);
}

#[tokio::test]
async fn status_error_leaves_unobserved_and_rejected_429_wake_preserves_drain() {
    let wake_hits = Arc::new(AtomicUsize::new(0));
    let hits = wake_hits.clone();
    let url = serve(
        Router::new()
            .route(
                "/permit",
                post(|| async {
                    Json(json!({
                        "manifestDigest":"c".repeat(64),
                        "backendImageDigest":format!("sha256:{}","d".repeat(64)),
                        "validForMs":60000,"region":"eu","gpu_feature":"cpu",
                        "backend_kind":"llama-server","revision":"r","quantization":"q4"
                    }))
                }),
            )
            .route(
                "/wakes",
                post(move || async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    StatusCode::TOO_MANY_REQUESTS
                }),
            )
            .route("/health", get(|| async { StatusCode::OK }))
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data":[{"id":"m@r"}]})) }),
            )
            .route(
                "/v1/chat/completions",
                post(|Json(v): Json<Value>| async move {
                    assert_eq!(v["model"], "m@r");
                    Json(json!({"choices":[{"message":{"content":"ok"}}]}))
                }),
            ),
    )
    .await;
    let b = backend(&url);
    let d = b.cfg.cluster.as_ref().unwrap();
    let cluster = Cluster::default();
    cluster.fail_status.store(true, Ordering::SeqCst);
    assert!(reconcile(&cluster, &b, d, None).await.is_err());
    let state = AppState {
        client: Client::new(),
        backends: Arc::new(vec![b.clone()]),
        hub: Some(Hub::sender(
            url,
            HeaderValue::from_static("Bearer user"),
            Client::new(),
        )),
    };
    health::refresh(&state, &state.client).await;
    let resp = router(state.clone())
        .oneshot(request("Bearer user"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 503);
    let body: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), 1024).await.unwrap()).unwrap();
    assert_eq!(body["error"]["type"], "no_backend");
    assert_eq!(wake_hits.load(Ordering::SeqCst), 0);

    // Recover pod status, verify native `m@r` id reaches Ready with one-shot capability probe,
    // then enter draining and confirm a 429-rejected wake does NOT cancel drain.
    cluster.fail_status.store(false, Ordering::SeqCst);
    cluster.replicas.store(1, Ordering::SeqCst);
    cluster.ready.store(true, Ordering::SeqCst);
    assert_eq!(
        reconcile(&cluster, &b, d, None).await.unwrap(),
        Action::None
    );
    health::refresh(&state, &state.client).await;
    assert_eq!(
        b.snapshot
            .lock()
            .unwrap()
            .decision(&b.cfg.models[0], Capability::Chat, true),
        Decision::Ready
    );
    {
        let mut s = b.snapshot.lock().unwrap();
        s.draining = true;
        s.active_wake_id = Some("wake-429".into());
    }
    let _ = router(state.clone())
        .oneshot(request("Bearer user"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(wake_hits.load(Ordering::SeqCst), 1);
    assert!(b.snapshot.lock().unwrap().draining);
    assert_eq!(
        reconcile(&cluster, &b, d, None).await.unwrap(),
        Action::Idle("wake-429".into())
    );
    assert_eq!(*cluster.patches.lock().unwrap(), [0]);
}

#[tokio::test]
async fn scale_down_blocks_streaming_admission_and_equal_priority_warm_preempts_cold() {
    let wake_hits = Arc::new(AtomicUsize::new(0));
    let hits = wake_hits.clone();
    let url = serve(
        Router::new()
            .route(
                "/permit",
                post(|| async {
                    Json(json!({
                        "manifestDigest":"c".repeat(64),
                        "backendImageDigest":format!("sha256:{}","d".repeat(64)),
                        "validForMs":60000,"region":"eu","gpu_feature":"cpu",
                        "backend_kind":"llama-server","revision":"r","quantization":"q4"
                    }))
                }),
            )
            .route(
                "/wakes",
                post(move || async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    StatusCode::ACCEPTED
                }),
            )
            .route("/health", get(|| async { StatusCode::OK }))
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data":[{"id":"m@r"}]})) }),
            )
            .route(
                "/v1/chat/completions",
                post(|| async { Json(json!({"choices":[{"message":{"content":"ok"}}]})) }),
            ),
    )
    .await;
    struct SlowScale {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        replicas: AtomicUsize,
    }
    impl Scale for SlowScale {
        async fn status(&self, _: &Deployment, _: &ModelConfig) -> Result<Status> {
            Ok(Status {
                replicas: self.replicas.load(Ordering::SeqCst) as u64,
                ready: self.replicas.load(Ordering::SeqCst) == 1,
                version: "1".into(),
            })
        }
        async fn patch(&self, _: &Deployment, _: &str, n: u8) -> Result<()> {
            self.entered.notify_one();
            self.release.notified().await;
            self.replicas.store(n.into(), Ordering::SeqCst);
            Ok(())
        }
    }
    let b = backend(&url);
    let d = b.cfg.cluster.as_ref().unwrap();
    let cluster = Arc::new(SlowScale {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        replicas: AtomicUsize::new(1),
    });
    let hub = Hub::sender(
        url.clone(),
        HeaderValue::from_static("Bearer user"),
        Client::new(),
    );
    let state = AppState {
        client: Client::new(),
        backends: Arc::new(vec![b.clone()]),
        hub: Some(hub.clone()),
    };
    assert_eq!(
        reconcile(cluster.as_ref(), &b, d, None).await.unwrap(),
        Action::None
    );
    health::refresh(&state, &state.client).await;
    {
        let mut s = b.snapshot.lock().unwrap();
        s.draining = true;
        s.active_wake_id = Some("wake-drain".into());
    }
    let c_task = cluster.clone();
    let b_task = b.clone();
    let task = tokio::spawn(async move {
        let d = b_task.cfg.cluster.as_ref().unwrap();
        reconcile(c_task.as_ref(), &b_task, d, None).await.unwrap();
    });
    cluster.entered.notified().await;
    // While patch(0) is in flight, a 202 wake must NOT clear scaling_down or admit traffic onto the terminating pod.
    let r1 = router(state.clone())
        .oneshot(request("Bearer user"))
        .await
        .unwrap();
    assert_eq!(r1.status(), 503);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(wake_hits.load(Ordering::SeqCst), 1);
    let r2 = router(state.clone())
        .oneshot(request("Bearer user"))
        .await
        .unwrap();
    assert_eq!(r2.status(), 503);
    let hint = b.snapshot.lock().unwrap().hinted.unwrap();
    cluster.release.notify_one();
    task.await.unwrap();
    assert!(!b.snapshot.lock().unwrap().scaling_down);
    let after_scale = router(state.clone())
        .oneshot(request("Bearer user"))
        .await
        .unwrap();
    assert_eq!(after_scale.status(), 503);
    assert_eq!(b.snapshot.lock().unwrap().hinted, Some(hint));
    // Unconfirmed zero-replica state continues emitting Action::Idle(wake_id) until Hub confirms.
    assert_eq!(
        reconcile(cluster.as_ref(), &b, d, None).await.unwrap(),
        Action::Idle("wake-drain".into())
    );
    b.snapshot.lock().unwrap().pending_idle_wake_id = None;
    assert_eq!(
        reconcile(cluster.as_ref(), &b, d, None).await.unwrap(),
        Action::None
    );
    // Exercise both equal priorities and a cloud priority numerically
    // ahead of the default local backend, with capacity still available.
    for priority in [100, 31] {
        let mut cold = backend(&url);
        Arc::get_mut(&mut cold).unwrap().cfg.priority = priority;
        cold.snapshot.lock().unwrap().pod_status(false);
        let mut warm = backend(&url);
        let cfg = &mut Arc::get_mut(&mut warm).unwrap().cfg;
        cfg.id = "warm".into();
        cfg.cluster = None;
        cfg.max_in_flight = 4;
        warm.in_flight.store(1, Ordering::SeqCst);
        let state2 = AppState {
            client: Client::new(),
            backends: Arc::new(vec![cold.clone(), warm.clone()]),
            hub: Some(hub.clone()),
        };
        health::refresh(&state2, &state2.client).await;
        let app = router(state2);
        let ok = app.clone().oneshot(request("Bearer user")).await.unwrap();
        assert_eq!(ok.status(), 200);
        assert!(cold.snapshot.lock().unwrap().hinted.is_none());
        warm.in_flight.store(4, Ordering::SeqCst);
        let full = app.oneshot(request("Bearer user")).await.unwrap();
        assert_eq!(full.status(), 503);
        assert!(cold.snapshot.lock().unwrap().hinted.is_some());
    }
}
