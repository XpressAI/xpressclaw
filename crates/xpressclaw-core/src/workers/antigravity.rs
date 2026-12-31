//! Antigravity's ACP server can report a provider failure as the final reply.

use rusqlite::OptionalExtension;

use super::acp::AcpSessionStart;
use crate::db::Database;
use crate::error::{Error, Result};

pub(super) const INVALID_MEDIA: &str = "⚠ INVALID_ARGUMENT (code 400): Unable to process input: the file or media data is empty, corrupted, or malformed.";

// The built-in viewer can attach a workspace DOCX as media even when the
// original prompt was text-only. File discovery happens inside the harness.
const DOCX_GUIDANCE: &str = "For .docx files, extract text and tables locally with a document parser or unzip -p on word/document.xml. Keep DOCX binaries out of the file viewer and media inputs.";

pub(super) fn is_slash_command(prompt: &str) -> bool {
    prompt
        .split_whitespace()
        .next()
        .and_then(|first| first.strip_prefix('/'))
        .is_some_and(|name| !name.contains('/'))
}

pub(super) fn prepare_prompt(prompt: &mut String) {
    if prompt.trim().is_empty() || is_slash_command(prompt) {
        return;
    }
    prompt.push_str("\n\n");
    prompt.push_str(DOCX_GUIDANCE);
}

pub(super) fn failure(message: &str) -> Error {
    Error::Backend(format!("Antigravity: {message}"))
}

// A successful attempt and a later failed turn can share one mutable session.
// Both resume and fork carry its rejected media forward. Check the selected
// session, including warnings recorded as successful replies by older builds.
pub(super) fn task_session(
    db: &Database,
    agent_id: &str,
    start: AcpSessionStart,
) -> Result<AcpSessionStart> {
    let native_id = match &start {
        AcpSessionStart::New => return Ok(start),
        AcpSessionStart::Resume(id)
        | AcpSessionStart::Fork(id)
        | AcpSessionStart::IsolatedFork(id) => id,
    };
    let rejected = db.with_conn(|conn| {
        conn.query_row(
            "SELECT (status = 'completed' AND result IS ?3)
                 OR (status = 'failed' AND error_message IS ?4)
             FROM work_attempts
             WHERE session_id = ?1 AND runner = 'antigravity' AND native_session_id = ?2
               AND status IN ('completed', 'failed')
             ORDER BY COALESCE(completed_at, created_at) DESC, rowid DESC LIMIT 1",
            rusqlite::params![
                agent_id,
                native_id,
                INVALID_MEDIA,
                failure(INVALID_MEDIA).to_string()
            ],
            |row| row.get::<_, bool>(0),
        )
        .optional()
    })?;
    Ok(if rejected == Some(true) {
        AcpSessionStart::New
    } else {
        start
    })
}

/// Whether the latest terminal attempt on this thread ended with an Antigravity
/// media rejection, so the next turn cannot rely on that session's memory.
pub(super) fn thread_ended_with_rejected_media(
    db: &Database,
    task_id: &str,
    thread_id: &str,
    exclude_attempt_id: &str,
) -> Result<bool> {
    let rejected = db.with_conn(|conn| {
        conn.query_row(
            "SELECT runner = 'antigravity'
                AND ((status = 'completed' AND result IS ?4)
                     OR (status = 'failed' AND error_message IS ?5))
             FROM work_attempts
             WHERE task_id = ?1 AND COALESCE(thread_id, task_id) = ?2
               AND id != ?3
               AND status IN ('completed', 'failed')
             ORDER BY COALESCE(completed_at, created_at) DESC, rowid DESC LIMIT 1",
            rusqlite::params![
                task_id,
                thread_id,
                exclude_attempt_id,
                INVALID_MEDIA,
                failure(INVALID_MEDIA).to_string()
            ],
            |row| row.get::<_, bool>(0),
        )
        .optional()
    })?;
    Ok(rejected == Some(true))
}

/// Match a standalone Google provider notice, never a substring of a reply.
pub(super) fn is_terminal_error(message: &str) -> bool {
    let Some((status, detail)) = message.strip_prefix("⚠ ").and_then(|s| s.split_once(": "))
    else {
        return false;
    };
    !detail.trim().is_empty()
        && !detail.contains(['\r', '\n'])
        && matches!(
            status,
            "INVALID_ARGUMENT (code 400)"
                | "FAILED_PRECONDITION (code 400)"
                | "OUT_OF_RANGE (code 400)"
                | "UNAUTHENTICATED (code 401)"
                | "PERMISSION_DENIED (code 403)"
                | "NOT_FOUND (code 404)"
                | "ABORTED (code 409)"
                | "ALREADY_EXISTS (code 409)"
                | "RESOURCE_EXHAUSTED (code 429)"
                | "INTERNAL (code 500)"
                | "UNKNOWN (code 500)"
                | "UNIMPLEMENTED (code 501)"
                | "UNAVAILABLE (code 503)"
                | "DEADLINE_EXCEEDED (code 504)"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docx_guidance_covers_workspace_discovery_and_preserves_commands() {
        for input in ["Find the statement of work", "/workspace/contract.docx"] {
            let mut prompt = input.to_string();
            prepare_prompt(&mut prompt);
            assert!(prompt.starts_with(input));
            assert!(prompt.contains("word/document.xml"));
        }
        for input in ["", "  ", "/usage", "/model name"] {
            let mut prompt = input.to_string();
            prepare_prompt(&mut prompt);
            assert_eq!(prompt, input);
        }
    }

    #[test]
    fn only_standalone_provider_errors_with_matching_status_codes_fail() {
        assert!(is_terminal_error(INVALID_MEDIA));
        assert!(is_terminal_error(
            "⚠ RESOURCE_EXHAUSTED (code 429): Quota exceeded."
        ));
        for text in [
            "INVALID_ARGUMENT (code 400): Invalid file.",
            "⚠ INVALID_ARGUMENT (code 200): Invalid file.",
            "⚠ INVALID_ARGUMENT (code 400): ",
            "> ⚠ INVALID_ARGUMENT (code 400): Invalid file.",
            "⚠ EXAMPLE (code 400): Invalid file.",
        ] {
            assert!(!is_terminal_error(text), "{text}");
        }
    }
}
