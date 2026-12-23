//! Offline growth probe. See ../JOURNAL_PROBE.md for reproduction.
use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use agent_harness_app_server::AppServer;
use agent_harness_core::{
    AgentRuntime, BoxFuture, CapabilityPolicy, EventEnvelope, JsonlEventStore,
    LayeredContextCompiler, ModelAdapter, ModelError, ModelRequest, ModelResponse, RuntimeEvent,
    StopReason, ThreadId, ToolRegistry, TurnId,
};
use serde_json::{Value, json};

const THREAD: &str = "thread_synthetic_history";
const PAUSED: &str = "turn_paused_at_model_boundary";
const REQUESTS: usize = 20;
const CURSOR_EVENTS: u64 = 20;
const USER_TEXT: &str = "Synthetic user input for the journal replay growth probe.";
const MODEL_TEXT: &str = "Synthetic model output for the journal replay growth probe.";

struct UnusedModel;

impl ModelAdapter for UnusedModel {
    fn complete(&self, _: ModelRequest) -> BoxFuture<'_, Result<ModelResponse, ModelError>> {
        panic!("read-only probe entered the model")
    }
}

fn generate(path: &Path, historical_turns: u64) -> Result<(), Box<dyn Error>> {
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let mut output = BufWriter::new(file);
    let mut sequence = 0;
    let mut append = |turn: Option<&TurnId>, event| -> Result<(), Box<dyn Error>> {
        serde_json::to_writer(
            &mut output,
            &EventEnvelope {
                id: format!("event_{sequence:08}").into(),
                sequence,
                at_unix_ms: 1_800_000_000_000 + u128::from(sequence),
                thread_id: ThreadId::from(THREAD),
                turn_id: turn.cloned(),
                event,
            },
        )?;
        writeln!(output)?;
        sequence += 1;
        Ok(())
    };
    append(None, RuntimeEvent::ThreadStarted)?;
    let input = || RuntimeEvent::UserMessage {
        content: USER_TEXT.into(),
    };
    let request = || RuntimeEvent::ModelRequestStarted { iteration: 0 };
    for index in 0..historical_turns {
        let turn = TurnId::from(format!("turn_history_{index:08}"));
        for event in [
            RuntimeEvent::TurnStarted,
            input(),
            request(),
            RuntimeEvent::AssistantMessage {
                content: MODEL_TEXT.into(),
                tool_calls: Vec::new(),
                stop_reason: StopReason::EndTurn,
                usage: Default::default(),
            },
            RuntimeEvent::TurnCompleted {
                content: MODEL_TEXT.into(),
            },
        ] {
            append(Some(&turn), event)?;
        }
    }
    let turn = TurnId::from(PAUSED);
    for event in [
        RuntimeEvent::TurnStarted,
        input(),
        RuntimeEvent::TurnResumable {
            version: 1,
            max_model_iterations: 8,
        },
        request(),
    ] {
        append(Some(&turn), event)?;
    }
    output.flush()?;
    Ok(())
}

fn measure(
    server: &AppServer,
    method: &str,
    params: Value,
    response: &mut Vec<u8>,
) -> Result<f64, Box<dyn Error>> {
    let request = format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
        })
    );
    response.clear();
    server.serve(request.as_bytes(), &mut *response)?;
    let mut durations = [0.0; REQUESTS];
    for elapsed in &mut durations {
        response.clear();
        let start = Instant::now();
        server.serve(request.as_bytes(), &mut *response)?;
        *elapsed = start.elapsed().as_secs_f64() * 1000.0;
    }
    durations.sort_by(f64::total_cmp);
    Ok((durations[REQUESTS / 2 - 1] + durations[REQUESTS / 2]) / 2.0)
}

fn server(store: JsonlEventStore) -> AppServer {
    let runtime = Arc::new(AgentRuntime::new(
        Arc::new(UnusedModel),
        Arc::new(store),
        Arc::new(LayeredContextCompiler::new()),
        ToolRegistry::new(),
        Arc::new(CapabilityPolicy::deny_by_default()),
    ));
    AppServer::new(runtime)
}

// One operation per process so a full response cannot inflate another RSS sample.
fn sample(path: &Path, operation: &str, target: &str) -> Result<(), Box<dyn Error>> {
    if !path.is_file() {
        return Err("missing journal".into());
    }
    let start = Instant::now();
    let store = JsonlEventStore::open(path)?;
    if operation == "reopen" {
        eprintln!("{}", start.elapsed().as_nanos());
        return Ok(());
    }
    let (method, params) = match operation {
        "status" => (
            "turn/status",
            json!({"thread_id": THREAD, "turn_id": target}),
        ),
        "cursor" => (
            "thread/events",
            json!({"thread_id": THREAD, "after_sequence": target.parse::<u64>()?}),
        ),
        "full" => ("thread/events", json!({"thread_id": THREAD})),
        _ => return Err("unknown sample operation".into()),
    };
    let mut response = Vec::new();
    let ms = measure(&server(store), method, params, &mut response)?;
    eprintln!("{}", (ms * 1e6).round() as u128);
    std::io::stdout().write_all(&response)?;
    Ok(())
}

fn probe(path: &Path, events: u64) -> Result<(), Box<dyn Error>> {
    let size = fs::metadata(path)?.len();
    let start = Instant::now();
    let store = JsonlEventStore::open(path)?;
    let restart = start.elapsed().as_secs_f64() * 1000.0;
    let server = server(store);
    let mut response = Vec::new();
    let status = measure(
        &server,
        "turn/status",
        json!({"thread_id": THREAD, "turn_id": PAUSED}),
        &mut response,
    )?;
    let status_result: Value = serde_json::from_slice(&response)?;
    assert_eq!(
        status_result["result"]["state"],
        json!({"status": "resumable", "next_model_iteration": 0})
    );
    let cursor = measure(
        &server,
        "thread/events",
        json!({
            "thread_id": THREAD, "after_sequence": events - CURSOR_EVENTS - 1,
        }),
        &mut response,
    )?;
    let cursor_result: Value = serde_json::from_slice(&response)?;
    assert_eq!(
        cursor_result["result"].as_array().unwrap().len() as u64,
        CURSOR_EVENTS
    );
    let full = measure(
        &server,
        "thread/events",
        json!({"thread_id": THREAD}),
        &mut response,
    )?;
    assert_eq!(
        response
            .as_slice()
            .split(|byte| *byte == b':')
            .filter(|key| key.ends_with(br#""sequence""#))
            .count() as u64,
        events
    );
    println!(
        "{events} events, {size} bytes, restart {restart:.2} ms, status {status:.2} ms, cursor {cursor:.2} ms, full {full:.2} ms"
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.len() == 4 && args[0] == "sample" {
        return sample(Path::new(&args[1]), &args[2], &args[3]);
    }
    let [mode, path, historical_turns] = args.as_slice() else {
        return Err(
            "usage: journal_probe <generate|probe> <journal-path> <historical-turns>".into(),
        );
    };
    let turns = historical_turns.parse::<u64>()?;
    let events = turns
        .checked_mul(5)
        .and_then(|count| count.checked_add(5))
        .filter(|count| *count > CURSOR_EVENTS)
        .ok_or("invalid turn count")?;
    let path = Path::new(path);
    match mode.as_str() {
        "generate" => generate(path, turns),
        "probe" if path.is_file() => probe(path, events),
        "probe" => Err("generate the journal before probing".into()),
        _ => Err("expected generate or probe".into()),
    }
}
