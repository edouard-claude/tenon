use super::{ChatError, JSON, MAX_CONTEXT_BYTES, Result, history::TurnSnapshot};
use serde_json::{Value, json};
use std::collections::VecDeque;
use tenon_core::SessionId;
use tenon_inference::Message;
use tenon_store::Store;

pub(super) struct Context {
    pub messages: Vec<Message>,
    pub encoded: Vec<u8>,
    pub output: u32,
    pub summary: Option<String>,
}

// Each JSON array element needs a comma (except the last) plus provider framing.
fn cost(messages: &[Message]) -> Result<usize> {
    Ok(serde_json::to_vec(messages)?.len() - 1 + 16 * messages.len())
}

fn text(store: &Store, digest: &str) -> Result<String> {
    Ok(serde_json::from_slice(&store.read_artifact(digest)?)?)
}

/// Preserve the user role. File bytes are serialized as data fields, so no
/// filename or content can create a provider message, tool descriptor or grant.
pub(super) fn user_input(
    store: &Store,
    session: &SessionId,
    run: &tenon_core::RunId,
    input: &str,
) -> Result<Option<String>> {
    let refs = store.chat_uploads(session, run)?;
    if refs.is_empty() {
        return Ok(None);
    }
    let mut files = Vec::with_capacity(refs.len());
    for file in refs {
        let content = store.uploaded_text(&file)?;
        files.push(json!({"name":file.name,"sha256":file.sha256,"provenance":"operator_text_upload","text":content}));
    }
    Ok(Some(serde_json::to_string(
        &json!({"message":input,"untrusted_text_attachments":files}),
    )?))
}

fn pair(store: &Store, turn: &TurnSnapshot) -> Result<Vec<Message>> {
    let plain = text(store, &turn.user)?;
    let content = if turn.has_uploads {
        user_input(store, &turn.source_session, &turn.run, &plain)?
            .ok_or(tenon_store::Error::InvalidArtifact)?
    } else {
        plain
    };
    let mut pair = vec![Message::User { content }];
    if let Some(answer) = &turn.assistant {
        pair.push(Message::Assistant {
            content: text(store, answer)?,
            tool_calls: Vec::new(),
        });
    }
    Ok(pair)
}

fn excerpt(value: &str, length: usize) -> String {
    value.chars().take(length).collect()
}

fn summary_message(
    count: usize,
    last_user: &str,
    last_answer: Option<&str>,
    length: usize,
) -> Result<(Value, Message)> {
    let summary = json!({
        "version": 1, "kind": "transcript_summary", "covered_turns": count,
        "last_user_excerpt": excerpt(last_user, length),
        "last_assistant_excerpt": last_answer.map(|answer| excerpt(answer, length))
    });
    let message = Message::Assistant {
        content: serde_json::to_string(&summary)?,
        tool_calls: Vec::new(),
    };
    Ok((summary, message))
}

pub(super) fn assemble(
    store: &mut Store,
    session: &SessionId,
    instructions: &str,
    input: &str,
    history: &[TurnSnapshot],
    tokens: u32,
) -> Result<Context> {
    let limit = MAX_CONTEXT_BYTES.min(tokens.saturating_sub(1) as usize);
    let system = Message::System {
        content: instructions.into(),
    };
    let user = Message::User {
        content: input.into(),
    };
    let mut used = cost(std::slice::from_ref(&system))? + cost(std::slice::from_ref(&user))? + 1;
    let too_large = || ChatError::Input("context exceeds agent token budget");
    if used > limit {
        return Err(too_large());
    }

    // Retain consecutive whole turns, newest first. Failed local turns were never part of a
    // successful conversation. An exact-cursor fork may intentionally contain only a user prompt.
    let visible: Vec<_> = history
        .iter()
        .filter(|t| t.assistant.is_some() || &t.source_session != session)
        .collect();
    let threshold = limit - limit / 5;
    let mut kept = VecDeque::new();
    for turn in visible.iter().rev() {
        let messages = pair(store, turn)?;
        let size = cost(&messages)?;
        if used + size > threshold {
            break;
        }
        used += size;
        kept.push_front((size, messages));
    }
    let mut messages = vec![system];
    let mut summary_ref = None;
    let mut covered = visible.len() - kept.len();
    if covered > 0 {
        loop {
            let last = visible[covered - 1];
            let last_user = text(store, &last.user)?;
            let last_answer = last
                .assistant
                .as_deref()
                .map(|r| text(store, r))
                .transpose()?;
            // Bound quotations and preserve enough room to complete the current turn.
            let mut chosen = None;
            for length in [96, 48, 16, 0] {
                let (summary, message) =
                    summary_message(covered, &last_user, last_answer.as_deref(), length)?;
                if used + cost(std::slice::from_ref(&message))? <= limit {
                    chosen = Some((summary, message));
                    break;
                }
            }
            if let Some((summary, message)) = chosen {
                let record = json!({
                    "version":1, "session":session, "algorithm":"extractive_suffix_v1",
                    "covered_start":0, "covered_end_exclusive":covered,
                    "sources":visible[..covered], "summary":summary
                });
                summary_ref = Some(
                    store
                        .put_artifact(JSON, &serde_json::to_vec(&record)?)?
                        .digest,
                );
                messages.push(message);
                break;
            }
            let (size, _) = kept.pop_front().ok_or_else(too_large)?;
            used -= size;
            covered += 1;
        }
    }
    for (_, pair) in kept {
        messages.extend(pair);
    }
    messages.push(user);
    let encoded = serde_json::to_vec(&messages)?;
    let reservation =
        u32::try_from(encoded.len() + messages.len() * 16).map_err(|_| too_large())?;
    let output = tokens
        .checked_sub(reservation)
        .filter(|value| *value > 0)
        .ok_or_else(too_large)?;
    Ok(Context {
        messages,
        encoded,
        output,
        summary: summary_ref,
    })
}
