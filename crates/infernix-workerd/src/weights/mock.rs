//! In-process HTTPS S3 fixture. Authenticate the wire request, including the
//! Host port and received payload, before allowing any object operation.
use super::*;
use axum::body::{Body, Bytes, to_bytes};
use hmac::{Hmac, KeyInit, Mac};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use std::sync::Mutex;
use tokio_rustls::{
    TlsAcceptor,
    rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer},
};

#[derive(Default)]
pub struct Objects {
    pub data: BTreeMap<String, Bytes>,
    pub requests: Vec<(Method, String)>,
    pub reject: Option<(Method, String)>,
}

pub struct Server {
    pub args: StoreArgs,
    pub objects: Arc<Mutex<Objects>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    pub fn source(&self, bucket: &str) -> Source {
        self.args.open(bucket, "eu").unwrap()
    }

    pub async fn start(root: &Path) -> Self {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.cert.der().clone()],
                PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let args = StoreArgs {
            bucket_url: format!("https://{}", listener.local_addr().unwrap()),
            ca_cert: root.join("ca.crt"),
            s3_credentials_file: root.join("credentials.json"),
        };
        fs::write(&args.ca_cert, cert.cert.pem()).await.unwrap();
        fs::write(
            &args.s3_credentials_file,
            br#"{"access_key":"fixture","secret_key":"test-secret"}"#,
        )
        .await
        .unwrap();
        let objects = Arc::new(Mutex::new(Objects::default()));
        let state = objects.clone();
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let state = state.clone();
                tokio::spawn(async move {
                    if let Ok(tls) = acceptor.accept(socket).await {
                        let service = service_fn(move |request| respond(request, state.clone()));
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(tls), service)
                            .await;
                    }
                });
            }
        });
        Self {
            args,
            objects,
            task,
        }
    }
}

async fn respond(
    request: Request<Incoming>,
    objects: Arc<Mutex<Objects>>,
) -> Result<Response<Body>> {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(Body::new(body), 1024 * 1024).await?;
    let sha = result::sha256_bytes(&bytes);
    let date = parts.headers["x-amz-date"].to_str()?;
    let day = chrono::NaiveDateTime::parse_from_str(date, "%Y%m%dT%H%M%SZ")?
        .format("%Y%m%d")
        .to_string();
    let path = parts.uri.path();
    let query = parts.uri.query().unwrap_or("");
    let names = "host;x-amz-content-sha256;x-amz-date";
    let mut canonical = format!("{}\n{path}\n{query}\n", parts.method);
    for name in names.split(';') {
        canonical.push_str(&format!("{name}:{}\n", parts.headers[name].to_str()?));
    }
    canonical.push_str(&format!("\n{names}\n{sha}"));
    let scope = format!("{day}/eu/s3/aws4_request");
    let mut key = b"AWS4test-secret".to_vec();
    let message = format!(
        "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
        result::sha256_bytes(canonical.as_bytes())
    );
    for part in scope.split('/').chain([message.as_str()]) {
        let mut mac = Hmac::<Sha256>::new_from_slice(&key)?;
        mac.update(part.as_bytes());
        key = mac.finalize().into_bytes().to_vec();
    }
    let sig: String = key.iter().map(|b| format!("{b:02x}")).collect();
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential=fixture/{scope}, SignedHeaders={names}, Signature={sig}"
    );
    let empty = |status| Response::builder().status(status).body(Body::empty());
    if parts.headers["authorization"] != auth || parts.headers["x-amz-content-sha256"] != sha {
        return Ok(empty(StatusCode::FORBIDDEN)?);
    }
    let mut state = objects.lock().unwrap();
    let op = (parts.method.clone(), path.to_owned());
    state.requests.push(op.clone());
    if state.reject.as_ref() == Some(&op) {
        return Ok(empty(StatusCode::SERVICE_UNAVAILABLE)?);
    }
    match parts.method {
        Method::GET if query.split('&').any(|pair| pair == "list-type=2") => {
            let prefix_raw = query
                .split('&')
                .find_map(|pair| pair.strip_prefix("prefix="))
                .unwrap_or("");
            let prefix = percent_decode(prefix_raw);
            let bucket_prefix = format!("{}/", path.trim_end_matches('/'));
            let full_prefix = format!("{bucket_prefix}{prefix}");
            let mut xml = String::from("<ListBucketResult><IsTruncated>false</IsTruncated>");
            for key in state.data.keys() {
                if let Some(rel) = key.strip_prefix(&bucket_prefix) {
                    if key.starts_with(&full_prefix) {
                        xml.push_str("<Contents><Key>");
                        xml.push_str(rel);
                        xml.push_str("</Key></Contents>");
                    }
                }
            }
            xml.push_str("</ListBucketResult>");
            Ok(Response::new(Body::from(xml)))
        }
        Method::GET => match state.data.get(path) {
            Some(data) => Ok(Response::new(Body::from(data.clone()))),
            None => Ok(empty(StatusCode::NOT_FOUND)?),
        },
        Method::PUT => {
            state.data.insert(path.into(), bytes);
            Ok(empty(StatusCode::OK)?)
        }
        Method::DELETE => {
            state.data.remove(path);
            Ok(empty(StatusCode::NO_CONTENT)?)
        }
        _ => Ok(empty(StatusCode::METHOD_NOT_ALLOWED)?),
    }
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
