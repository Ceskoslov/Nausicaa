//! Optional line-oriented JSON-RPC control plane.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::{BufRead, BufWriter, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread;

use agent_harness_core::{
    AgentRuntime, CancellationToken, EventEnvelope, JournalTurnState, RuntimeError, ThreadId,
    TurnId,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TurnRunState {
    Running,
    Completed { content: String },
    Failed { error: String },
    Cancelled,
}

#[derive(Clone)]
struct TurnControl {
    thread_id: ThreadId,
    cancellation: CancellationToken,
    state: TurnRunState,
}

enum TurnRequest {
    Start { input: String, resumable: bool },
    Resume,
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ServerError {
    #[error("JSON-RPC input error: {0}")]
    Input(String),
    #[error("JSON-RPC output error: {0}")]
    Output(String),
}

#[derive(Clone, Debug, Serialize)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn invalid_request(message: impl Into<String>) -> Self {
        Self {
            code: -32600,
            message: message.into(),
        }
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: message.into(),
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum RpcResult {
    Json(Value),
    Events(Vec<EventEnvelope>),
}

#[derive(Serialize)]
#[serde(untagged)]
enum RpcBody {
    Success { result: RpcResult },
    Failure { error: RpcError },
}

#[derive(Serialize)]
struct RpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(flatten)]
    body: RpcBody,
}

impl RpcResponse {
    fn new(id: Value, result: Result<RpcResult, RpcError>) -> Self {
        let body = match result {
            Ok(result) => RpcBody::Success { result },
            Err(error) => RpcBody::Failure { error },
        };
        Self {
            jsonrpc: "2.0",
            id,
            body,
        }
    }
}

pub struct AppServer {
    runtime: Arc<AgentRuntime>,
    turns: Arc<Mutex<BTreeMap<TurnId, TurnControl>>>,
}

impl AppServer {
    #[must_use]
    pub fn new(runtime: Arc<AgentRuntime>) -> Self {
        Self {
            runtime,
            turns: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Handles one JSON-RPC value. Notifications (requests without `id`) are
    /// executed but return `None`.
    pub fn handle_value(&self, request: Value) -> Option<Value> {
        let response = self.respond(request)?;
        Some(serde_json::to_value(&response).unwrap_or_else(|error| {
            json!({
                "jsonrpc": "2.0", "id": response.id,
                "error": { "code": -32603, "message": error.to_string() }
            })
        }))
    }

    fn respond(&self, request: Value) -> Option<RpcResponse> {
        let id = request.get("id").cloned();
        let result = self.dispatch(&request);
        id.map(|id| RpcResponse::new(id, result))
    }

    pub fn serve<R, W>(&self, reader: R, writer: W) -> Result<(), ServerError>
    where
        R: BufRead,
        W: Write,
    {
        let mut writer = BufWriter::new(writer);
        for line in reader.lines() {
            let line = line.map_err(|error| ServerError::Input(error.to_string()))?;
            if line.trim().is_empty() {
                continue;
            }
            let response = match serde_json::from_str::<Value>(&line) {
                Ok(request) => self.respond(request),
                Err(error) => Some(RpcResponse::new(
                    Value::Null,
                    Err(RpcError {
                        code: -32700,
                        message: error.to_string(),
                    }),
                )),
            };
            if let Some(response) = response {
                serde_json::to_writer(&mut writer, &response)
                    .map_err(|error| ServerError::Output(error.to_string()))?;
                writer
                    .write_all(b"\n")
                    .and_then(|()| writer.flush())
                    .map_err(|error| ServerError::Output(error.to_string()))?;
            }
        }
        Ok(())
    }

    fn dispatch(&self, request: &Value) -> Result<RpcResult, RpcError> {
        if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(RpcError::invalid_request("jsonrpc must be `2.0`"));
        }
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_request("method must be a string"))?;
        let params = request.get("params").unwrap_or(&Value::Null);
        match method {
            "server/health" => Ok(json!({ "status": "ok" })),
            "thread/start" => {
                let thread_id = self.runtime.start_thread().map_err(runtime_error)?;
                Ok(json!({ "thread_id": thread_id }))
            }
            "thread/events" => {
                let thread_id = thread_param(params)?;
                let events = match params.get("after_sequence").and_then(Value::as_u64) {
                    Some(sequence) => self.runtime.events_after(&thread_id, sequence),
                    None => self.runtime.events(&thread_id),
                }
                .map_err(runtime_error)?;
                // Match the JSON value path's number range before writing the
                // response so a legacy out-of-range timestamp yields an RPC error.
                if let Some(event) = events
                    .iter()
                    .find(|event| event.at_unix_ms > u64::MAX.into())
                {
                    serde_json::to_value(event.at_unix_ms)
                        .map_err(|error| RpcError::internal(error.to_string()))?;
                }
                return Ok(RpcResult::Events(events));
            }
            "thread/recover" => {
                let thread_id = thread_param(params)?;
                let report = self.runtime.recover(&thread_id).map_err(runtime_error)?;
                serde_json::to_value(report).map_err(|error| RpcError::internal(error.to_string()))
            }
            "turn/start" => self.start_turn(params),
            "turn/resume" => self.resume_turn(params),
            "turn/status" => {
                let turn_id = turn_param(params)?;
                if params.get("thread_id").is_some() {
                    let thread_id = thread_param(params)?;
                    let status = self
                        .runtime
                        .turn_status(&thread_id, &turn_id)
                        .map_err(runtime_error)?
                        .ok_or_else(|| RpcError::invalid_params("turn does not exist"))?;
                    return Ok(RpcResult::Json(json!({
                        "thread_id": thread_id,
                        "turn_id": turn_id,
                        "state": status.state,
                        "unknown_call_ids": status.unknown_call_ids,
                    })));
                }
                let turns = self
                    .turns
                    .lock()
                    .map_err(|_| RpcError::internal("turn state lock was poisoned"))?;
                let control = turns
                    .get(&turn_id)
                    .ok_or_else(|| RpcError::invalid_params("turn does not exist"))?;
                Ok(json!({
                    "thread_id": control.thread_id,
                    "turn_id": turn_id,
                    "state": control.state
                }))
            }
            "turn/cancel" => {
                let turn_id = turn_param(params)?;
                let turns = self
                    .turns
                    .lock()
                    .map_err(|_| RpcError::internal("turn state lock was poisoned"))?;
                let control = turns
                    .get(&turn_id)
                    .ok_or_else(|| RpcError::invalid_params("turn does not exist"))?;
                if control.state != TurnRunState::Running {
                    return Err(RpcError::invalid_params("turn is not running"));
                }
                control.cancellation.cancel();
                Ok(json!({ "turn_id": turn_id, "cancellation_requested": true }))
            }
            _ => Err(RpcError {
                code: -32601,
                message: format!("method `{method}` was not found"),
            }),
        }
        .map(RpcResult::Json)
    }

    fn start_turn(&self, params: &Value) -> Result<Value, RpcError> {
        let thread_id = thread_param(params)?;
        self.runtime.events(&thread_id).map_err(runtime_error)?;
        let input = params
            .get("input")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("input must be a string"))?
            .to_owned();
        let resumable = match params.get("resumable") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| RpcError::invalid_params("resumable must be a boolean"))?,
        };
        self.spawn_turn(
            thread_id,
            TurnId::new(),
            TurnRequest::Start { input, resumable },
        )
    }

    fn resume_turn(&self, params: &Value) -> Result<Value, RpcError> {
        let thread_id = thread_param(params)?;
        let turn_id = turn_param(params)?;
        let status = self
            .runtime
            .turn_status(&thread_id, &turn_id)
            .map_err(runtime_error)?
            .ok_or_else(|| RpcError::invalid_params("turn does not exist"))?;
        match status.state {
            JournalTurnState::Resumable { .. } => {
                self.spawn_turn(thread_id, turn_id, TurnRequest::Resume)
            }
            JournalTurnState::RecoveryRequired { reason } => Err(RpcError::invalid_params(reason)),
            _ => Err(RpcError::invalid_params(
                "turn is already active or terminal",
            )),
        }
    }

    fn spawn_turn(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
        request: TurnRequest,
    ) -> Result<Value, RpcError> {
        let cancellation = CancellationToken::new();
        let mut controls = self
            .turns
            .lock()
            .map_err(|_| RpcError::internal("turn state lock was poisoned"))?;
        if controls.get(&turn_id).is_some_and(|control| {
            control.state == TurnRunState::Running || control.thread_id != thread_id
        }) {
            return Err(RpcError::invalid_params("turn ID is already in use"));
        }
        let previous = controls.insert(
            turn_id.clone(),
            TurnControl {
                thread_id: thread_id.clone(),
                cancellation: cancellation.clone(),
                state: TurnRunState::Running,
            },
        );
        let runtime = self.runtime.clone();
        let turns = self.turns.clone();
        let background_turn_id = turn_id.clone();
        let background_thread_id = thread_id.clone();
        let spawned = thread::Builder::new().spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| {
                block_on(async {
                    let thread_id = &background_thread_id;
                    let turn_id = background_turn_id.clone();
                    match request {
                        TurnRequest::Start {
                            input,
                            resumable: false,
                        } => {
                            runtime
                                .run_turn_with_id_and_cancellation(
                                    thread_id,
                                    turn_id,
                                    input,
                                    cancellation,
                                )
                                .await
                        }
                        TurnRequest::Start {
                            input,
                            resumable: true,
                        } => {
                            runtime
                                .run_resumable_turn(thread_id, turn_id, input, cancellation)
                                .await
                        }
                        TurnRequest::Resume => {
                            runtime.resume_turn(thread_id, turn_id, cancellation).await
                        }
                    }
                })
            }));
            if let Ok(mut turns) = turns.lock() {
                if let Some(control) = turns.get_mut(&background_turn_id) {
                    control.state = match result {
                        Ok(Ok(outcome)) => TurnRunState::Completed {
                            content: outcome.content,
                        },
                        Ok(Err(RuntimeError::Cancelled(_))) => TurnRunState::Cancelled,
                        Ok(Err(error)) => TurnRunState::Failed {
                            error: error.to_string(),
                        },
                        Err(_) => TurnRunState::Failed {
                            error: "turn worker panicked".into(),
                        },
                    };
                }
            }
        });
        if let Err(error) = spawned {
            if let Some(control) = previous {
                controls.insert(turn_id, control);
            } else {
                controls.remove(&turn_id);
            }
            return Err(RpcError::internal(error.to_string()));
        }
        Ok(json!({ "thread_id": thread_id, "turn_id": turn_id }))
    }
}

fn thread_param(params: &Value) -> Result<ThreadId, RpcError> {
    params
        .get("thread_id")
        .and_then(Value::as_str)
        .map(ThreadId::from_string)
        .ok_or_else(|| RpcError::invalid_params("thread_id must be a string"))
}

fn turn_param(params: &Value) -> Result<TurnId, RpcError> {
    params
        .get("turn_id")
        .and_then(Value::as_str)
        .map(TurnId::from_string)
        .ok_or_else(|| RpcError::invalid_params("turn_id must be a string"))
}

fn runtime_error(error: RuntimeError) -> RpcError {
    RpcError::internal(error.to_string())
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::yield_now(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use agent_harness_core::{
        BoxFuture, CapabilityPolicy, JsonlEventStore, LayeredContextCompiler, MemoryEventStore,
        ModelAdapter, ModelError, ModelRequest, ModelResponse, ToolRegistry,
    };

    use super::*;

    struct TextModel;

    impl ModelAdapter for TextModel {
        fn complete<'a>(
            &'a self,
            _request: ModelRequest,
        ) -> BoxFuture<'a, Result<ModelResponse, ModelError>> {
            Box::pin(async { Ok(ModelResponse::text("hello")) })
        }
    }

    fn request(id: u64, method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    fn rpc(server: &AppServer, method: &str, params: Value) -> Value {
        let mut output = Vec::new();
        let input = format!("{}\n", request(1, method, params));
        server.serve(input.as_bytes(), &mut output).unwrap();
        serde_json::from_slice(&output).unwrap()
    }

    #[test]
    fn journal_event_responses_match_between_value_and_line_protocols() {
        let runtime = Arc::new(AgentRuntime::new(
            Arc::new(TextModel),
            Arc::new(MemoryEventStore::new()),
            Arc::new(LayeredContextCompiler::new()),
            ToolRegistry::new(),
            Arc::new(CapabilityPolicy::deny_by_default()),
        ));
        let thread = runtime.start_thread().unwrap();
        block_on(runtime.run_turn(&thread, "input on\ntwo lines")).unwrap();
        let server = AppServer::new(runtime);
        let requests = [
            request(1, "thread/events", json!({"thread_id": thread})),
            request(
                2,
                "thread/events",
                json!({"thread_id": thread, "after_sequence": 0}),
            ),
            request(3, "thread/events", json!({"thread_id": "missing"})),
        ];
        let input = format!(
            "{}\n{}\n{}\n{}\n",
            requests[0],
            json!({"jsonrpc": "2.0", "method": "thread/events", "params": {"thread_id": thread}}),
            requests[1],
            requests[2],
        );
        let mut output = Vec::new();
        server.serve(input.as_bytes(), &mut output).unwrap();
        let lines: Vec<Value> = output
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        assert_eq!(
            lines,
            requests.map(|request| server.handle_value(request).unwrap())
        );
        assert_eq!(lines[0]["result"][0]["sequence"], 0);
        assert_eq!(lines[1]["result"][0]["sequence"], 1);
        assert!(lines[2]["error"].is_object());
    }

    struct GatedModel(AtomicBool);

    impl ModelAdapter for GatedModel {
        fn complete<'a>(
            &'a self,
            _: ModelRequest,
        ) -> BoxFuture<'a, Result<ModelResponse, ModelError>> {
            Box::pin(std::future::poll_fn(|_| {
                if self.0.load(Ordering::Acquire) {
                    Poll::Ready(Ok(ModelResponse::text("continued")))
                } else {
                    Poll::Pending
                }
            }))
        }
    }

    #[test]
    fn reconnects_to_legacy_and_resumable_turns_over_json_rpc() {
        let path = std::env::temp_dir().join(format!("nausicaa-app-{}.jsonl", TurnId::new()));
        struct RemoveJournal(std::path::PathBuf);
        impl Drop for RemoveJournal {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let journal = RemoveJournal(path);
        let runtime = |model: Arc<dyn ModelAdapter>| {
            Arc::new(AgentRuntime::new(
                model,
                Arc::new(JsonlEventStore::open(&journal.0).unwrap()),
                Arc::new(LayeredContextCompiler::new()),
                ToolRegistry::new(),
                Arc::new(CapabilityPolicy::deny_by_default()),
            ))
        };
        let legacy = TurnId::new();
        let resumable = TurnId::new();
        let (legacy_thread, resume_thread) = {
            let runtime = runtime(Arc::new(GatedModel(AtomicBool::new(false))));
            let legacy_thread = runtime.start_thread().unwrap();
            let resume_thread = runtime.start_thread().unwrap();
            let mut context = Context::from_waker(Waker::noop());
            assert!(
                std::pin::pin!(runtime.run_turn_with_id_and_cancellation(
                    &legacy_thread,
                    legacy.clone(),
                    "legacy",
                    CancellationToken::new(),
                ))
                .as_mut()
                .poll(&mut context)
                .is_pending()
            );
            assert!(
                std::pin::pin!(runtime.run_resumable_turn(
                    &resume_thread,
                    resumable.clone(),
                    "resume",
                    CancellationToken::new(),
                ))
                .as_mut()
                .poll(&mut context)
                .is_pending()
            );
            (legacy_thread, resume_thread)
        };
        let model = Arc::new(GatedModel(AtomicBool::new(false)));
        let runtime = runtime(model.clone());
        let server = AppServer::new(runtime.clone());
        let legacy_params = json!({ "thread_id": legacy_thread, "turn_id": legacy });
        let resume_params = json!({ "thread_id": resume_thread, "turn_id": resumable });
        let before = runtime.events(&resume_thread).unwrap();
        let legacy_events = runtime.events(&legacy_thread).unwrap();
        assert_eq!(
            rpc(
                &server,
                "thread/events",
                json!({"thread_id": legacy_thread, "after_sequence": legacy_events[0].sequence})
            )["result"],
            json!(legacy_events[1..])
        );
        assert_eq!(
            rpc(
                &server,
                "thread/events",
                json!({"thread_id": resume_thread, "after_sequence": u64::MAX})
            )["result"],
            json!([])
        );
        let missing_thread = ThreadId::new();
        let full_error = rpc(
            &server,
            "thread/events",
            json!({"thread_id": missing_thread}),
        );
        assert_eq!(full_error["error"]["code"], -32603);
        assert_eq!(
            rpc(
                &server,
                "thread/events",
                json!({"thread_id": missing_thread, "after_sequence": u64::MAX})
            ),
            full_error
        );
        assert_eq!(
            rpc(&server, "turn/status", legacy_params.clone())["result"]["state"]["status"],
            "recovery_required"
        );
        assert_eq!(
            rpc(&server, "turn/resume", legacy_params)["error"]["code"],
            -32602
        );
        assert_eq!(
            rpc(&server, "turn/status", resume_params.clone())["result"]["state"],
            json!({"status": "resumable", "next_model_iteration": 0})
        );
        assert_eq!(runtime.events(&resume_thread).unwrap(), before);
        assert_eq!(
            rpc(&server, "turn/resume", resume_params.clone())["result"]["turn_id"],
            json!(resumable)
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        // Release the worker even if a check panics.
        struct ReleaseModel(Arc<GatedModel>);
        impl Drop for ReleaseModel {
            fn drop(&mut self) {
                self.0.0.store(true, Ordering::Release);
            }
        }
        let release = ReleaseModel(model);
        while rpc(&server, "turn/status", resume_params.clone())["result"]["state"]["status"]
            != "running"
        {
            assert!(
                Instant::now() < deadline,
                "continuation did not take ownership"
            );
            thread::yield_now();
        }
        let reconnect = AppServer::new(runtime.clone());
        assert_eq!(
            rpc(&reconnect, "turn/resume", resume_params.clone())["error"]["code"],
            -32602
        );
        assert_eq!(
            rpc(
                &reconnect,
                "thread/recover",
                json!({"thread_id": resume_thread})
            )["error"]["code"],
            -32603
        );
        drop(release);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let result = rpc(&reconnect, "turn/status", resume_params.clone());
            if result["result"]["state"]["status"] == "completed" {
                assert_eq!(result["result"]["state"]["content"], "continued");
                break;
            }
            assert!(Instant::now() < deadline, "continuation did not finish");
            thread::yield_now();
        }
    }

    #[test]
    fn starts_thread_and_background_turn() {
        let runtime = Arc::new(AgentRuntime::new(
            Arc::new(TextModel),
            Arc::new(MemoryEventStore::new()),
            Arc::new(LayeredContextCompiler::new()),
            ToolRegistry::new(),
            Arc::new(CapabilityPolicy::deny_by_default()),
        ));
        let server = AppServer::new(runtime);
        let thread_response = server
            .handle_value(request(1, "thread/start", json!({})))
            .unwrap();
        let thread_id = thread_response["result"]["thread_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let turn_response = server
            .handle_value(request(
                2,
                "turn/start",
                json!({ "thread_id": thread_id, "input": "hi" }),
            ))
            .unwrap();
        let turn_id = turn_response["result"]["turn_id"]
            .as_str()
            .unwrap()
            .to_owned();

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let status = server
                .handle_value(request(3, "turn/status", json!({ "turn_id": turn_id })))
                .unwrap();
            if status["result"]["state"]["status"] == "completed" {
                assert_eq!(status["result"]["state"]["content"], "hello");
                break;
            }
            assert!(Instant::now() < deadline, "turn did not complete");
            thread::yield_now();
        }
    }
}
