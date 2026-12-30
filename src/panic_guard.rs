//! Panic containment helpers for the server, background workers and debugger.
//!
//! Release builds unwind so a single bad request can be reported and skipped
//! instead of terminating the process. The panic hook logs one concise line.

use std::any::Any;
use std::sync::Once;

static HOOK: Once = Once::new();

fn payload_text(payload: &(dyn Any + Send)) -> String {
    let text = if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".to_owned()
    };
    let single: String = text
        .chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .take(300)
        .collect();
    single.trim().to_owned()
}

pub fn install_hook() {
    HOOK.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let thread = std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_owned();
            let message = payload_text(info.payload());
            let location = info
                .location()
                .map(|loc| format!("{}:{}", loc.file(), loc.line()))
                .unwrap_or_default();
            if location.is_empty() {
                eprintln!("arro-jls: panic in {thread}: {message}");
            } else {
                eprintln!("arro-jls: panic in {thread}: {message} ({location})");
            }
        }));
    });
}

/// Hidden fault-injection hook used by tests; only active when explicitly enabled.
pub fn test_hook_enabled() -> bool {
    std::env::var_os("ARRO_JLS_TEST_PANIC").is_some()
}

pub fn test_marker(text: &str) -> bool {
    test_hook_enabled() && text.contains("__ARRO_TEST_PANIC__")
}
