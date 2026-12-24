//! Only the hydrator reads the Hub. S3 publishes the marker last; each replica
//! verifies every shard before a same-filesystem atomic directory rename.
mod store;
pub use store::StoreArgs;
#[cfg(test)]
pub(crate) mod mock;
use super::*;
use anyhow::ensure;
use sha2::{Digest, Sha256};
use tokio::fs::{self, File};

struct InstallLock(std::fs::File);

impl Drop for InstallLock {
    fn drop(&mut self) {
        // A forked child can still hold the open file description until exec.
        // Release the flock on every exit, including a failed shard check.
        let _ = self.0.unlock();
    }
}

#[derive(Debug, ClapArgs)]
pub struct Location {
    #[arg(long)]
    pub root: PathBuf,
    #[arg(long)]
    pub digest: String,
    #[arg(long)]
    pub region: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    digest: String,
    manifest: Manifest,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    files: Vec<Pin>,
    required_files: BTreeSet<String>,
    license_accepted: bool,
    allowed_regions: BTreeSet<String>,
    backend_image_digest: String,
    ctx_size: u32,
    vram_mib: u32,
    quantization: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pin {
    repo: String,
    rev: String,
    file: String,
    size_bytes: u64,
    sha256: String,
}
fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}
pub fn digest(s: &str) -> bool {
    hex(s, 64)
}
fn path(s: &str) -> bool {
    s.split('/').all(|c| {
        !matches!(c, "" | "." | "..")
            && c.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    })
}
impl Location {
    fn parse(&self, bytes: &[u8]) -> Result<Manifest> {
        let envelope: Recipe = serde_json::from_slice(bytes)?;
        let mut canonical: Value = serde_json::from_slice(bytes)?;
        canonical.sort_all_objects();
        ensure!(
            digest(&self.digest)
                && self.digest == envelope.digest
                && result::sha256_bytes(&serde_json::to_vec(&canonical["manifest"])?)
                    == self.digest,
            "unexpected manifest digest"
        );
        let m = envelope.manifest;
        ensure!(
            m.license_accepted
                && m.allowed_regions.contains(&self.region)
                && !m.files.is_empty()
                && m.ctx_size > 0
                && !m.quantization.trim().is_empty()
                && m.backend_image_digest
                    .strip_prefix("sha256:")
                    .is_some_and(digest),
            "invalid model policy"
        );
        ensure!(
            m.files.iter().map(|p| &p.file).eq(&m.required_files),
            "incomplete weight inventory"
        );
        let mut shards = BTreeMap::new();
        for p in &m.files {
            ensure!(
                path(&p.repo)
                    && p.repo.matches('/').count() == 1
                    && !p.repo.ends_with("/main")
                    && hex(&p.rev, 40)
                    && path(&p.file)
                    && p.file != "COMPLETE.json"
                    && !p.file.starts_with("COMPLETE.json/")
                    && !p
                        .file
                        .match_indices('/')
                        .any(|(i, _)| m.required_files.contains(&p.file[..i]))
                    && p.size_bytes > 0
                    && digest(&p.sha256),
                "invalid file pin"
            );
            // GGUF and safetensors convention: name-00001-of-00012.ext.
            if let Some((head, tail)) = p.file.rsplit_once("-of-") {
                if tail.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                    let (prefix, n) = head.rsplit_once('-').context("invalid shard prefix")?;
                    let (count, ext) = tail.split_once('.').context("invalid shard count")?;
                    let n = n.parse::<usize>().context("invalid shard index")?;
                    let count = count.parse::<usize>().context("invalid shard total")?;
                    let (total, seen) = shards
                        .entry((prefix, ext, &p.repo, &p.rev))
                        .or_insert_with(|| (count, BTreeSet::new()));
                    ensure!(
                        *total == count && n > 0 && n <= count && seen.insert(n),
                        "invalid or duplicate shard index"
                    );
                }
            }
        }
        ensure!(
            shards.values().all(|(total, seen)| seen.len() == *total),
            "incomplete sharded weight inventory"
        );
        Ok(m)
    }
    pub async fn verify(&self, manifest: &Path) -> Result<()> {
        let bytes = fs::read(manifest).await?;
        let m = self.parse(&bytes)?;
        self.check_dir(&self.root.join(&self.digest), &m).await
    }
    pub async fn verify_worker(&self, manifest: &Path, image: &str, vram: u32) -> Result<()> {
        let m = self.parse(&fs::read(manifest).await?)?;
        ensure!(
            image
                .split_once('@')
                .is_some_and(|(_, d)| d == m.backend_image_digest)
                && m.vram_mib <= vram,
            "worker resources or image do not match manifest"
        );
        self.check_dir(&self.root.join(&self.digest), &m).await
    }
    async fn check_marker(&self, dir: &Path) -> Result<()> {
        let marker = dir.join("COMPLETE.json");
        ensure!(
            fs::symlink_metadata(dir).await?.is_dir()
                && fs::symlink_metadata(&marker).await?.is_file(),
            "invalid model directory or completion marker"
        );
        self.parse(&fs::read(marker).await?)?;
        Ok(())
    }
    async fn check_dir(&self, dir: &Path, m: &Manifest) -> Result<()> {
        self.check_marker(dir).await?;
        // The server can open any path under the digest, including implicit
        // shards and configuration files. Only descend into pinned prefixes.
        let mut pending = vec![dir.to_owned()];
        while let Some(parent) = pending.pop() {
            let mut entries = fs::read_dir(parent).await?;
            while let Some(entry) = entries.next_entry().await? {
                let path = entry.path();
                let name = path
                    .strip_prefix(dir)?
                    .to_str()
                    .context("invalid weight path")?;
                let kind = entry.file_type().await?;
                if kind.is_dir() {
                    let prefix = format!("{name}/");
                    ensure!(
                        m.required_files
                            .range::<String, _>(&prefix..)
                            .next()
                            .is_some_and(|file| file.starts_with(&prefix)),
                        "unlisted directory: {name}"
                    );
                    pending.push(path);
                } else {
                    ensure!(
                        kind.is_file()
                            && (name == "COMPLETE.json" || m.required_files.contains(name)),
                        "unexpected model entry: {name}"
                    );
                }
            }
        }
        let mut buf = vec![0; 256 * 1024];
        for p in &m.files {
            copy_checked(dir, p, None, &mut buf).await?;
        }
        Ok(())
    }
    pub async fn hydrate(&self, manifest: &Path, ingress: Source, store: Source) -> Result<()> {
        self.install(manifest, ingress).await?;
        let dir = self.root.join(&self.digest);
        let bytes = fs::read(dir.join("COMPLETE.json")).await?;
        let m = self.parse(&bytes)?;
        for pin in m.files {
            store
                .upload(
                    &format!("{}/{}", self.digest, pin.file),
                    &dir.join(&pin.file),
                    &pin.sha256,
                    pin.size_bytes,
                )
                .await?;
        }
        store
            .publish_marker(&format!("{}/COMPLETE.json", self.digest), &bytes)
            .await
    }

    pub async fn install(&self, manifest: &Path, source: Source) -> Result<()> {
        let bytes = fs::read(manifest).await?;
        let m = self.parse(&bytes)?;
        let target = self.root.join(&self.digest);
        fs::create_dir_all(&self.root).await?;
        let lock = std::fs::File::create(self.root.join(format!(".{}.lock", self.digest)))?;
        lock.try_lock()?;
        let _guard = InstallLock(lock);
        if target.try_exists()? {
            return self.check_dir(&target, &m).await;
        }
        match &source {
            #[cfg(test)]
            Source::Bucket(bucket) => self.check_marker(&bucket.join(&self.digest)).await?,
            Source::ObjectStore { .. } => {
                let marker = source
                    .marker(
                        &format!("{}/COMPLETE.json", self.digest),
                        bytes.len() as u64,
                    )
                    .await?;
                self.parse(&marker)?;
            }
            _ => {}
        }
        let staging = self.root.join(format!(".{}.partial", self.digest));
        if staging.try_exists()? {
            fs::remove_dir_all(&staging).await?;
        }
        fs::create_dir(&staging).await?;
        let mut nested_dirs: BTreeSet<PathBuf> = BTreeSet::new();
        let mut buf = Vec::new();
        for pin in &m.files {
            let dest = staging.join(&pin.file);
            let parent = dest.parent().context("missing weight directory")?;
            fs::create_dir_all(parent).await?;
            collect_nested_dirs(&staging, parent, &mut nested_dirs);
            let mut out = File::create_new(&dest).await?;
            match &source {
                Source::ObjectStore { .. } => {
                    source
                        .download(
                            &format!("{}/{}", self.digest, pin.file),
                            &mut out,
                            &pin.sha256,
                            Some(pin.size_bytes),
                        )
                        .await?;
                }
                #[cfg(test)]
                Source::Bucket(bucket) => {
                    buf.resize(256 * 1024, 0);
                    copy_checked(&bucket.join(&self.digest), pin, Some(&mut out), &mut buf).await?
                }
                Source::Mirror(root) => {
                    buf.resize(256 * 1024, 0);
                    copy_checked(
                        &root.join(&pin.repo).join(&pin.rev),
                        pin,
                        Some(&mut out),
                        &mut buf,
                    )
                    .await?
                }
                Source::Hub(client, token) => {
                    let url = format!(
                        "https://huggingface.co/{}/resolve/{}/{}",
                        pin.repo, pin.rev, pin.file
                    );
                    let mut request = client.get(url);
                    if let Some(token) = token {
                        request = request.bearer_auth(token.trim());
                    }
                    let response = request.send().await?.error_for_status()?;
                    store::copy_response(response, &mut out, &pin.sha256, pin.size_bytes).await?;
                }
            }
            out.flush().await?;
            out.sync_all().await?;
        }
        let mut marker = File::create_new(staging.join("COMPLETE.json")).await?;
        marker.write_all(&bytes).await?;
        marker.flush().await?;
        marker.sync_all().await?;
        for dir in sorted_dirs_bottom_up(&nested_dirs) {
            File::open(&dir).await?.sync_all().await?;
        }
        File::open(&staging).await?.sync_all().await?;
        fs::rename(staging, &target).await?;
        File::open(&self.root).await?.sync_all().await?;
        Ok(())
    }
}

fn collect_nested_dirs(staging: &Path, dir: &Path, out: &mut BTreeSet<PathBuf>) {
    let mut cursor = dir;
    while cursor != staging {
        if !out.insert(cursor.to_path_buf()) {
            break;
        }
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
    }
}

fn sorted_dirs_bottom_up(dirs: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let mut ordered: Vec<PathBuf> = dirs.iter().cloned().collect();
    ordered.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| a.cmp(b))
    });
    ordered
}
pub enum Source {
    ObjectStore {
        client: reqwest::Client,
        endpoint: reqwest::Url,
        bucket: String,
        access_key: String,
        secret_key: String,
        region: String,
    },
    #[cfg(test)]
    Bucket(PathBuf),
    Mirror(PathBuf),
    Hub(reqwest::Client, Option<String>),
}
fn check_hash(pin: &Pin, size: u64, hash: Sha256) -> Result<()> {
    ensure!(
        size == pin.size_bytes && result::finish_hash(hash) == pin.sha256,
        "invalid size or sha256 for {}",
        pin.file
    );
    Ok(())
}
async fn copy_checked(
    dir: &Path,
    pin: &Pin,
    mut out: Option<&mut File>,
    buf: &mut [u8],
) -> Result<()> {
    let mut file = dir.to_owned();
    for component in pin.file.split('/') {
        file.push(component);
        ensure!(
            !fs::symlink_metadata(&file).await?.is_symlink(),
            "symlink in model inventory"
        );
    }
    let mut input = File::open(file).await?;
    let meta = input.metadata().await?;
    ensure!(
        meta.is_file() && meta.len() == pin.size_bytes,
        "incorrect shard size"
    );
    let mut sha = Sha256::new();
    let mut size = 0;
    loop {
        let n = input.read(buf).await?;
        if n == 0 {
            break;
        }
        size += n as u64;
        ensure!(size <= pin.size_bytes, "shard changed");
        sha.update(&buf[..n]);
        if let Some(dst) = &mut out {
            dst.write_all(&buf[..n]).await?;
        }
    }
    check_hash(pin, size, sha)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::Method;

    #[tokio::test]
    async fn signed_store_publishes_last_and_verifies_each_replica() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let rev = "b".repeat(40);
        let mirror = root.join("mirror");
        let files = mirror.join("owner/model").join(&rev);
        fs::create_dir_all(&files).await.unwrap();
        let mut s3 = mock::Server::start(&root).await;
        let endpoint = s3.args.bucket_url.clone();
        for bad in [
            "http://localhost",
            "https://huggingface.co",
            "https://hf.co",
            "https://cdn-lfs.huggingface.co",
            "https://a.hf.co.",
            "https://HF.CO",
            "https://u@private",
            "https://private/path",
        ] {
            s3.args.bucket_url = bad.into();
            assert!(s3.args.open("weights", "eu").is_err(), "{bad}");
        }
        s3.args.bucket_url = endpoint;
        let data = vec![42; 300_000];
        let pins: Vec<_> = ["a","nested/b"].iter().map(|name| json!({"file":name,"repo":"owner/model","rev":rev,"size_bytes":data.len(),"sha256":result::sha256_bytes(&data)})).collect();
        let manifest = json!({"files":pins,"required_files":["a","nested/b"],"license_accepted":true,"allowed_regions":["eu"],"backend_image_digest":format!("sha256:{}","a".repeat(64)),"ctx_size":32,"vram_mib":0,"quantization":"q4"});
        let digest = result::sha256_bytes(&serde_json::to_vec(&manifest).unwrap());
        let config = root.join("manifest.json");
        fs::write(
            &config,
            json!({"digest":digest,"manifest":manifest}).to_string(),
        )
        .await
        .unwrap();
        let location = |name| Location {
            root: root.join(name),
            digest: digest.clone(),
            region: "eu".into(),
        };
        let scratch = location("scratch");
        let replica = location("models");
        let hydrate = || {
            scratch.hydrate(
                &config,
                Source::Mirror(mirror.clone()),
                s3.source("weights"),
            )
        };
        let install = || replica.install(&config, s3.source("weights"));
        fs::write(files.join("a"), &data).await.unwrap();
        fs::create_dir(files.join("nested")).await.unwrap();
        fs::write(files.join("nested/b"), "short").await.unwrap();
        assert!(hydrate().await.is_err());
        assert!(s3.objects.lock().unwrap().requests.is_empty());
        fs::write(files.join("nested/b"), &data).await.unwrap();
        let key = format!("/weights/{digest}/nested/b");
        let marker = format!("/weights/{digest}/COMPLETE.json");
        s3.objects.lock().unwrap().reject = Some((Method::PUT, key.clone()));
        assert!(hydrate().await.is_err());
        assert!(!s3.objects.lock().unwrap().data.contains_key(&marker));
        assert!(install().await.is_err());
        s3.objects.lock().unwrap().reject = None;
        hydrate().await.unwrap();
        assert_eq!(
            s3.objects.lock().unwrap().requests.last(),
            Some(&(Method::PUT, marker))
        );
        for bad in [
            vec![0; data.len()],
            vec![42; data.len() - 1],
            vec![42; data.len() + 1],
        ] {
            s3.objects
                .lock()
                .unwrap()
                .data
                .insert(key.clone(), bad.into());
            assert!(install().await.is_err());
            assert!(!replica.root.join(&digest).exists());
        }
        s3.objects.lock().unwrap().data.insert(key, data.into());
        let pinned = fs::read(&s3.args.ca_cert).await.unwrap();
        let other = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        fs::write(&s3.args.ca_cert, other.cert.pem()).await.unwrap();
        assert!(install().await.is_err());
        fs::write(&s3.args.ca_cert, pinned).await.unwrap();
        install().await.unwrap();
        replica.verify(&config).await.unwrap();
        fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn missing_or_corrupt_shard_never_publishes_and_previous_digest_survives() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let rev = "a".repeat(40);
        let mirror = root.join("source");
        let files = mirror.join("owner/model").join(&rev);
        fs::create_dir_all(&files).await.unwrap();
        let pins:Vec<_>=["a.gguf","b.gguf"].iter().map(|f|json!({"file":f,"repo":"owner/model","rev":rev,"size_bytes":3,"sha256":result::sha256_bytes(b"abc")})).collect();
        let manifest = json!({"files":pins,"required_files":["a.gguf","b.gguf"],"license_accepted":true,"allowed_regions":["eu"],"backend_image_digest":format!("sha256:{}","a".repeat(64)),"ctx_size":32,"vram_mib":0,"quantization":"q4"});
        let digest = result::sha256_bytes(&serde_json::to_vec(&manifest).unwrap());
        let config = root.join("config.json");
        fs::write(
            &config,
            json!({"digest":digest,"manifest":manifest}).to_string(),
        )
        .await
        .unwrap();
        let bucket = Location {
            root: root.join("bucket"),
            digest: digest.clone(),
            region: "eu".into(),
        };
        let pvc = Location {
            root: root.join("pvc"),
            digest: digest.clone(),
            region: "eu".into(),
        };
        fs::write(files.join("a.gguf"), "abc").await.unwrap();
        assert!(
            bucket
                .install(&config, Source::Mirror(mirror.clone()))
                .await
                .is_err()
        );
        fs::write(files.join("b.gguf"), "abx").await.unwrap();
        assert!(
            bucket
                .install(&config, Source::Mirror(mirror.clone()))
                .await
                .is_err()
        );
        assert!(!bucket.root.join(&digest).exists());
        fs::write(files.join("b.gguf"), "abc").await.unwrap();
        bucket
            .install(&config, Source::Mirror(mirror))
            .await
            .unwrap();
        pvc.install(&config, Source::Bucket(bucket.root.clone()))
            .await
            .unwrap();
        pvc.verify(&config).await.unwrap();
        let extra = pvc.root.join(&digest).join("other.gguf");
        fs::write(&extra, "abc").await.unwrap();
        assert!(pvc.verify(&config).await.is_err());
        assert!(
            pvc.install(&config, Source::Bucket(bucket.root.clone()))
                .await
                .is_err()
        );
        fs::remove_file(extra).await.unwrap();
        #[cfg(unix)]
        {
            let dir = pvc.root.join(&digest);
            fs::symlink("a.gguf", dir.join("other.gguf")).await.unwrap();
            assert!(pvc.verify(&config).await.is_err());
            fs::remove_file(dir.join("other.gguf")).await.unwrap();
            fs::remove_file(dir.join("b.gguf")).await.unwrap();
            fs::symlink("a.gguf", dir.join("b.gguf")).await.unwrap();
            assert!(pvc.verify(&config).await.is_err());
            fs::remove_file(dir.join("b.gguf")).await.unwrap();
            fs::write(dir.join("b.gguf"), "abc").await.unwrap();
            let marker = dir.join("COMPLETE.json");
            fs::remove_file(&marker).await.unwrap();
            fs::symlink(&config, &marker).await.unwrap();
            assert!(pvc.verify(&config).await.is_err());
            fs::remove_file(&marker).await.unwrap();
            fs::copy(&config, &marker).await.unwrap();
            fs::rename(&dir, root.join("elsewhere")).await.unwrap();
            fs::symlink(root.join("elsewhere"), &dir).await.unwrap();
            assert!(pvc.verify(&config).await.is_err());
            fs::remove_file(&dir).await.unwrap();
            fs::rename(root.join("elsewhere"), &dir).await.unwrap();
        }
        fs::write(pvc.root.join(&digest).join("b.gguf"), "abd")
            .await
            .unwrap();
        assert!(pvc.verify(&config).await.is_err());
        fs::remove_file(pvc.root.join(&digest).join("b.gguf"))
            .await
            .unwrap();
        assert!(pvc.verify(&config).await.is_err());
        bucket.verify(&config).await.unwrap();
        fs::remove_dir_all(root).await.unwrap();
    }

    #[test]
    fn rejects_incomplete_sharded_manifest_and_blank_quantization() {
        let rev = "a".repeat(40);
        let sha = result::sha256_bytes(b"abc");
        let incomplete = json!({
            "files":[{"file":"model-00001-of-00002.gguf","repo":"owner/model","rev":rev,"size_bytes":3,"sha256":sha}],
            "required_files":["model-00001-of-00002.gguf"],
            "license_accepted":true,
            "allowed_regions":["eu"],
            "backend_image_digest":format!("sha256:{}","a".repeat(64)),
            "ctx_size":32,
            "vram_mib":0,
            "quantization":"q4"
        });
        let mut canon = incomplete.clone();
        canon.sort_all_objects();
        let d = result::sha256_bytes(&serde_json::to_vec(&canon).unwrap());
        let loc = Location {
            root: PathBuf::from("/models"),
            digest: d.clone(),
            region: "eu".into(),
        };
        let bytes = serde_json::to_vec(&json!({"digest":d,"manifest":incomplete})).unwrap();
        assert!(loc.parse(&bytes).is_err());

        let blank_quant = json!({
            "files":[{"file":"model.gguf","repo":"owner/model","rev":rev,"size_bytes":3,"sha256":sha}],
            "required_files":["model.gguf"],
            "license_accepted":true,
            "allowed_regions":["eu"],
            "backend_image_digest":format!("sha256:{}","a".repeat(64)),
            "ctx_size":32,
            "vram_mib":0,
            "quantization":"   "
        });
        let mut canon2 = blank_quant.clone();
        canon2.sort_all_objects();
        let d2 = result::sha256_bytes(&serde_json::to_vec(&canon2).unwrap());
        let loc2 = Location {
            root: PathBuf::from("/models"),
            digest: d2.clone(),
            region: "eu".into(),
        };
        let bytes2 = serde_json::to_vec(&json!({"digest":d2,"manifest":blank_quant})).unwrap();
        assert!(loc2.parse(&bytes2).is_err());
    }

    #[tokio::test]
    async fn nested_weight_dirs_are_collected_and_ordered_bottom_up() {
        let staging = Path::new("/tmp/staging-root");
        let mut dirs = BTreeSet::new();
        collect_nested_dirs(
            staging,
            Path::new("/tmp/staging-root/tokenizer/sub"),
            &mut dirs,
        );
        collect_nested_dirs(staging, Path::new("/tmp/staging-root/weights"), &mut dirs);
        collect_nested_dirs(staging, staging, &mut dirs);
        assert_eq!(
            sorted_dirs_bottom_up(&dirs),
            vec![
                PathBuf::from("/tmp/staging-root/tokenizer/sub"),
                PathBuf::from("/tmp/staging-root/tokenizer"),
                PathBuf::from("/tmp/staging-root/weights"),
            ]
        );

        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let rev = "c".repeat(40);
        let mirror = root.join("mirror");
        let files = mirror.join("owner/model").join(&rev);
        fs::create_dir_all(files.join("tokenizer/sub"))
            .await
            .unwrap();
        fs::write(files.join("tokenizer/sub/vocab.json"), b"{\"ok\":true}")
            .await
            .unwrap();
        let sha = result::sha256_bytes(b"{\"ok\":true}");
        let manifest = json!({
            "files": [{
                "file": "tokenizer/sub/vocab.json",
                "repo": "owner/model",
                "rev": rev,
                "size_bytes": 11,
                "sha256": sha
            }],
            "required_files": ["tokenizer/sub/vocab.json"],
            "license_accepted": true,
            "allowed_regions": ["eu"],
            "backend_image_digest": format!("sha256:{}", "a".repeat(64)),
            "ctx_size": 32,
            "vram_mib": 0,
            "quantization": "q4"
        });
        let mut canon = manifest.clone();
        canon.sort_all_objects();
        let digest = result::sha256_bytes(&serde_json::to_vec(&canon).unwrap());
        let config = root.join("config.json");
        fs::write(
            &config,
            json!({"digest": digest, "manifest": manifest}).to_string(),
        )
        .await
        .unwrap();
        let loc = Location {
            root: root.join("installed"),
            digest: digest.clone(),
            region: "eu".into(),
        };
        loc.install(&config, Source::Mirror(mirror)).await.unwrap();
        loc.verify(&config).await.unwrap();
        let installed = loc.root.join(&digest);
        let sub = installed.join("tokenizer/sub");
        let image = format!("worker@sha256:{}", "a".repeat(64));
        loc.verify_worker(&config, &image, 0).await.unwrap();
        fs::write(sub.join("unlisted.json"), "{}").await.unwrap();
        assert!(loc.verify_worker(&config, &image, 0).await.is_err());
        fs::remove_file(sub.join("unlisted.json")).await.unwrap();
        fs::create_dir(installed.join("token")).await.unwrap();
        assert!(loc.verify(&config).await.is_err());
        fs::remove_dir(installed.join("token")).await.unwrap();
        #[cfg(unix)]
        {
            fs::rename(&sub, root.join("elsewhere")).await.unwrap();
            fs::symlink(root.join("elsewhere"), &sub).await.unwrap();
            assert!(loc.verify(&config).await.is_err());
        }
        fs::remove_dir_all(root).await.unwrap();
    }
}
