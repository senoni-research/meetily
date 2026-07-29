// summary/notes.rs
//
// Structured meeting notes from a local Ollama server, replacing the bundled
// llama-helper sidecar for the Ollama provider.
//
// The model returns JSON matching a fixed schema and cites the transcript
// segment ids it read each item from. What a small model is unreliable at is
// then corrected here rather than by asking it again: relative deadlines are
// resolved against the meeting date, and decisions or open questions whose own
// cited evidence does not support them are dropped. This mirrors
// `src/note_taker/notes.py`, which is the reference implementation.

use chrono::{Datelike, Duration, NaiveDate};
use log::{info, warn};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration as StdDuration;
use tokio_util::sync::CancellationToken;

const REQUEST_TIMEOUT: StdDuration = StdDuration::from_secs(300);
/// Leaves room for the schema, the prompt and the model's own output.
const PROMPT_OVERHEAD_TOKENS: usize = 900;

// ============================================================================
// SCHEMA
// ============================================================================

fn evidence_ids_schema() -> Value {
    json!({ "type": "array", "items": { "type": "string" } })
}

/// Ollama constrains decoding to this schema, so the shape is guaranteed and
/// only the content has to be checked afterwards.
fn notes_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": { "type": "string" },
            "executive_summary": { "type": "string" },
            "topics": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "summary": { "type": "string" },
                        "evidence_segment_ids": evidence_ids_schema(),
                    },
                    "required": ["name", "summary", "evidence_segment_ids"],
                },
            },
            "decisions": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "decision": { "type": "string" },
                        "evidence_segment_ids": evidence_ids_schema(),
                    },
                    "required": ["decision", "evidence_segment_ids"],
                },
            },
            "action_items": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "task": { "type": "string" },
                        "owner": { "type": ["string", "null"] },
                        // The model copies the transcript's own date wording
                        // here; due_date is resolved locally so a small model
                        // never has to do calendar arithmetic.
                        "due_date_raw": { "type": ["string", "null"] },
                        // A pattern combined with a nullable string breaks
                        // Ollama's grammar parser, so the ISO format is checked
                        // after generation instead.
                        "due_date": { "type": ["string", "null"] },
                        "evidence_segment_ids": evidence_ids_schema(),
                    },
                    "required": ["task", "owner", "due_date_raw", "due_date", "evidence_segment_ids"],
                },
            },
            "open_questions": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "question": { "type": "string" },
                        "evidence_segment_ids": evidence_ids_schema(),
                    },
                    "required": ["question", "evidence_segment_ids"],
                },
            },
            "risks": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "risk": { "type": "string" },
                        "evidence_segment_ids": evidence_ids_schema(),
                    },
                    "required": ["risk", "evidence_segment_ids"],
                },
            },
        },
        "required": [
            "title",
            "executive_summary",
            "topics",
            "decisions",
            "action_items",
            "open_questions",
            "risks",
        ],
    })
}

const SYSTEM_PROMPT: &str = r#"You write meeting notes from a transcript. Follow every rule.

1. Use only what the transcript says. Never invent attendees, owners, dates,
   decisions or commitments.
2. Set owner to the person the transcript makes responsible, even when the name
   is in the sentence before the task ("Action item for Philippe." then "Prepare
   the pilot test set." means owner Philippe). Use null only when no name was
   given at all.
3. Cite the segment IDs you took each item from, including the segment holding
   the owner and the one holding the deadline.
4. A decision is a choice the group settled on ("we decided", "we agreed",
   "we will"). A sentence that merely describes how something works is not a
   decision; put it in a topic summary.
5. An open question is one the transcript explicitly asks or calls unresolved.
   Jokes, suggestions and plain statements are not open questions.
6. If a deadline is spoken for an action ("by Friday", "tomorrow"), copy those
   exact words into due_date_raw. Use null only when none was spoken.
7. Always leave due_date null; the application computes it from due_date_raw.
8. Return only the JSON object, with no reasoning."#;

// ============================================================================
// TYPES
// ============================================================================

/// One transcript segment as the frontend knows it, so evidence ids the model
/// cites are the same ids the transcript view can highlight later.
#[derive(Debug, Clone, Deserialize)]
pub struct TranscriptSegment {
    pub id: String,
    #[serde(default, alias = "startMs")]
    pub start_ms: i64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Topic {
    pub name: String,
    pub summary: String,
    pub evidence_segment_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub decision: String,
    pub evidence_segment_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionItem {
    pub task: String,
    pub owner: Option<String>,
    #[serde(default)]
    pub due_date_raw: Option<String>,
    pub due_date: Option<String>,
    pub evidence_segment_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenQuestion {
    pub question: String,
    pub evidence_segment_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Risk {
    pub risk: String,
    pub evidence_segment_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeetingNotes {
    pub title: String,
    pub executive_summary: String,
    #[serde(default)]
    pub topics: Vec<Topic>,
    #[serde(default)]
    pub decisions: Vec<Decision>,
    #[serde(default)]
    pub action_items: Vec<ActionItem>,
    #[serde(default)]
    pub open_questions: Vec<OpenQuestion>,
    #[serde(default)]
    pub risks: Vec<Risk>,
}

// ============================================================================
// DATE RESOLUTION
// ============================================================================

const WEEKDAYS: [(&str, u32); 7] = [
    ("monday", 0),
    ("tuesday", 1),
    ("wednesday", 2),
    ("thursday", 3),
    ("friday", 4),
    ("saturday", 5),
    ("sunday", 6),
];

fn iso_date_regex() -> Regex {
    Regex::new(r"\b(\d{4}-\d{2}-\d{2})\b").expect("valid ISO date pattern")
}

/// Resolve transcript date wording to an ISO date, or None when ambiguous.
///
/// Handles explicit ISO dates, today/tomorrow, and weekday names (the next
/// occurrence strictly after the meeting date). Anything else stays None, so the
/// notes never claim a date the transcript did not state.
pub fn resolve_due_date(raw: Option<&str>, meeting_date: NaiveDate) -> Option<String> {
    let text = raw?.trim().to_lowercase();
    if text.is_empty() {
        return None;
    }

    if let Some(found) = iso_date_regex().captures(&text) {
        return NaiveDate::parse_from_str(&found[1], "%Y-%m-%d")
            .ok()
            .map(|d| d.to_string());
    }

    if text.contains("today") {
        return Some(meeting_date.to_string());
    }
    if text.contains("tomorrow") {
        return Some((meeting_date + Duration::days(1)).to_string());
    }

    for (name, index) in WEEKDAYS {
        if !contains_word(&text, name) {
            continue;
        }
        let today = meeting_date.weekday().num_days_from_monday();
        let mut delta = (index + 7 - today) % 7;
        if delta == 0 {
            delta = 7; // "Friday" spoken on a Friday means the next one
        }
        let mut days = i64::from(delta);
        if text.contains("next week") {
            days += 7;
        }
        return Some((meeting_date + Duration::days(days)).to_string());
    }

    None
}

fn contains_word(haystack: &str, word: &str) -> bool {
    haystack.split(|c: char| !c.is_alphanumeric()).any(|w| w == word)
}

/// Requiring a deadline preposition keeps the fallback from reading a due date
/// out of an incidental "today we are testing".
fn deadline_phrase_regex() -> Regex {
    let weekdays: Vec<&str> = WEEKDAYS.iter().map(|(name, _)| *name).collect();
    Regex::new(&format!(
        r"(?i)\b(?:by|before|due(?:\s+on)?|until|no later than)\s+(\d{{4}}-\d{{2}}-\d{{2}}|today|tomorrow|{})\b",
        weekdays.join("|")
    ))
    .expect("valid deadline pattern")
}

fn apply_due_dates(notes: &mut MeetingNotes, meeting_date: NaiveDate, texts: &HashMap<String, String>) {
    let phrase = deadline_phrase_regex();
    for item in &mut notes.action_items {
        if item.due_date.is_none() {
            item.due_date = resolve_due_date(item.due_date_raw.as_deref(), meeting_date);
        }
        if item.due_date.is_some() {
            continue;
        }
        // The model sometimes drops a deadline it clearly read: recover it from
        // the evidence it cited, which keeps the date grounded in the transcript.
        let cited = cited_text(&item.evidence_segment_ids, texts);
        if let Some(found) = phrase.captures(&cited) {
            let spoken = found[1].to_string();
            item.due_date = resolve_due_date(Some(&spoken), meeting_date);
            if item.due_date_raw.is_none() {
                item.due_date_raw = Some(spoken);
            }
        }
    }
}

fn cited_text(ids: &[String], texts: &HashMap<String, String>) -> String {
    ids.iter()
        .filter_map(|id| texts.get(id))
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ")
}

// ============================================================================
// EVIDENCE-BASED PRUNING
// ============================================================================

// A 4B model flips between calling a stray remark an open question and calling a
// description a decision, whatever the prompt says. These markers check the
// cited evidence instead, so both sections stay trustworthy; anything dropped is
// still covered by the summary and topics.
fn decision_markers() -> Regex {
    Regex::new(r"(?i)\b(decid\w+|decision|agreed|we will|we'll|let's|going to|settled on)\b")
        .expect("valid decision pattern")
}

fn unresolved_markers() -> Regex {
    Regex::new(
        r"(?i)\b(open question|unresolved|undecided|to be decided|tbd|still (?:need|have) to (?:decide|choose|figure)|need to decide)\b",
    )
    .expect("valid unresolved pattern")
}

fn prune_unsupported(notes: &mut MeetingNotes, texts: &HashMap<String, String>) {
    let decision_marker = decision_markers();
    notes.decisions.retain(|item| {
        let keep = decision_marker.is_match(&cited_text(&item.evidence_segment_ids, texts));
        if !keep {
            info!("Dropping unsupported decision: {}", item.decision);
        }
        keep
    });

    let unresolved = unresolved_markers();
    notes.open_questions.retain(|item| {
        let cited = cited_text(&item.evidence_segment_ids, texts);
        let keep = cited.contains('?') || unresolved.is_match(&cited);
        if !keep {
            info!("Dropping unsupported open question: {}", item.question);
        }
        keep
    });
}

/// Move wording like "Friday" out of due_date so deserialization can succeed.
fn relocate_non_iso_due_dates(data: &mut Value) {
    let iso = iso_date_regex();
    let Some(items) = data.get_mut("action_items").and_then(Value::as_array_mut) else {
        return;
    };
    for item in items {
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        let spoken = match object.get("due_date").and_then(Value::as_str) {
            Some(value) if iso.is_match(value.trim()) => continue,
            Some(value) => value.to_string(),
            None => continue,
        };
        object.insert("due_date".to_string(), Value::Null);
        let raw_missing = object
            .get("due_date_raw")
            .map(|v| v.is_null() || v.as_str() == Some(""))
            .unwrap_or(true);
        if raw_missing {
            object.insert("due_date_raw".to_string(), Value::String(spoken));
        }
    }
}

fn validate_evidence(notes: &MeetingNotes, valid_ids: &[String]) -> Result<(), String> {
    let known = |ids: &[String]| -> Result<(), String> {
        for id in ids {
            if !valid_ids.contains(id) {
                return Err(format!("Unknown evidence segment id: {id}"));
            }
        }
        Ok(())
    };

    for item in &notes.topics {
        known(&item.evidence_segment_ids)?;
    }
    for item in &notes.decisions {
        known(&item.evidence_segment_ids)?;
    }
    for item in &notes.action_items {
        known(&item.evidence_segment_ids)?;
    }
    for item in &notes.open_questions {
        known(&item.evidence_segment_ids)?;
    }
    for item in &notes.risks {
        known(&item.evidence_segment_ids)?;
    }
    Ok(())
}

// ============================================================================
// GENERATION
// ============================================================================

/// Reject a non-loopback endpoint: the transcript is the meeting's content, and
/// this build never sends it off the machine.
pub fn assert_loopback(endpoint: &str) -> Result<(), String> {
    let host = endpoint
        .split("://")
        .nth(1)
        .unwrap_or(endpoint)
        .split('/')
        .next()
        .unwrap_or("")
        .rsplit_once(':')
        .map(|(host, _)| host)
        .unwrap_or_else(|| endpoint.split("://").nth(1).unwrap_or(endpoint))
        .trim_matches(|c| c == '[' || c == ']')
        .to_lowercase();

    if matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        Ok(())
    } else {
        Err(format!(
            "Refusing to send the transcript to '{endpoint}': notes are generated on loopback only"
        ))
    }
}

/// Rough token estimate matching the one the summary processor uses.
fn rough_token_count(text: &str) -> usize {
    (text.chars().count() as f64 * 0.35) as usize
}

fn segment_line(segment: &TranscriptSegment) -> String {
    format!("[{}] ({}ms) {}", segment.id, segment.start_ms, segment.text)
}

/// Split segments into windows that fit the model's context.
fn window_segments<'a>(
    segments: &'a [TranscriptSegment],
    token_budget: usize,
) -> Vec<&'a [TranscriptSegment]> {
    if segments.is_empty() {
        return Vec::new();
    }
    let budget = token_budget.max(400);
    let mut windows = Vec::new();
    let mut start = 0;
    let mut tokens = 0;

    for (index, segment) in segments.iter().enumerate() {
        let cost = rough_token_count(&segment_line(segment));
        if tokens + cost > budget && index > start {
            windows.push(&segments[start..index]);
            start = index;
            tokens = 0;
        }
        tokens += cost;
    }
    windows.push(&segments[start..]);
    windows
}

/// Generate notes for a meeting and render them as markdown for the UI.
///
/// Returns the validated notes, their markdown, and how many windows the
/// transcript was split into.
pub async fn generate_notes(
    client: &reqwest::Client,
    endpoint: Option<&str>,
    model: &str,
    segments: &[TranscriptSegment],
    meeting_date: NaiveDate,
    token_threshold: usize,
    cancel: Option<&CancellationToken>,
) -> Result<(MeetingNotes, String, usize), String> {
    if segments.is_empty() {
        return Err("No transcript segments to summarise".to_string());
    }
    let endpoint = endpoint.unwrap_or("http://localhost:11434").trim_end_matches('/');
    assert_loopback(endpoint)?;
    let url = format!("{endpoint}/api/chat");

    let texts: HashMap<String, String> = segments
        .iter()
        .map(|s| (s.id.clone(), s.text.clone()))
        .collect();

    let budget = token_threshold.saturating_sub(PROMPT_OVERHEAD_TOKENS);
    let windows = window_segments(segments, budget);
    info!(
        "Generating notes with Ollama model '{}' from {} segments in {} window(s)",
        model,
        segments.len(),
        windows.len()
    );

    let mut merged: Option<MeetingNotes> = None;
    for window in &windows {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err("Summary generation cancelled".to_string());
        }
        let notes = request_notes(client, &url, model, window, meeting_date).await?;
        merged = Some(match merged {
            None => notes,
            Some(existing) => merge_notes(existing, notes),
        });
    }

    let mut notes = merged.unwrap_or_default();
    apply_due_dates(&mut notes, meeting_date, &texts);
    prune_unsupported(&mut notes, &texts);
    let markdown = to_markdown(&notes);
    Ok((notes, markdown, windows.len()))
}

async fn request_notes(
    client: &reqwest::Client,
    url: &str,
    model: &str,
    segments: &[TranscriptSegment],
    meeting_date: NaiveDate,
) -> Result<MeetingNotes, String> {
    let block: Vec<String> = segments.iter().map(segment_line).collect();
    let valid_ids: Vec<String> = segments.iter().map(|s| s.id.clone()).collect();
    let user_content = format!(
        "Meeting date: {}\nTranscript segments:\n{}\n\nProduce structured meeting notes as JSON matching the schema.",
        meeting_date,
        block.join("\n")
    );

    let mut messages = vec![
        json!({ "role": "system", "content": SYSTEM_PROMPT }),
        json!({ "role": "user", "content": user_content }),
    ];

    let mut last_error = String::new();
    for attempt in 1..=2 {
        let payload = json!({
            "model": model,
            "messages": messages,
            "stream": false,
            "think": false,
            "format": notes_schema(),
            "options": { "temperature": 0.1 },
        });

        let response = client
            .post(url)
            .timeout(REQUEST_TIMEOUT)
            .json(&payload)
            .send()
            .await
            .map_err(|e| format!("Could not reach Ollama at {url}: {e}"))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(format!("Ollama returned {status}: {body}"));
        }

        let body: Value = response
            .json()
            .await
            .map_err(|e| format!("Unreadable Ollama response: {e}"))?;
        let content = body
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        match parse_notes(&content, &valid_ids) {
            Ok(notes) => return Ok(notes),
            Err(e) => {
                warn!("Notes validation failed (attempt {attempt}): {e}");
                last_error = e.clone();
                messages.push(json!({
                    "role": "user",
                    "content": format!(
                        "Previous output failed validation: {e}. Return corrected JSON only, with valid evidence_segment_ids."
                    ),
                }));
            }
        }
    }

    Err(format!("Ollama notes validation failed: {last_error}"))
}

fn parse_notes(content: &str, valid_ids: &[String]) -> Result<MeetingNotes, String> {
    let mut data: Value =
        serde_json::from_str(content).map_err(|e| format!("Model did not return JSON: {e}"))?;
    relocate_non_iso_due_dates(&mut data);
    let notes: MeetingNotes =
        serde_json::from_value(data).map_err(|e| format!("Notes do not match the schema: {e}"))?;
    validate_evidence(&notes, valid_ids)?;
    Ok(notes)
}

/// Merge notes from consecutive transcript windows.
///
/// Evidence ids stay valid because every window cites its own segments, so the
/// lists are concatenated and only exact repeats are dropped.
fn merge_notes(mut base: MeetingNotes, next: MeetingNotes) -> MeetingNotes {
    if base.title.trim().is_empty() {
        base.title = next.title;
    }
    if !next.executive_summary.trim().is_empty() {
        if base.executive_summary.trim().is_empty() {
            base.executive_summary = next.executive_summary;
        } else {
            base.executive_summary =
                format!("{}\n\n{}", base.executive_summary.trim(), next.executive_summary.trim());
        }
    }

    extend_unique(&mut base.topics, next.topics, |t| normalise(&t.name));
    extend_unique(&mut base.decisions, next.decisions, |d| normalise(&d.decision));
    extend_unique(&mut base.action_items, next.action_items, |a| normalise(&a.task));
    extend_unique(&mut base.open_questions, next.open_questions, |q| {
        normalise(&q.question)
    });
    extend_unique(&mut base.risks, next.risks, |r| normalise(&r.risk));
    base
}

fn extend_unique<T, F>(target: &mut Vec<T>, incoming: Vec<T>, key: F)
where
    F: Fn(&T) -> String,
{
    let mut seen: Vec<String> = target.iter().map(&key).collect();
    for item in incoming {
        let item_key = key(&item);
        if seen.contains(&item_key) {
            continue;
        }
        seen.push(item_key);
        target.push(item);
    }
}

fn normalise(text: &str) -> String {
    text.trim().to_lowercase()
}

// ============================================================================
// MARKDOWN
// ============================================================================

fn evidence_suffix(ids: &[String]) -> String {
    if ids.is_empty() {
        String::new()
    } else {
        format!(" `[{}]`", ids.join(", "))
    }
}

/// Render notes as markdown for the existing summary editor.
///
/// The leading H1 is how the app names the meeting, so the title stays first.
pub fn to_markdown(notes: &MeetingNotes) -> String {
    let mut out = String::new();
    let title = notes.title.trim();
    out.push_str(&format!(
        "# {}\n\n",
        if title.is_empty() { "Meeting notes" } else { title }
    ));

    out.push_str("## Summary\n\n");
    let summary = notes.executive_summary.trim();
    out.push_str(if summary.is_empty() {
        "None noted in this section."
    } else {
        summary
    });
    out.push_str("\n\n");

    if !notes.topics.is_empty() {
        out.push_str("## Topics\n\n");
        for topic in &notes.topics {
            out.push_str(&format!("### {}\n\n", topic.name.trim()));
            out.push_str(&format!(
                "{}{}\n\n",
                topic.summary.trim(),
                evidence_suffix(&topic.evidence_segment_ids)
            ));
        }
    }

    if !notes.decisions.is_empty() {
        out.push_str("## Decisions\n\n");
        for item in &notes.decisions {
            out.push_str(&format!(
                "- {}{}\n",
                item.decision.trim(),
                evidence_suffix(&item.evidence_segment_ids)
            ));
        }
        out.push('\n');
    }

    if !notes.action_items.is_empty() {
        out.push_str("## Action items\n\n");
        for item in &notes.action_items {
            let mut line = format!("- **{}**", item.task.trim());
            if let Some(owner) = item.owner.as_deref().map(str::trim).filter(|o| !o.is_empty()) {
                line.push_str(&format!(" — {owner}"));
            }
            match (item.due_date.as_deref(), item.due_date_raw.as_deref()) {
                (Some(date), Some(raw)) => line.push_str(&format!(" (due {date}, \"{raw}\")")),
                (Some(date), None) => line.push_str(&format!(" (due {date})")),
                // Wording the resolver did not understand is shown as spoken
                // rather than turned into a date the transcript never stated.
                (None, Some(raw)) => line.push_str(&format!(" (due \"{raw}\", unresolved)")),
                (None, None) => {}
            }
            line.push_str(&evidence_suffix(&item.evidence_segment_ids));
            out.push_str(&line);
            out.push('\n');
        }
        out.push('\n');
    }

    if !notes.open_questions.is_empty() {
        out.push_str("## Open questions\n\n");
        for item in &notes.open_questions {
            out.push_str(&format!(
                "- {}{}\n",
                item.question.trim(),
                evidence_suffix(&item.evidence_segment_ids)
            ));
        }
        out.push('\n');
    }

    if !notes.risks.is_empty() {
        out.push_str("## Risks\n\n");
        for item in &notes.risks {
            out.push_str(&format!(
                "- {}{}\n",
                item.risk.trim(),
                evidence_suffix(&item.evidence_segment_ids)
            ));
        }
        out.push('\n');
    }

    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thursday() -> NaiveDate {
        // 2026-07-30 is a Thursday.
        NaiveDate::from_ymd_opt(2026, 7, 30).unwrap()
    }

    fn segment(id: &str, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            id: id.to_string(),
            start_ms: 0,
            text: text.to_string(),
        }
    }

    fn texts(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(id, text)| (id.to_string(), text.to_string()))
            .collect()
    }

    #[test]
    fn resolves_iso_today_and_tomorrow() {
        assert_eq!(
            resolve_due_date(Some("by 2026-08-03"), thursday()).as_deref(),
            Some("2026-08-03")
        );
        assert_eq!(resolve_due_date(Some("today"), thursday()).as_deref(), Some("2026-07-30"));
        assert_eq!(
            resolve_due_date(Some("tomorrow"), thursday()).as_deref(),
            Some("2026-07-31")
        );
    }

    #[test]
    fn resolves_weekday_to_next_occurrence() {
        assert_eq!(
            resolve_due_date(Some("by Friday"), thursday()).as_deref(),
            Some("2026-07-31")
        );
        // The same weekday means the next one, never the meeting day itself.
        assert_eq!(
            resolve_due_date(Some("by Thursday"), thursday()).as_deref(),
            Some("2026-08-06")
        );
        assert_eq!(
            resolve_due_date(Some("Friday next week"), thursday()).as_deref(),
            Some("2026-08-07")
        );
    }

    #[test]
    fn leaves_wording_it_cannot_resolve_alone() {
        assert_eq!(resolve_due_date(Some("soon"), thursday()), None);
        assert_eq!(resolve_due_date(Some("end of quarter"), thursday()), None);
        assert_eq!(resolve_due_date(None, thursday()), None);
    }

    #[test]
    fn recovers_a_dropped_deadline_from_cited_evidence() {
        let mut notes = MeetingNotes {
            action_items: vec![ActionItem {
                task: "Prepare the pilot test set".to_string(),
                owner: Some("Philippe".to_string()),
                due_date_raw: None,
                due_date: None,
                evidence_segment_ids: vec!["s1".to_string()],
            }],
            ..Default::default()
        };
        let texts = texts(&[("s1", "Prepare the pilot test set by Friday.")]);

        apply_due_dates(&mut notes, thursday(), &texts);

        assert_eq!(notes.action_items[0].due_date.as_deref(), Some("2026-07-31"));
        assert_eq!(notes.action_items[0].due_date_raw.as_deref(), Some("Friday"));
    }

    #[test]
    fn ignores_a_date_without_a_deadline_preposition() {
        let mut notes = MeetingNotes {
            action_items: vec![ActionItem {
                task: "Run the test".to_string(),
                owner: None,
                due_date_raw: None,
                due_date: None,
                evidence_segment_ids: vec!["s1".to_string()],
            }],
            ..Default::default()
        };
        let texts = texts(&[("s1", "Today we are testing the transcription.")]);

        apply_due_dates(&mut notes, thursday(), &texts);

        assert_eq!(notes.action_items[0].due_date, None);
    }

    #[test]
    fn drops_a_decision_its_evidence_does_not_support() {
        let mut notes = MeetingNotes {
            decisions: vec![
                Decision {
                    decision: "Keep audio in memory".to_string(),
                    evidence_segment_ids: vec!["s1".to_string()],
                },
                Decision {
                    decision: "Whisper runs on loopback".to_string(),
                    evidence_segment_ids: vec!["s2".to_string()],
                },
            ],
            ..Default::default()
        };
        let texts = texts(&[
            ("s1", "We agreed to keep all captured sound in memory only."),
            ("s2", "The server listens on a local port."),
        ]);

        prune_unsupported(&mut notes, &texts);

        assert_eq!(notes.decisions.len(), 1);
        assert_eq!(notes.decisions[0].decision, "Keep audio in memory");
    }

    #[test]
    fn keeps_only_questions_the_transcript_actually_asks() {
        let mut notes = MeetingNotes {
            open_questions: vec![
                OpenQuestion {
                    question: "One stream or two?".to_string(),
                    evidence_segment_ids: vec!["s1".to_string()],
                },
                OpenQuestion {
                    question: "Should we go swimming?".to_string(),
                    evidence_segment_ids: vec!["s2".to_string()],
                },
                OpenQuestion {
                    question: "Which backend?".to_string(),
                    evidence_segment_ids: vec!["s3".to_string()],
                },
            ],
            ..Default::default()
        };
        let texts = texts(&[
            ("s1", "Should system audio and the microphone run as two streams?"),
            ("s2", "If the weather stays this hot, we should go swimming."),
            ("s3", "We still need to decide which backend to use."),
        ]);

        prune_unsupported(&mut notes, &texts);

        assert_eq!(notes.open_questions.len(), 2);
        assert_eq!(notes.open_questions[0].question, "One stream or two?");
        assert_eq!(notes.open_questions[1].question, "Which backend?");
    }

    #[test]
    fn moves_spoken_wording_out_of_due_date_before_parsing() {
        let content = r#"{
            "title": "Test",
            "executive_summary": "A test.",
            "topics": [],
            "decisions": [],
            "action_items": [{
                "task": "Prepare the set",
                "owner": "Philippe",
                "due_date_raw": null,
                "due_date": "Friday",
                "evidence_segment_ids": ["s1"]
            }],
            "open_questions": [],
            "risks": []
        }"#;

        let notes = parse_notes(content, &["s1".to_string()]).unwrap();

        assert_eq!(notes.action_items[0].due_date, None);
        assert_eq!(notes.action_items[0].due_date_raw.as_deref(), Some("Friday"));
    }

    #[test]
    fn rejects_evidence_the_transcript_does_not_contain() {
        let content = r#"{
            "title": "Test",
            "executive_summary": "A test.",
            "topics": [],
            "decisions": [{"decision": "We agreed", "evidence_segment_ids": ["ghost"]}],
            "action_items": [],
            "open_questions": [],
            "risks": []
        }"#;

        let error = parse_notes(content, &["s1".to_string()]).unwrap_err();

        assert!(error.contains("Unknown evidence segment id"), "{error}");
    }

    #[test]
    fn refuses_a_non_loopback_endpoint() {
        assert!(assert_loopback("http://127.0.0.1:11434").is_ok());
        assert!(assert_loopback("http://localhost:11434").is_ok());
        assert!(assert_loopback("http://[::1]:11434").is_ok());
        assert!(assert_loopback("http://ollama.example.com:11434").is_err());
        assert!(assert_loopback("https://10.0.0.5").is_err());
    }

    #[test]
    fn splits_long_transcripts_into_windows() {
        let segments: Vec<TranscriptSegment> = (0..40)
            .map(|i| segment(&format!("s{i}"), "A sentence of a reasonable length here."))
            .collect();

        let windows = window_segments(&segments, 400);

        assert!(windows.len() > 1, "expected several windows");
        let total: usize = windows.iter().map(|w| w.len()).sum();
        assert_eq!(total, segments.len(), "no segment may be dropped");
    }

    #[test]
    fn merges_windows_without_repeating_items() {
        let first = MeetingNotes {
            title: "Weekly".to_string(),
            executive_summary: "First half.".to_string(),
            decisions: vec![Decision {
                decision: "Keep audio in memory".to_string(),
                evidence_segment_ids: vec!["s1".to_string()],
            }],
            ..Default::default()
        };
        let second = MeetingNotes {
            title: "Weekly".to_string(),
            executive_summary: "Second half.".to_string(),
            decisions: vec![
                Decision {
                    decision: "keep audio in memory ".to_string(),
                    evidence_segment_ids: vec!["s9".to_string()],
                },
                Decision {
                    decision: "Ship on Friday".to_string(),
                    evidence_segment_ids: vec!["s9".to_string()],
                },
            ],
            ..Default::default()
        };

        let merged = merge_notes(first, second);

        assert_eq!(merged.decisions.len(), 2);
        assert_eq!(merged.executive_summary, "First half.\n\nSecond half.");
    }

    /// End-to-end check against a real Ollama server:
    /// `cargo test --lib summary::notes::live -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "requires a local Ollama server; set NOTES_TEST_MODEL to pick the model"]
    async fn live_notes_from_a_local_ollama_server() {
        let model = std::env::var("NOTES_TEST_MODEL").unwrap_or_else(|_| "qwen3.5:4b".to_string());
        let segments = vec![
            segment("s1", "Good morning, this is the weekly transcription sync."),
            segment(
                "s2",
                "We agreed that captured audio stays in memory and is never written to disk.",
            ),
            segment("s3", "Action item for Philippe."),
            segment("s4", "Prepare the pilot test set by Friday."),
            segment(
                "s5",
                "Should the microphone and system audio run as two separate streams?",
            ),
            segment("s6", "If this heat keeps up we should all go swimming."),
        ];

        let (notes, markdown, windows) = generate_notes(
            &reqwest::Client::new(),
            None,
            &model,
            &segments,
            thursday(),
            8000,
            None,
        )
        .await
        .expect("notes generation should succeed");

        println!("--- windows: {windows} ---\n{markdown}");
        assert!(!notes.action_items.is_empty(), "expected an action item");
        let action = &notes.action_items[0];
        assert_eq!(
            action.due_date.as_deref(),
            Some("2026-07-31"),
            "Friday should resolve to a date: {action:?}"
        );
        assert_eq!(
            action.owner.as_deref().map(str::trim),
            Some("Philippe"),
            "owner named in an earlier segment should carry over: {action:?}"
        );
        assert!(
            notes.open_questions.iter().all(|q| !q.question.to_lowercase().contains("swim")),
            "the swimming remark is not an open question: {:?}",
            notes.open_questions
        );
    }

    #[test]
    fn markdown_starts_with_the_title_and_shows_unresolved_dates() {
        let notes = MeetingNotes {
            title: "Weekly sync".to_string(),
            executive_summary: "We tested transcription.".to_string(),
            action_items: vec![
                ActionItem {
                    task: "Prepare the set".to_string(),
                    owner: Some("Philippe".to_string()),
                    due_date_raw: Some("Friday".to_string()),
                    due_date: Some("2026-07-31".to_string()),
                    evidence_segment_ids: vec!["s1".to_string()],
                },
                ActionItem {
                    task: "Review the exemplar".to_string(),
                    owner: None,
                    due_date_raw: Some("end of quarter".to_string()),
                    due_date: None,
                    evidence_segment_ids: vec![],
                },
            ],
            ..Default::default()
        };

        let markdown = to_markdown(&notes);

        assert!(markdown.starts_with("# Weekly sync\n"), "{markdown}");
        assert!(markdown.contains("## Summary"));
        assert!(markdown.contains("- **Prepare the set** — Philippe (due 2026-07-31, \"Friday\") `[s1]`"));
        assert!(markdown.contains("(due \"end of quarter\", unresolved)"));
        // Empty sections stay out of the notes entirely.
        assert!(!markdown.contains("## Risks"));
    }
}
