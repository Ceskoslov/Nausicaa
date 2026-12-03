use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use agent_harness_core::{
    CanonicalAction, EffectKind, EventStore, JsonlEventStore, PreparedToolCall, RetrySafety,
    RuntimeEvent, StopReason, ThreadId, ToolCall, ToolReceipt, TurnId,
};
use serde_json::{Value, json};

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        let workspace =
            Self(std::env::temp_dir().join(format!("nausicaa-tui-{}", ThreadId::new())));
        fs::create_dir(&workspace.0).unwrap();
        workspace
    }

    fn status(&self, thread: &str, turn: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_agent-harness-tui"))
            .args(["status", thread, turn, "--workspace"])
            .arg(&self.0)
            .env_remove("HARNESS_MODEL")
            .env("HARNESS_REQUEST_TIMEOUT", "invalid")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn read_status(&self, thread: &str, turn: &str) -> Value {
        let output = self.status(thread, turn);
        assert!(output.status.success(), "{:?}", output);
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(status["thread_id"], thread);
        assert_eq!(status["turn_id"], turn);
        status
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn inspects_saved_turns_without_starting_a_session_or_writing_the_log() {
    let workspace = Workspace::new();
    let directory = workspace.0.join(".agent-harness");
    let path = directory.join("events.jsonl");
    assert!(!workspace.status("history", "done").status.success());
    assert!(!directory.exists());

    fs::create_dir(&directory).unwrap();
    let store = JsonlEventStore::open(&path).unwrap();
    let start = |thread: &str, turn: &str, events: Vec<RuntimeEvent>| {
        store
            .append(thread.into(), None, RuntimeEvent::ThreadStarted)
            .unwrap();
        for event in std::iter::once(RuntimeEvent::TurnStarted)
            .chain(std::iter::once(RuntimeEvent::UserMessage {
                content: "fixture".into(),
            }))
            .chain(events)
        {
            store
                .append(thread.into(), Some(TurnId::from(turn)), event)
                .unwrap();
        }
    };
    start(
        "history",
        "done",
        vec![RuntimeEvent::TurnCompleted {
            content: "saved".into(),
        }],
    );
    let resumable = RuntimeEvent::TurnResumable {
        version: 1,
        max_model_iterations: 8,
    };
    let request = RuntimeEvent::ModelRequestStarted { iteration: 0 };
    start(
        "boundary",
        "paused",
        vec![resumable.clone(), request.clone()],
    );
    let call = ToolCall::new("fixture", json!({}));
    let prepared = PreparedToolCall {
        call_id: call.id.clone(),
        action: CanonicalAction::new(
            call.name.clone(),
            call.arguments.clone(),
            EffectKind::ExternalSideEffect,
            RetrySafety::Unsafe,
        ),
    };
    let events = vec![
        resumable,
        request,
        RuntimeEvent::AssistantMessage {
            content: String::new(),
            tool_calls: vec![call.clone()],
            stop_reason: StopReason::ToolUse,
            usage: Default::default(),
        },
        RuntimeEvent::ToolExecutionStarted {
            prepared: prepared.clone(),
        },
    ];
    let mut recovered = events.clone();
    recovered.push(RuntimeEvent::ToolReceiptRecorded {
        receipt: ToolReceipt::unknown(prepared, "outcome could not be reconciled"),
    });
    start("receipt", "recorded-unknown", recovered);
    start("pending-receipt", "interrupted", events);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let locked = workspace.status("history", "done");
        assert!(!locked.status.success());
        assert!(String::from_utf8_lossy(&locked.stderr).contains("already has an owner"));
    }
    drop(store);

    let complete = fs::read(&path).unwrap();
    assert_eq!(complete.last(), Some(&b'\n'));
    fs::write(&path, &complete[..complete.len() - 1]).unwrap();
    assert_eq!(
        workspace.read_status("pending-receipt", "interrupted")["unknown_call_ids"],
        json!([call.id])
    );
    assert_eq!(fs::read(&path).unwrap(), &complete[..complete.len() - 1]);

    fs::write(&path, &complete).unwrap();
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(br#"{"event":{"type":"tool_receipt_recorded""#)
        .unwrap();
    let before = fs::read(&path).unwrap();

    assert_eq!(
        workspace.read_status("history", "done")["state"],
        json!({"status": "completed", "content": "saved"}),
    );
    assert_eq!(
        workspace.read_status("boundary", "paused")["state"],
        json!({"status": "resumable", "next_model_iteration": 0}),
    );
    for (thread, turn) in [
        ("receipt", "recorded-unknown"),
        ("pending-receipt", "interrupted"),
    ] {
        let interrupted = workspace.read_status(thread, turn);
        assert_eq!(interrupted["state"]["status"], "recovery_required");
        assert_eq!(interrupted["unknown_call_ids"], json!([call.id]));
    }
    assert!(!workspace.status("history", "paused").status.success());
    assert!(!workspace.status("missing", "done").status.success());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
}
