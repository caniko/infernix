use super::*;
use infernix_workload_testing::{TestCluster, fresh_database};
use std::sync::Mutex;
use weights::mock::Server;

fn storage(root: &Path, s3: &Server) -> Storage {
    Storage {
        object_store: ObjectStore {
            endpoint: s3.args.bucket_url.clone(),
            region: "eu".into(),
            ca_secret: "canix-inference-object-store-ca".into(),
            weights_bucket: "weights".into(),
            inputs_bucket: "inputs".into(),
            staging_bucket: "staging".into(),
            worker_secret: "canix-inference-worker-s3".into(),
            controller_credentials_file: s3.args.s3_credentials_file.clone(),
        },
        ledger_secret: "db".into(),
        proxy_secret: "proxy".into(),
        proxy_image: format!("proxy@sha256:{}", "c".repeat(64)),
        proxy_upstream: "192.0.2.1:5432".parse().unwrap(),
        proxy_sni: "ledger.example.org".into(),
        artifact_root: root.join("outputs"),
    }
}

fn cli(c: &Value) -> CommandKind {
    let args = c["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap());
    Args::try_parse_from(std::iter::once("infernix-workerd").chain(args))
        .unwrap()
        .command
}

#[derive(Default)]
struct Capacity(Mutex<Vec<Value>>);
impl Jobs for Capacity {
    async fn list(&self, _: &str) -> Result<Vec<Value>> {
        Ok(self.0.lock().unwrap().clone())
    }
    async fn launch(&self, mut job: Value) -> Result<()> {
        job["metadata"]["uid"] = json!("test");
        self.0.lock().unwrap().push(job);
        Ok(())
    }
    async fn remove(&self, name: &str, _: &str) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .retain(|j| j["metadata"]["name"] != name);
        Ok(())
    }
}

fn output_result(payload: &[u8]) -> Value {
    let digest_hex = result::sha256_bytes(payload);
    json!({
        "artifacts": [{
            "source": "output",
            "path": "out",
            "size": payload.len(),
            "sha256": digest_hex,
            "mime": "text/plain"
        }],
        "contentFingerprint": "a".repeat(64),
        "cacheHit": false,
        "validation": {"state": "ok", "findings": []},
        "telemetry": {
            "peakVramBytes": 1,
            "peakRssBytes": 1,
            "gpuSeconds": 1,
            "cpuSeconds": 0,
            "maxTempC": null,
            "maxPowerW": null,
            "device": "amd",
            "backend": "rocm"
        }
    })
}

#[tokio::test]
async fn reject_remote_and_mixed_no_tls_hosts() {
    for url in [
        "postgresql://db.invalid/work",
        "host=127.0.0.1,192.0.2.1",
        "host=127.0.0.1 hostaddr=192.0.2.1",
        "postgresql://[2001:db8::1]/db",
    ] {
        assert!(
            matches!(
                WorkloadClient::connect(url).await,
                Err(infernix_workload::postgres::PgError::RemotePlaintext)
            ),
            "{url}"
        );
    }
}
#[tokio::test]
async fn pg_owns_eviction_retry_and_retained_delivery() {
    let cluster = TestCluster::start();
    let db = fresh_database(&cluster).await.unwrap();
    let mut profile = Profile {
        name: "edit".into(),
        workload: "vagrant".into(),
        queue: "gpu".into(),
        vendor: "gpu-amd".into(),
        min_vram_mib: 8192,
        region: "eu".into(),
        image: format!("edit@sha256:{}", "a".repeat(64)),
        manifest_digest: "b".repeat(64),
        config_map: "edit".into(),
        config_sha256: "d".repeat(64),
        max_workers: 2,
        max_attempts: 2,
        weight_storage_gib: 10,
        deadline_seconds: 900,
    };
    let s3 = Server::start(cluster.root()).await;
    let storage = storage(cluster.root(), &s3);
    let mut fingerprints = Vec::new();
    for (vendor, resource) in [
        ("cpu", None),
        ("gpu-nvidia", Some("nvidia.com/gpu")),
        ("gpu-amd", Some("amd.com/gpu")),
    ] {
        profile.vendor = vendor.into();
        profile.min_vram_mib = if resource.is_some() { 8192 } else { 0 };
        profile.validate().unwrap();
        let job = profile.job(&storage);
        assert_eq!(job["apiVersion"], "batch/v1");
        assert_eq!(job["spec"]["backoffLimit"], 0);
        assert_eq!(job["spec"]["parallelism"], 1);
        let key = fingerprint(&json!({"profile":"edit"}), &profile.requirements()).unwrap();
        assert!(!fingerprints.contains(&key));
        fingerprints.push(key);
        let spec = &job["spec"]["template"]["spec"];
        assert_eq!(spec["securityContext"]["runAsNonRoot"], true);
        assert_eq!(
            spec["securityContext"]["seccompProfile"]["type"],
            "RuntimeDefault"
        );
        assert_eq!(spec["automountServiceAccountToken"], false);
        let volumes = spec["volumes"].as_array().unwrap();
        assert!(
            volumes
                .iter()
                .all(|v| v.get("persistentVolumeClaim").is_none())
        );
        for name in ["inputs", "staging"] {
            assert!(
                volumes
                    .iter()
                    .any(|v| v["name"] == name && v["emptyDir"].is_object())
            );
        }
        assert!(volumes.iter().any(|v| v["name"] == "models"
            && v["ephemeral"]["volumeClaimTemplate"]["spec"]["accessModes"]
                == json!(["ReadWriteOnce"])));
        assert!(
            matches!(cli(&spec["initContainers"][0]), CommandKind::InitWeights { store, bucket, .. } if store.bucket_url == s3.args.bucket_url && bucket == "weights")
        );
        for field in ["containers", "initContainers"] {
            for container in spec[field].as_array().unwrap() {
                let context = &container["securityContext"];
                assert!(container.get("envFrom").is_none());
                assert!(
                    !container["env"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|e| matches!(
                            e["name"].as_str(),
                            Some("HF_TOKEN" | "HUGGING_FACE_HUB_TOKEN")
                        ))
                );
                assert_eq!(context["allowPrivilegeEscalation"], false);
                assert_eq!(context["capabilities"]["drop"], json!(["ALL"]));
            }
        }
        assert_eq!(spec["initContainers"][0]["args"][2], "init-weights");
        let proxy = &spec["initContainers"][1];
        assert_eq!(proxy["restartPolicy"], "Always");
        assert_eq!(
            proxy["startupProbe"]["exec"]["command"],
            json!(["/usr/bin/pg_isready", "-h", "127.0.0.1"])
        );
        assert_eq!(
            proxy["args"],
            json!([
                "postgres-proxy",
                "--listen",
                "127.0.0.1:5432",
                "--upstream",
                "192.0.2.1:5432",
                "--sni",
                "ledger.example.org",
                "--ca-der",
                "/etc/ledger/ca.der",
                "--client-cert-der",
                "/etc/ledger/client.der",
                "--client-key-der",
                "/etc/ledger/client.key.der"
            ])
        );
        let worker = &spec["containers"][0];
        assert!(
            matches!(cli(worker), CommandKind::Worker { once: true, remote } if remote.bucket_url.as_ref() == Some(&s3.args.bucket_url))
        );
        assert!(
            !worker["volumeMounts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["name"] == "weights-s3")
        );
        if let Some(key) = resource {
            assert_eq!(worker["resources"]["limits"][key], 1);
            assert_eq!(worker["resources"]["requests"][key], 1);
        } else {
            assert_eq!(worker["resources"], json!({}));
        }
    }
    let input = result::sha256_bytes(b"abc");
    let principals = ["alice", "bob"].map(|owner| Principal {
        owner: owner.into(),
        token_sha256: result::sha256_bytes(owner.as_bytes()),
        profiles: ["edit".into()].into(),
        inputs: [input.clone()].into(),
    });
    let g = Arc::new(Gateway {
        db: db.clone(),
        staging: s3.source("staging"),
        profiles: vec![profile],
        principals: principals.into(),
        storage,
    });
    let p = &g.profiles[0];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/jobs", listener.local_addr().unwrap());
    let app = router(g.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = reqwest::Client::new();
    let put = |seed: u64| {
        http.post(&url)
            .bearer_auth("alice")
            .json(&json!({"profile":"edit","parameters":{"steps":1},"seed":seed,"inputs":[input,{"sha256":input,"size_bytes":3}]}))
            .send()
    };
    let first = put(1).await.unwrap();
    assert_eq!(first.status(), 202);
    let id = first.json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        put(1).await.unwrap().json::<Value>().await.unwrap()["id"],
        id
    );
    let second = put(2).await.unwrap().json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    for owner in ["bob", "alice"] {
        let r = http
            .post(format!("{url}/{second}/cancel"))
            .bearer_auth(owner)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), if owner == "bob" { 404 } else { 200 });
    }
    assert_eq!(
        http.get(format!("{url}/{id}"))
            .bearer_auth("bob")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let id = JobId::new(id).unwrap();
    let api = Capacity::default();
    let mut backoff = PreClaimBackoff::default();
    sync(&g, &api, p, &mut backoff).await.unwrap();
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(api.0.lock().unwrap().len(), 1);
    let claim = || async {
        let name = api.0.lock().unwrap()[0]["metadata"]["name"]
            .as_str()
            .unwrap()
            .to_owned();
        let w = WorkerProfile {
            id: WorkerId::new(name).unwrap(),
            boot_id: Uuid::new_v4().to_string(),
            capabilities: p.requirements(),
            concurrency: 1,
            drained: false,
        };
        db.register_worker(&w).await.unwrap();
        db.claim(
            &w.id,
            &w.boot_id,
            &w.capabilities.iter().cloned().collect::<Vec<_>>(),
            &[(p.workload.clone(), p.queue.clone())],
            Duration::minutes(1),
        )
        .await
        .unwrap()
        .unwrap()
    };
    let old = claim().await.lease;
    // Even a clean exit from --once, which logs task errors, is not a verdict.
    let finished = || {
        api.0.lock().unwrap()[0]["status"] =
            json!({"conditions":[{"type":"Complete","status":"True"}]});
    };
    finished();
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(
        db.status(&id).await.unwrap().unwrap().state,
        JobState::Leased
    );
    db.raw().execute("update infernix_workload_jobs set lease_expires_at=now()-interval '1 second' where state='leased'",&[]).await.unwrap();
    db.reap_expired().await.unwrap();
    assert_eq!(
        db.status(&id).await.unwrap().unwrap().state,
        JobState::Pending
    );
    sync(&g, &api, p, &mut backoff).await.unwrap();
    let job = claim().await;
    let lease = job.lease.clone();
    assert_eq!(lease.attempt, 2);
    assert_ne!(old.worker_id, lease.worker_id);
    assert!(!db.complete(&old, &json!({})).await.unwrap());
    let root = cluster.root();
    let input_root = root.join("inputs");
    fs::create_dir(&input_root).await.unwrap();
    let store = WorkerStore {
        inputs: s3.source("inputs"),
        staging: s3.source("staging"),
        input_root: input_root.clone(),
    };
    let input_key = format!("/inputs/{input}");
    let mut unpinned = job.clone();
    unpinned.payload["inputs"] = json!(["../bad"]);
    assert!(store.fetch_inputs(&unpinned).await.is_err());
    assert!(s3.objects.lock().unwrap().requests.is_empty());
    for bad in ["abd", "ab", "abcd"] {
        s3.objects
            .lock()
            .unwrap()
            .data
            .insert(input_key.clone(), bad.into());
        assert!(store.fetch_inputs(&job).await.is_err());
        assert!(!input_root.join(&input).exists());
        assert!(!input_root.join(format!(".{input}.part")).exists());
    }
    s3.objects
        .lock()
        .unwrap()
        .data
        .insert(input_key, "abc".into());
    let value = json!({"artifacts":[
        {"source":"metadata","path":"meta","size":3,"sha256":result::sha256_bytes(b"xyz"),"mime":"text/plain"},
        {"source":"output","path":"out-file","size":3,"sha256":result::sha256_bytes(b"abc"),"mime":"text/plain"}
    ],"contentFingerprint":"a".repeat(64),"cacheHit":false,"validation":{"state":"ok","findings":[]},"telemetry":{"peakVramBytes":1,"peakRssBytes":1,"gpuSeconds":1,"cpuSeconds":0,"maxTempC":null,"maxPowerW":null,"device":"amd","backend":"rocm"}});
    let mut config: Config = serde_json::from_value(json!({
        "worker":{"id":lease.worker_id.as_str(),"staging_root":root.join("stage")},
        "adapters":[{"workload":"vagrant","queues":["gpu"],"profiles":["edit"],"artifacts":true,
            "command":"sh","args":["-ec",r#"read -r envelope
                cat "$INPUT" > "$INFERNIX_WORKLOAD_STAGING_DIRECTORY/out-file"
                printf xyz > "$INFERNIX_WORKLOAD_STAGING_DIRECTORY/meta"
                printf %s "$RESULT""#],
            "environment":{"INPUT":input_root.join(&input),"RESULT":value.to_string()}
        }]
    }))
    .unwrap();
    config.worker.cluster = Some(Arc::new(store));
    let (_tx, shutdown) = watch::channel(false);
    execute_job(
        db.clone(),
        config.clone(),
        job,
        AdmissionLog::default(),
        shutdown.clone(),
    )
    .await
    .unwrap();
    let output_key = format!("/staging/{}/2/output", id.as_str());
    assert_eq!(s3.objects.lock().unwrap().data[&output_key], "abc");
    assert_eq!(
        db.status(&id).await.unwrap().unwrap().state,
        JobState::Succeeded
    );
    fs::remove_dir_all(root.join("stage")).await.unwrap();
    finished();
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(api.0.lock().unwrap().len(), 1);
    let dest = g.storage.artifact_root.join(id.as_str());
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("output"), b"bad").unwrap();
    assert!(deliver(&g, &id, &lease.worker_id).await.is_err());
    assert_eq!(std::fs::read(dest.join("metadata")).unwrap(), b"xyz");
    assert!(
        db.status(&id)
            .await
            .unwrap()
            .unwrap()
            .delivered_at
            .is_none()
    );
    std::fs::remove_file(dest.join("output")).unwrap();
    std::fs::write(dest.join(".output.part"), b"a").unwrap();
    for bad in ["bad", "ab"] {
        s3.objects
            .lock()
            .unwrap()
            .data
            .insert(output_key.clone(), bad.into());
        assert!(deliver(&g, &id, &lease.worker_id).await.is_err());
        assert!(
            db.status(&id)
                .await
                .unwrap()
                .unwrap()
                .delivered_at
                .is_none()
        );
        assert!(!dest.join("output").exists());
    }
    s3.objects
        .lock()
        .unwrap()
        .data
        .insert(output_key.clone(), "abc".into());
    s3.objects.lock().unwrap().reject = Some((Method::DELETE, output_key.clone()));
    assert!(deliver(&g, &id, &lease.worker_id).await.is_err());
    assert!(
        db.status(&id)
            .await
            .unwrap()
            .unwrap()
            .delivered_at
            .is_some()
    );
    assert!(
        g.storage
            .artifact_root
            .join(".cleanup")
            .join(id.as_str())
            .exists()
    );
    s3.objects.lock().unwrap().reject = None;
    deliver(&g, &id, &lease.worker_id).await.unwrap();
    assert!(
        !s3.objects
            .lock()
            .unwrap()
            .data
            .keys()
            .any(|k| k.starts_with("/staging/"))
    );
    assert!(
        !g.storage
            .artifact_root
            .join(".cleanup")
            .join(id.as_str())
            .exists()
    );
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert!(api.0.lock().unwrap().is_empty());
    let item = format!("{url}/{}/artifacts/output", id.as_str());
    assert_eq!(
        http.get(&item)
            .bearer_auth("bob")
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        http.get(item)
            .bearer_auth("alice")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "abc"
    );
    let s = db.status(&id).await.unwrap().unwrap();
    assert_eq!(s.attempts, 2);
    assert!(s.delivered_at.is_some());

    // A failed second PUT must not commit an incomplete result or retain the first object.
    let response = put(3).await.unwrap();
    assert_eq!(response.status(), 202);
    sync(&g, &api, p, &mut backoff).await.unwrap();
    let job = claim().await;
    let id = job.lease.job_id.clone();
    config.worker.id = job.lease.worker_id.as_str().into();
    let key = format!("/staging/{}/1/output", id.as_str());
    s3.objects.lock().unwrap().reject = Some((Method::PUT, key.clone()));
    assert!(
        execute_job(db.clone(), config, job, AdmissionLog::default(), shutdown)
            .await
            .is_err()
    );
    let status = db.status(&id).await.unwrap().unwrap();
    assert_eq!(status.state, JobState::Pending);
    assert!(status.result.is_none());
    let objects = s3.objects.lock().unwrap();
    assert!(objects.requests.contains(&(Method::PUT, key)));
    assert!(!objects.data.keys().any(|k| k.starts_with("/staging/")));
    server.abort();
}

#[tokio::test]
async fn pre_claim_job_failures_back_off_exponentially_without_crash_looping() {
    let cluster = TestCluster::start();
    let db = fresh_database(&cluster).await.unwrap();
    let profile = Profile {
        name: "edit".into(),
        workload: "vagrant".into(),
        queue: "gpu".into(),
        vendor: "gpu-amd".into(),
        min_vram_mib: 8192,
        region: "eu".into(),
        image: format!("edit@sha256:{}", "a".repeat(64)),
        manifest_digest: "b".repeat(64),
        config_map: "edit".into(),
        config_sha256: "d".repeat(64),
        max_workers: 2,
        max_attempts: 2,
        weight_storage_gib: 10,
        deadline_seconds: 900,
    };
    let s3 = Server::start(cluster.root()).await;
    let storage = storage(cluster.root(), &s3);
    let g = Arc::new(Gateway {
        db: db.clone(),
        staging: s3.source("staging"),
        profiles: vec![profile],
        principals: vec![Principal {
            owner: "alice".into(),
            token_sha256: result::sha256_bytes(b"alice"),
            profiles: ["edit".into()].into(),
            inputs: BTreeSet::new(),
        }],
        storage,
    });
    let p = &g.profiles[0];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/jobs", listener.local_addr().unwrap());
    let app = router(g.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let resp = reqwest::Client::new()
        .post(&url)
        .bearer_auth("alice")
        .json(&json!({"profile":"edit","parameters":{"steps":1},"seed":42,"inputs":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 202);
    let api = Capacity::default();
    let mut backoff = PreClaimBackoff::default();
    tokio::time::pause();
    // Initial launch succeeds.
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(api.0.lock().unwrap().len(), 1);
    // Job fails before registering/claiming work -> 5 s backoff suppresses immediate relaunch.
    api.0.lock().unwrap()[0]["status"] = json!({"conditions":[{"type":"Failed","status":"True"}]});
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(backoff.consecutive_failures, 1);
    assert!(api.0.lock().unwrap().is_empty());
    tokio::time::advance(StdDuration::from_secs(4)).await;
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert!(api.0.lock().unwrap().is_empty());
    // After 5 s, one canary launches; a second pre-claim failure advances backoff to 10 s.
    tokio::time::advance(StdDuration::from_secs(2)).await;
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(api.0.lock().unwrap().len(), 1);
    api.0.lock().unwrap()[0]["status"] = json!({"conditions":[{"type":"Failed","status":"True"}]});
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(backoff.consecutive_failures, 2);
    assert!(api.0.lock().unwrap().is_empty());
    tokio::time::advance(StdDuration::from_secs(9)).await;
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert!(api.0.lock().unwrap().is_empty());
    tokio::time::advance(StdDuration::from_secs(2)).await;
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(api.0.lock().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn pre_claim_registered_and_admission_denied_complete_workers_back_off_until_claim() {
    let cluster = TestCluster::start();
    let db = fresh_database(&cluster).await.unwrap();
    let profile = Profile {
        name: "edit".into(),
        workload: "vagrant".into(),
        queue: "gpu".into(),
        vendor: "gpu-amd".into(),
        min_vram_mib: 8192,
        region: "eu".into(),
        image: format!("edit@sha256:{}", "a".repeat(64)),
        manifest_digest: "b".repeat(64),
        config_map: "edit".into(),
        config_sha256: "d".repeat(64),
        max_workers: 2,
        max_attempts: 2,
        weight_storage_gib: 10,
        deadline_seconds: 900,
    };
    let s3 = Server::start(cluster.root()).await;
    let mut st = storage(cluster.root(), &s3);
    // Exercise deeply nested artifact_root creation and ancestor fsync.
    st.artifact_root = cluster.root().join("nested").join("deep").join("outputs");
    let g = Arc::new(Gateway {
        db: db.clone(),
        staging: s3.source("staging"),
        profiles: vec![profile],
        principals: vec![Principal {
            owner: "alice".into(),
            token_sha256: result::sha256_bytes(b"alice"),
            profiles: ["edit".into()].into(),
            inputs: BTreeSet::new(),
        }],
        storage: st,
    });
    let p = &g.profiles[0];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/jobs", listener.local_addr().unwrap());
    let app = router(g.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let resp = reqwest::Client::new()
        .post(&url)
        .bearer_auth("alice")
        .json(&json!({"profile":"edit","parameters":{"steps":1},"seed":77,"inputs":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 202);
    let job_id = JobId::new(
        resp.json::<Value>().await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned(),
    )
    .unwrap();

    let api = Capacity::default();
    let mut backoff = PreClaimBackoff::default();
    tokio::time::pause();

    // 1. Worker registers, skips claiming (e.g. admission gate denied), and exits 0 (Complete).
    // Pending due work is unchanged -> MUST back off instead of resetting and spin-looping.
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(api.0.lock().unwrap().len(), 1);
    let first_name = api.0.lock().unwrap()[0]["metadata"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    db.register_worker(&WorkerProfile {
        id: WorkerId::new(first_name).unwrap(),
        boot_id: Uuid::new_v4().to_string(),
        capabilities: p.requirements(),
        concurrency: 1,
        drained: false,
    })
    .await
    .unwrap();
    api.0.lock().unwrap()[0]["status"] =
        json!({"conditions":[{"type":"Complete","status":"True"}]});
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(backoff.consecutive_failures, 1);
    assert!(api.0.lock().unwrap().is_empty());

    // 2. After 5s backoff expires, canary launches, registers, and exits Failed before claiming.
    // Registration alone must NOT exempt it from pre-claim backoff.
    tokio::time::advance(StdDuration::from_secs(6)).await;
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(api.0.lock().unwrap().len(), 1);
    let second_name = api.0.lock().unwrap()[0]["metadata"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    db.register_worker(&WorkerProfile {
        id: WorkerId::new(second_name).unwrap(),
        boot_id: Uuid::new_v4().to_string(),
        capabilities: p.requirements(),
        concurrency: 1,
        drained: false,
    })
    .await
    .unwrap();
    api.0.lock().unwrap()[0]["status"] = json!({"conditions":[{"type":"Failed","status":"True"}]});
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(backoff.consecutive_failures, 2);
    assert!(api.0.lock().unwrap().is_empty());

    // 3. After 10s backoff expires, worker registers AND actually claims the job -> backoff resets!
    tokio::time::advance(StdDuration::from_secs(11)).await;
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(api.0.lock().unwrap().len(), 1);
    let third_name = api.0.lock().unwrap()[0]["metadata"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    let third_boot = Uuid::new_v4().to_string();
    let third_worker = WorkerProfile {
        id: WorkerId::new(third_name).unwrap(),
        boot_id: third_boot.clone(),
        capabilities: p.requirements(),
        concurrency: 1,
        drained: false,
    };
    db.register_worker(&third_worker).await.unwrap();
    let claimed = db
        .claim(
            &third_worker.id,
            &third_boot,
            &third_worker
                .capabilities
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            &[(p.workload.clone(), p.queue.clone())],
            Duration::minutes(1),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.lease.job_id, job_id);
    sync(&g, &api, p, &mut backoff).await.unwrap();
    assert_eq!(backoff.consecutive_failures, 0);
    assert!(backoff.next_launch_at.is_none());
    tokio::time::resume();

    // 4. Verify delivery into non-existent nested artifact_root creates and fsyncs all ancestors.
    let payload = b"ok";
    let out_key = format!(
        "/staging/{}/{}/output",
        job_id.as_str(),
        claimed.lease.attempt
    );
    s3.objects
        .lock()
        .unwrap()
        .data
        .insert(out_key, payload.as_slice().into());
    let res_doc = output_result(payload);
    assert!(db.complete(&claimed.lease, &res_doc).await.unwrap());
    deliver(&g, &job_id, &third_worker.id).await.unwrap();
    assert_eq!(
        std::fs::read(g.storage.artifact_root.join(job_id.as_str()).join("output")).unwrap(),
        payload
    );
    assert!(
        db.status(&job_id)
            .await
            .unwrap()
            .unwrap()
            .delivered_at
            .is_some()
    );
    server.abort();
}

#[tokio::test]
async fn abandoned_staging_objects_are_reclaimed_while_active_and_undelivered_attempts_survive() {
    let cluster = TestCluster::start();
    let db = fresh_database(&cluster).await.unwrap();
    let s3 = Server::start(cluster.root()).await;
    let st = storage(cluster.root(), &s3);
    let profile = Profile {
        name: "edit".into(),
        workload: "vagrant".into(),
        queue: "gpu".into(),
        vendor: "gpu-amd".into(),
        min_vram_mib: 8192,
        region: "eu".into(),
        image: format!("edit@sha256:{}", "a".repeat(64)),
        manifest_digest: "b".repeat(64),
        config_map: "edit".into(),
        config_sha256: "d".repeat(64),
        max_workers: 2,
        max_attempts: 3,
        weight_storage_gib: 10,
        deadline_seconds: 900,
    };
    let reqs = profile.requirements();
    let workload = profile.workload.clone();
    let queue = profile.queue.clone();
    let g = Gateway {
        db: db.clone(),
        staging: s3.source("staging"),
        profiles: vec![profile],
        principals: Vec::new(),
        storage: st,
    };
    let worker = WorkerProfile {
        id: WorkerId::new("infx-cleanup").unwrap(),
        boot_id: Uuid::new_v4().to_string(),
        capabilities: reqs.clone(),
        concurrency: 4,
        drained: false,
    };
    db.register_worker(&worker).await.unwrap();
    let pairs = vec![(workload.clone(), queue.clone())];
    let caps: Vec<String> = worker.capabilities.iter().cloned().collect();

    let enqueue_job = |seed: u64| {
        let id = JobId::new(Uuid::new_v4().to_string()).unwrap();
        infernix_workload::JobSpec {
            id,
            workload: workload.clone(),
            queue: queue.clone(),
            input_fingerprint: infernix_workload::InputFingerprint::new(format!("fp-{seed:064x}"))
                .unwrap(),
            payload: json!({"seed": seed}),
            priority: 0,
            requirements: reqs.clone(),
            max_attempts: 3,
        }
    };

    // 1. Cancelled job with staged attempt 1 -> abandoned.
    let cancelled_spec = enqueue_job(1);
    let cancelled_id = cancelled_spec.id.clone();
    db.enqueue(&cancelled_spec).await.unwrap();
    let cancelled_claim = db
        .claim(
            &worker.id,
            &worker.boot_id,
            &caps,
            &pairs,
            Duration::minutes(1),
        )
        .await
        .unwrap()
        .unwrap();
    db.cancel(&cancelled_id).await.unwrap();
    assert!(db.confirm_cancelled(&cancelled_claim.lease).await.unwrap());

    // 2. Active leased job on attempt 2 with stale attempt 1 + in-flight attempt 2.
    let leased_spec = enqueue_job(2);
    let leased_id = leased_spec.id.clone();
    db.enqueue(&leased_spec).await.unwrap();
    let leased_a1 = db
        .claim(
            &worker.id,
            &worker.boot_id,
            &caps,
            &pairs,
            Duration::minutes(1),
        )
        .await
        .unwrap()
        .unwrap();
    db.fail(&leased_a1.lease, "retry").await.unwrap();
    let leased_a2 = db
        .claim(
            &worker.id,
            &worker.boot_id,
            &caps,
            &pairs,
            Duration::minutes(1),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(leased_a2.lease.attempt, 2);

    // 3. Succeeded undelivered job on attempt 2 with stale attempt 1 + winning attempt 2.
    let succeeded_spec = enqueue_job(3);
    let succeeded_id = succeeded_spec.id.clone();
    db.enqueue(&succeeded_spec).await.unwrap();
    let succ_a1 = db
        .claim(
            &worker.id,
            &worker.boot_id,
            &caps,
            &pairs,
            Duration::minutes(1),
        )
        .await
        .unwrap()
        .unwrap();
    db.fail(&succ_a1.lease, "retry").await.unwrap();
    let succ_a2 = db
        .claim(
            &worker.id,
            &worker.boot_id,
            &caps,
            &pairs,
            Duration::minutes(1),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(succ_a2.lease.attempt, 2);
    assert!(
        db.complete(&succ_a2.lease, &output_result(b"blob"))
            .await
            .unwrap()
    );

    // 4. Orphan object for a nonexistent job.
    let orphan_id = JobId::new(Uuid::new_v4().to_string()).unwrap();

    let put = |id: &JobId, attempt: u32, src: &str| {
        let k = format!("/staging/{}/{attempt}/{src}", id.as_str());
        s3.objects
            .lock()
            .unwrap()
            .data
            .insert(k.clone(), b"blob".as_slice().into());
        k
    };
    let k_cancelled = put(&cancelled_id, 1, "output");
    let k_leased_stale = put(&leased_id, 1, "output");
    let k_leased_live = put(&leased_id, 2, "output");
    let k_succ_stale = put(&succeeded_id, 1, "output");
    let k_succ_live = put(&succeeded_id, 2, "output");
    let k_orphan = put(&orphan_id, 1, "output");

    let deleted = cleanup_abandoned_staging(&g).await.unwrap();
    assert_eq!(deleted, 4);
    {
        let data = &s3.objects.lock().unwrap().data;
        assert!(!data.contains_key(&k_cancelled));
        assert!(!data.contains_key(&k_leased_stale));
        assert!(!data.contains_key(&k_succ_stale));
        assert!(!data.contains_key(&k_orphan));
        assert!(data.contains_key(&k_leased_live));
        assert!(data.contains_key(&k_succ_live));
    }
    // A temporary outage must retain the winner. Once the object is lost,
    // only its own worker can record failure and release the terminal Job.
    s3.objects.lock().unwrap().reject = Some((Method::GET, k_succ_live.clone()));
    assert!(deliver(&g, &succeeded_id, &worker.id).await.is_err());
    assert_eq!(
        db.status(&succeeded_id).await.unwrap().unwrap().state,
        JobState::Succeeded
    );
    {
        let mut objects = s3.objects.lock().unwrap();
        objects.reject = None;
        objects.data.remove(&k_succ_live).unwrap();
    }
    let wrong = WorkerId::new("infx-other").unwrap();
    assert!(deliver(&g, &succeeded_id, &wrong).await.is_err());
    assert_eq!(
        db.status(&succeeded_id).await.unwrap().unwrap().state,
        JobState::Succeeded
    );
    deliver(&g, &succeeded_id, &worker.id).await.unwrap();
    let lost = db.status(&succeeded_id).await.unwrap().unwrap();
    assert_eq!(lost.state, JobState::Failed);
    assert_eq!(lost.error.as_deref(), Some("staging_lost"));
    assert!(lost.delivered_at.is_none());
    assert!(
        !g.storage
            .artifact_root
            .join(succeeded_id.as_str())
            .join(".output.part")
            .exists()
    );
    // Retire the other active lease before the same worker's Job can go.
    let api = Capacity::default();
    api.launch(json!({"metadata":{"name":worker.id.as_str()},
        "status":{"conditions":[{"type":"Complete","status":"True"}]}}))
        .await
        .unwrap();
    let mut backoff = PreClaimBackoff::default();
    sync(&g, &api, &g.profiles[0], &mut backoff).await.unwrap();
    assert_eq!(api.0.lock().unwrap().len(), 1);
    db.cancel(&leased_id).await.unwrap();
    assert!(db.confirm_cancelled(&leased_a2.lease).await.unwrap());
    sync(&g, &api, &g.profiles[0], &mut backoff).await.unwrap();
    assert!(api.0.lock().unwrap().is_empty());

    // 5. Worker-side `cleanup_attempt` removes uploaded objects and tolerates 404 on unuploaded ones.
    let worker_store = WorkerStore {
        inputs: s3.source("inputs"),
        staging: s3.source("staging"),
        input_root: cluster.root().join("in"),
    };
    let k_worker_partial = put(&leased_id, 2, "frame");
    let artifacts = vec![
        result::ValidatedArtifact {
            source: "frame".into(),
            path: cluster.root().join("frame"),
            size: 4,
            sha256: result::sha256_bytes(b"blob"),
            mime: "application/octet-stream".into(),
        },
        result::ValidatedArtifact {
            source: "never_uploaded".into(),
            path: cluster.root().join("never_uploaded"),
            size: 4,
            sha256: result::sha256_bytes(b"blob"),
            mime: "application/octet-stream".into(),
        },
    ];
    worker_store
        .cleanup_attempt(&leased_id, 2, &artifacts)
        .await;
    assert!(
        !s3.objects
            .lock()
            .unwrap()
            .data
            .contains_key(&k_worker_partial)
    );
}
