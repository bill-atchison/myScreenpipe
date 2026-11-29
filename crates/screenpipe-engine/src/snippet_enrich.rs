// screenpipe — AI that knows everything you've seen, said, or heard
// https://screenpipe.com

//! Titles, descriptions and tags for saved snippets, from a local Ollama
//! model (`snippetAiModel`, default `qwen2.5-coder:14b`). Runs after each
//! snippet worker pass, at most `MAX_PER_PASS` snippets.
//!
//! Privacy: snippet text never leaves the machine. The only destination is
//! Ollama on a loopback IP (`OLLAMA_URL`); `OllamaClient::new` refuses any
//! other host and any model whose name says "cloud", and the client ignores
//! proxy settings and follows no redirects. Right before each snippet is
//! sent, `/api/show` must confirm the model runs locally: Ollama marks a
//! model it proxies to ollama.com (a `*-cloud` model or an alias built
//! `FROM` one) with `remote_host` / `remote_model`, and an error or
//! unreadable reply counts as remote too. Model output that looks like a
//! secret is never written.
//!
//! CPU: a background CPU permit is taken before each call only to wait for
//! the lane and for a suspension to end; it is dropped before the call
//! (Ollama's CPU is not ours) and the worker then rests at least as long as
//! the call took.
//!
//! When Ollama is not running, times out, fails (5xx), or the model is not
//! pulled or not local, the snippets stay unenriched and enrichment backs off
//! (2^n minutes after n failures in a row, at most an hour); each distinct
//! cause is logged once per process. When only one snippet's request fails
//! (an empty reply, another 4xx), the pass goes on; after `MAX_TRIES` such
//! failures, or timeouts, that snippet gets the fallback so it cannot stall
//! the queue. Until the model has answered any snippet since startup, such
//! failures count as Ollama being unavailable instead, so a model that
//! cannot do the job never writes the fallback to everything.

use crate::snippet_worker::contains_secret;
use anyhow::{bail, Result};
use once_cell::sync::Lazy;
use screenpipe_db::{DatabaseManager, Snippet, SnippetFilter, SnippetUpdate};
use screenpipe_resource::ResourceGovernor;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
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
/// A snippet whose own request fails this often gets the fallback.
const MAX_TRIES: u32 = 3;
const MAX_TRACKED_TRIES: usize = 1_000;
const MAX_SEEN_CAUSES: usize = 64;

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
        Self::with_timeout(base, model, TIMEOUT)
    }

    fn with_timeout(base: &str, model: &str, timeout: Duration) -> Result<Self> {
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
            .timeout(timeout)
            .build()?;
        Ok(Self {
            client,
            chat_url: base.join("api/chat")?,
            show_url: base.join("api/show")?,
            model: model.to_string(),
        })
    }

    /// A successful JSON object reply. Connection errors, 5xx and 404 (model
    /// not pulled) are `Unavailable`, a timeout is `Timeout`; another 4xx or
    /// an odd 2xx reply is about this request (`Content`).
    async fn post(&self, url: &reqwest::Url, body: &Value) -> Result<Value, AskError> {
        let response = self
            .client
            .post(url.clone())
            .json(body)
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() {
                    AskError::Unavailable(format!("Ollama is not running at {OLLAMA_URL}"))
                } else if e.is_timeout() {
                    AskError::Timeout("Ollama timed out".to_string())
                } else {
                    AskError::Unavailable(format!("Ollama request failed: {e}"))
                }
            })?;
        let status = response.status();
        let text = response.text().await.map_err(|e| {
            let cause = format!("Ollama reply cut off ({status}): {e}");
            if e.is_timeout() {
                AskError::Timeout(cause)
            } else {
                AskError::Unavailable(cause)
            }
        })?;
        let reply: Option<Value> = serde_json::from_str(&text).ok();
        if !status.is_success() {
            let error = reply
                .as_ref()
                .and_then(|r| r["error"].as_str())
                .unwrap_or("");
            let cause = format!(
                "Ollama {status} for model {}: {error} (is it pulled? ollama pull {})",
                self.model, self.model
            );
            return Err(
                if status.is_client_error() && status != reqwest::StatusCode::NOT_FOUND {
                    AskError::Content(cause)
                } else {
                    AskError::Unavailable(cause)
                },
            );
        }
        match reply {
            Some(reply) if reply.is_object() => Ok(reply),
            _ => Err(AskError::Content(format!(
                "Ollama sent an unexpected reply ({status})"
            ))),
        }
    }

    /// `Ok` only when Ollama confirms the model runs on this machine.
    pub async fn check_local(&self) -> Result<(), String> {
        let show = self
            .post(&self.show_url, &json!({"model": self.model}))
            .await
            .map_err(AskError::cause)?;
        match remote_marker(&show) {
            Some(marker) => Err(format!(
                "model {} is an Ollama cloud model ({marker}); snippets stay on this machine",
                self.model
            )),
            None => Ok(()),
        }
    }

    /// The model's reply text.
    pub async fn chat(&self, mut body: Value) -> Result<String, AskError> {
        body["model"] = json!(self.model);
        let reply = self.post(&self.chat_url, &body).await?;
        match reply["message"]["content"].as_str() {
            Some(content) if !content.trim().is_empty() => Ok(content.to_string()),
            _ => Err(AskError::Content(format!(
                "Ollama sent an empty reply for model {}",
                self.model
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskError {
    /// Ollama cannot be used right now: stop the pass and back off.
    Unavailable(String),
    /// The request timed out: back off, and count a try for this snippet.
    Timeout(String),
    /// This snippet's request failed: retry it, then give up on it.
    Content(String),
}

impl AskError {
    fn cause(self) -> String {
        match self {
            AskError::Unavailable(cause) | AskError::Timeout(cause) | AskError::Content(cause) => {
                cause
            }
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

/// `true` when `cause` is new. Bounded: causes carry model names and status
/// text, so the set is cleared at `MAX_SEEN_CAUSES`.
fn remember(seen: &mut HashSet<String>, cause: &str) -> bool {
    if seen.len() >= MAX_SEEN_CAUSES && !seen.contains(cause) {
        seen.clear();
    }
    seen.insert(cause.to_string())
}

/// `true` the first time this process sees `cause`.
fn warn_once(cause: &str) -> bool {
    static SEEN: Lazy<Mutex<HashSet<String>>> = Lazy::new(Default::default);
    let first = SEEN
        .lock()
        .map(|mut seen| remember(&mut seen, cause))
        .unwrap_or(true);
    if first {
        warn!("snippets: not enriching snippets: {cause}; will retry");
    }
    first
}

/// Consecutive Ollama failures and when to try again, and the failed tries
/// of each snippet whose own request keeps failing.
#[derive(Debug, Default)]
pub struct Backoff {
    failures: u32,
    until: Option<Instant>,
    tries: HashMap<i64, u32>,
    /// The model has answered a snippet since startup. Never reset within a
    /// process: if the model behind the name changes mid-process, its
    /// Content failures and timeouts count as tries straight away.
    ever_ok: bool,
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

    /// Ollama answered: availability is fine again.
    fn answered(&mut self) {
        self.failures = 0;
        self.until = None;
    }

    /// Count a failed try of snippet `id`; `true` (and forgotten) once it
    /// reaches `MAX_TRIES` and should get the fallback.
    fn try_failed(&mut self, id: i64) -> bool {
        let tries = self.tries.entry(id).or_default();
        *tries += 1;
        if *tries >= MAX_TRIES {
            self.tries.remove(&id);
            true
        } else {
            false
        }
    }
}

fn cut(cause: &str) -> String {
    cause.chars().take(MAX_CAUSE_CHARS).collect()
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

/// Enrich up to `MAX_PER_PASS` unenriched snippets. Before each snippet is
/// sent, `check` must confirm the model is local
/// (`OllamaClient::check_local`); `ask` is the chat call
/// (`OllamaClient::chat`). The database is not held across either.
pub async fn pass<C, CF, A, AF>(
    db: &DatabaseManager,
    governor: &Arc<ResourceGovernor>,
    backoff: &mut Backoff,
    check: C,
    ask: A,
) -> Result<EnrichStats>
where
    C: Fn() -> CF,
    CF: Future<Output = Result<(), String>>,
    A: Fn(Value) -> AF,
    AF: Future<Output = Result<String, AskError>>,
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
        let cause = cut(&cause);
        warn_once(&cause);
        backoff.failed(Instant::now());
        stats.unavailable = Some(cause);
    }
    // ponytail: tries of snippets deleted meanwhile linger; cleared wholesale.
    if backoff.tries.len() > MAX_TRACKED_TRIES {
        backoff.tries.clear();
    }
    // A Content failure counts toward a snippet's fallback only once the
    // model has answered some snippet since startup (this pass included):
    // until then every request failing means the model (or this Ollama)
    // cannot do the job, an availability problem, not a bad snippet.
    let mut content_failed: Vec<(i64, Option<String>)> = Vec::new();
    let mut last_content_cause = String::new();
    let mut give_up: Vec<(i64, Option<String>)> = Vec::new();
    for snippet in snippets {
        // Wait for the lane and for any suspension, then let go: Ollama's
        // CPU is another process's, and other background work may run.
        drop(governor.acquire_background_cpu().await);
        // Checked right before each send: the model can change meanwhile.
        if let Err(cause) = check().await {
            unavailable(&mut stats, backoff, cause);
            break;
        }
        let started = Instant::now();
        let result = ask(request(&snippet)).await;
        let elapsed = started.elapsed();
        let language = snippet.language.as_deref();
        match result {
            Err(AskError::Unavailable(cause)) => {
                unavailable(&mut stats, backoff, cause);
                break;
            }
            Err(AskError::Timeout(cause)) => {
                // Back off, but a snippet that always times out must not
                // stall the queue: it counts a try too, once the model has
                // answered at all (a model too slow for every request, say a
                // cold load past the timeout, must not drain the backlog).
                unavailable(&mut stats, backoff, cause);
                if backoff.ever_ok && backoff.try_failed(snippet.id) {
                    give_up.push((snippet.id, snippet.language.clone()));
                }
                break;
            }
            Ok(reply) => {
                backoff.ever_ok = true;
                backoff.answered();
                backoff.tries.remove(&snippet.id);
                let update = validate(&reply, language).unwrap_or_else(|| {
                    stats.fallback += 1;
                    fallback(language)
                });
                if db.update_snippet(snippet.id, &update).await?.is_some() {
                    stats.enriched += 1;
                }
            }
            Err(AskError::Content(cause)) => {
                let cause = cut(&cause);
                debug!(id = snippet.id, "snippets: enrich failed: {cause}");
                content_failed.push((snippet.id, snippet.language.clone()));
                last_content_cause = cause;
                // Two in a row with nothing working: stop, see below.
                if !backoff.ever_ok && content_failed.len() >= 2 {
                    break;
                }
            }
        }
        // Rest at least as long as the call took: about half the time busy.
        tokio::time::sleep(elapsed.max(MIN_REST)).await;
    }
    if backoff.ever_ok {
        for (id, language) in content_failed {
            if backoff.try_failed(id) {
                give_up.push((id, language));
            }
        }
    } else if !content_failed.is_empty() && stats.unavailable.is_none() {
        unavailable(
            &mut stats,
            backoff,
            format!("every request failed: {last_content_cause}"),
        );
    }
    for (id, language) in give_up {
        stats.fallback += 1;
        if db
            .update_snippet(id, &fallback(language.as_deref()))
            .await?
            .is_some()
        {
            stats.enriched += 1;
        }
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

    async fn never_asked(_: Value) -> Result<String, AskError> {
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
            async move { Err(AskError::Unavailable(long)) }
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

    /// The model turns remote after the first snippet: the check runs right
    /// before each send, so the second snippet is never sent.
    #[tokio::test]
    async fn a_model_that_turns_remote_mid_pass_gets_no_more_snippets() {
        let db = db_with(&["let a = b();", "fn c() {}"]).await;
        let checks = AtomicU32::new(0);
        let sent = Mutex::new(Vec::new());
        let ok = r#"{"title":"Call b","description":"d","tags":["rust","calls"]}"#;
        let mut backoff = Backoff::default();
        let stats = pass(
            &db,
            &governor(),
            &mut backoff,
            || {
                let n = checks.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        Ok(())
                    } else {
                        Err("model m is an Ollama cloud model (remote_host)".to_string())
                    }
                }
            },
            |body: Value| {
                sent.lock()
                    .unwrap()
                    .push(body["messages"][1]["content"].as_str().unwrap().to_string());
                async move { Ok(ok.to_string()) }
            },
        )
        .await
        .unwrap();
        let sent = sent.into_inner().unwrap();
        assert_eq!(sent.len(), 1, "only the snippet checked local is sent");
        assert!(sent[0].contains("fn c() {}"), "newest first");
        assert_eq!(stats.enriched, 1);
        assert!(stats.unavailable.unwrap().contains("cloud"));
        assert_eq!(backoff.failures, 1);
        let older = all(&db)
            .await
            .into_iter()
            .find(|s| s.content == "let a = b();");
        assert!(older.unwrap().enriched_at.is_none());
    }

    /// A snippet whose own request keeps failing does not hold up older ones,
    /// does not back off, and gets the fallback after `MAX_TRIES` passes.
    #[tokio::test]
    async fn a_bad_snippet_does_not_stall_the_queue_and_falls_back_after_three_tries() {
        let db = db_with(&["let a = b();", "fn bad() {}"]).await;
        let ok = r#"{"title":"Call b","description":"d","tags":["rust","calls"]}"#;
        let ask = |body: Value| {
            let bad = body["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("fn bad()");
            async move {
                if bad {
                    Err(AskError::Content("Ollama sent an empty reply".to_string()))
                } else {
                    Ok(ok.to_string())
                }
            }
        };
        let mut backoff = Backoff::default();
        let find = |snippets: Vec<Snippet>, content: &str| {
            snippets.into_iter().find(|s| s.content == content).unwrap()
        };
        let bad_id = find(all(&db).await, "fn bad() {}").id;
        for try_no in 1..MAX_TRIES {
            let stats = pass(&db, &governor(), &mut backoff, local, ask)
                .await
                .unwrap();
            assert_eq!(stats.unavailable, None);
            assert!(find(all(&db).await, "fn bad() {}").enriched_at.is_none());
            assert_eq!(backoff.tries.get(&bad_id), Some(&try_no));
            assert_eq!((backoff.failures, backoff.until), (0, None), "no backoff");
        }
        let older = find(all(&db).await, "let a = b();");
        assert_eq!(older.title.as_deref(), Some("Call b"), "not held up");
        let stats = pass(&db, &governor(), &mut backoff, local, ask)
            .await
            .unwrap();
        assert_eq!((stats.enriched, stats.fallback), (1, 1));
        let bad = find(all(&db).await, "fn bad() {}");
        assert_eq!(bad.title.as_deref(), Some("Snippet"));
        assert_eq!(bad.tags, ["rust"]);
        assert!(backoff.tries.is_empty());
    }

    /// A model that fails every request (an embedding model, an Ollama that
    /// rejects the body) is unavailable: it backs off after two failures in a
    /// row and never writes the fallback, however many passes run.
    #[tokio::test]
    async fn a_model_that_fails_every_request_never_writes_the_fallback() {
        let db = db_with(&["let a = 1;", "let b = 2;", "let c = 3;"]).await;
        let calls = AtomicU32::new(0);
        let mut backoff = Backoff::default();
        for n in 1..=MAX_TRIES + 2 {
            backoff.until = None;
            let stats = pass(&db, &governor(), &mut backoff, local, |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(AskError::Content("Ollama 400: bad request".to_string())) }
            })
            .await
            .unwrap();
            assert!(stats.unavailable.unwrap().contains("every request failed"));
            assert_eq!((stats.enriched, stats.fallback), (0, 0));
            assert_eq!(backoff.failures, n, "backs off");
            assert!(backoff.tries.is_empty(), "no tries counted");
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2 * (MAX_TRIES + 2),
            "stops after two failures in a row"
        );
        assert!(all(&db).await.iter().all(|s| s.enriched_at.is_none()));
    }

    /// Once the model has answered, a snippet that always times out backs off
    /// each time and still gets the fallback after `MAX_TRIES`, so it cannot
    /// stall the queue.
    #[tokio::test]
    async fn a_snippet_that_always_times_out_falls_back_after_three_tries() {
        let db = db_with(&["let slow = 1;"]).await;
        let mut backoff = Backoff {
            ever_ok: true,
            ..Default::default()
        };
        for n in 1..=MAX_TRIES {
            backoff.until = None;
            let stats = pass(&db, &governor(), &mut backoff, local, |_| async {
                Err(AskError::Timeout("Ollama timed out".to_string()))
            })
            .await
            .unwrap();
            assert_eq!(stats.unavailable.as_deref(), Some("Ollama timed out"));
            assert_eq!(backoff.failures, n, "backs off");
            let s = &all(&db).await[0];
            if n < MAX_TRIES {
                assert!(s.enriched_at.is_none());
            } else {
                assert_eq!(s.title.as_deref(), Some("Snippet"));
                assert_eq!(s.tags, ["rust"]);
                assert_eq!((stats.enriched, stats.fallback), (1, 1));
            }
        }
    }

    /// Before the model has ever answered (a cold load slower than the
    /// timeout on every retry), timeouts back off but never write the
    /// fallback.
    #[tokio::test]
    async fn timeouts_before_any_answer_never_write_the_fallback() {
        let db = db_with(&["let a = 1;", "let b = 2;"]).await;
        let mut backoff = Backoff::default();
        for n in 1..=MAX_TRIES + 2 {
            backoff.until = None;
            let stats = pass(&db, &governor(), &mut backoff, local, |_| async {
                Err(AskError::Timeout("Ollama timed out".to_string()))
            })
            .await
            .unwrap();
            assert_eq!(backoff.failures, n, "backs off");
            assert_eq!((stats.enriched, stats.fallback), (0, 0));
            assert!(backoff.tries.is_empty(), "no tries counted");
        }
        assert!(all(&db).await.iter().all(|s| s.enriched_at.is_none()));
    }

    #[test]
    fn remembered_causes_are_capped() {
        let mut seen = HashSet::new();
        assert!(remember(&mut seen, "a"));
        assert!(!remember(&mut seen, "a"));
        for i in 1..MAX_SEEN_CAUSES {
            remember(&mut seen, &i.to_string());
        }
        assert_eq!(seen.len(), MAX_SEEN_CAUSES);
        assert!(!remember(&mut seen, "a"), "a known cause does not clear");
        assert!(remember(&mut seen, "new"));
        assert_eq!(seen.len(), 1, "cleared at the cap");
        assert!(remember(&mut seen, "a"), "forgotten, so logged again");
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

    /// The real client against a local fake Ollama. Availability failures
    /// (missing model, 5xx, nothing listening) are told apart from failures
    /// of one request (empty reply, another 4xx).
    #[tokio::test]
    async fn client_reads_replies_and_classifies_failures() {
        use wiremock::matchers::{body_partial_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        for (model, reply) in [
            (
                "qwen2.5-coder:14b",
                ResponseTemplate::new(200).set_body_json(json!({"message": {"content": "{}"}})),
            ),
            (
                "empty",
                ResponseTemplate::new(200).set_body_json(json!({"message": {"content": ""}})),
            ),
            (
                "missing",
                ResponseTemplate::new(404)
                    .set_body_json(json!({"error": "model 'missing' not found"})),
            ),
            (
                "toolong",
                ResponseTemplate::new(400).set_body_json(json!({"error": "input too long"})),
            ),
            (
                "broken",
                ResponseTemplate::new(500).set_body_json(json!({"error": "runner crashed"})),
            ),
            (
                "slow",
                ResponseTemplate::new(200)
                    .set_body_json(json!({"message": {"content": "{}"}}))
                    .set_delay(Duration::from_secs(5)),
            ),
        ] {
            Mock::given(method("POST"))
                .and(path("/api/chat"))
                .and(body_partial_json(json!({"model": model})))
                .respond_with(reply)
                .mount(&server)
                .await;
        }
        let chat = |model: &str| {
            let client = OllamaClient::new(&server.uri(), model).unwrap();
            async move { client.chat(json!({})).await }
        };
        assert_eq!(chat("qwen2.5-coder:14b").await.unwrap(), "{}");
        let content = |e: AskError| match e {
            AskError::Content(cause) => cause,
            other => panic!("expected a content failure, got {other:?}"),
        };
        let unavailable = |e: AskError| match e {
            AskError::Unavailable(cause) => cause,
            other => panic!("expected unavailable, got {other:?}"),
        };
        assert!(content(chat("empty").await.unwrap_err()).contains("empty reply"));
        assert!(content(chat("toolong").await.unwrap_err()).contains("too long"));
        assert!(unavailable(chat("missing").await.unwrap_err()).contains("not found"));
        assert!(unavailable(chat("broken").await.unwrap_err()).contains("500"));
        let slow =
            OllamaClient::with_timeout(&server.uri(), "slow", Duration::from_millis(200)).unwrap();
        assert!(
            matches!(slow.chat(json!({})).await, Err(AskError::Timeout(_))),
            "a timeout is its own class"
        );
        // A port nothing listens on (wiremock keeps dropped servers pooled).
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let closed = OllamaClient::new(&format!("http://127.0.0.1:{port}"), "m").unwrap();
        let cause = unavailable(closed.chat(json!({})).await.unwrap_err());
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
