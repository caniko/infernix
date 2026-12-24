//! Pod-local Garage v2 bootstrap and TLS termination. Bootstrap runs as a
//! separate init container: the listener never mounts the admin or S3 keys.
use anyhow::{Context, Result, ensure};
use axum::body::Body;
use clap::Parser;
use hyper::{HeaderMap, Method, Request, Response, Uri, body::Incoming, service::service_fn};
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

fn valid_query_value(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return false;
            }
            i += 3;
            continue;
        }
        if !(b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/')) {
            return false;
        }
        i += 1;
    }
    true
}

fn is_staging_list_v2_query(query: &str) -> bool {
    if query.is_empty() {
        return false;
    }
    let mut saw_list_type = false;
    let mut saw_prefix = false;
    let mut saw_continuation = false;
    for part in query.split('&') {
        let Some((key, value)) = part.split_once('=') else {
            return false;
        };
        match key {
            "list-type" => {
                if saw_list_type || value != "2" {
                    return false;
                }
                saw_list_type = true;
            }
            "prefix" => {
                if saw_prefix || !valid_query_value(value) {
                    return false;
                }
                saw_prefix = true;
            }
            "continuation-token" => {
                if saw_continuation || value.is_empty() || !valid_query_value(value) {
                    return false;
                }
                saw_continuation = true;
            }
            _ => return false,
        }
    }
    saw_list_type
}

// Garage's write permission also permits deletes. Expose only the Lane C
// object operations and narrowly scoped staging ListObjectsV2 reconciliation
// listings, never bucket management, multi-delete or copy requests.
fn request_allowed(method: &Method, uri: &Uri, headers: &HeaderMap) -> bool {
    if uri.authority().is_some()
        || !uri.path().starts_with('/')
        || headers.contains_key("x-amz-copy-source")
    {
        return false;
    }
    if let Some(query) = uri.query() {
        return method == Method::GET
            && matches!(uri.path(), "/staging" | "/staging/")
            && is_staging_list_v2_query(query);
    }
    let allowed = matches!(
        (method, uri.path().split('/').nth(1)),
        (&Method::GET, Some("weights" | "staging" | "inputs"))
            | (&Method::PUT, Some("weights" | "staging"))
            | (&Method::DELETE, Some("staging"))
    );
    allowed && uri.path().split('/').nth(2).is_some_and(|s| !s.is_empty())
}

async fn forward(request: Request<Incoming>) -> Result<Response<Body>> {
    forward_to(request, "127.0.0.1:3902").await
}

async fn forward_to(request: Request<Incoming>, upstream: &str) -> Result<Response<Body>> {
    if !request_allowed(request.method(), request.uri(), request.headers()) {
        return Ok(Response::builder().status(403).body(Body::empty())?);
    }
    // Keep the original signed Host and request target, never route by them.
    let socket = TcpStream::connect(upstream).await?;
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
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn allowed(method: Method, target: &str) -> bool {
        let uri: Uri = target.parse().expect("valid test uri");
        request_allowed(&method, &uri, &HeaderMap::new())
    }

    #[test]
    fn staging_list_v2_requests_are_narrowly_permitted() {
        assert!(allowed(Method::GET, "/staging?list-type=2"));
        assert!(allowed(Method::GET, "/staging/?list-type=2"));
        assert!(allowed(
            Method::GET,
            "/staging?list-type=2&prefix=job-1%2F1%2F"
        ));
        assert!(allowed(
            Method::GET,
            "/staging?continuation-token=tok%2B1%3D&list-type=2"
        ));
        assert!(allowed(
            Method::GET,
            "/staging?continuation-token=tok%2F2%3D&list-type=2&prefix=job-1%2F"
        ));
        assert!(allowed(Method::GET, "/staging/job-1/1/out.bin"));
        assert!(allowed(Method::PUT, "/staging/job-1/1/out.bin"));
        assert!(allowed(Method::DELETE, "/staging/job-1/1/out.bin"));
        assert!(allowed(Method::GET, "/weights/model/file.safetensors"));
        assert!(allowed(Method::PUT, "/weights/model/file.safetensors"));
        assert!(allowed(Method::GET, "/inputs/job-1/input.bin"));

        // Bucket-level operations outside staging ListObjectsV2 remain forbidden.
        assert!(!allowed(Method::GET, "/staging"));
        assert!(!allowed(Method::GET, "/staging/"));
        assert!(!allowed(Method::GET, "/weights?list-type=2"));
        assert!(!allowed(Method::GET, "/inputs?list-type=2"));
        assert!(!allowed(Method::GET, "/other?list-type=2"));
        assert!(!allowed(Method::POST, "/staging?list-type=2"));
        assert!(!allowed(Method::POST, "/staging?delete"));
        assert!(!allowed(Method::DELETE, "/staging?list-type=2"));
        assert!(!allowed(Method::PUT, "/staging?list-type=2"));
        assert!(!allowed(Method::GET, "/staging/key?list-type=2"));
        assert!(!allowed(Method::GET, "/staging?list-type=1"));
        assert!(!allowed(Method::GET, "/staging?prefix=job-1%2F"));
        assert!(!allowed(Method::GET, "/staging?list-type=2&acl"));
        assert!(!allowed(Method::GET, "/staging?list-type=2&acl=1"));
        assert!(!allowed(Method::GET, "/staging?list-type=2&uploads="));
        assert!(!allowed(Method::GET, "/staging?list-type=2&list-type=2"));
        assert!(!allowed(
            Method::GET,
            "/staging?list-type=2&continuation-token="
        ));
        assert!(!allowed(Method::GET, "/staging?list-type=2&prefix=bad%ZZ"));
        assert!(!allowed(Method::GET, "/staging?list-type=2&"));
        assert!(!allowed(
            Method::GET,
            "http://example.invalid/staging?list-type=2"
        ));
        assert!(!allowed(Method::DELETE, "/weights/model/file.safetensors"));
        assert!(!allowed(Method::PUT, "/inputs/job-1/input.bin"));
        assert!(!allowed(Method::DELETE, "/inputs/job-1/input.bin"));

        let mut copy_headers = HeaderMap::new();
        copy_headers.insert("x-amz-copy-source", "staging/a".parse().unwrap());
        let uri: Uri = "/staging?list-type=2".parse().unwrap();
        assert!(!request_allowed(&Method::GET, &uri, &copy_headers));
    }

    #[tokio::test]
    async fn forward_proxy_preserves_staging_list_v2_and_blocks_other_bucket_queries() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap().to_string();
        let seen_server = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = upstream_listener.accept().await else {
                    break;
                };
                let seen_conn = seen_server.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let seen_req = seen_conn.clone();
                        async move {
                            seen_req.lock().unwrap().push(format!(
                                "{} {}",
                                req.method(),
                                req.uri()
                            ));
                            Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(200)
                                    .body(Body::from("<ListBucketResult></ListBucketResult>"))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .keep_alive(false)
                        .serve_connection(TokioIo::new(socket), service)
                        .await;
                });
            }
        });

        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = proxy_listener.accept().await else {
                    break;
                };
                let upstream = upstream_addr.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let upstream = upstream.clone();
                        async move { forward_to(req, &upstream).await }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .keep_alive(false)
                        .serve_connection(TokioIo::new(socket), service)
                        .await;
                });
            }
        });

        let client = Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{proxy_addr}");

        let list_first = client
            .get(format!("{base}/staging?list-type=2"))
            .send()
            .await
            .unwrap();
        assert_eq!(list_first.status(), 200);

        let list_page = client
            .get(format!(
                "{base}/staging?continuation-token=tok%2B1%3D&list-type=2&prefix=job-1%2F"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(list_page.status(), 200);

        let blocked_weights = client
            .get(format!("{base}/weights?list-type=2"))
            .send()
            .await
            .unwrap();
        assert_eq!(blocked_weights.status(), 403);

        let blocked_multi_delete = client
            .post(format!("{base}/staging?delete"))
            .send()
            .await
            .unwrap();
        assert_eq!(blocked_multi_delete.status(), 403);

        let blocked_v1 = client.get(format!("{base}/staging")).send().await.unwrap();
        assert_eq!(blocked_v1.status(), 403);

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                "GET /staging?list-type=2".to_string(),
                "GET /staging?continuation-token=tok%2B1%3D&list-type=2&prefix=job-1%2F"
                    .to_string(),
            ]
        );
    }
}
