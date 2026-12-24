//! Path-style S3. Keys use only unreserved characters and '/' so the URL sent
//! over the wire is also the SigV4 canonical URI. Never follow a redirect.
use super::*;
use futures_util::TryStreamExt;
use hmac::{Hmac, KeyInit, Mac};
use infernix_workload::cluster::label;
use reqwest::{Client, Method, Response, Url};
use tokio_util::io::ReaderStream;

#[derive(Debug, ClapArgs)]
pub struct StoreArgs {
    #[arg(long)]
    pub bucket_url: String,
    #[arg(long)]
    pub s3_credentials_file: PathBuf,
    #[arg(long)]
    pub ca_cert: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    access_key: String,
    secret_key: String,
}

fn origin(raw: &str) -> Result<Url> {
    let url = Url::parse(raw)?;
    let host = url
        .host_str()
        .context("missing object store host")?
        .trim_end_matches('.');
    ensure!(
        url.scheme() == "https"
            && raw == url.origin().ascii_serialization()
            && !["huggingface.co", "hf.co"]
                .iter()
                .any(|suffix| host == *suffix
                    || host.strip_suffix(suffix).is_some_and(|p| p.ends_with('.'))),
        "expected a private HTTPS object store origin"
    );
    Ok(url)
}

impl StoreArgs {
    pub fn open(&self, bucket: &str, region: &str) -> Result<Source> {
        let endpoint = origin(&self.bucket_url)?;
        if let Some(origin) = std::env::var_os("INFERNIX_STORE_ORIGIN") {
            ensure!(
                origin == self.bucket_url.as_str()
                    && endpoint.host_str()
                        == Some("canix-inference-object-store.canix-inference.svc")
                    && endpoint.port() == Some(3900),
                "unexpected in-cluster object store"
            );
        }
        let Credentials {
            access_key,
            secret_key,
        } = serde_json::from_slice(&std::fs::read(&self.s3_credentials_file)?)?;
        ensure!(
            label(bucket)
                && label(region)
                && !access_key.is_empty()
                && access_key.bytes().all(|c| c.is_ascii_alphanumeric())
                && !secret_key.trim().is_empty(),
            "invalid S3 configuration"
        );
        let ca = reqwest::Certificate::from_pem(&std::fs::read(&self.ca_cert)?)?;
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .tls_built_in_root_certs(false)
            .add_root_certificate(ca)
            .connect_timeout(StdDuration::from_secs(10))
            .read_timeout(StdDuration::from_secs(60))
            .build()?;
        Ok(Source::ObjectStore {
            client,
            endpoint,
            bucket: bucket.into(),
            access_key,
            secret_key,
            region: region.into(),
        })
    }
}

fn sign(key: &[u8], message: &str) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(message.as_bytes());
    mac.finalize().into_bytes().into()
}

fn signature(secret: &str, region: &str, date: &str, canonical: &str) -> String {
    let day = &date[..8];
    let key = sign(format!("AWS4{secret}").as_bytes(), day);
    let key = sign(&sign(&sign(&key, region), "s3"), "aws4_request");
    let digest = result::sha256_bytes(canonical.as_bytes());
    let sig = sign(
        &key,
        &format!("AWS4-HMAC-SHA256\n{date}\n{day}/{region}/s3/aws4_request\n{digest}"),
    );
    sig.iter().map(|b| format!("{b:02x}")).collect()
}

fn sigv4_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn xml_unescape(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn extract_xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let rest = &xml[start..];
    let end = rest.find(&close)?;
    Some(&rest[..end])
}

fn parse_list_objects_v2(xml: &str) -> (Vec<String>, Option<String>) {
    let mut keys = Vec::new();
    let mut cursor = xml;
    while let Some(pos) = cursor.find("<Key>") {
        let after_open = &cursor[pos + "<Key>".len()..];
        let Some(end) = after_open.find("</Key>") else {
            break;
        };
        keys.push(xml_unescape(&after_open[..end]));
        cursor = &after_open[end + "</Key>".len()..];
    }
    let truncated = extract_xml_tag(xml, "IsTruncated") == Some("true");
    let next_token = if truncated {
        extract_xml_tag(xml, "NextContinuationToken").map(xml_unescape)
    } else {
        None
    };
    (keys, next_token)
}

impl Source {
    fn request(&self, method: Method, key: &str, sha: &str) -> Result<reqwest::RequestBuilder> {
        ensure!(path(key), "invalid object key");
        self.request_path_query(method, Some(key), &[], sha)
    }

    fn request_path_query(
        &self,
        method: Method,
        key: Option<&str>,
        query: &[(&str, &str)],
        sha: &str,
    ) -> Result<reqwest::RequestBuilder> {
        let Self::ObjectStore {
            client,
            endpoint,
            bucket,
            access_key,
            secret_key,
            region,
        } = self
        else {
            bail!("not an object store")
        };
        ensure!(digest(sha), "invalid object digest");
        let date = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let host = endpoint.authority();
        let uri = match key {
            Some(key) => format!("/{bucket}/{key}"),
            None => format!("/{bucket}"),
        };
        let mut encoded_query: Vec<(String, String)> = query
            .iter()
            .map(|(k, v)| (sigv4_encode(k), sigv4_encode(v)))
            .collect();
        encoded_query.sort();
        let canonical_query = encoded_query
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        let headers = "host;x-amz-content-sha256;x-amz-date";
        let canonical = format!(
            "{method}\n{uri}\n{canonical_query}\nhost:{host}\nx-amz-content-sha256:{sha}\nx-amz-date:{date}\n\n{headers}\n{sha}"
        );
        let sig = signature(secret_key, region, &date, &canonical);
        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={access_key}/{}/{region}/s3/aws4_request, SignedHeaders={headers}, Signature={sig}",
            &date[..8]
        );
        let target = if canonical_query.is_empty() {
            uri
        } else {
            format!("{uri}?{canonical_query}")
        };
        Ok(client
            .request(method, endpoint.join(&target)?)
            .header("host", host)
            .header("x-amz-date", date)
            .header("x-amz-content-sha256", sha)
            .header("authorization", auth))
    }
    async fn get(&self, key: &str) -> Result<Response> {
        let response = self
            .request(Method::GET, key, &result::sha256_bytes(b""))?
            .send()
            .await?
            .error_for_status()?;
        ensure!(response.status() == 200, "GET {key}: {}", response.status());
        Ok(response)
    }

    pub async fn download(
        &self,
        key: &str,
        out: &mut File,
        sha: &str,
        size: Option<u64>,
    ) -> Result<()> {
        let response = self.get(key).await?;
        // Digest-only input references still require an exact S3 Content-Length.
        let len = response.content_length().context("missing object length")?;
        ensure!(
            size.is_none_or(|n| n == len),
            "incorrect object size: {key}"
        );
        copy_response(response, out, sha, len).await
    }

    pub(super) async fn publish_marker(&self, key: &str, bytes: &[u8]) -> Result<()> {
        // Compact JSON stays bounded by the replica's local manifest size.
        let body = serde_json::to_vec(&serde_json::from_slice::<Value>(bytes)?)?;
        let response = self
            .request(Method::PUT, key, &result::sha256_bytes(&body))?
            .body(body)
            .send()
            .await?;
        ensure!(response.status() == 200, "PUT {key}: {}", response.status());
        Ok(())
    }

    pub(super) async fn marker(&self, key: &str, limit: u64) -> Result<Vec<u8>> {
        let mut response = self.get(key).await?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                (bytes.len() + chunk.len()) as u64 <= limit,
                "oversized completion marker"
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    pub async fn upload(&self, key: &str, file: &Path, sha: &str, size: u64) -> Result<()> {
        let input = File::open(file).await?;
        let meta = input.metadata().await?;
        ensure!(
            meta.is_file() && meta.len() == size,
            "incorrect upload size: {key}"
        );
        // Withhold the final chunk until the exact bytes being sent match the pin.
        let expected = sha.to_owned();
        let mut remaining = size;
        let mut hash = Sha256::new();
        let stream = ReaderStream::with_capacity(input, 256 * 1024).and_then(move |chunk| {
            hash.update(&chunk);
            let valid = remaining.checked_sub(chunk.len() as u64).is_some_and(|n| {
                remaining = n;
                n != 0 || result::finish_hash(hash.clone()) == expected
            });
            std::future::ready(if valid {
                Ok(chunk)
            } else {
                Err(std::io::Error::other("upload changed"))
            })
        });
        ensure!(
            size != 0 || sha == result::sha256_bytes(b""),
            "invalid empty object digest"
        );
        let response = self
            .request(Method::PUT, key, sha)?
            .header("content-length", size)
            .body(reqwest::Body::wrap_stream(stream))
            .send()
            .await?;
        ensure!(response.status() == 200, "PUT {key}: {}", response.status());
        Ok(())
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        let response = self
            .request(Method::DELETE, key, &result::sha256_bytes(b""))?
            .send()
            .await?;
        ensure!(
            response.status().is_success() || response.status() == reqwest::StatusCode::NOT_FOUND,
            "DELETE {key}: {}",
            response.status()
        );
        Ok(())
    }

    pub async fn list_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        let empty_sha = result::sha256_bytes(b"");
        let mut keys = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            let mut query: Vec<(&str, &str)> = vec![("list-type", "2")];
            if !prefix.is_empty() {
                query.push(("prefix", prefix));
            }
            if let Some(token) = continuation.as_deref() {
                query.push(("continuation-token", token));
            }
            let response = self
                .request_path_query(Method::GET, None, &query, &empty_sha)?
                .send()
                .await?;
            ensure!(
                response.status().is_success(),
                "LIST prefix `{prefix}`: {}",
                response.status()
            );
            let body = response.text().await?;
            let (page, next) = parse_list_objects_v2(&body);
            keys.extend(page);
            match next {
                Some(token) if !token.is_empty() => continuation = Some(token),
                _ => break,
            }
        }
        Ok(keys)
    }
}

pub(super) async fn copy_response(
    mut response: Response,
    out: &mut File,
    sha: &str,
    size: u64,
) -> Result<()> {
    let mut hash = Sha256::new();
    let mut remaining = size;
    while let Some(chunk) = response.chunk().await? {
        remaining = remaining
            .checked_sub(chunk.len() as u64)
            .context("oversized object")?;
        hash.update(&chunk);
        out.write_all(&chunk).await?;
    }
    ensure!(
        remaining == 0 && result::finish_hash(hash) == sha,
        "invalid object size or sha256"
    );
    out.flush().await?;
    Ok(())
}
