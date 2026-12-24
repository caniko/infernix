use super::*;
use std::future::IntoFuture;
#[cfg(test)]
mod tests;

pub async fn run(path: &Path, args: weights::StoreArgs) -> Result<()> {
    let contents = std::fs::read_to_string(path)?;
    let cfg: Controller = if path.extension().is_some_and(|ext| ext == "toml") {
        toml::from_str(&contents)?
    } else {
        serde_json::from_str(&contents)?
    };
    ensure!(
        cfg.listen.ip().is_loopback(),
        "serve the batch gateway behind a local TLS terminator"
    );
    let store = &cfg.storage.object_store;
    ensure!(
        args.bucket_url == store.endpoint
            && args.s3_credentials_file == store.controller_credentials_file
            && label(&store.ca_secret)
            && label(&store.worker_secret)
            && label(&store.weights_bucket)
            && label(&store.inputs_bucket)
            && store.weights_bucket != store.inputs_bucket
            && store.weights_bucket != store.staging_bucket
            && store.inputs_bucket != store.staging_bucket,
        "invalid object store configuration"
    );
    let staging = args.open(&store.staging_bucket, &store.region)?;
    let mut names = BTreeSet::new();
    for p in &cfg.profiles {
        p.validate()?;
        ensure!(p.region == store.region, "cross-region weight placement");
        ensure!(names.insert(&p.name), "duplicate placement profile");
    }
    ensure!(
        cfg.storage
            .proxy_image
            .split_once("@sha256:")
            .is_some_and(|(image, d)| !image.is_empty() && digest(d)),
        "unpinned proxy"
    );
    ensure!(
        cfg.storage.proxy_upstream.port() != 0
            && !cfg.storage.proxy_upstream.ip().is_unspecified()
            && !cfg.storage.proxy_upstream.ip().is_loopback()
            && !cfg.storage.proxy_sni.trim().is_empty(),
        "invalid ledger proxy endpoint"
    );
    ensure!(
        cfg.principals
            .iter()
            .all(|p| label(&p.owner) && digest(&p.token_sha256)),
        "invalid principal"
    );
    let api = Api::new(cfg.kubernetes)?;
    let db = WorkloadClient::connect(&std::env::var(default_database_url_env())?).await?;
    ensure!(
        db.raw()
            .query_one(
                "select has_table_privilege('infernix_workload_workers', 'DELETE')",
                &[],
            )
            .await?
            .get::<_, bool>(0),
        "batch controller needs DELETE on infernix_workload_workers"
    );
    // Session-scoped leader lock. Loss of this connection also stops all scheduling reads.
    let leader: bool = db
        .raw()
        .query_one("select pg_try_advisory_lock(192014, 3)", &[])
        .await?
        .get(0);
    ensure!(leader, "another batch controller owns this ledger");
    let g = Arc::new(Gateway {
        db,
        staging,
        profiles: cfg.profiles,
        principals: cfg.principals,
        storage: cfg.storage,
    });
    let listener = tokio::net::TcpListener::bind(cfg.listen).await?;
    tokio::select! {
        result=axum::serve(listener,router(g.clone())).into_future()=>result?,
        result=reaper(&g.db)=>result?,
        result=schedule(&g,&api)=>result?,
        result=deliveries(&g)=>result?,
    }
    Ok(())
}
async fn reaper(db: &WorkloadClient) -> Result<()> {
    let mut tick = interval(StdDuration::from_secs(5));
    loop {
        tick.tick().await;
        db.reap_expired().await?;
    }
}
#[derive(Default)]
struct PreClaimBackoff {
    consecutive_failures: u32,
    next_launch_at: Option<tokio::time::Instant>,
    claimed_workers: BTreeSet<String>,
}

async fn schedule(g: &Gateway, api: &Api) -> Result<()> {
    let mut tick = interval(StdDuration::from_secs(3));
    let mut backoffs: std::collections::BTreeMap<String, PreClaimBackoff> =
        std::collections::BTreeMap::new();
    loop {
        tick.tick().await;
        for profile in &g.profiles {
            let backoff = backoffs.entry(profile.name.clone()).or_default();
            if let Err(error) = sync(g, api, profile, backoff).await {
                warn!(%error,profile=profile.name,"capacity reconciliation failed");
            }
        }
    }
}
trait Jobs {
    async fn list(&self, profile: &str) -> Result<Vec<Value>>;
    async fn launch(&self, job: Value) -> Result<()>;
    async fn remove(&self, name: &str, uid: &str) -> Result<()>;
}
impl Jobs for Api {
    async fn list(&self, profile: &str) -> Result<Vec<Value>> {
        #[derive(Deserialize)]
        struct List {
            items: Vec<Value>,
        }
        Ok(self
            .request(Method::GET, "batch", "jobs")?
            .query(&[(
                "labelSelector",
                format!(
                    "app.kubernetes.io/managed-by=infernix-workerd,infernix.io/profile={profile}"
                ),
            )])
            .send()
            .await?
            .error_for_status()?
            .json::<List>()
            .await?
            .items)
    }
    async fn launch(&self, job: Value) -> Result<()> {
        self.request(Method::POST, "batch", "jobs")?
            .json(&job)
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
    async fn remove(&self, name: &str, uid: &str) -> Result<()> {
        self.request(Method::DELETE, "batch", &format!("jobs/{name}"))?
            .json(&json!({"propagationPolicy":"Foreground","preconditions":{"uid":uid}}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
}
async fn sync(
    g: &Gateway,
    api: &impl Jobs,
    profile: &Profile,
    backoff: &mut PreClaimBackoff,
) -> Result<()> {
    let due: i64 = g.db.raw().query_one(
        "select count(*) from infernix_workload_jobs where workload=$1 and queue=$2 and requirements=$3
         and state='pending' and cancel_requested_at is null and attempts<max_attempts
         and (not_before is null or not_before<=now())",
        &[&profile.workload, &profile.queue, &profile.requirements().into_iter().collect::<Vec<_>>()],
    ).await?.get(0);
    let mut live = 0;
    let mut starting = 0;
    let mut active_jobs = BTreeSet::new();
    let mut newly_claimed = false;
    let mut pre_claim_stalls: Vec<(String, &'static str)> = Vec::new();
    for job in api.list(&profile.name).await? {
        let name = job["metadata"]["name"]
            .as_str()
            .context("missing job name")?;
        ensure!(name.starts_with("infx-") && label(name), "foreign job");
        // A terminal pod is only a cleanup hint. Never UPDATE a job verdict here.
        let conditions = job["status"]["conditions"].as_array();
        let complete_cond = conditions.is_some_and(|cs| {
            cs.iter()
                .any(|c| c["status"] == "True" && c["type"] == "Complete")
        });
        let failed_cond = conditions.is_some_and(|cs| {
            cs.iter()
                .any(|c| c["status"] == "True" && c["type"] == "Failed")
        });
        let terminal = complete_cond || failed_cond;
        let occupied =
            g.db.raw()
                .query_opt(
                    "select 1 from infernix_workload_jobs where lease_owner=$1
             and (state='leased' or (state='succeeded' and delivered_at is null)) limit 1",
                    &[&name],
                )
                .await?
                .is_some();
        let claimed = occupied
            || g.db
                .raw()
                .query_opt(
                    "select 1 from infernix_workload_workers where id=$1 and claimed_jobs>0
             union all
             select 1 from infernix_workload_jobs where lease_owner=$1
             limit 1",
                    &[&name],
                )
                .await?
                .is_some();
        if claimed && backoff.claimed_workers.insert(name.to_owned()) {
            newly_claimed = true;
        }
        if terminal {
            if !occupied && job["metadata"]["deletionTimestamp"].is_null() {
                if !claimed && failed_cond {
                    pre_claim_stalls.push((name.to_owned(), "failed"));
                } else if !claimed && complete_cond && due > 0 {
                    pre_claim_stalls.push((name.to_owned(), "completed"));
                }
                api.remove(
                    name,
                    job["metadata"]["uid"].as_str().context("missing job UID")?,
                )
                .await?;
                g.db.raw()
                    .execute(
                        "delete from infernix_workload_workers where id=$1",
                        &[&name],
                    )
                    .await?;
            } else {
                active_jobs.insert(name.to_owned());
            }
        } else {
            active_jobs.insert(name.to_owned());
            live += 1;
            if !occupied {
                starting += 1;
            }
        }
    }
    backoff.claimed_workers.retain(|w| active_jobs.contains(w));
    if !pre_claim_stalls.is_empty() {
        for (job_name, outcome) in pre_claim_stalls {
            backoff.consecutive_failures = backoff.consecutive_failures.saturating_add(1);
            let delay = StdDuration::from_secs(
                (5u64 << backoff.consecutive_failures.min(6).saturating_sub(1)).min(300),
            );
            backoff.next_launch_at = Some(tokio::time::Instant::now() + delay);
            warn!(
                profile = profile.name,
                job = job_name,
                outcome,
                consecutive_failures = backoff.consecutive_failures,
                backoff_secs = delay.as_secs(),
                "batch worker exited before claiming work; backing off next launch"
            );
        }
    } else if newly_claimed {
        backoff.consecutive_failures = 0;
        backoff.next_launch_at = None;
    }
    let mut count = (due as usize)
        .saturating_sub(starting)
        .min(profile.max_workers.saturating_sub(live));
    if backoff
        .next_launch_at
        .is_some_and(|at| tokio::time::Instant::now() < at)
    {
        count = 0;
    } else if backoff.consecutive_failures > 0 {
        count = count.min(1);
    }
    for _ in 0..count {
        api.launch(profile.job(&g.storage)).await?;
    }
    Ok(())
}
async fn create_dir_all_tracking(path: &Path) -> Result<Vec<PathBuf>> {
    let mut created = Vec::new();
    let mut cursor = path;
    while !fs::try_exists(cursor).await? {
        created.push(cursor.to_path_buf());
        let Some(parent) = cursor.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        cursor = parent;
    }
    fs::create_dir_all(path).await?;
    Ok(created)
}

async fn sync_dir(path: &Path, synced: &mut BTreeSet<PathBuf>) -> Result<()> {
    let dir = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    if synced.insert(dir.to_path_buf()) {
        File::open(dir).await?.sync_all().await?;
    }
    Ok(())
}

async fn sync_dir_and_ancestors(dir: &Path, created: &[PathBuf]) -> Result<()> {
    let mut synced = BTreeSet::new();
    sync_dir(dir, &mut synced).await?;
    if let Some(parent) = dir.parent() {
        sync_dir(parent, &mut synced).await?;
    }
    for created_dir in created {
        sync_dir(created_dir, &mut synced).await?;
        if let Some(parent) = created_dir.parent() {
            sync_dir(parent, &mut synced).await?;
        }
    }
    Ok(())
}

async fn deliveries(g: &Gateway) -> Result<()> {
    let mut tick = interval(StdDuration::from_secs(5));
    let cleanup = g.storage.artifact_root.join(".cleanup");
    let created_cleanup = create_dir_all_tracking(&cleanup).await?;
    sync_dir_and_ancestors(&cleanup, &created_cleanup).await?;
    loop {
        tick.tick().await;
        // A crash or failed DELETE after mark_delivered must not leak staging.
        let mut pending = Vec::new();
        let mut entries = fs::read_dir(&cleanup).await?;
        while let Some(entry) = entries.next_entry().await? {
            pending.push(entry.file_name().to_string_lossy().into_owned());
        }
        let rows =
            g.db.raw()
                .query(
                    "select id,lease_owner from infernix_workload_jobs
             where state='succeeded' and (delivered_at is null or id=any($1)) and 'lane-c'=any(requirements)",
                    &[&pending],
                )
                .await?;
        for row in rows {
            let id = JobId::new(row.get::<_, String>(0))?;
            let worker = WorkerId::new(row.get::<_, String>(1))?;
            if let Err(error) = deliver(g, &id, &worker).await {
                warn!(%error,job=id.as_str(),"retained delivery pending");
            }
        }
        if let Err(error) = cleanup_abandoned_staging(g).await {
            warn!(%error, "abandoned staging cleanup pending");
        }
    }
}

fn parse_staging_object_key(key: &str) -> Option<(JobId, u32)> {
    let mut parts = key.split('/');
    let id = JobId::new(parts.next()?.to_owned()).ok()?;
    let attempt = parts.next()?.parse::<u32>().ok()?;
    let source = parts.next()?;
    if parts.next().is_some() || !result::valid_source(source) {
        return None;
    }
    Some((id, attempt))
}

async fn cleanup_abandoned_staging(g: &Gateway) -> Result<usize> {
    g.db.reap_expired().await?;
    let keys = g.staging.list_prefix("").await?;
    let mut by_attempt: BTreeMap<(JobId, u32), Vec<String>> = BTreeMap::new();
    for key in keys {
        if let Some(coord) = parse_staging_object_key(&key) {
            by_attempt.entry(coord).or_default().push(key);
        }
    }
    if by_attempt.is_empty() {
        return Ok(0);
    }
    let ids: Vec<String> = by_attempt
        .keys()
        .map(|(id, _)| id.as_str().to_owned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let rows = g
        .db
        .raw()
        .query(
            "select id,state,attempts,delivered_at is not null from infernix_workload_jobs where id = any($1)",
            &[&ids],
        )
        .await?;
    let mut jobs: BTreeMap<String, (String, u32, bool)> = BTreeMap::new();
    for row in rows {
        let id: String = row.get(0);
        let state: String = row.get(1);
        let attempts = row.get::<_, i32>(2).max(0) as u32;
        let delivered: bool = row.get(3);
        jobs.insert(id, (state, attempts, delivered));
    }
    let mut deleted = 0usize;
    for ((id, attempt), object_keys) in by_attempt {
        let abandoned = match jobs.get(id.as_str()) {
            None => true,
            Some((state, attempts, delivered)) => match state.as_str() {
                "failed" | "cancelled" | "pending" => true,
                "leased" => attempt < *attempts,
                "succeeded" => attempt != *attempts || *delivered,
                _ => false,
            },
        };
        if !abandoned {
            continue;
        }
        for key in object_keys {
            g.staging.delete(&key).await?;
            deleted += 1;
        }
    }
    Ok(deleted)
}
async fn deliver(g: &Gateway, id: &JobId, worker: &WorkerId) -> Result<()> {
    let status = g.db.status(id).await?.context("job disappeared")?;
    ensure!(
        status.state == JobState::Succeeded
            && status.requirements.contains("lane-c")
            && result::valid_generation_request_id(id.as_str()),
        "no fenced completion"
    );
    let result: result::AdapterResult =
        serde_json::from_value(status.result.context("missing result")?)?;
    result::check_result_document(&result)?;
    let mut names = BTreeSet::new();
    ensure!(
        !result.artifacts.is_empty()
            && result.validation["state"] != "fail"
            && result
                .artifacts
                .iter()
                .all(|a| result::valid_source(&a.source)
                    && names.insert(&a.source)
                    && digest(&a.sha256)
                    && a.size <= result::MAX_ARTIFACT_BYTES),
        "invalid batch artifacts"
    );
    let key = |a: &result::Artifact| staging_key(id, status.attempts, &a.source);
    let root = &g.storage.artifact_root;
    let cleanup = root.join(".cleanup");
    let receipt = cleanup.join(id.as_str());
    if status.delivered_at.is_none() {
        let dest = root.join(id.as_str());
        let created_dest = create_dir_all_tracking(&dest).await?;
        ensure!(
            fs::symlink_metadata(&dest).await?.is_dir(),
            "invalid delivery directory"
        );
        for a in &result.artifacts {
            let target = dest.join(&a.source);
            match fs::symlink_metadata(&target).await {
                Ok(meta) => {
                    ensure!(
                        meta.is_file()
                            && meta.len() == a.size
                            && tokio::task::spawn_blocking(move || result::sha256_file(&target))
                                .await??
                                == a.sha256,
                        "conflicting delivered output"
                    );
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            let tmp = dest.join(format!(".{}.part", a.source));
            if fs::try_exists(&tmp).await? {
                fs::remove_file(&tmp).await?;
            }
            let mut out = File::create_new(&tmp).await?;
            if let Err(error) = g
                .staging
                .download(&key(a), &mut out, &a.sha256, Some(a.size))
                .await
            {
                // Upload precedes ledger completion. A missing winning key,
                // unlike a transport error or 5xx, cannot be retried by the worker.
                if error
                    .downcast_ref::<reqwest::Error>()
                    .and_then(reqwest::Error::status)
                    != Some(StatusCode::NOT_FOUND)
                {
                    return Err(error);
                }
                drop(out);
                fs::remove_file(tmp).await?;
                ensure!(
                    g.db.mark_delivery_failed(id, worker, DELIVERY_STAGING_LOST)
                        .await?,
                    "delivery failure fenced"
                );
                warn!(
                    job = id.as_str(),
                    source = a.source,
                    "winning staging object missing"
                );
                return Ok(());
            }
            out.sync_all().await?;
            fs::rename(tmp, target).await?;
        }
        let created_cleanup = create_dir_all_tracking(&cleanup).await?;
        File::create(&receipt).await?.sync_all().await?;
        let mut created = created_dest;
        created.extend(created_cleanup);
        sync_dir_and_ancestors(&dest, &created).await?;
        sync_dir_and_ancestors(&cleanup, &[]).await?;
        ensure!(g.db.mark_delivered(id, worker).await?, "delivery fenced");
    }
    for a in &result.artifacts {
        g.staging.delete(&key(a)).await?;
    }
    fs::remove_file(receipt).await?;
    File::open(&cleanup).await?.sync_all().await?;
    Ok(())
}
