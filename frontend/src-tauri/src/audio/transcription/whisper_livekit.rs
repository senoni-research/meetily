// audio/transcription/whisper_livekit.rs
//
// Streaming client for a locally running WhisperLiveKit server.
//
// Captured audio never reaches the filesystem: PCM frames travel from the audio
// pipeline straight into the websocket, and only committed transcript text comes
// back out. The client deliberately knows nothing about Tauri so the protocol
// handling can be unit tested; callers forward the emitted events.

use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use log::{debug, info, warn};
use serde_json::Value;
use std::collections::HashMap;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use url::Url;

/// WhisperLiveKit marks silence gaps with this speaker id.
const SILENCE_SPEAKER: i64 = -2;

/// A committed line as reported by the server.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptLine {
    pub text: String,
    pub start: Option<f64>,
    pub end: Option<f64>,
    pub speaker: Option<i64>,
}

impl TranscriptLine {
    pub fn is_silence(&self) -> bool {
        self.speaker == Some(SILENCE_SPEAKER)
    }
}

/// A parsed server message.
#[derive(Debug, Clone, PartialEq)]
pub enum AsrUpdate {
    /// Handshake. `pcm_input` is false when the server expects encoded media.
    Config { pcm_input: bool, mode: Option<String> },
    /// Full replacement of the server window.
    Snapshot {
        n_lines: Option<usize>,
        lines: Vec<TranscriptLine>,
        buffer: String,
    },
    /// Incremental update of the server window.
    Diff {
        n_lines: Option<usize>,
        lines_pruned: usize,
        new_lines: Vec<TranscriptLine>,
        buffer: String,
    },
    ReadyToStop,
    Error(String),
    Other { buffer: String },
}

/// One sentence of committed transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub id: String,
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SegmentEvent {
    /// A sentence appeared for the first time.
    New(Segment),
    /// Whisper revised the wording of a sentence it had already sent.
    Revised(Segment),
}

/// What the caller receives while a session is running.
#[derive(Debug, Clone, PartialEq)]
pub enum AsrEvent {
    Segment(SegmentEvent),
    /// Volatile text: replace any previous provisional text, never append.
    Provisional(String),
    ReadyToStop,
    Failed(String),
    Closed,
}

/// Parse WhisperLiveKit timestamps, which arrive either as seconds or as
/// `H:MM:SS.cc`.
pub fn parse_wlk_time(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => parse_time_str(s.trim()),
        _ => None,
    }
}

fn parse_time_str(text: &str) -> Option<f64> {
    if text.is_empty() {
        return None;
    }
    if let Ok(seconds) = text.parse::<f64>() {
        return Some(seconds);
    }

    let mut parts = text.split(':');
    let hours: u64 = parts.next()?.parse().ok()?;
    let minutes: u64 = parts.next()?.parse().ok()?;
    let seconds_part = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    let (secs, frac) = match seconds_part.split_once('.') {
        Some((s, f)) => (s, Some(f)),
        None => (seconds_part, None),
    };
    let seconds: u64 = secs.parse().ok()?;
    // Two digits mean centiseconds, three mean milliseconds.
    let fraction = match frac {
        Some(f) if !f.is_empty() && f.len() <= 3 => {
            let digits: u64 = f.parse().ok()?;
            let divisor = if f.len() <= 2 { 100.0 } else { 1000.0 };
            digits as f64 / divisor
        }
        Some(_) => return None,
        None => 0.0,
    };
    Some((hours * 3600 + minutes * 60 + seconds) as f64 + fraction)
}

fn parse_line(item: &Value) -> TranscriptLine {
    if let Value::String(text) = item {
        return TranscriptLine {
            text: text.clone(),
            start: None,
            end: None,
            speaker: None,
        };
    }
    let text = item
        .get("text")
        .or_else(|| item.get("utterance"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    TranscriptLine {
        text,
        start: parse_wlk_time(item.get("start").or_else(|| item.get("start_time"))),
        end: parse_wlk_time(item.get("end").or_else(|| item.get("end_time"))),
        speaker: item.get("speaker").and_then(Value::as_i64),
    }
}

/// Typed parse of a WhisperLiveKit JSON message.
pub fn parse_asr_message(data: &Value) -> AsrUpdate {
    let msg_type = data.get("type").and_then(Value::as_str);

    if msg_type == Some("ready_to_stop") || data.get("ready_to_stop") == Some(&Value::Bool(true)) {
        return AsrUpdate::ReadyToStop;
    }

    if msg_type == Some("config")
        || (msg_type.is_none()
            && data.get("useAudioWorklet").is_some()
            && data.get("lines").is_none())
    {
        return AsrUpdate::Config {
            // useAudioWorklet=false means the server wants encoded media.
            pcm_input: data
                .get("useAudioWorklet")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            mode: data
                .get("mode")
                .and_then(Value::as_str)
                .map(str::to_string),
        };
    }

    if msg_type == Some("error") {
        let message = data
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown ASR error")
            .to_string();
        return AsrUpdate::Error(message);
    }

    let buffer = data
        .get("buffer_transcription")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let n_lines = data
        .get("n_lines")
        .and_then(Value::as_u64)
        .map(|n| n as usize);

    if msg_type == Some("snapshot") || (msg_type != Some("diff") && data.get("lines").is_some()) {
        let lines: Vec<TranscriptLine> = data
            .get("lines")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(parse_line).collect())
            .unwrap_or_default();
        return AsrUpdate::Snapshot {
            n_lines: n_lines.or(Some(lines.len())),
            lines,
            buffer,
        };
    }

    if msg_type == Some("diff")
        || data.get("new_lines").is_some()
        || data.get("lines_pruned").is_some()
    {
        let new_lines: Vec<TranscriptLine> = data
            .get("new_lines")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(parse_line).collect())
            .unwrap_or_default();
        return AsrUpdate::Diff {
            n_lines,
            lines_pruned: data
                .get("lines_pruned")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            new_lines,
            buffer,
        };
    }

    AsrUpdate::Other { buffer }
}

/// Split a line on sentence terminators.
///
/// WhisperLiveKit closes a line only when its VAD reports silence, so a
/// continuous speaker produces one line that grows for minutes. Splitting gives
/// a readable live view and evidence the notes model can cite precisely.
pub fn split_sentences(text: &str) -> Vec<&str> {
    let text = text.trim();
    let mut sentences = Vec::new();
    let mut start = 0usize;
    let mut chars = text.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        if !matches!(ch, '.' | '!' | '?') {
            continue;
        }
        // Requiring whitespace after the terminator keeps "3.5" in one piece.
        match chars.peek() {
            Some((next_idx, next_ch)) if next_ch.is_whitespace() => {
                let end = idx + ch.len_utf8();
                let sentence = text[start..end].trim();
                if !sentence.is_empty() {
                    sentences.push(sentence);
                }
                start = *next_idx;
            }
            _ => {}
        }
    }

    let tail = text[start..].trim();
    if !tail.is_empty() {
        sentences.push(tail);
    }
    sentences
}

fn normalise_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Keeps the server's current window and the growing archive of sentences.
///
/// The server revises lines in place, so segments are upserted under an id
/// derived from the line's start time; nothing is ever duplicated and nothing
/// already archived is deleted because the server pruned its own window.
#[derive(Debug, Default)]
pub struct TranscriptArchive {
    server_window: Vec<TranscriptLine>,
    segments: Vec<Segment>,
    positions: HashMap<String, usize>,
    line_segment_ids: HashMap<String, Vec<String>>,
    provisional: String,
    out_of_sync: bool,
}

impl TranscriptArchive {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    pub fn provisional(&self) -> &str {
        &self.provisional
    }

    pub fn is_out_of_sync(&self) -> bool {
        self.out_of_sync
    }

    pub fn apply(&mut self, update: &AsrUpdate) -> Vec<SegmentEvent> {
        match update {
            AsrUpdate::Snapshot {
                lines,
                buffer,
                n_lines: _,
            } => {
                self.server_window = lines.clone();
                let mut events = Vec::new();
                for line in lines.clone() {
                    events.extend(self.upsert(&line));
                }
                self.provisional = buffer.clone();
                self.out_of_sync = false;
                events
            }
            AsrUpdate::Diff {
                n_lines,
                lines_pruned,
                new_lines,
                buffer,
            } => {
                if *lines_pruned > 0 {
                    let drop = (*lines_pruned).min(self.server_window.len());
                    self.server_window.drain(..drop);
                }

                let mut events = Vec::new();
                if !new_lines.is_empty() {
                    if let Some(total) = n_lines {
                        let keep = total.saturating_sub(new_lines.len());
                        self.server_window.truncate(keep);
                    }
                    self.server_window.extend(new_lines.clone());
                    for line in new_lines {
                        events.extend(self.upsert(line));
                    }
                }

                match n_lines {
                    Some(total) if self.server_window.len() != *total => {
                        if !self.out_of_sync {
                            debug!(
                                "ASR n_lines mismatch: window={} n_lines={}",
                                self.server_window.len(),
                                total
                            );
                        }
                        self.out_of_sync = true;
                    }
                    _ => self.out_of_sync = false,
                }

                self.provisional = buffer.clone();
                events
            }
            AsrUpdate::Other { buffer } => {
                if !buffer.is_empty() {
                    self.provisional = buffer.clone();
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn upsert(&mut self, line: &TranscriptLine) -> Vec<SegmentEvent> {
        let text = normalise_whitespace(&line.text);
        if text.is_empty() {
            return Vec::new();
        }

        let line_start = line.start.unwrap_or(0.0);
        let line_end = line.end.unwrap_or(line_start).max(line_start);
        let line_key = format!("{:08}", (line_start * 100.0).round() as i64);
        let span = line_end - line_start;

        let sentences: Vec<String> = split_sentences(&text)
            .into_iter()
            .map(str::to_string)
            .collect();
        let total_chars: usize = sentences.iter().map(|s| s.chars().count()).sum();
        let total_chars = total_chars.max(1) as f64;

        let mut events = Vec::new();
        let mut seen_ids = Vec::with_capacity(sentences.len());
        let mut consumed = 0f64;

        for (index, sentence) in sentences.iter().enumerate() {
            let id = format!("seg-{}-{:02}", line_key, index);
            let start = line_start + span * (consumed / total_chars);
            consumed += sentence.chars().count() as f64;
            let end = line_start + span * (consumed / total_chars);
            seen_ids.push(id.clone());
            if let Some(event) = self.upsert_sentence(id, sentence, start, end) {
                events.push(event);
            }
        }

        self.drop_stale_sentences(&line_key, &seen_ids);
        self.line_segment_ids.insert(line_key, seen_ids);
        events
    }

    fn upsert_sentence(
        &mut self,
        id: String,
        text: &str,
        start: f64,
        end: f64,
    ) -> Option<SegmentEvent> {
        let start_ms = (start * 1000.0) as i64;
        let end_ms = (end * 1000.0) as i64;

        if let Some(&position) = self.positions.get(&id) {
            let existing = &mut self.segments[position];
            // Re-interpolate both bounds: the line's span grows after a start is
            // first recorded, so keeping the old start would overlap neighbours.
            existing.start_ms = start_ms;
            existing.end_ms = end_ms;
            if existing.text == text {
                return None;
            }
            existing.text = text.to_string();
            return Some(SegmentEvent::Revised(existing.clone()));
        }

        let segment = Segment {
            id: id.clone(),
            text: text.to_string(),
            start_ms,
            end_ms,
        };
        self.positions.insert(id, self.segments.len());
        self.segments.push(segment.clone());
        Some(SegmentEvent::New(segment))
    }

    /// Remove segments left behind when a revision merges sentences.
    fn drop_stale_sentences(&mut self, line_key: &str, seen_ids: &[String]) {
        let Some(previous) = self.line_segment_ids.get(line_key) else {
            return;
        };
        let stale: Vec<String> = previous
            .iter()
            .filter(|id| !seen_ids.contains(id))
            .cloned()
            .collect();
        if stale.is_empty() {
            return;
        }
        self.segments.retain(|segment| !stale.contains(&segment.id));
        self.positions.clear();
        for (position, segment) in self.segments.iter().enumerate() {
            self.positions.insert(segment.id.clone(), position);
        }
    }
}

/// Reject any endpoint that is not on the loopback interface.
fn assert_loopback(url: &Url) -> Result<()> {
    match url.host_str() {
        Some("localhost") | Some("127.0.0.1") | Some("::1") | Some("[::1]") => Ok(()),
        other => bail!(
            "refusing to stream audio to non-loopback host {:?}",
            other.unwrap_or("<none>")
        ),
    }
}

/// Build the `/asr` websocket URL, forcing the diff protocol.
pub fn build_asr_ws_url(base: &str, language: &str) -> Result<Url> {
    let mut url = Url::parse(base).with_context(|| format!("invalid ASR URL {base}"))?;
    assert_loopback(&url)?;
    if url.path().is_empty() || url.path() == "/" {
        url.set_path("/asr");
    }
    let existing: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != "language" && key != "mode")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut query = url.query_pairs_mut();
        query.clear();
        for (key, value) in existing {
            query.append_pair(&key, &value);
        }
        query.append_pair("language", language);
        query.append_pair("mode", "diff");
    }
    Ok(url)
}

/// A live streaming session against WhisperLiveKit.
pub struct WhisperLiveKitSession {
    pcm_tx: mpsc::Sender<Vec<u8>>,
}

impl WhisperLiveKitSession {
    /// Connect and start streaming. The returned receiver yields transcript
    /// events until the server closes or [`Self::end_of_audio`] is acknowledged.
    pub async fn connect(
        base_url: &str,
        language: &str,
    ) -> Result<(Self, mpsc::UnboundedReceiver<AsrEvent>)> {
        let url = build_asr_ws_url(base_url, language)?;
        info!("Connecting to WhisperLiveKit at {url}");

        let (stream, _) = tokio_tungstenite::connect_async(url.as_str())
            .await
            .with_context(|| {
                format!("could not reach WhisperLiveKit at {url}. Is the local server running?")
            })?;
        let (mut writer, mut reader) = stream.split();

        // The handshake tells us whether the server was started with --pcm-input.
        let handshake = reader
            .next()
            .await
            .ok_or_else(|| anyhow!("WhisperLiveKit closed before sending its configuration"))??;
        if let Message::Text(text) = &handshake {
            let value: Value = serde_json::from_str(text)
                .with_context(|| format!("unreadable ASR handshake: {text}"))?;
            if let AsrUpdate::Config { pcm_input, mode } = parse_asr_message(&value) {
                if !pcm_input {
                    bail!(
                        "WhisperLiveKit expects encoded media; restart it with --pcm-input"
                    );
                }
                if let Some(mode) = mode.filter(|m| m != "diff") {
                    warn!("WhisperLiveKit reports mode {mode:?}; expecting diff");
                }
            }
        }

        // Bound PCM so a slow websocket cannot grow RAM without limit.
        const PCM_QUEUE: usize = 4500;
        let (pcm_tx, mut pcm_rx) = mpsc::channel::<Vec<u8>>(PCM_QUEUE);
        let (event_tx, event_rx) = mpsc::unbounded_channel::<AsrEvent>();

        // Writer: never blocks the audio pipeline, which only enqueues.
        tokio::spawn(async move {
            while let Some(frame) = pcm_rx.recv().await {
                if let Err(e) = writer.send(Message::Binary(frame)).await {
                    warn!("WhisperLiveKit send failed: {e}");
                    break;
                }
            }
            let _ = writer.close().await;
        });

        // Reader: turns the diff protocol into sentence events.
        let reader_events = event_tx.clone();
        tokio::spawn(async move {
            let mut archive = TranscriptArchive::new();
            let mut last_provisional = String::new();

            while let Some(message) = reader.next().await {
                let message = match message {
                    Ok(message) => message,
                    Err(e) => {
                        let _ = reader_events.send(AsrEvent::Failed(e.to_string()));
                        break;
                    }
                };
                let Message::Text(text) = message else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    warn!("Discarding non-JSON ASR message");
                    continue;
                };

                let update = parse_asr_message(&value);
                if let AsrUpdate::Error(message) = &update {
                    let _ = reader_events.send(AsrEvent::Failed(message.clone()));
                    continue;
                }

                for event in archive.apply(&update) {
                    let _ = reader_events.send(AsrEvent::Segment(event));
                }

                if archive.provisional() != last_provisional {
                    last_provisional = archive.provisional().to_string();
                    let _ = reader_events.send(AsrEvent::Provisional(last_provisional.clone()));
                }

                if update == AsrUpdate::ReadyToStop {
                    let _ = reader_events.send(AsrEvent::ReadyToStop);
                    break;
                }
            }
            let _ = reader_events.send(AsrEvent::Closed);
        });

        Ok((Self { pcm_tx }, event_rx))
    }

    /// Queue mono 16 kHz samples. Returns false once the session is gone.
    pub fn send_pcm(&self, samples: &[i16]) -> bool {
        if samples.is_empty() {
            return true;
        }
        let mut frame = Vec::with_capacity(samples.len() * 2);
        for sample in samples {
            frame.extend_from_slice(&sample.to_le_bytes());
        }
        match self.pcm_tx.try_send(frame) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => false,
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!("WhisperLiveKit PCM queue full; dropping frame (transcript gap)");
                true
            }
        }
    }

    /// Signal end of stream with an empty binary frame, WhisperLiveKit's
    /// convention, so it flushes and answers `ready_to_stop`.
    pub fn end_of_audio(&self) -> bool {
        self.pcm_tx.try_send(Vec::new()).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn diff(text: &str, start: &str, end: &str) -> AsrUpdate {
        parse_asr_message(&json!({
            "type": "diff",
            "n_lines": 1,
            "new_lines": [{"speaker": 1, "text": text, "start": start, "end": end}],
            "buffer_transcription": "",
        }))
    }

    #[test]
    fn parses_centisecond_timestamps() {
        assert_eq!(parse_time_str("0:00:07.17"), Some(7.17));
        assert_eq!(parse_time_str("0:01:02.05"), Some(62.05));
        assert_eq!(parse_time_str("3.5"), Some(3.5));
        assert_eq!(parse_time_str("nonsense"), None);
    }

    #[test]
    fn splits_on_terminators_but_not_decimals() {
        assert_eq!(
            split_sentences("Hello there. What now? Version 3.5 ships"),
            vec!["Hello there.", "What now?", "Version 3.5 ships"]
        );
    }

    #[test]
    fn silence_line_produces_no_segment() {
        let mut archive = TranscriptArchive::new();
        let update = parse_asr_message(&json!({
            "type": "diff",
            "n_lines": 1,
            "new_lines": [{"speaker": -2, "text": "", "start": "0:00:01.00", "end": "0:00:02.00"}],
            "buffer_transcription": "",
        }));
        assert!(archive.apply(&update).is_empty());
        assert!(!archive.is_out_of_sync());
    }

    #[test]
    fn growing_line_becomes_one_segment_per_sentence() {
        let mut archive = TranscriptArchive::new();
        let mut events = Vec::new();
        events.extend(archive.apply(&diff("Hello.", "0:00:01.64", "0:00:02.00")));
        events.extend(archive.apply(&diff(
            "Hello. What are you doing?",
            "0:00:01.64",
            "0:00:05.00",
        )));

        let texts: Vec<&str> = archive
            .segments()
            .iter()
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(texts, vec!["Hello.", "What are you doing?"]);
        assert_eq!(archive.segments()[0].id, "seg-00000164-00");
        assert_eq!(archive.segments()[1].id, "seg-00000164-01");
        assert!(events.iter().all(|e| matches!(e, SegmentEvent::New(_))));
    }

    #[test]
    fn sentence_timings_never_overlap() {
        let mut archive = TranscriptArchive::new();
        archive.apply(&diff("One two three.", "0:00:01.64", "0:00:04.00"));
        archive.apply(&diff(
            "One two three. Four five six.",
            "0:00:01.64",
            "0:00:08.00",
        ));
        archive.apply(&diff(
            "One two three. Four five six. Seven eight nine.",
            "0:00:01.64",
            "0:00:12.00",
        ));

        assert_eq!(archive.segments()[0].start_ms, 1640);
        for pair in archive.segments().windows(2) {
            assert!(pair[0].end_ms <= pair[1].start_ms);
        }
    }

    #[test]
    fn merged_revision_drops_stale_segments() {
        let mut archive = TranscriptArchive::new();
        archive.apply(&diff("Ready. Set. Go.", "0:00:01.64", "0:00:06.00"));
        assert_eq!(archive.segments().len(), 3);

        archive.apply(&diff("Ready, set, go.", "0:00:01.64", "0:00:06.00"));
        let ids: Vec<&str> = archive.segments().iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["seg-00000164-00"]);
        assert_eq!(archive.segments()[0].text, "Ready, set, go.");
    }

    #[test]
    fn revision_of_settled_sentence_is_reported() {
        let mut archive = TranscriptArchive::new();
        archive.apply(&diff("Hello there. And now", "0:00:01.00", "0:00:04.00"));
        let events = archive.apply(&diff("Hello here. And now", "0:00:01.00", "0:00:04.00"));
        assert!(matches!(events.first(), Some(SegmentEvent::Revised(_))));
    }

    #[test]
    fn rejects_non_loopback_endpoints() {
        assert!(build_asr_ws_url("ws://127.0.0.1:8000", "en").is_ok());
        assert!(build_asr_ws_url("ws://example.com:8000", "en").is_err());
    }

    #[test]
    fn ws_url_forces_diff_mode_and_language() {
        let url = build_asr_ws_url("ws://127.0.0.1:8000", "fr").unwrap();
        assert_eq!(url.path(), "/asr");
        let query = url.query().unwrap();
        assert!(query.contains("language=fr"));
        assert!(query.contains("mode=diff"));
    }
}
