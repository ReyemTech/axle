//! Any OpenAI-compatible embeddings API: `POST {endpoint}/v1/embeddings` with `input` and
//! `model`, a bearer key. OpenAI, OpenRouter (`https://openrouter.ai/api`) and Hugging
//! Face TEI answer it.

use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::json;

use super::{Config, EmbedError, Provider, Purpose, checked, client};

pub struct OpenAi {
    url: String,
    model: String,
    key: SecretString,
}

impl OpenAi {
    pub fn new(config: &Config, key: SecretString) -> Self {
        // A base that already ends in `/v1` is taken as is.
        let base = config.endpoint.trim_end_matches('/');
        let base = base.strip_suffix("/v1").unwrap_or(base);
        Self {
            url: format!("{base}/v1/embeddings"),
            model: config.model.clone(),
            key,
        }
    }
}

#[derive(Deserialize)]
struct Answer {
    data: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    #[serde(default)]
    index: usize,
    embedding: Vec<f32>,
}

#[async_trait::async_trait]
impl Provider for OpenAi {
    async fn embed(&self, texts: &[String], _: Purpose) -> Result<Vec<Vec<f32>>, EmbedError> {
        let res = client()
            .post(&self.url)
            .bearer_auth(self.key.expose_secret())
            .json(&json!({ "input": texts, "model": self.model }))
            .send()
            .await
            .map_err(|_| EmbedError::http("the embeddings endpoint", None))?;
        if !res.status().is_success() {
            return Err(EmbedError::http(
                "the embeddings endpoint",
                Some(res.status()),
            ));
        }
        let mut answer: Answer = res.json().await.map_err(|_| {
            EmbedError::Unreachable("the embeddings endpoint answered no vectors".into())
        })?;
        answer.data.sort_by_key(|i| i.index);
        checked(
            answer.data.into_iter().map(|i| i.embedding).collect(),
            texts.len(),
        )
    }
}
