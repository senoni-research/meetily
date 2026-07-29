// audio/transcription/wlk_stream.rs
//
// Bridges Meetily's audio pipeline to a local WhisperLiveKit server.
//
// The mixed 48 kHz stream is the tap point rather than the VAD speech segments:
// WhisperLiveKit runs its own VAD and closes a transcript line when it hears
// silence, so handing it pre-trimmed speech would remove exactly the silence it
// needs. Audio is resampled to 16 kHz mono in memory and streamed straight out;
// nothing is written to disk.

use log::{error, info, warn};
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use std::sync::atomic::{AtomicU64, Ordering};
use tauri::{AppHandle, Emitter, Runtime};
use tokio::sync::mpsc;

use super::whisper_livekit::{AsrEvent, Segment, SegmentEvent, WhisperLiveKitSession};
use super::worker::TranscriptUpdate;
use crate::audio::AudioChunk;

/// Provider name stored in the transcript configuration.
pub const PROVIDER_NAME: &str = "whisperlivekit";

const ASR_SAMPLE_RATE: u32 = 16000;
/// 10 ms of 48 kHz audio, so a partially filled buffer never adds much latency.
const RESAMPLER_CHUNK: usize = 480;

static SEQUENCE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct WlkSettings {
    pub url: String,
    pub language: String,
}

impl Default for WlkSettings {
    fn default() -> Self {
        Self {
            url: "ws://127.0.0.1:8000".to_string(),
            language: "en".to_string(),
        }
    }
}

impl WlkSettings {
    /// Read overrides from the environment, keeping loopback defaults.
    pub fn from_env() -> Self {
        let defaults = Self::default();
        Self {
            url: std::env::var("MEETILY_ASR_URL").unwrap_or(defaults.url),
            language: std::env::var("MEETILY_ASR_LANGUAGE").unwrap_or(defaults.language),
        }
    }

    /// True when the environment explicitly points at an ASR server, which
    /// forces this provider regardless of stored settings.
    pub fn is_forced_by_env() -> bool {
        std::env::var_os("MEETILY_ASR_URL").is_some()
    }
}

/// Streams mixed audio to WhisperLiveKit and re-emits its transcript as the
/// `transcript-update` events the frontend already consumes.
pub fn start_whisper_livekit_task<R: Runtime>(
    app: AppHandle<R>,
    mut audio_receiver: mpsc::UnboundedReceiver<AudioChunk>,
    settings: WlkSettings,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        SEQUENCE_COUNTER.store(0, Ordering::SeqCst);

        let (session, events) =
            match WhisperLiveKitSession::connect(&settings.url, &settings.language).await {
                Ok(pair) => pair,
                Err(e) => {
                    error!("WhisperLiveKit unavailable: {e:#}");
                    let _ = app.emit(
                        "transcription-error",
                        serde_json::json!({
                            "error": format!("{e:#}"),
                            "userMessage": "Could not reach the local WhisperLiveKit server. \
                                            Start it with ./scripts/start_asr.sh and try again.",
                            "actionable": true
                        }),
                    );
                    return;
                }
            };
        info!("WhisperLiveKit streaming started ({})", settings.url);

        let forwarder = tokio::spawn(forward_events(app.clone(), events));

        let mut resampler = match PcmDownsampler::new() {
            Ok(resampler) => resampler,
            Err(e) => {
                error!("Could not build the 48 kHz to 16 kHz resampler: {e}");
                return;
            }
        };

        while let Some(chunk) = audio_receiver.recv().await {
            let pcm = resampler.push(&chunk.data, chunk.sample_rate);
            if !pcm.is_empty() && !session.send_pcm(&pcm) {
                warn!("WhisperLiveKit session closed while streaming");
                break;
            }
        }

        // The pipeline closed the channel, so ask the server to flush its tail.
        session.end_of_audio();
        let _ = forwarder.await;
        info!("WhisperLiveKit streaming finished");
    })
}

async fn forward_events<R: Runtime>(
    app: AppHandle<R>,
    mut events: mpsc::UnboundedReceiver<AsrEvent>,
) {
    let mut announced_speech = false;

    while let Some(event) = events.recv().await {
        match event {
            AsrEvent::Segment(segment_event) => {
                let segment = match &segment_event {
                    SegmentEvent::New(segment) | SegmentEvent::Revised(segment) => segment,
                };
                if !announced_speech {
                    announced_speech = true;
                    let _ = app.emit("speech-detected", serde_json::json!({"detected": true}));
                }
                let _ = app.emit("transcript-update", &to_update(segment));
            }
            // Volatile text is not forwarded: sentences already appear as soon
            // as their first words are committed, and are revised in place.
            AsrEvent::Provisional(_) => {}
            AsrEvent::ReadyToStop | AsrEvent::Closed => break,
            AsrEvent::Failed(message) => {
                warn!("WhisperLiveKit reported an error: {message}");
                let _ = app.emit(
                    "transcription-warning",
                    serde_json::json!({"warning": message}),
                );
            }
        }
    }
}

fn to_update(segment: &Segment) -> TranscriptUpdate {
    let start = segment.start_ms as f64 / 1000.0;
    let end = segment.end_ms as f64 / 1000.0;
    TranscriptUpdate {
        text: segment.text.clone(),
        timestamp: chrono::Local::now().format("%H:%M:%S").to_string(),
        source: "WhisperLiveKit".to_string(),
        sequence_id: SEQUENCE_COUNTER.fetch_add(1, Ordering::SeqCst),
        chunk_start_time: start,
        is_partial: false,
        // WhisperLiveKit reports no per-segment confidence.
        confidence: 1.0,
        audio_start_time: start,
        audio_end_time: end,
        duration: (end - start).max(0.0),
        // Lets the UI replace a sentence in place when Whisper revises it.
        segment_id: Some(segment.id.clone()),
    }
}

/// Persistent 48 kHz → 16 kHz resampler.
///
/// A resampler is kept across chunks, and leftover samples are buffered, because
/// starting a new one per chunk would add a discontinuity at every boundary.
struct PcmDownsampler {
    inner: SincFixedIn<f32>,
    pending: Vec<f32>,
    warned_rate: Option<u32>,
}

impl PcmDownsampler {
    fn new() -> anyhow::Result<Self> {
        let params = SincInterpolationParameters {
            sinc_len: 256,
            f_cutoff: 0.95,
            interpolation: SincInterpolationType::Linear,
            oversampling_factor: 256,
            window: WindowFunction::BlackmanHarris2,
        };
        let inner = SincFixedIn::<f32>::new(
            ASR_SAMPLE_RATE as f64 / 48000.0,
            2.0,
            params,
            RESAMPLER_CHUNK,
            1,
        )?;
        Ok(Self {
            inner,
            pending: Vec::with_capacity(RESAMPLER_CHUNK * 2),
            warned_rate: None,
        })
    }

    fn push(&mut self, samples: &[f32], sample_rate: u32) -> Vec<i16> {
        if samples.is_empty() {
            return Vec::new();
        }
        if sample_rate == ASR_SAMPLE_RATE {
            return samples.iter().copied().map(to_i16).collect();
        }
        if sample_rate != 48000 {
            if self.warned_rate != Some(sample_rate) {
                warn!("Mixed audio arrived at {sample_rate} Hz; expected 48000 Hz");
                self.warned_rate = Some(sample_rate);
            }
            return Vec::new();
        }

        self.pending.extend_from_slice(samples);
        let mut out = Vec::with_capacity(self.pending.len() / 3 + 1);
        while self.pending.len() >= RESAMPLER_CHUNK {
            let block: Vec<f32> = self.pending.drain(..RESAMPLER_CHUNK).collect();
            match self.inner.process(&[block], None) {
                Ok(mut resampled) => {
                    if let Some(channel) = resampled.pop() {
                        out.extend(channel.into_iter().map(to_i16));
                    }
                }
                Err(e) => {
                    warn!("Resampling failed, dropping a block: {e}");
                }
            }
        }
        out
    }
}

fn to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downsamples_48k_to_16k() {
        let mut resampler = PcmDownsampler::new().unwrap();
        // One second of 48 kHz audio should yield about one second at 16 kHz.
        let input: Vec<f32> = (0..48000)
            .map(|n| (n as f32 * 0.01).sin() * 0.5)
            .collect();

        let mut produced = 0;
        for block in input.chunks(1024) {
            produced += resampler.push(block, 48000).len();
        }

        let expected = 16000;
        assert!(
            (produced as i32 - expected).abs() < 500,
            "expected roughly {expected} samples, produced {produced}"
        );
    }

    #[test]
    fn passes_through_audio_already_at_16k() {
        let mut resampler = PcmDownsampler::new().unwrap();
        let pcm = resampler.push(&[0.0, 1.0, -1.0], ASR_SAMPLE_RATE);
        assert_eq!(pcm, vec![0, i16::MAX, -i16::MAX]);
    }

    #[test]
    fn ignores_unexpected_sample_rates() {
        let mut resampler = PcmDownsampler::new().unwrap();
        assert!(resampler.push(&[0.1, 0.2], 44100).is_empty());
    }

    #[test]
    fn env_settings_default_to_loopback() {
        let settings = WlkSettings::default();
        assert_eq!(settings.url, "ws://127.0.0.1:8000");
        assert_eq!(settings.language, "en");
    }
}
