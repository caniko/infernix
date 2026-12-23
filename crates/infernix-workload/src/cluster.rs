//! Namespaced in-cluster API transport. Reload projected credentials on rotation.
use anyhow::{Result, ensure};
use reqwest::{Certificate, Client, Method, RequestBuilder};
use serde::Deserialize;
use std::{path::PathBuf, time::Duration};

#[derive(Debug, Deserialize)]
pub struct Kubernetes {
    pub server: String,
    pub namespace: String,
    pub ca: PathBuf,
    pub token_file: PathBuf,
}
pub struct Api {
    config: Kubernetes,
    client: Client,
}
pub fn label(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
impl Api {
    pub fn new(config: Kubernetes) -> Result<Self> {
        ensure!(
            label(&config.namespace) && config.server.starts_with("https://"),
            "invalid Kubernetes endpoint"
        );
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .add_root_certificate(Certificate::from_pem(&std::fs::read(&config.ca)?)?)
            .timeout(Duration::from_secs(3))
            .build()?;
        Ok(Self { config, client })
    }
    pub fn request(&self, method: Method, group: &str, path: &str) -> Result<RequestBuilder> {
        let token = std::fs::read_to_string(&self.config.token_file)?;
        ensure!(!token.trim().is_empty(), "empty service account token");
        let url = format!(
            "{}/apis/{group}/v1/namespaces/{}/{path}",
            self.config.server.trim_end_matches('/'),
            self.config.namespace
        );
        Ok(self.client.request(method, url).bearer_auth(token.trim()))
    }
}
