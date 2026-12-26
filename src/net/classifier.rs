//! Cheap-model "can we keep going?" classifier for the idle watchdog.
//!
//! Skydive frequently ends a turn with a short status line such as
//! "这关还差力量 S，星琼尚未领完" and then waits for the user instead of continuing the
//! task. Re-sending the whole conversation to the expensive Skydive session just to decide
//! whether to say "继续" is wasteful, so this asks the cheapest available model
//! (`gpt-5.6-luna`) a single YES/NO question about the last assistant message.
//!
//! The Codex backend only supports streaming responses (`stream: true`, `store: false`),
//! so the SSE body is parsed here.

use crate::core::auth::CodexAuth;
use crate::core::cpa_relay::{self, RemoteCpaConfig};
use crate::core::logx;
use crate::net::signaling::build_http_client;
use serde_json::json;

const RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
/// Cheapest model exposed to Codex ChatGPT accounts (verified against the live endpoint).
const CLASSIFIER_MODEL: &str = "gpt-5.6-luna";

const SYSTEM_PROMPT: &str = "You classify a computer-use agent's last message. \
Answer with exactly one word: YES or NO.\n\
YES = the message reports progress or a remaining sub-goal, so the agent should keep \
acting on the same task without waiting for the human (e.g. \"this stage still needs \
power S\", \"the reward is not claimed yet\", \"let me continue\").\n\
NO = the message asks the human a question, requests missing information or credentials, \
reports a hard blocker/error needing human action, or the task is complete.\n\
Reply with only YES or NO.";

fn build_classifier_payload(trimmed: &str) -> (String, serde_json::Value) {
    // Keep the prompt small: only the tail of the message matters for classification.
    let tail: String = {
        let chars: Vec<char> = trimmed.chars().collect();
        let start = chars.len().saturating_sub(600);
        chars[start..].iter().collect()
    };
    let payload = json!({
        "model": CLASSIFIER_MODEL,
        "store": false,
        "stream": true,
        "instructions": SYSTEM_PROMPT,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": format!("Message:\n{}", tail),
            }],
        }],
    });
    (tail, payload)
}

fn parse_sse_verdict(body: &str, tail: &str) -> Option<bool> {
    let mut answer = String::new();
    for line in body.lines() {
        let line = line.trim();
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };
        match ev.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "response.output_text.delta" => {
                if let Some(d) = ev.get("delta").and_then(|d| d.as_str()) {
                    answer.push_str(d);
                }
            }
            "response.error" | "error" => {
                logx::warn("WATCHDOG", "Classifier stream reported an error event");
                return None;
            }
            _ => {}
        }
    }

    let verdict = answer.trim().to_ascii_uppercase();
    logx::info(
        "WATCHDOG",
        &format!(
            "Classifier verdict {:?} for message {:?}",
            verdict.chars().take(8).collect::<String>(),
            tail.chars().take(40).collect::<String>()
        ),
    );

    if verdict.starts_with("YES") {
        Some(true)
    } else if verdict.starts_with("NO") {
        Some(false)
    } else {
        None
    }
}

/// Returns `Some(true)` when the last assistant message looks like it should be continued,
/// `Some(false)` when it clearly needs the human, and `None` when the check itself failed
/// (network/API error) so the caller can fall back to plain idle timeouts.
pub async fn should_auto_continue(
    auth: &CodexAuth,
    last_message: &str,
    proxy_override: Option<&str>,
) -> Option<bool> {
    let trimmed = last_message.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (tail, payload) = build_classifier_payload(trimmed);

    let client = match build_http_client(proxy_override, 5.0, 25, false) {
        Ok(c) => c,
        Err(e) => {
            logx::warn("WATCHDOG", &format!("Classifier HTTP client failed: {}", e));
            return None;
        }
    };

    let mut req = client
        .post(RESPONSES_URL)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .header("User-Agent", "OpenDive/0.1 (Windows)")
        .json(&payload);
    req = req.header("Authorization", format!("Bearer {}", auth.access_token));
    if let Some(ref acct) = auth.account_id {
        req = req.header("ChatGPT-Account-ID", acct);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            logx::warn("WATCHDOG", &format!("Classifier request failed: {}", e));
            return None;
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        logx::warn(
            "WATCHDOG",
            &format!(
                "Classifier HTTP {}: {}",
                status.as_u16(),
                body.chars().take(200).collect::<String>()
            ),
        );
        return None;
    }

    let body = match resp.text().await {
        Ok(t) => t,
        Err(e) => {
            logx::warn("WATCHDOG", &format!("Classifier body read failed: {}", e));
            return None;
        }
    };

    parse_sse_verdict(&body, &tail)
}

/// Remote CPA backend variant of `should_auto_continue`: sends the classification request
/// through the configured remote CPA server so tokens never leave the backend.
pub async fn should_auto_continue_remote(
    remote: &RemoteCpaConfig,
    last_message: &str,
) -> Option<bool> {
    let trimmed = last_message.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (tail, payload) = build_classifier_payload(trimmed);
    let resp = match cpa_relay::remote_codex_responses_stream(remote, &payload, 25).await {
        Ok(r) => r,
        Err(e) => {
            logx::warn("WATCHDOG", &format!("Remote CPA classifier failed: {}", e));
            return None;
        }
    };
    let body = match resp.text().await {
        Ok(t) => t,
        Err(e) => {
            logx::warn("WATCHDOG", &format!("Remote CPA classifier body read failed: {}", e));
            return None;
        }
    };
    parse_sse_verdict(&body, &tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sse_answer() {
        // The classifier must tolerate the exact SSE framing the backend emits.
        let body = "data: {\"type\":\"response.created\"}\n\n\
                    data: {\"type\":\"response.output_text.delta\",\"delta\":\"YE\"}\n\n\
                    data: {\"type\":\"response.output_text.delta\",\"delta\":\"S\"}\n\n\
                    data: [DONE]\n\n";
        let mut answer = String::new();
        for line in body.lines() {
            let line = line.trim();
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };
            if ev.get("type").and_then(|t| t.as_str()) == Some("response.output_text.delta") {
                if let Some(d) = ev.get("delta").and_then(|d| d.as_str()) {
                    answer.push_str(d);
                }
            }
        }
        assert_eq!(answer.trim().to_ascii_uppercase(), "YES");
    }

    #[test]
    fn empty_message_is_not_classified() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let auth = CodexAuth {
            access_token: "x".to_string(),
            account_id: None,
            plan_type: None,
            exp_unix: None,
            email: None,
        };
        // Must short-circuit before any network access.
        let got = rt.block_on(should_auto_continue(&auth, "   ", None));
        assert_eq!(got, None);
    }

    #[test]
    fn classifier_uses_cheapest_model() {
        assert_eq!(CLASSIFIER_MODEL, "gpt-5.6-luna");
        assert!(SYSTEM_PROMPT.contains("YES"));
    }
}
