// screenpipe — AI that knows everything you've seen, said, or heard
// https://screenpipe.com

//! Fork rule: audio is transcribed on this device only (PERSONAL.md, "Audio
//! transcription stays local"). Enforced in every build of the fork, like the
//! pipe guard, because a build-time flag is easy to forget and a forgotten flag
//! here means recordings leave the machine.
//!
//! Remote engines (Screenpipe Cloud, Deepgram, an OpenAI-compatible endpoint off
//! loopback) become local Whisper; remote live meeting providers become the
//! selected engine. Recording never stops for this: if the Whisper model is not
//! on disk yet, the engine factory returns `Disabled`, chunks stay on disk
//! untranscribed, and reconciliation transcribes them once the model is there.

use std::sync::{Arc, Once};

use tracing::{debug, warn};
use url::{Host, Url};

use crate::core::engine::AudioTranscriptionEngine;
use crate::meeting_streaming::{MeetingStreamingConfig, MeetingStreamingProvider};

/// The local engine a refused engine is replaced with.
pub const LOCAL_FALLBACK_ENGINE: AudioTranscriptionEngine =
    AudioTranscriptionEngine::WhisperLargeV3TurboQuantized;

/// Why `engine` would send audio off this device, or `None` if it stays local.
/// `openai_endpoint` is the configured OpenAI-compatible endpoint; `None` means
/// the default (`DEFAULT_OPENAI_COMPATIBLE_ENDPOINT`, loopback).
pub fn remote_engine_reason(
    engine: &AudioTranscriptionEngine,
    openai_endpoint: Option<&str>,
) -> Option<String> {
    match engine {
        // Also covers "screenpipe-cloud", which parses to Deepgram.
        AudioTranscriptionEngine::Deepgram => {
            Some("Screenpipe Cloud / Deepgram is a cloud service".to_string())
        }
        AudioTranscriptionEngine::OpenAICompatible => {
            let endpoint = openai_endpoint.unwrap_or(crate::DEFAULT_OPENAI_COMPATIBLE_ENDPOINT);
            (!is_loopback_url(endpoint)).then(|| {
                format!(
                    "OpenAI-compatible endpoint {endpoint:?} is not on 127.0.0.1, ::1 or localhost"
                )
            })
        }
        _ => None,
    }
}

/// `engine`, or the local fallback if `engine` is remote. Warns once per process.
pub fn local_only_engine(
    engine: Arc<AudioTranscriptionEngine>,
    openai_endpoint: Option<&str>,
) -> Arc<AudioTranscriptionEngine> {
    let Some(reason) = remote_engine_reason(&engine, openai_endpoint) else {
        return engine;
    };
    static WARNED: Once = Once::new();
    let msg = format!(
        "local-only transcription: refusing audio engine {engine} ({reason}); using {LOCAL_FALLBACK_ENGINE} instead (PERSONAL.md)"
    );
    warn_once(&WARNED, &msg);
    Arc::new(LOCAL_FALLBACK_ENGINE)
}

/// `config`, with a cloud live meeting provider replaced by the selected engine.
/// The selected engine is local after `local_only_engine`, and when it cannot
/// stream (transcription disabled) the controller already turns live notes off
/// with a readiness error while background recording continues.
pub fn local_only_meeting_config(config: MeetingStreamingConfig) -> MeetingStreamingConfig {
    if !matches!(
        config.provider,
        MeetingStreamingProvider::ScreenpipeCloud | MeetingStreamingProvider::DeepgramLive
    ) {
        return config;
    }
    static WARNED: Once = Once::new();
    let msg = format!(
        "local-only transcription: refusing live meeting provider {} (cloud); using selected-engine instead (PERSONAL.md)",
        config.provider.as_str()
    );
    warn_once(&WARNED, &msg);
    let mut config = config.with_provider(MeetingStreamingProvider::SelectedEngine);
    // Drop cloud credentials so nothing downstream can reuse them.
    config.auth_token = None;
    config
}

fn warn_once(once: &Once, msg: &str) {
    let mut first = false;
    once.call_once(|| first = true);
    if first {
        warn!("{msg}");
    } else {
        debug!("{msg}");
    }
}

fn is_loopback_url(endpoint: &str) -> bool {
    match Url::parse(endpoint.trim())
        .ok()
        .as_ref()
        .and_then(Url::host)
    {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_engines_fall_back_to_local_whisper() {
        for name in ["screenpipe-cloud", "deepgram"] {
            let engine: AudioTranscriptionEngine = name.parse().unwrap();
            assert_eq!(
                *local_only_engine(Arc::new(engine), None),
                AudioTranscriptionEngine::WhisperLargeV3TurboQuantized,
                "{name}"
            );
        }
    }

    #[test]
    fn openai_compatible_is_allowed_only_on_loopback() {
        let oc = || Arc::new(AudioTranscriptionEngine::OpenAICompatible);
        for local in [
            None,
            Some("http://127.0.0.1:8080"),
            Some("http://localhost:8080/v1/audio/transcriptions"),
            Some("http://[::1]:9000"),
        ] {
            assert_eq!(
                *local_only_engine(oc(), local),
                AudioTranscriptionEngine::OpenAICompatible,
                "{local:?}"
            );
        }
        for remote in [
            "https://api.openai.com/v1",
            "http://192.168.1.5:8080",
            "http://localhost.example.com",
            "not a url",
            "",
        ] {
            assert_eq!(
                *local_only_engine(oc(), Some(remote)),
                LOCAL_FALLBACK_ENGINE,
                "{remote:?}"
            );
        }
    }

    #[test]
    fn local_engines_pass_through() {
        for engine in [
            AudioTranscriptionEngine::WhisperLargeV3TurboQuantized,
            AudioTranscriptionEngine::WhisperTiny,
            AudioTranscriptionEngine::Parakeet,
            AudioTranscriptionEngine::Qwen3Asr,
            AudioTranscriptionEngine::Disabled,
        ] {
            assert_eq!(*local_only_engine(Arc::new(engine.clone()), None), engine);
        }
    }

    #[test]
    fn cloud_meeting_providers_fall_back_to_selected_engine() {
        for provider in ["screenpipe-cloud", "deepgram-live"] {
            let config = MeetingStreamingConfig::from_settings(
                true,
                provider,
                Some("cloud-token".to_string()),
                Some("dg-key".to_string()),
                None,
                None,
            );
            let local = local_only_meeting_config(config);
            assert_eq!(
                local.provider,
                MeetingStreamingProvider::SelectedEngine,
                "{provider}"
            );
            assert!(local.auth_token.is_none() && local.api_key.is_none());
            assert!(local.endpoint.is_empty());
        }
        for provider in ["selected-engine", "disabled"] {
            let config =
                MeetingStreamingConfig::from_settings(true, provider, None, None, None, None);
            assert_eq!(local_only_meeting_config(config.clone()), config);
        }
    }

    /// Counts WARN and DEBUG events on the current thread.
    #[derive(Clone, Default)]
    struct LevelCount(Arc<std::sync::Mutex<(usize, usize)>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LevelCount {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut count = self.0.lock().unwrap();
            match *event.metadata().level() {
                tracing::Level::WARN => count.0 += 1,
                tracing::Level::DEBUG => count.1 += 1,
                _ => {}
            }
        }
    }

    // The warned-once flags are per process and other tests may trip them
    // first, so this only checks that repeats never warn again: at most one
    // warning per kind, every other refusal at debug.
    #[test]
    fn repeated_refusals_warn_at_most_once_per_kind() {
        use tracing_subscriber::layer::SubscriberExt;
        let count = LevelCount::default();
        let subscriber = tracing_subscriber::registry().with(count.clone());
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..3 {
                local_only_engine(Arc::new(AudioTranscriptionEngine::Deepgram), None);
                local_only_meeting_config(MeetingStreamingConfig::from_settings(
                    true,
                    "screenpipe-cloud",
                    None,
                    None,
                    None,
                    None,
                ));
            }
        });
        let (warns, debugs) = *count.0.lock().unwrap();
        assert!(warns <= 2, "{warns} warnings for 6 refusals of 2 kinds");
        assert_eq!(warns + debugs, 6);
    }

    // Loads the real Whisper model, so it only runs where the model is cached.
    #[tokio::test]
    async fn public_stt_never_calls_deepgram() {
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        if crate::transcription::whisper::model::get_cached_whisper_model_path(
            &LOCAL_FALLBACK_ENGINE,
        )
        .is_none()
        {
            eprintln!("skipping: {LOCAL_FALLBACK_ENGINE} is not in the HF cache");
            return;
        }
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": {"channels": [{"alternatives": [{"transcript": "sent to cloud"}]}]}
            })))
            .expect(0)
            .mount(&server)
            .await;
        let whisper = crate::TranscriptionEngine::new(
            Arc::new(LOCAL_FALLBACK_ENGINE),
            None,
            None,
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("whisper engine");
        let mut state = whisper
            .whisper_context()
            .expect("whisper context")
            .create_state()
            .expect("whisper state");
        // Loud enough to pass Deepgram's silence skip.
        let audio: Vec<f32> = (0..16_000).map(|n| (n as f32 * 0.05).sin() * 0.2).collect();

        let text = crate::stt(
            &audio,
            16_000,
            "test",
            Arc::new(AudioTranscriptionEngine::Deepgram),
            Some(
                crate::transcription::deepgram::DeepgramTranscriptionConfig {
                    endpoint: format!("{}/v1/listen", server.uri()),
                    auth_token: "test".into(),
                    auth_header_prefix: "Bearer",
                },
            ),
            None,
            vec![screenpipe_core::Language::English],
            &mut state,
            &[],
            None,
        )
        .await
        .unwrap_or_default();

        assert_ne!(text, "sent to cloud");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn audio_manager_options_record_locally_with_cloud_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut builder = crate::audio_manager::AudioManagerBuilder::new()
            .is_disabled(true) // no device enumeration
            .output_path(dir.path().to_path_buf())
            // No Deepgram credentials: upstream would refuse to build at all.
            .transcription_engine(AudioTranscriptionEngine::Deepgram)
            .meeting_streaming(MeetingStreamingConfig::from_settings(
                true,
                "screenpipe-cloud",
                Some("cloud-token".to_string()),
                None,
                None,
                None,
            ));

        let options = builder.build_options().await.expect("options build");

        assert_eq!(*options.transcription_engine, LOCAL_FALLBACK_ENGINE);
        assert_eq!(
            options.meeting_streaming.provider,
            MeetingStreamingProvider::SelectedEngine
        );
    }

    // Loads the real Whisper model, so it only runs where the model is cached
    // (never starts a download).
    #[tokio::test]
    async fn engine_factory_never_builds_a_cloud_engine() {
        if crate::transcription::whisper::model::get_cached_whisper_model_path(
            &LOCAL_FALLBACK_ENGINE,
        )
        .is_none()
        {
            eprintln!("skipping: {LOCAL_FALLBACK_ENGINE} is not in the HF cache");
            return;
        }
        let engine = crate::TranscriptionEngine::new(
            Arc::new(AudioTranscriptionEngine::Deepgram),
            Some(
                crate::transcription::deepgram::DeepgramTranscriptionConfig::screenpipe_cloud(
                    "cloud-token".to_string(),
                ),
            ),
            None,
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("engine");
        assert_eq!(engine.config(), LOCAL_FALLBACK_ENGINE);
    }
}
