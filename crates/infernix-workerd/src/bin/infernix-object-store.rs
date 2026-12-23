//! Pod-local Garage v2 bootstrap and TLS termination. Bootstrap runs as a
//! separate init container: the listener never mounts the admin or S3 keys.
use anyhow::{Context, Result, ensure};
use axum::body::Body;
use clap::Parser;
use hyper::{Method, Request, Response, body::Incoming, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};

#[derive(Parser)]
enum Command {
    Bootstrap { secrets: PathBuf, grants: PathBuf },
    Serve { tls: PathBuf },
}

#[tokio::main]
async fn main() -> Result<()> {
    match Command::parse() {
        Command::Bootstrap { secrets, grants } => bootstrap(&secrets, &grants).await,
        Command::Serve { tls } => serve(&tls).await,
    }
}

struct Admin {
    http: Client,
    token: String,
}
impl Admin {
    async fn call(&self, action: &str, body: Option<Value>) -> Result<Value> {
        let url = format!("http://127.0.0.1:3903/v2/{action}");
        let request = match body {
            None => self.http.get(url),
            Some(value) => self.http.post(url).json(&value),
        };
        let response = request.bearer_auth(self.token.trim()).send().await?;
        ensure!(
            response.status().is_success(),
            "Garage {action}: {}",
            response.status()
        );
        Ok(response.json().await?)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    access_key: String,
    secret_key: String,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct Grant {
    read: bool,
    write: bool,
}

async fn bootstrap(secrets: &Path, grants: &Path) -> Result<()> {
    let admin = Admin {
        http: Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()?,
        token: fs::read_to_string(secrets.join("admin-token"))?,
    };
    let grants: BTreeMap<String, BTreeMap<String, Grant>> =
        serde_json::from_slice(&fs::read(grants)?)?;
    let status = admin.call("GetClusterStatus", None).await?;
    let [node] = status["nodes"]
        .as_array()
        .context("missing nodes")?
        .as_slice()
    else {
        anyhow::bail!("expected a dedicated single-node Garage")
    };
    if status["layoutVersion"] == 0 {
        admin.call("UpdateClusterLayout", Some(json!({"roles":[{"id":node["id"],"zone":"inference","capacity":500_000_000_000_u64,"tags":[]}]}))).await?;
        admin
            .call("ApplyClusterLayout", Some(json!({"version":1})))
            .await?;
    }
    let existing = admin.call("ListBuckets", None).await?;
    let mut buckets = BTreeMap::new();
    for bucket in ["weights", "inputs", "staging"] {
        let found = existing
            .as_array()
            .context("invalid bucket list")?
            .iter()
            .find(|b| {
                b["globalAliases"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|name| name == bucket))
            });
        let id = match found {
            Some(b) => b["id"].clone(),
            None => admin
                .call("CreateBucket", Some(json!({"globalAlias":bucket})))
                .await?["id"]
                .clone(),
        };
        ensure!(id.is_string(), "missing Garage bucket id");
        buckets.insert(bucket, id);
    }
    let keys = admin.call("ListKeys", None).await?;
    let keys = keys.as_array().context("invalid key list")?;
    let mut configured = BTreeSet::new();
    for (role, permissions) in grants {
        let creds: Credentials =
            serde_json::from_slice(&fs::read(secrets.join(format!("{role}.json")))?)?;
        let id = creds.access_key;
        ensure!(
            id.bytes().all(|c| c.is_ascii_alphanumeric()) && configured.insert(id.clone()),
            "invalid or shared key for {role}"
        );
        if keys.iter().any(|k| k["id"] == id) {
            let key = admin
                .call(&format!("GetKeyInfo?id={id}&showSecretKey=true"), None)
                .await?;
            ensure!(
                key["secretAccessKey"] == creds.secret_key
                    && key["permissions"]["createBucket"] == false
                    && key["expired"] == false,
                "invalid existing key for {role}"
            );
        } else {
            admin
                .call(
                    "ImportKey",
                    Some(json!({"name":role,"accessKeyId":id,"secretAccessKey":creds.secret_key})),
                )
                .await?;
        }
        for (bucket, bucket_id) in &buckets {
            let grant = permissions.get(*bucket);
            let read = grant.is_some_and(|p| p.read);
            let write = grant.is_some_and(|p| p.write);
            let change = |read, write, owner| json!({"bucketId":bucket_id,"accessKeyId":id,"permissions":{"read":read,"write":write,"owner":owner}});
            admin
                .call("DenyBucketKey", Some(change(!read, !write, true)))
                .await?;
            if read || write {
                admin
                    .call("AllowBucketKey", Some(change(read, write, false)))
                    .await?;
            }
        }
    }
    ensure!(
        keys.iter()
            .all(|k| k["id"].as_str().is_some_and(|id| configured.contains(id))),
        "unexpected keys on dedicated Garage"
    );
    Ok(())
}

// Garage's write permission also permits deletes. Expose only the Lane C
// object operations, never bucket management, multi-delete or copy requests.
async fn forward(request: Request<Incoming>) -> Result<Response<Body>> {
    let uri = request.uri();
    let allowed = matches!(
        (request.method(), uri.path().split('/').nth(1)),
        (&Method::GET, Some("weights" | "staging" | "inputs"))
            | (&Method::PUT, Some("weights" | "staging"))
            | (&Method::DELETE, Some("staging"))
    );
    if !allowed
        || uri.authority().is_some()
        || uri.query().is_some()
        || request.headers().contains_key("x-amz-copy-source")
        || !uri.path().split('/').nth(2).is_some_and(|s| !s.is_empty())
    {
        return Ok(Response::builder().status(403).body(Body::empty())?);
    }
    // Keep the original signed Host and request target, never route by them.
    let socket = TcpStream::connect("127.0.0.1:3902").await?;
    let (mut client, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(socket)).await?;
    tokio::spawn(connection);
    Ok(client.send_request(request).await?.map(Body::new))
}

async fn serve(tls: &Path) -> Result<()> {
    let certs =
        CertificateDer::pem_file_iter(tls.join("tls.crt"))?.collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_file(tls.join("tls.key"))?;
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("0.0.0.0:3900").await?;
    let slots = Arc::new(Semaphore::new(256));
    loop {
        let permit = slots.clone().acquire_owned().await?;
        let (socket, _) = listener.accept().await?;
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let Ok(Ok(tls)) = timeout(Duration::from_secs(10), acceptor.accept(socket)).await
            else {
                return;
            };
            let mut http = hyper::server::conn::http1::Builder::new();
            http.timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(15))
                .keep_alive(false);
            if let Err(e) = http
                .serve_connection(TokioIo::new(tls), service_fn(forward))
                .await
            {
                eprintln!("Garage TLS connection: {e}");
            }
        });
    }
}
