//! Read-only paginated projection of the original Codex conversation.
use super::codex_control::{CodexControlService, ControlResult};
use super::codex_endpoint::RpcFailure;
use polar_station_protocol::CodexBindingV1;
use polar_station_session::{
    ConversationCursor, ConversationPage, ConversationPart, ConversationRole,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const ITEM_LIMIT: usize = 20;
const PAGE_BYTES: usize = 8 * 1024;

impl CodexControlService {
    pub fn conversation_revision(binding: &CodexBindingV1) -> ControlResult<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(binding).map_err(|_| "invalid_binding")?)))
    }

    pub async fn read_conversation(
        &self,
        binding: &CodexBindingV1,
        before: Option<ConversationCursor>,
    ) -> ControlResult<ConversationPage> {
        if binding.owner_host_id != self.owner {
            return Err("owner_mismatch");
        }
        let revision = Self::conversation_revision(binding)?;
        let mut cursor = before.unwrap_or_else(|| ConversationCursor {
            revision: revision.clone(),
            provider_cursor: None,
            item_index: 0,
            bytes_read: 0,
            anchor_item: None,
        });
        if cursor.revision != revision
            || usize::from(cursor.item_index) >= ITEM_LIMIT
            || cursor
                .provider_cursor
                .as_ref()
                .is_some_and(|value| value.is_empty() || value.len() > 1024)
        {
            return Err("cursor_expired");
        }
        let client = self.endpoint(&binding.endpoint_id).await?;
        for _ in 0..3 {
            let response = client
                .request(
                    "thread/items/list",
                    json!({
                        "threadId": binding.thread_id,
                        "cursor": cursor.provider_cursor,
                        "limit": ITEM_LIMIT,
                        "sortDirection": "desc",
                    }),
                )
                .await
                .map_err(RpcFailure::code)?;
            let page = project(response, cursor)?;
            cursor = match &page.next {
                Some(next) if page.parts.is_empty() => next.clone(),
                _ => return Ok(page),
            };
        }
        Ok(ConversationPage {
            revision,
            parts: Vec::new(),
            next: Some(cursor),
            fingerprint: None,
            unchanged: false,
        })
    }
}

fn message(entry: &Value) -> Option<(String, ConversationRole, String)> {
    let item = &entry["item"];
    let id = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(entry["turnId"].as_str()?, item["id"].as_str()?)).ok()?
        )
    );
    let (role, text) = match item["type"].as_str()? {
        "userMessage" => (
            ConversationRole::User,
            item["content"]
                .as_array()?
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        "agentMessage" if item["phase"].is_null() || item["phase"] == "final_answer" => (
            ConversationRole::Assistant,
            item["text"].as_str()?.to_owned(),
        ),
        _ => return None,
    };
    (!text.trim().is_empty()).then_some((id, role, text))
}

fn project(response: Value, mut cursor: ConversationCursor) -> ControlResult<ConversationPage> {
    let entries = response["data"]
        .as_array()
        .filter(|entries| entries.len() <= ITEM_LIMIT)
        .ok_or("invalid_codex_response")?;
    let start = usize::from(cursor.item_index);
    if start > entries.len() || (start == entries.len() && cursor.bytes_read > 0) {
        return Err("cursor_expired");
    }

    let mut parts = Vec::new();
    let mut remaining = PAGE_BYTES;
    for (index, entry) in entries.iter().enumerate().skip(start) {
        let bytes_read = if index == start {
            cursor.bytes_read as usize
        } else {
            0
        };
        let Some((id, role, text)) = message(entry) else {
            if index == start && (bytes_read > 0 || cursor.anchor_item.is_some()) {
                return Err("cursor_expired");
            }
            continue;
        };
        if index == start
            && cursor
                .anchor_item
                .as_ref()
                .is_some_and(|expected| expected != &id)
        {
            return Err("cursor_expired");
        }
        let end = text
            .len()
            .checked_sub(bytes_read)
            .filter(|&end| end > 0 && text.is_char_boundary(end))
            .ok_or("cursor_expired")?;
        let mut offset = end.saturating_sub(remaining);
        while !text.is_char_boundary(offset) {
            offset += 1;
        }
        if offset > 0 {
            cursor.anchor_item = Some(id.clone());
        }
        if offset < end {
            parts.push(ConversationPart {
                id,
                role,
                client_id: entry["item"]["clientId"].as_str().map(str::to_owned),
                turn_id: entry["turnId"].as_str().map(str::to_owned),
                time_ms: ["startedAtMs", "completedAtMs"].iter().find_map(|key|
                    entry["item"][*key].as_i64().or_else(|| entry[*key].as_i64()).filter(|t| *t > 0)),
                offset: u32::try_from(offset).map_err(|_| "invalid_codex_response")?,
                text: text[offset..end].to_owned(),
            });
            remaining -= end - offset;
        }
        if offset > 0 {
            cursor.item_index = index as u8;
            cursor.bytes_read =
                u32::try_from(text.len() - offset).map_err(|_| "invalid_codex_response")?;
            return Ok(ConversationPage {
                revision: cursor.revision.clone(),
                parts,
                next: Some(cursor),
                fingerprint: None,
                unchanged: false,
            });
        }
    }
    let revision = cursor.revision;
    let next = match response["nextCursor"].as_str() {
        None => None,
        Some(next)
            if !next.is_empty()
                && next.len() <= 1024
                && Some(next) != cursor.provider_cursor.as_deref() =>
        {
            Some(ConversationCursor {
                revision: revision.clone(),
                provider_cursor: Some(next.into()),
                item_index: 0,
                bytes_read: 0,
                anchor_item: None,
            })
        }
        Some(_) => return Err("invalid_codex_response"),
    };
    Ok(ConversationPage {
        revision,
        parts,
        next,
        fingerprint: None,
        unchanged: false,
    })
}


