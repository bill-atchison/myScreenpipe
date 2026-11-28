// screenpipe — AI that knows everything you've seen, said, or heard
// https://screenpipe.com

//! Titles, descriptions and tags for saved snippets, from a local Ollama
//! model (`snippetAiModel`, default `qwen2.5-coder:7b`). Runs after each
//! snippet worker pass, at most `MAX_PER_PASS` snippets, one background CPU
//! permit per snippet.
//!
//! Privacy: snippet text never leaves the machine. The only destination is
//! Ollama on loopback (`OLLAMA_CHAT_URL`); `OllamaClient::new` refuses any
//! other host, and the client ignores proxy settings and follows no
//! redirects. Model output that looks like a secret is never written.
//!
//! When Ollama is not running or the model is not pulled, the snippets stay
//! unenriched and are retried next pass; each distinct cause is logged once
//! per process.

use crate::snippet_worker::contains_secret;
use anyhow::{bail, Result};
use once_cell::sync::Lazy;
use screenpipe_db::{DatabaseManager, Snippet, SnippetFilter, SnippetUpdate};
use screenpipe_resource::ResourceGovernor;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::future::Future;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

pub const OLLAMA_CHAT_URL: &str = "http://127.0.0.1:11434/api/chat";
const MAX_PER_PASS: i64 = 10;
const CONTENT_CHARS: usize = 4_000;
const TIMEOUT: Duration = Duration::from_secs(60);
const MAX_TITLE: usize = 60;
const MAX_DESCRIPTION: usize = 200;
const MAX_TAGS: usize = 5;
const MAX_TAG_CHARS: usize = 40;
const MIN_COOLDOWN: Duration = Duration::from_millis(50);
const MAX_COOLDOWN: Duration = Duration::from_secs(10);

const SYSTEM: &str = "You label code snippets a developer copied. Reply with JSON only: \
{\"title\": string, \"description\": string, \"tags\": [string]}. \
title: what the code does, under 60 characters. \
description: one plain sentence on what it does and when to reuse it. \
tags: 2 to 5 short lowercase tags: the language or tool, the topic, and project:<name> \
only when the window title or path names one of dtpos, canopy, myscreenpipe, multiterminal. \
Never copy secrets, tokens, passwords or keys into any field.";

/// Only loopback hosts: snippet text must not leave the machine.
pub fn loopback_url(url: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url)?;
    let host = parsed.host_str().unwrap_or("");
    let ip = host.trim_start_matches('[').trim_end_matches(']');
    let loopback = host == "localhost" || ip.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if parsed.scheme() != "http" || !loopback {
        bail!("snippet enrichment only calls Ollama on loopback, refusing {url}");
    }
    Ok(parsed)
}

pub struct OllamaClient {
    client: reqwest::Client,
    url: reqwest::Url,
    model: String,
}

impl OllamaClient {
    pub fn new(url: &str, model: &str) -> Result<Self> {
        let url = loopback_url(url)?;
        let client = reqwest::Client::builder()
            // A proxy or a redirect would send the snippet somewhere else.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIMEOUT)
            .build()?;
        Ok(Self {
            client,
            url,
            model: model.to_string(),
        })
    }

    /// The model's reply text, or `Err(cause)` when Ollama cannot answer.
    pub async fn chat(&self, mut body: Value) -> Result<String, String> {
        body["model"] = json!(self.model);
        let response = self
            .client
            .post(self.url.clone())
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() {
                    format!("Ollama is not running at {}", self.url)
                } else if e.is_timeout() {
                    "Ollama timed out".to_string()
                } else {
                    format!("Ollama request failed: {e}")
                }
            })?;
        let status = response.status();
        let reply: Value = response
            .json()
            .await
            .map_err(|e| format!("Ollama sent an unreadable reply ({status}): {e}"))?;
        if !status.is_success() {
            // 404 with "model ... not found" when the model is not pulled.
            let error = reply["error"].as_str().unwrap_or("");
            return Err(format!(
                "Ollama {status} for model {}: {error} (ollama pull {})",
                self.model, self.model
            ));
        }
        Ok(reply["message"]["content"]
            .as_str()
            .unwrap_or("")
            .to_string())
    }
}

/// The chat request for one snippet, without `model` (the client adds it).
pub fn request(snippet: &Snippet) -> Value {
    let code: String = snippet.content.chars().take(CONTENT_CHARS).collect();
    let user = json!({
        "language": snippet.language,
        "app": snippet.app_name,
        "window_title": snippet.window_title,
        "document_path": snippet.document_path,
        "browser_url": snippet.browser_url,
        "code": code,
    });
    json!({
        "stream": false,
        "format": "json",
        "options": {"temperature": 0},
        "messages": [
            {"role": "system", "content": SYSTEM},
            {"role": "user", "content": user.to_string()},
        ],
    })
}

fn clamp(text: &str, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    text.chars()
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Title "Snippet" and the language as the only tag.
fn fallback(language: Option<&str>) -> SnippetUpdate {
    SnippetUpdate {
        title: Some("Snippet".to_string()),
        tags: Some(language.map(str::to_string).into_iter().collect()),
        ..Default::default()
    }
}

/// What to write for the model's reply. `None` for invalid output or output
/// that looks like it carries a secret: write the fallback instead.
pub fn validate(reply: &str, language: Option<&str>) -> Option<SnippetUpdate> {
    #[derive(Deserialize)]
    struct Reply {
        title: String,
        #[serde(default)]
        description: String,
        #[serde(default)]
        tags: Vec<String>,
    }
    let reply = serde_json::from_str::<Reply>(reply.trim()).ok()?;
    let title = clamp(&reply.title, MAX_TITLE);
    let description = clamp(&reply.description, MAX_DESCRIPTION);
    let mut tags: Vec<String> = Vec::new();
    for tag in reply.tags {
        let tag = tag.trim().to_lowercase();
        if !tag.is_empty() && tag.chars().count() <= MAX_TAG_CHARS && !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    tags.truncate(MAX_TAGS);
    if let Some(language) = language.filter(|_| tags.len() < 2) {
        let language = language.to_lowercase();
        if !tags.contains(&language) {
            tags.push(language);
        }
    }
    let written = [title.as_str(), description.as_str()]
        .into_iter()
        .chain(tags.iter().map(String::as_str));
    if title.is_empty() || tags.is_empty() || written.into_iter().any(contains_secret) {
        return None;
    }
    Some(SnippetUpdate {
        title: Some(title),
        description: (!description.is_empty()).then_some(description),
        tags: Some(tags),
        language: None,
    })
}

/// `true` the first time this process sees `cause`.
fn warn_once(cause: &str) -> bool {
    static SEEN: Lazy<Mutex<HashSet<String>>> = Lazy::new(Default::default);
    let first = SEEN
        .lock()
        .map(|mut seen| seen.insert(cause.to_string()))
        .unwrap_or(true);
    if first {
        warn!("snippets: not enriching snippets: {cause}; will retry");
    }
    first
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EnrichStats {
    pub enriched: u64,
    /// Written with the fallback title (invalid or secret-shaped output).
    pub fallback: u64,
    /// Why Ollama could not answer; the rest wait for the next pass.
    pub unavailable: Option<String>,
}

/// Enrich up to `MAX_PER_PASS` unenriched snippets with `ask`, the chat
/// call (the real one is `OllamaClient::chat`). The database is not held
/// across the call.
pub async fn pass<F, Fut>(
    db: &DatabaseManager,
    governor: &Arc<ResourceGovernor>,
    ask: F,
) -> Result<EnrichStats>
where
    F: Fn(Value) -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let mut stats = EnrichStats::default();
    let snippets = db
        .list_snippets(&SnippetFilter {
            unenriched: true,
            limit: MAX_PER_PASS,
            ..Default::default()
        })
        .await?;
    for snippet in snippets {
        let permit = governor.acquire_background_cpu().await;
        let started = Instant::now();
        let reply = match ask(request(&snippet)).await {
            Ok(reply) => reply,
            Err(cause) => {
                warn_once(&cause);
                stats.unavailable = Some(cause);
                break;
            }
        };
        let language = snippet.language.as_deref();
        let update = validate(&reply, language).unwrap_or_else(|| {
            stats.fallback += 1;
            fallback(language)
        });
        if db.update_snippet(snippet.id, &update).await?.is_some() {
            stats.enriched += 1;
        }
        let cooldown = permit
            .finish(started.elapsed(), MIN_COOLDOWN, MAX_COOLDOWN)
            .cooldown;
        tokio::time::sleep(cooldown).await;
    }
    if stats.enriched > 0 {
        debug!(
            enriched = stats.enriched,
            fallback = stats.fallback,
            "snippets: enriched"
        );
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use screenpipe_db::NewSnippet;

    fn governor() -> Arc<ResourceGovernor> {
        ResourceGovernor::new(Default::default())
    }

    async fn db_with(contents: &[&str]) -> DatabaseManager {
        let db = DatabaseManager::new("sqlite::memory:", Default::default())
            .await
            .unwrap();
        let new: Vec<NewSnippet> = contents
            .iter()
            .enumerate()
            .map(|(i, c)| NewSnippet {
                created_at: format!("2026-11-28T10:00:0{i}.000Z"),
                content: c.to_string(),
                language: Some("rust".into()),
                app_name: Some("Code".into()),
                window_title: Some("lib.rs — myScreenpipe".into()),
                browser_url: None,
                document_path: Some("/src/lib.rs".into()),
                frame_id: None,
                ui_event_id: i as i64 + 1,
                release_key: None,
            })
            .collect();
        db.insert_snippets(&new).await.unwrap();
        db
    }

    async fn all(db: &DatabaseManager) -> Vec<Snippet> {
        db.list_snippets(&SnippetFilter {
            limit: 50,
            ..Default::default()
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn writes_valid_enrichment_clamped_and_lowercased() {
        let db = db_with(&["let a = b();"]).await;
        let long_title = "T".repeat(100);
        let reply = json!({
            "title": long_title,
            "description": "Calls b and keeps the result.",
            "tags": ["Rust", "rust", "project:myscreenpipe", "a", "b", "c", "d"],
        })
        .to_string();
        let stats = pass(&db, &governor(), |body: Value| {
            // The request names the snippet's code and context.
            let user = body["messages"][1]["content"].as_str().unwrap().to_string();
            assert!(user.contains("let a = b();") && user.contains("myScreenpipe"));
            assert_eq!(body["stream"], false);
            let reply = reply.clone();
            async move { Ok(reply) }
        })
        .await
        .unwrap();
        assert_eq!((stats.enriched, stats.fallback), (1, 0));
        let s = &all(&db).await[0];
        assert_eq!(s.title.as_deref(), Some("T".repeat(60).as_str()));
        assert_eq!(
            s.description.as_deref(),
            Some("Calls b and keeps the result.")
        );
        assert_eq!(s.tags, ["rust", "project:myscreenpipe", "a", "b", "c"]);
        assert!(s.enriched_at.is_some());
    }

    #[test]
    fn request_truncates_content() {
        let snippet = Snippet {
            id: 1,
            created_at: String::new(),
            content: "x".repeat(10_000),
            language: None,
            title: None,
            description: None,
            tags: vec![],
            app_name: None,
            window_title: None,
            browser_url: None,
            document_path: None,
            frame_id: None,
            ui_event_id: None,
            enriched_at: None,
        };
        let user = request(&snippet)["messages"][1]["content"]
            .as_str()
            .unwrap()
            .to_string();
        let user: Value = serde_json::from_str(&user).unwrap();
        assert_eq!(user["code"].as_str().unwrap().len(), CONTENT_CHARS);
    }

    #[tokio::test]
    async fn invalid_json_writes_the_safe_fallback() {
        let db = db_with(&["let a = b();"]).await;
        let stats = pass(&db, &governor(), |_| async {
            Ok("Sure! Here is a title: Call b".to_string())
        })
        .await
        .unwrap();
        assert_eq!((stats.enriched, stats.fallback), (1, 1));
        let s = &all(&db).await[0];
        assert_eq!(s.title.as_deref(), Some("Snippet"));
        assert_eq!(s.description, None);
        assert_eq!(s.tags, ["rust"]);
        assert!(s.enriched_at.is_some(), "not retried forever");
    }

    #[tokio::test]
    async fn secret_in_model_output_is_never_written() {
        let replies = [
            r#"{"title":"Uses ghp_aB3dE5fG7hI9jK1lM3nO5pQ7rS9tU1vW3","description":"x","tags":["git","auth"]}"#,
            r#"{"title":"Login","description":"Sets password = \"hunter2hunter2\"","tags":["sql","auth"]}"#,
            r#"{"title":"Login","description":"ok","tags":["sk-proj-4f9aB2cD8eF1gH7iJ3kL6mN0pQ5rS9tU","x"]}"#,
        ];
        let db = db_with(&["let a = b();", "fn c() {}", "let d = 1;"]).await;
        let next = std::sync::atomic::AtomicUsize::new(0);
        let stats = pass(&db, &governor(), |_| {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let reply = replies[i].to_string();
            async move { Ok(reply) }
        })
        .await
        .unwrap();
        assert_eq!((stats.enriched, stats.fallback), (3, 3));
        for s in all(&db).await {
            assert_eq!(s.title.as_deref(), Some("Snippet"));
            assert_eq!(s.description, None);
            assert_eq!(s.tags, ["rust"]);
        }
        assert!(validate(replies[0], None).is_none());
        // No language: no tags at all.
        assert_eq!(fallback(None).tags, Some(vec![]));
    }

    #[tokio::test]
    async fn unavailable_ollama_leaves_snippets_unenriched_and_warns_once() {
        let db = db_with(&["let a = b();", "fn c() {}"]).await;
        let cause = "test: Ollama is not running (unavailable test)";
        let calls = std::sync::atomic::AtomicU32::new(0);
        let stats = pass(&db, &governor(), |_| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { Err(cause.to_string()) }
        })
        .await
        .unwrap();
        assert_eq!(stats.unavailable.as_deref(), Some(cause));
        assert_eq!(stats.enriched, 0);
        assert_eq!(calls.into_inner(), 1, "stops at the first failure");
        assert!(all(&db).await.iter().all(|s| s.enriched_at.is_none()));
        assert!(!warn_once(cause), "the pass already logged this cause");
        // A later pass retries once Ollama answers.
        let ok = r#"{"title":"Call b","description":"d","tags":["rust","calls"]}"#;
        let stats = pass(&db, &governor(), |_| async { Ok(ok.to_string()) })
            .await
            .unwrap();
        assert_eq!(stats.enriched, 2);
    }

    #[test]
    fn refuses_non_loopback_urls() {
        for ok in [
            OLLAMA_CHAT_URL,
            "http://localhost:11434/api/chat",
            "http://[::1]:11434/api/chat",
        ] {
            assert!(OllamaClient::new(ok, "m").is_ok(), "{ok}");
        }
        for bad in [
            "http://10.0.0.5:11434/api/chat",
            "http://example.com/api/chat",
            "http://127.0.0.1.evil.com/api/chat",
            "http://localhost.evil.com/api/chat",
            "https://ollama.com/api/chat",
            "file:///etc/passwd",
        ] {
            assert!(OllamaClient::new(bad, "m").is_err(), "{bad}");
        }
    }

    /// The real client against a local fake Ollama: the reply, a missing
    /// model, and nothing listening.
    #[tokio::test]
    async fn client_reads_replies_and_reports_unavailable_causes() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .and(body_partial_json(json!({"model": "qwen2.5-coder:7b"})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"message": {"content": "{}"}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(json!({"error": "model 'missing' not found"})),
            )
            .mount(&server)
            .await;
        let url = format!("{}/api/chat", server.uri());
        let client = OllamaClient::new(&url, "qwen2.5-coder:7b").unwrap();
        assert_eq!(client.chat(json!({})).await.unwrap(), "{}");
        let missing = OllamaClient::new(&url, "missing").unwrap();
        let cause = missing.chat(json!({})).await.unwrap_err();
        assert!(cause.contains("not found"), "{cause}");
        // A port nothing listens on (wiremock keeps dropped servers pooled).
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let closed = OllamaClient::new(&format!("http://127.0.0.1:{port}/api/chat"), "m").unwrap();
        let cause = closed.chat(json!({})).await.unwrap_err();
        assert!(cause.contains("not running"), "{cause}");
    }
}
