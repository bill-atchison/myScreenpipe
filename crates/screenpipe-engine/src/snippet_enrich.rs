// screenpipe — AI that knows everything you've seen, said, or heard
// https://screenpipe.com

//! Titles, descriptions and tags for saved snippets, from a local Ollama
//! model (`snippetAiModel`, default `qwen2.5-coder:14b`). Runs after each
//! snippet worker pass, at most `MAX_PER_PASS` snippets.
//!
//! Privacy: snippet text never leaves the machine. The only destination is
//! Ollama on a loopback IP (`OLLAMA_URL`); `OllamaClient::new` refuses any
//! other host and any model whose name says "cloud", and the client ignores
//! proxy settings and follows no redirects. Before each pass `/api/show` must
//! confirm the model runs locally: Ollama marks a model it proxies to
//! ollama.com (a `*-cloud` model or an alias built `FROM` one) with
//! `remote_host` / `remote_model`, and an error or unreadable reply counts
//! as remote too. Model output that looks like a secret is never written.
//!
//! CPU: a background CPU permit is taken before each call only to wait for
//! the lane and for a suspension to end; it is dropped before the call
//! (Ollama's CPU is not ours) and the worker then rests at least as long as
//! the call took.
//!
//! When Ollama is not running, the model is not pulled or not local, or a
//! reply is empty, the snippets stay unenriched and enrichment backs off
//! (2^n minutes after n failures in a row, at most an hour); each distinct
//! cause is logged once per process.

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

pub const OLLAMA_URL: &str = "http://127.0.0.1:11434";
const MAX_PER_PASS: i64 = 10;
const CONTENT_CHARS: usize = 4_000;
const TIMEOUT: Duration = Duration::from_secs(60);
const MAX_TITLE: usize = 60;
const MAX_DESCRIPTION: usize = 200;
const MAX_TAGS: usize = 5;
const MAX_TAG_CHARS: usize = 40;
const MAX_CAUSE_CHARS: usize = 200;
const MIN_REST: Duration = Duration::from_millis(50);
const MAX_BACKOFF: Duration = Duration::from_secs(60 * 60);

const SYSTEM: &str = "You label code snippets a developer copied. Reply with JSON only: \
{\"title\": string, \"description\": string, \"tags\": [string]}. \
title: what the code does, under 60 characters. \
description: one plain sentence on what it does and when to reuse it. \
tags: 2 to 5 short lowercase tags: the language or tool, the topic, and project:<name> \
only when the window title or path names one of dtpos, canopy, myscreenpipe, multiterminal. \
Never copy secrets, tokens, passwords or keys into any field.";

/// Only loopback IP literals: snippet text must not leave the machine, and a
/// host name could resolve anywhere.
pub fn loopback_url(url: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url)?;
    let host = parsed.host_str().unwrap_or("");
    let ip = host.trim_start_matches('[').trim_end_matches(']');
    let loopback = ip.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if parsed.scheme() != "http" || !loopback {
        bail!("snippet enrichment only calls Ollama on a loopback IP, refusing {url}");
    }
    Ok(parsed)
}

/// Why `/api/show` says the model does not run on this machine.
fn remote_marker(show: &Value) -> Option<String> {
    for key in ["remote_host", "remote_model"] {
        match &show[key] {
            Value::Null => {}
            Value::String(s) if s.is_empty() => {}
            value => return Some(format!("{key} {value}")),
        }
    }
    let parent = show["details"]["parent_model"].as_str().unwrap_or("");
    parent
        .to_lowercase()
        .contains("cloud")
        .then(|| format!("parent_model {parent}"))
}

pub struct OllamaClient {
    client: reqwest::Client,
    chat_url: reqwest::Url,
    show_url: reqwest::Url,
    model: String,
}

impl OllamaClient {
    /// `base` is Ollama's root, e.g. `OLLAMA_URL`.
    pub fn new(base: &str, model: &str) -> Result<Self> {
        let base = loopback_url(base)?;
        let model = model.trim();
        if model.is_empty() {
            bail!("snippetAiModel is empty");
        }
        if model.to_lowercase().contains("cloud") {
            bail!("{model} looks like an Ollama cloud model; snippets stay on this machine");
        }
        let client = reqwest::Client::builder()
            // A proxy or a redirect would send the snippet somewhere else.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIMEOUT)
            .build()?;
        Ok(Self {
            client,
            chat_url: base.join("api/chat")?,
            show_url: base.join("api/show")?,
            model: model.to_string(),
        })
    }

    /// A successful JSON object reply, or `Err(cause)`.
    async fn post(&self, url: &reqwest::Url, body: &Value) -> Result<Value, String> {
        let response = self
            .client
            .post(url.clone())
            .json(body)
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() {
                    format!("Ollama is not running at {OLLAMA_URL}")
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
                "Ollama {status} for model {}: {error} (is it pulled? ollama pull {})",
                self.model, self.model
            ));
        }
        if !reply.is_object() {
            return Err(format!("Ollama sent an unexpected reply ({status})"));
        }
        Ok(reply)
    }

    /// `Ok` only when Ollama confirms the model runs on this machine.
    pub async fn check_local(&self) -> Result<(), String> {
        let show = self
            .post(&self.show_url, &json!({"model": self.model}))
            .await?;
        match remote_marker(&show) {
            Some(marker) => Err(format!(
                "model {} is an Ollama cloud model ({marker}); snippets stay on this machine",
                self.model
            )),
            None => Ok(()),
        }
    }

    /// The model's reply text, or `Err(cause)` when Ollama cannot answer.
    pub async fn chat(&self, mut body: Value) -> Result<String, String> {
        body["model"] = json!(self.model);
        let reply = self.post(&self.chat_url, &body).await?;
        match reply["message"]["content"].as_str() {
            Some(content) if !content.trim().is_empty() => Ok(content.to_string()),
            _ => Err(format!(
                "Ollama sent an empty reply for model {}",
                self.model
            )),
        }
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

/// Consecutive Ollama failures and when to try again.
#[derive(Debug, Default)]
pub struct Backoff {
    failures: u32,
    until: Option<Instant>,
}

/// 2^n minutes after n failures in a row, at most an hour.
fn backoff_delay(failures: u32) -> Duration {
    (Duration::from_secs(60) * 2u32.pow(failures.min(6))).min(MAX_BACKOFF)
}

impl Backoff {
    fn failed(&mut self, now: Instant) {
        self.failures += 1;
        self.until = Some(now + backoff_delay(self.failures));
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EnrichStats {
    pub enriched: u64,
    /// Written with the fallback title (invalid or secret-shaped output).
    pub fallback: u64,
    /// Why Ollama could not be used; the rest wait for a later pass.
    pub unavailable: Option<String>,
    /// Skipped: backing off after failures.
    pub backing_off: bool,
}

/// Enrich up to `MAX_PER_PASS` unenriched snippets. `check` must confirm the
/// model is local (`OllamaClient::check_local`) and `ask` is the chat call
/// (`OllamaClient::chat`). The database is not held across either.
pub async fn pass<C, CF, A, AF>(
    db: &DatabaseManager,
    governor: &Arc<ResourceGovernor>,
    backoff: &mut Backoff,
    check: C,
    ask: A,
) -> Result<EnrichStats>
where
    C: FnOnce() -> CF,
    CF: Future<Output = Result<(), String>>,
    A: Fn(Value) -> AF,
    AF: Future<Output = Result<String, String>>,
{
    let mut stats = EnrichStats::default();
    if backoff.until.is_some_and(|until| Instant::now() < until) {
        stats.backing_off = true;
        return Ok(stats);
    }
    let snippets = db
        .list_snippets(&SnippetFilter {
            unenriched: true,
            limit: MAX_PER_PASS,
            ..Default::default()
        })
        .await?;
    if snippets.is_empty() {
        return Ok(stats);
    }
    fn unavailable(stats: &mut EnrichStats, backoff: &mut Backoff, cause: String) {
        let cause: String = cause.chars().take(MAX_CAUSE_CHARS).collect();
        warn_once(&cause);
        backoff.failed(Instant::now());
        stats.unavailable = Some(cause);
    }
    if let Err(cause) = check().await {
        unavailable(&mut stats, backoff, cause);
        return Ok(stats);
    }
    for snippet in snippets {
        // Wait for the lane and for any suspension, then let go: Ollama's
        // CPU is another process's, and other background work may run.
        drop(governor.acquire_background_cpu().await);
        let started = Instant::now();
        let reply = match ask(request(&snippet)).await {
            Ok(reply) => reply,
            Err(cause) => {
                unavailable(&mut stats, backoff, cause);
                break;
            }
        };
        let elapsed = started.elapsed();
        *backoff = Backoff::default();
        let language = snippet.language.as_deref();
        let update = validate(&reply, language).unwrap_or_else(|| {
            stats.fallback += 1;
            fallback(language)
        });
        if db.update_snippet(snippet.id, &update).await?.is_some() {
            stats.enriched += 1;
        }
        // Rest at least as long as the call took: about half the time busy.
        tokio::time::sleep(elapsed.max(MIN_REST)).await;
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
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    fn governor() -> Arc<ResourceGovernor> {
        ResourceGovernor::new(Default::default())
    }

    async fn local() -> Result<(), String> {
        Ok(())
    }

    async fn never_checked() -> Result<(), String> {
        panic!("checked while backing off")
    }

    async fn never_asked(_: Value) -> Result<String, String> {
        panic!("asked a model not confirmed local")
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
        let stats = pass(
            &db,
            &governor(),
            &mut Backoff::default(),
            local,
            |body: Value| {
                // The request names the snippet's code and context.
                let user = body["messages"][1]["content"].as_str().unwrap().to_string();
                assert!(user.contains("let a = b();") && user.contains("myScreenpipe"));
                assert_eq!(body["stream"], false);
                let reply = reply.clone();
                async move { Ok(reply) }
            },
        )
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
        let stats = pass(
            &db,
            &governor(),
            &mut Backoff::default(),
            local,
            |_| async { Ok("Sure! Here is a title: Call b".to_string()) },
        )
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
        let next = AtomicUsize::new(0);
        let stats = pass(&db, &governor(), &mut Backoff::default(), local, |_| {
            let reply = replies[next.fetch_add(1, Ordering::SeqCst)].to_string();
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
    async fn unavailable_ollama_leaves_snippets_unenriched_warns_once_and_backs_off() {
        let db = db_with(&["let a = b();", "fn c() {}"]).await;
        let long = format!("test: Ollama is not running {}", "x".repeat(500));
        let cause: String = long.chars().take(MAX_CAUSE_CHARS).collect();
        let calls = AtomicU32::new(0);
        let mut backoff = Backoff::default();
        let stats = pass(&db, &governor(), &mut backoff, local, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            let long = long.clone();
            async move { Err(long) }
        })
        .await
        .unwrap();
        assert_eq!(stats.unavailable.as_deref(), Some(cause.as_str()), "cut");
        assert_eq!(stats.enriched, 0);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "stops at the first failure"
        );
        assert!(all(&db).await.iter().all(|s| s.enriched_at.is_none()));
        assert!(!warn_once(&cause), "the pass already logged this cause");
        assert_eq!(backoff.failures, 1);

        // Backing off: the next pass calls nothing.
        let ok = r#"{"title":"Call b","description":"d","tags":["rust","calls"]}"#;
        let stats = pass(&db, &governor(), &mut backoff, never_checked, never_asked)
            .await
            .unwrap();
        assert!(stats.backing_off);
        assert_eq!(stats.enriched, 0);

        // Once the wait is over, a success resets the backoff.
        backoff.until = Some(Instant::now());
        let stats = pass(&db, &governor(), &mut backoff, local, |_| async {
            Ok(ok.to_string())
        })
        .await
        .unwrap();
        assert_eq!(stats.enriched, 2);
        assert_eq!((backoff.failures, backoff.until), (0, None));
    }

    #[test]
    fn backoff_doubles_from_two_minutes_up_to_an_hour() {
        let minutes = |n| backoff_delay(n).as_secs() / 60;
        assert_eq!(
            [1, 2, 3, 4, 5, 6, 7, 30].map(minutes),
            [2, 4, 8, 16, 32, 60, 60, 60]
        );
    }

    #[tokio::test]
    async fn a_model_not_confirmed_local_is_never_asked() {
        let db = db_with(&["let a = b();"]).await;
        let mut backoff = Backoff::default();
        let stats = pass(
            &db,
            &governor(),
            &mut backoff,
            || async { Err("model m is an Ollama cloud model".to_string()) },
            never_asked,
        )
        .await
        .unwrap();
        assert!(stats.unavailable.unwrap().contains("cloud"));
        assert_eq!(backoff.failures, 1);
        assert!(all(&db).await[0].enriched_at.is_none());
    }

    #[test]
    fn refuses_non_loopback_urls_and_empty_or_cloud_models() {
        for ok in [OLLAMA_URL, "http://127.0.0.2:11434", "http://[::1]:11434"] {
            assert!(OllamaClient::new(ok, "m").is_ok(), "{ok}");
        }
        for bad in [
            "http://localhost:11434",
            "http://10.0.0.5:11434",
            "http://example.com",
            "http://127.0.0.1.evil.com",
            "https://127.0.0.1:11434",
            "https://ollama.com",
            "file:///etc/passwd",
        ] {
            assert!(OllamaClient::new(bad, "m").is_err(), "{bad}");
        }
        for model in ["", "  ", "gpt-oss:120b-cloud", "MyCloudAlias"] {
            assert!(OllamaClient::new(OLLAMA_URL, model).is_err(), "{model:?}");
        }
    }

    /// The real client against a local fake Ollama: the reply, an empty
    /// reply, a missing model, and nothing listening.
    #[tokio::test]
    async fn client_reads_replies_and_reports_unavailable_causes() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .and(body_partial_json(json!({"model": "qwen2.5-coder:14b"})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"message": {"content": "{}"}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/chat"))
            .and(body_partial_json(json!({"model": "empty"})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"message": {"content": ""}})),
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
        let client = OllamaClient::new(&server.uri(), "qwen2.5-coder:14b").unwrap();
        assert_eq!(client.chat(json!({})).await.unwrap(), "{}");
        let empty = OllamaClient::new(&server.uri(), "empty").unwrap();
        let cause = empty.chat(json!({})).await.unwrap_err();
        assert!(cause.contains("empty reply"), "{cause}");
        let missing = OllamaClient::new(&server.uri(), "missing").unwrap();
        let cause = missing.chat(json!({})).await.unwrap_err();
        assert!(cause.contains("not found"), "{cause}");
        // A port nothing listens on (wiremock keeps dropped servers pooled).
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let closed = OllamaClient::new(&format!("http://127.0.0.1:{port}"), "m").unwrap();
        let cause = closed.chat(json!({})).await.unwrap_err();
        assert!(cause.contains("not running"), "{cause}");
    }

    /// `/api/show` as Ollama 0.40 returns it: a local model has no
    /// `remote_host` / `remote_model`; a cloud model or an alias of one does.
    /// Errors and odd replies fail closed.
    #[tokio::test]
    async fn check_local_refuses_cloud_models_and_fails_closed() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let show = |model: &str, reply: ResponseTemplate| {
            Mock::given(method("POST"))
                .and(path("/api/show"))
                .and(body_partial_json(json!({"model": model})))
                .respond_with(reply)
        };
        let local_reply = json!({
            "details": {"parent_model": "", "format": "gguf", "family": "llama"},
            "capabilities": ["completion", "tools"],
            "modified_at": "2025-07-27T12:10:38.76322394-04:00",
        });
        let remote_reply = json!({
            "details": {"parent_model": "", "format": "", "family": ""},
            "remote_host": "https://ollama.com:443",
            "remote_model": "gpt-oss:120b",
        });
        let alias_reply = json!({"details": {"parent_model": "gpt-oss:120b-cloud"}});
        for (model, reply) in [
            (
                "local",
                ResponseTemplate::new(200).set_body_json(local_reply),
            ),
            (
                "remote",
                ResponseTemplate::new(200).set_body_json(remote_reply),
            ),
            (
                "alias",
                ResponseTemplate::new(200).set_body_json(alias_reply),
            ),
            (
                "missing",
                ResponseTemplate::new(404).set_body_json(json!({"error": "not found"})),
            ),
            (
                "garbled",
                ResponseTemplate::new(200).set_body_string("<html>"),
            ),
            ("list", ResponseTemplate::new(200).set_body_json(json!([]))),
        ] {
            show(model, reply).mount(&server).await;
        }
        let check = |model: &str| {
            let client = OllamaClient::new(&server.uri(), model).unwrap();
            async move { client.check_local().await }
        };
        assert_eq!(check("local").await, Ok(()));
        for model in ["remote", "alias"] {
            let cause = check(model).await.unwrap_err();
            assert!(cause.contains("cloud model"), "{model}: {cause}");
        }
        for model in ["missing", "garbled", "list"] {
            assert!(check(model).await.is_err(), "{model} fails closed");
        }
    }

    /// A redirect is not followed: the snippet would go to another server.
    #[tokio::test]
    async fn redirects_are_not_followed() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let elsewhere = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"message": {"content": "{}"}})),
            )
            .expect(0)
            .mount(&elsewhere)
            .await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/api/chat", elsewhere.uri())),
            )
            .mount(&server)
            .await;
        let client = OllamaClient::new(&server.uri(), "m").unwrap();
        assert!(client.chat(json!({})).await.is_err());
        elsewhere.verify().await;
    }
}
