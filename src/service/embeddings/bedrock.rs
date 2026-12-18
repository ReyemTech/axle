//! AWS Bedrock InvokeModel with access keys, signed with SigV4 ([`super::sigv4`]). Titan
//! embed models take one text per call (`inputText` → `embedding`); Cohere embed models a
//! batch (`texts` → `embeddings`).

use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};

use super::{Config, EmbedError, Provider, Purpose, checked, client, sigv4};

pub struct Bedrock {
    /// Scheme and host, no path.
    origin: String,
    /// The endpoint's own path (a proxy's prefix), as sent; empty for none.
    base_path: String,
    host: String,
    region: String,
    model: String,
    access_key_id: String,
    secret: SecretString,
}

impl Bedrock {
    pub fn new(
        config: &Config,
        access_key_id: String,
        secret: SecretString,
    ) -> Result<Self, EmbedError> {
        let url = url::Url::parse(&config.endpoint)
            .map_err(|_| EmbedError::Missing("the Bedrock endpoint is not a URL".into()))?;
        let host = url
            .host_str()
            .ok_or_else(|| EmbedError::Missing("the Bedrock endpoint has no host".into()))?;
        let host = match url.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_string(),
        };
        Ok(Self {
            origin: format!("{}://{host}", url.scheme()),
            base_path: url.path().trim_end_matches('/').to_string(),
            host,
            region: config.region.clone(),
            model: config.model.clone(),
            access_key_id,
            secret,
        })
    }

    fn cohere(&self) -> bool {
        self.model.contains("cohere.embed")
    }

    async fn invoke(&self, body: &Value) -> Result<Value, EmbedError> {
        let path = format!(
            "{}/model/{}/invoke",
            self.base_path,
            sigv4::uri_encode(&self.model)
        );
        let body = serde_json::to_vec(body).expect("JSON serialises");
        let headers = [
            ("content-type", "application/json"),
            ("host", self.host.as_str()),
        ];
        let signed = sigv4::sign(&sigv4::Request {
            method: "POST",
            path: &path,
            headers: &headers,
            body: &body,
            region: &self.region,
            service: "bedrock",
            access_key_id: &self.access_key_id,
            secret: self.secret.expose_secret(),
            at: time::OffsetDateTime::now_utc(),
        });
        let mut req = client()
            .post(format!("{}{path}", self.origin))
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(body);
        for (k, v) in signed {
            req = req.header(k, v);
        }
        let res = req
            .send()
            .await
            .map_err(|_| EmbedError::http("Bedrock", None))?;
        if !res.status().is_success() {
            return Err(EmbedError::http("Bedrock", Some(res.status())));
        }
        res.json()
            .await
            .map_err(|_| EmbedError::Unreachable("Bedrock answered no JSON".into()))
    }
}

fn floats(v: &Value) -> Option<Vec<f32>> {
    v.as_array()?
        .iter()
        .map(|f| f.as_f64().map(|f| f as f32))
        .collect()
}

#[async_trait::async_trait]
impl Provider for Bedrock {
    async fn embed(&self, texts: &[String], purpose: Purpose) -> Result<Vec<Vec<f32>>, EmbedError> {
        let none = || EmbedError::Unreachable("Bedrock answered no vectors".into());
        let mut out = Vec::with_capacity(texts.len());
        if self.cohere() {
            let input_type = match purpose {
                Purpose::Document => "search_document",
                Purpose::Query => "search_query",
            };
            // Cohere takes at most 96 texts a call.
            for chunk in texts.chunks(96) {
                let a = self
                    .invoke(&json!({ "texts": chunk, "input_type": input_type }))
                    .await?;
                for v in a["embeddings"].as_array().ok_or_else(none)? {
                    out.push(floats(v).ok_or_else(none)?);
                }
            }
        } else {
            // shortcut: one call per text, as Titan takes; a batch job would cut calls.
            for t in texts {
                let a = self.invoke(&json!({ "inputText": t })).await?;
                out.push(floats(&a["embedding"]).ok_or_else(none)?);
            }
        }
        checked(out, texts.len())
    }
}
