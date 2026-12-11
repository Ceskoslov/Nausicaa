use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::approval::{ApprovalDecision, ApprovalProvider, ApprovalRequest, DenyAllApprovals};
use crate::context::{ContextCompiler, ContextError, ContextInput};
use crate::control::{CancellationToken, TaskBudget, TaskBudgetError};
use crate::event::{EventEnvelope, EventObserver, HookPoint, RuntimeEvent};
use crate::executor::{RejectingExecutor, ToolExecutor};
use crate::hook::{HookContext, HookError, HookSet};
use crate::id::{CallId, ThreadId, TurnId};
use crate::model::{
    ModelAdapter, ModelControl, ModelError, ModelProgressObserver, ModelRequest, StopReason,
};
use crate::policy::{CapabilityProjection, PolicyContext, ToolPolicy, project_capabilities};
use crate::protocol::{ReceiptStatus, ToolCall, ToolReceipt, TranscriptMessage};
use crate::recovery::{RecoveryReport, recover_thread};
use crate::resume::{ModelBoundary, NOT_LATEST_TURN, RESUME_VERSION, model_boundary};
use crate::retry::{ModelRetryPolicy, RetryTimer, wait_for_retry};
use crate::store::{
    ActiveThread, EventStore, StoreError, ThreadGuards, TurnEventSnapshot, is_thread_start,
    read_jsonl_thread,
};
use crate::tool::{ToolExecutionContext, ToolRegistry};

#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub max_model_iterations: usize,
    pub workspace: Option<PathBuf>,
    pub tool_metadata: BTreeMap<String, String>,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            max_model_iterations: 32,
            workspace: None,
            tool_metadata: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TurnOutcome {
    pub thread_id: ThreadId,
    pub turn_id: TurnId,
    pub content: String,
    pub model_iterations: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct JournalTurnStatus {
    pub state: JournalTurnState,
    /// Calls whose execution outcome is unknown at this snapshot.
    pub unknown_call_ids: Vec<CallId>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum JournalTurnState {
    Running,
    Completed { content: String },
    Failed { error: String },
    Cancelled,
    Resumable { next_model_iteration: usize },
    RecoveryRequired { reason: String },
}

impl JournalTurnStatus {
    /// Inspect a saved JSONL turn without starting a runtime or repairing the log.
    /// On Linux and macOS, an existing cooperating owner prevents inspection.
    /// Replay uses the complete records preceding an incomplete final JSON value.
    /// A resumable state describes the journal boundary; a runtime still checks
    /// its configuration and acquires thread ownership before continuing.
    pub fn inspect_jsonl(
        path: impl AsRef<Path>,
        thread_id: &ThreadId,
        turn_id: &TurnId,
    ) -> Result<Option<Self>, RuntimeError> {
        let events = read_jsonl_thread(path.as_ref(), thread_id)?;
        let snapshot = TurnEventSnapshot::from_thread(&events, turn_id)
            .ok_or_else(|| RuntimeError::UnknownThread(thread_id.clone()))?;
        Ok(Self::classify(&snapshot, turn_id, false, None))
    }

    fn classify(
        snapshot: &TurnEventSnapshot,
        turn_id: &TurnId,
        running: bool,
        restriction: Option<&'static str>,
    ) -> Option<Self> {
        let mut started = false;
        let mut terminal = None;
        let mut pending = BTreeSet::new();
        let mut unknown = BTreeSet::new();
        for envelope in &snapshot.events {
            match &envelope.event {
                RuntimeEvent::TurnStarted => started = true,
                RuntimeEvent::ToolExecutionStarted { prepared } => {
                    pending.insert(&prepared.call_id);
                }
                RuntimeEvent::ToolReceiptRecorded { receipt } => {
                    pending.remove(&receipt.call_id);
                    if receipt.status == ReceiptStatus::Unknown {
                        unknown.insert(&receipt.call_id);
                    }
                }
                RuntimeEvent::TurnCompleted { content } => {
                    terminal = Some(JournalTurnState::Completed {
                        content: content.clone(),
                    });
                }
                RuntimeEvent::TurnFailed { error } => {
                    terminal = Some(JournalTurnState::Failed {
                        error: error.clone(),
                    });
                }
                RuntimeEvent::TurnCancelled => terminal = Some(JournalTurnState::Cancelled),
                _ => {}
            }
        }
        if !started {
            return None;
        }
        if !running || terminal.is_some() {
            unknown.extend(pending);
        }
        let state = terminal.unwrap_or_else(|| {
            if running {
                return JournalTurnState::Running;
            }
            let boundary = match (restriction, snapshot.latest_start) {
                (Some(reason), _) => Err(reason),
                (None, Some(start)) => model_boundary(&snapshot.events[start..], turn_id),
                (None, None) => Err(NOT_LATEST_TURN),
            };
            match boundary {
                Ok(boundary) => JournalTurnState::Resumable {
                    next_model_iteration: boundary.next_iteration,
                },
                Err(reason) => JournalTurnState::RecoveryRequired {
                    reason: reason.into(),
                },
            }
        });
        Some(Self {
            state,
            unknown_call_ids: unknown.into_iter().cloned().collect(),
        })
    }
}

fn ensure_journal_thread(
    events: &[EventEnvelope],
    thread_id: &ThreadId,
) -> Result<(), RuntimeError> {
    if !events.iter().any(is_thread_start) {
        return Err(RuntimeError::UnknownThread(thread_id.clone()));
    }
    Ok(())
}

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Context(#[from] ContextError),
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error(transparent)]
    Hook(#[from] HookError),
    #[error("thread `{0}` does not exist")]
    UnknownThread(ThreadId),
    #[error("thread `{0}` already has an active turn")]
    ConcurrentTurn(ThreadId),
    #[error("turn `{turn_id}` cannot be resumed: {reason}")]
    TurnNotResumable {
        turn_id: TurnId,
        reason: &'static str,
    },
    #[error("turn `{turn_id}` already exists in thread `{thread_id}`")]
    DuplicateTurn {
        thread_id: ThreadId,
        turn_id: TurnId,
    },
    #[error("model returned an invalid response for turn `{turn_id}`: {reason}")]
    InvalidModelResponse { turn_id: TurnId, reason: String },
    #[error("model stopped without a complete response for turn `{turn_id}`: {stop_reason:?}")]
    IncompleteModelResponse {
        turn_id: TurnId,
        stop_reason: StopReason,
    },
    #[error("model request retry limit ({retries}) exhausted: {last_error}")]
    ModelRetriesExhausted {
        retries: u32,
        #[source]
        last_error: ModelError,
    },
    #[error(transparent)]
    TaskBudget(#[from] TaskBudgetError),
    #[error("turn `{0}` was cancelled")]
    Cancelled(TurnId),
    #[error("turn `{turn_id}` exceeded {maximum} model iterations")]
    MaxModelIterations { turn_id: TurnId, maximum: usize },
    #[error(
        "tool `{tool_name}` may have changed external state, but receipt `{call_id}` could not be persisted: {source}"
    )]
    ReceiptPersistenceUnknown {
        call_id: CallId,
        tool_name: String,
        source: StoreError,
    },
}

/// One event-driven cognitive core. The control plane owns thread/turn calls;
/// the execution plane is replaceable through `ToolExecutor`.
pub struct AgentRuntime {
    model: Arc<dyn ModelAdapter>,
    store: Arc<dyn EventStore>,
    compiler: Arc<dyn ContextCompiler>,
    tools: ToolRegistry,
    policy: Arc<dyn ToolPolicy>,
    policy_context: PolicyContext,
    parent_capabilities: Option<CapabilityProjection>,
    approvals: Arc<dyn ApprovalProvider>,
    executor: Arc<dyn ToolExecutor>,
    hooks: HookSet,
    observers: Vec<Arc<dyn EventObserver>>,
    model_observer: Option<Arc<dyn ModelProgressObserver>>,
    config: RuntimeConfig,
    task_budget: Option<TaskBudget>,
    model_retry: Option<(ModelRetryPolicy, Arc<dyn RetryTimer>)>,
    active_threads: ThreadGuards,
}

impl AgentRuntime {
    #[must_use]
    pub fn new(
        model: Arc<dyn ModelAdapter>,
        store: Arc<dyn EventStore>,
        compiler: Arc<dyn ContextCompiler>,
        tools: ToolRegistry,
        policy: Arc<dyn ToolPolicy>,
    ) -> Self {
        Self {
            model,
            store,
            compiler,
            tools,
            policy,
            policy_context: PolicyContext::default(),
            parent_capabilities: None,
            approvals: Arc::new(DenyAllApprovals),
            executor: Arc::new(RejectingExecutor),
            hooks: HookSet::default(),
            observers: Vec::new(),
            model_observer: None,
            config: RuntimeConfig::default(),
            task_budget: None,
            model_retry: None,
            active_threads: ThreadGuards::default(),
        }
    }

    #[must_use]
    pub fn with_policy_context(mut self, context: PolicyContext) -> Self {
        self.policy_context = context;
        self
    }

    #[must_use]
    pub fn with_parent_capabilities(mut self, parent: CapabilityProjection) -> Self {
        self.parent_capabilities = Some(parent);
        self
    }

    #[must_use]
    pub fn with_approval_provider(mut self, provider: Arc<dyn ApprovalProvider>) -> Self {
        self.approvals = provider;
        self
    }

    #[must_use]
    pub fn with_executor(mut self, executor: Arc<dyn ToolExecutor>) -> Self {
        self.executor = executor;
        self
    }

    #[must_use]
    pub fn with_hooks(mut self, hooks: HookSet) -> Self {
        self.hooks = hooks;
        self
    }

    #[must_use]
    pub fn with_observer(mut self, observer: Arc<dyn EventObserver>) -> Self {
        self.observers.push(observer);
        self
    }

    #[must_use]
    pub fn with_config(mut self, config: RuntimeConfig) -> Self {
        self.config = config;
        self
    }

    #[must_use]
    pub fn with_model_observer(mut self, observer: Arc<dyn ModelProgressObserver>) -> Self {
        self.model_observer = Some(observer);
        self
    }

    /// Scope this runtime to one task when installing a shared time budget.
    #[must_use]
    pub fn with_task_budget(mut self, budget: TaskBudget) -> Self {
        self.task_budget = Some(budget);
        self
    }

    /// Opt in to retrying eligible model errors before accepting a response.
    #[must_use]
    pub fn with_model_retry(
        mut self,
        policy: ModelRetryPolicy,
        timer: Arc<dyn RetryTimer>,
    ) -> Self {
        self.model_retry = Some((policy, timer));
        self
    }

    #[must_use]
    pub fn capabilities(&self) -> CapabilityProjection {
        project_capabilities(
            self.tools.names(),
            self.policy.as_ref(),
            &self.policy_context,
            self.parent_capabilities.as_ref(),
        )
    }

    pub fn start_thread(&self) -> Result<ThreadId, RuntimeError> {
        let thread_id = ThreadId::new();
        self.append(thread_id.clone(), None, RuntimeEvent::ThreadStarted)?;
        Ok(thread_id)
    }

    pub fn events(&self, thread_id: &ThreadId) -> Result<Vec<EventEnvelope>, RuntimeError> {
        let events = self.store.load_thread(thread_id)?;
        ensure_journal_thread(&events, thread_id)?;
        Ok(events)
    }

    /// Read events strictly after a journal sequence in an existing thread.
    pub fn events_after(
        &self,
        thread_id: &ThreadId,
        after_sequence: u64,
    ) -> Result<Vec<EventEnvelope>, RuntimeError> {
        self.store
            .load_thread_after(thread_id, after_sequence)?
            .ok_or_else(|| RuntimeError::UnknownThread(thread_id.clone()))
    }

    /// Read journal status and local ownership without recovering or continuing the turn.
    /// A continuation request checks eligibility and acquires thread ownership again.
    pub fn turn_status(
        &self,
        thread_id: &ThreadId,
        turn_id: &TurnId,
    ) -> Result<Option<JournalTurnStatus>, RuntimeError> {
        let (snapshot, running) = self.thread_guards().snapshot(thread_id, |owner| {
            (
                self.store.load_turn_snapshot(thread_id, turn_id),
                owner == Some(turn_id),
            )
        })?;
        let snapshot = snapshot?.ok_or_else(|| RuntimeError::UnknownThread(thread_id.clone()))?;
        Ok(JournalTurnStatus::classify(
            &snapshot,
            turn_id,
            running,
            self.resume_runtime_restriction(),
        ))
    }

    /// Recovers an exclusively-owned thread and publishes recovered events to
    /// observers. No external action is automatically replayed.
    pub fn recover(&self, thread_id: &ThreadId) -> Result<RecoveryReport, RuntimeError> {
        self.ensure_thread(thread_id)?;
        let _active = self.acquire_thread(thread_id)?;
        self.recover_exclusive(thread_id)
    }

    // The caller must hold the active-thread guard.
    fn recover_exclusive(&self, thread_id: &ThreadId) -> Result<RecoveryReport, RuntimeError> {
        let before = self
            .store
            .load_thread(thread_id)?
            .last()
            .map_or(0, |event| event.sequence.saturating_add(1));
        let report = recover_thread(self.store.as_ref(), thread_id)?;
        if !report.receipts_recorded.is_empty() || !report.turns_marked_failed.is_empty() {
            for event in self.store.load_thread(thread_id)? {
                if event.sequence >= before {
                    self.notify(&event);
                }
            }
        }
        Ok(report)
    }

    pub async fn run_turn(
        &self,
        thread_id: &ThreadId,
        input: impl Into<String>,
    ) -> Result<TurnOutcome, RuntimeError> {
        self.run_turn_with_cancellation(thread_id, input, CancellationToken::new())
            .await
    }

    pub async fn run_turn_with_cancellation(
        &self,
        thread_id: &ThreadId,
        input: impl Into<String>,
        cancellation: CancellationToken,
    ) -> Result<TurnOutcome, RuntimeError> {
        self.run_turn_with_id_and_cancellation(thread_id, TurnId::new(), input, cancellation)
            .await
    }

    /// Runs a turn with a control-plane supplied id, allowing an app server to
    /// return the id before the background model loop finishes.
    pub async fn run_turn_with_id_and_cancellation(
        &self,
        thread_id: &ThreadId,
        turn_id: TurnId,
        input: impl Into<String>,
        cancellation: CancellationToken,
    ) -> Result<TurnOutcome, RuntimeError> {
        self.start_turn(thread_id, turn_id, input.into(), cancellation, false)
            .await
    }

    /// Start a turn that can later resume at a durable model request boundary.
    /// Version 1 excludes runtime hooks and process-local task budgets.
    pub async fn run_resumable_turn(
        &self,
        thread_id: &ThreadId,
        turn_id: TurnId,
        input: impl Into<String>,
        cancellation: CancellationToken,
    ) -> Result<TurnOutcome, RuntimeError> {
        self.ensure_resumable_runtime(&turn_id)?;
        self.start_turn(thread_id, turn_id, input.into(), cancellation, true)
            .await
    }

    /// Explicitly continue the latest resumable turn from its durable boundary.
    /// The host supplies the current authorized runtime configuration.
    pub async fn resume_turn(
        &self,
        thread_id: &ThreadId,
        turn_id: TurnId,
        cancellation: CancellationToken,
    ) -> Result<TurnOutcome, RuntimeError> {
        self.ensure_thread(thread_id)?;
        let active = self.acquire_thread(thread_id)?;
        let events = self.store.load_thread(thread_id)?;
        let mut boundary = self
            .continuation_boundary(&events, &turn_id)
            .map_err(|reason| RuntimeError::TurnNotResumable {
                turn_id: turn_id.clone(),
                reason,
            })?;
        boundary.max_iterations = boundary
            .max_iterations
            .min(self.config.max_model_iterations);
        active.set_turn(turn_id.clone())?;
        self.append(
            thread_id.clone(),
            Some(turn_id.clone()),
            RuntimeEvent::TurnResumed {
                iteration: boundary.next_iteration,
            },
        )?;
        let transcript = transcript_from_events(&events);
        drop(events);
        self.run_model_loop(thread_id, turn_id, cancellation, boundary, transcript)
            .await
    }

    fn ensure_resumable_runtime(&self, turn_id: &TurnId) -> Result<(), RuntimeError> {
        if let Some(reason) = self.resume_runtime_restriction() {
            return Err(RuntimeError::TurnNotResumable {
                turn_id: turn_id.clone(),
                reason,
            });
        }
        Ok(())
    }

    fn resume_runtime_restriction(&self) -> Option<&'static str> {
        (self.task_budget.is_some() || !self.hooks.is_empty())
            .then_some("version 1 requires a runtime without hooks or a process-local task budget")
    }

    fn continuation_boundary(
        &self,
        events: &[EventEnvelope],
        turn_id: &TurnId,
    ) -> Result<ModelBoundary, &'static str> {
        if let Some(reason) = self.resume_runtime_restriction() {
            return Err(reason);
        }
        model_boundary(events, turn_id)
    }

    async fn start_turn(
        &self,
        thread_id: &ThreadId,
        turn_id: TurnId,
        input: String,
        cancellation: CancellationToken,
        resumable: bool,
    ) -> Result<TurnOutcome, RuntimeError> {
        self.ensure_thread(thread_id)?;
        let active = self.acquire_thread(thread_id)?;
        let cancellation = cancellation.with_task_budget(self.task_budget.clone());
        self.ensure_turn_unused(thread_id, &turn_id)?;
        self.recover_exclusive(thread_id)?;
        active.set_turn(turn_id.clone())?;
        self.append(
            thread_id.clone(),
            Some(turn_id.clone()),
            RuntimeEvent::TurnStarted,
        )?;
        self.append(
            thread_id.clone(),
            Some(turn_id.clone()),
            RuntimeEvent::UserMessage { content: input },
        )?;
        if resumable {
            self.append(
                thread_id.clone(),
                Some(turn_id.clone()),
                RuntimeEvent::TurnResumable {
                    version: RESUME_VERSION,
                    max_model_iterations: self.config.max_model_iterations,
                },
            )?;
        }
        let transcript = transcript_from_events(&self.store.load_thread(thread_id)?);
        self.run_model_loop(
            thread_id,
            turn_id,
            cancellation,
            ModelBoundary::initial(self.config.max_model_iterations),
            transcript,
        )
        .await
    }

    async fn run_model_loop(
        &self,
        thread_id: &ThreadId,
        turn_id: TurnId,
        cancellation: CancellationToken,
        boundary: ModelBoundary,
        mut transcript: Vec<TranscriptMessage>,
    ) -> Result<TurnOutcome, RuntimeError> {
        let capabilities = self.capabilities();
        let visible_names: Vec<String> = capabilities.visible_names().map(str::to_owned).collect();
        let visible_tools = self
            .tools
            .definitions_for(visible_names.iter().map(String::as_str));
        let mut seen_call_ids = boundary.seen_call_ids;

        for iteration in boundary.next_iteration..boundary.max_iterations {
            if cancellation.is_cancelled() {
                return self.cancel_turn(thread_id, &turn_id, &cancellation, &[]);
            }

            let compiled = match self.compiler.compile(ContextInput {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
                transcript: transcript.clone(),
            }) {
                Ok(compiled) => compiled,
                Err(error) => {
                    self.fail_turn(thread_id, &turn_id, error.to_string())?;
                    return Err(error.into());
                }
            };

            let hook_context = HookContext {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
                iteration,
            };
            if let Err(error) = self.hooks.before_model(&hook_context, &compiled) {
                self.record_hook_failure(thread_id, &turn_id, HookPoint::BeforeModel, &error)?;
                self.fail_turn(thread_id, &turn_id, error.to_string())?;
                return Err(error.into());
            }

            self.append(
                thread_id.clone(),
                Some(turn_id.clone()),
                RuntimeEvent::ContextCompiled {
                    iteration,
                    prompt_segments: compiled.prompt.len(),
                    message_count: compiled.messages.len(),
                    visible_tools: visible_names.clone(),
                },
            )?;
            if cancellation.is_cancelled() {
                return self.cancel_turn(thread_id, &turn_id, &cancellation, &[]);
            }
            let pending_request = iteration == boundary.next_iteration && boundary.request_started;
            if !pending_request {
                self.append(
                    thread_id.clone(),
                    Some(turn_id.clone()),
                    RuntimeEvent::ModelRequestStarted { iteration },
                )?;
            }

            let request = ModelRequest {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
                iteration,
                context: compiled,
                tools: visible_tools.clone(),
            };
            let mut retries = if pending_request { boundary.retries } else { 0 };
            let mut delay = self.model_retry.as_ref().map(|(policy, _)| {
                // Even a one-nanosecond delay saturates Duration before 128 doublings.
                (0..retries.min(128))
                    .fold(policy.initial_delay(), |delay, _| policy.next_delay(delay))
            });
            let response = loop {
                if cancellation.is_cancelled() {
                    return self.cancel_turn(thread_id, &turn_id, &cancellation, &[]);
                }
                let error = match self
                    .model
                    .complete_controlled(
                        request.clone(),
                        ModelControl {
                            cancellation: cancellation.clone(),
                            observer: self.model_observer.clone(),
                        },
                    )
                    .await
                {
                    Ok(response) => break response,
                    Err(error) => error,
                };
                if cancellation.is_cancelled() {
                    return self.cancel_turn(thread_id, &turn_id, &cancellation, &[]);
                }
                let retry_policy = self.model_retry.as_ref().filter(|_| error.retryable);
                let Some(((policy, timer), current_delay)) = retry_policy.zip(delay) else {
                    self.fail_turn(thread_id, &turn_id, error.to_string())?;
                    return Err(error.into());
                };
                if retries >= policy.max_retries() {
                    let error = RuntimeError::ModelRetriesExhausted {
                        retries,
                        last_error: error,
                    };
                    self.fail_turn(thread_id, &turn_id, error.to_string())?;
                    return Err(error);
                }
                wait_for_retry(timer.as_ref(), current_delay, &cancellation).await;
                delay = Some(policy.next_delay(current_delay));
                if cancellation.is_cancelled() {
                    return self.cancel_turn(thread_id, &turn_id, &cancellation, &[]);
                }
                retries += 1;
                self.append(
                    thread_id.clone(),
                    Some(turn_id.clone()),
                    RuntimeEvent::ModelRequestRetried {
                        iteration,
                        retry: retries,
                    },
                )?;
            };

            if let Err(reason) = validate_tool_calls(&response.tool_calls, &seen_call_ids) {
                self.fail_turn(thread_id, &turn_id, reason.clone())?;
                return Err(RuntimeError::InvalidModelResponse { turn_id, reason });
            }
            seen_call_ids.extend(response.tool_calls.iter().map(|call| call.id.clone()));

            self.append(
                thread_id.clone(),
                Some(turn_id.clone()),
                RuntimeEvent::AssistantMessage {
                    content: response.content.clone(),
                    tool_calls: response.tool_calls.clone(),
                    stop_reason: response.stop_reason,
                    usage: response.usage.clone(),
                },
            )?;
            transcript.push(TranscriptMessage::Assistant {
                content: response.content.clone(),
                tool_calls: response.tool_calls.clone(),
            });

            // Retain partial output for inspection, but never execute calls from
            // an incomplete response or report it as successful completion.
            let stop_error = match response.stop_reason {
                StopReason::MaxTokens | StopReason::Other => {
                    Some(RuntimeError::IncompleteModelResponse {
                        turn_id: turn_id.clone(),
                        stop_reason: response.stop_reason,
                    })
                }
                StopReason::ToolUse if response.tool_calls.is_empty() => {
                    Some(RuntimeError::InvalidModelResponse {
                        turn_id: turn_id.clone(),
                        reason: "tool-use stop has no tool calls".to_owned(),
                    })
                }
                StopReason::EndTurn if !response.tool_calls.is_empty() => {
                    Some(RuntimeError::InvalidModelResponse {
                        turn_id: turn_id.clone(),
                        reason: "end-turn stop contains tool calls".to_owned(),
                    })
                }
                _ => None,
            };
            if let Some(error) = stop_error {
                for call in &response.tool_calls {
                    self.record_receipt(
                        thread_id,
                        &turn_id,
                        ToolReceipt::denied(
                            call.id.clone(),
                            call.name.clone(),
                            None,
                            error.to_string(),
                        ),
                        false,
                    )?;
                }
                self.fail_turn(thread_id, &turn_id, error.to_string())?;
                return Err(error);
            }

            if cancellation.is_cancelled() {
                return self.cancel_turn(thread_id, &turn_id, &cancellation, &response.tool_calls);
            }

            if response.tool_calls.is_empty() {
                self.append(
                    thread_id.clone(),
                    Some(turn_id.clone()),
                    RuntimeEvent::TurnCompleted {
                        content: response.content.clone(),
                    },
                )?;
                return Ok(TurnOutcome {
                    thread_id: thread_id.clone(),
                    turn_id,
                    content: response.content,
                    model_iterations: iteration + 1,
                });
            }

            for (index, call) in response.tool_calls.iter().enumerate() {
                if cancellation.is_cancelled() {
                    return self.cancel_turn(
                        thread_id,
                        &turn_id,
                        &cancellation,
                        &response.tool_calls[index..],
                    );
                }
                let receipt = self
                    .handle_tool_call(
                        thread_id,
                        &turn_id,
                        iteration,
                        call,
                        &capabilities,
                        cancellation.clone(),
                    )
                    .await?;
                transcript.push(TranscriptMessage::Tool { receipt });
            }
            if cancellation.is_cancelled() {
                return self.cancel_turn(thread_id, &turn_id, &cancellation, &[]);
            }
        }

        self.fail_turn(
            thread_id,
            &turn_id,
            format!(
                "maximum model iterations ({}) exceeded",
                boundary.max_iterations
            ),
        )?;
        Err(RuntimeError::MaxModelIterations {
            turn_id,
            maximum: boundary.max_iterations,
        })
    }

    async fn handle_tool_call(
        &self,
        thread_id: &ThreadId,
        turn_id: &TurnId,
        iteration: usize,
        call: &ToolCall,
        capabilities: &CapabilityProjection,
        cancellation: CancellationToken,
    ) -> Result<ToolReceipt, RuntimeError> {
        use crate::policy::Access;

        let access = capabilities.access(&call.name);
        let Some(tool) = self.tools.get(&call.name) else {
            let receipt = ToolReceipt::denied(
                call.id.clone(),
                call.name.clone(),
                None,
                "tool is not registered",
            );
            self.record_receipt(thread_id, turn_id, receipt.clone(), false)?;
            return Ok(receipt);
        };
        if access == Access::Deny {
            let receipt = ToolReceipt::denied(
                call.id.clone(),
                call.name.clone(),
                None,
                "tool is denied by the effective capability projection",
            );
            self.record_receipt(thread_id, turn_id, receipt.clone(), false)?;
            return Ok(receipt);
        }

        let execution_context = ToolExecutionContext {
            thread_id: thread_id.clone(),
            turn_id: turn_id.clone(),
            workspace: self.config.workspace.clone(),
            cancellation,
            metadata: self.config.tool_metadata.clone(),
        };
        let prepared = match tool.prepare(call, &execution_context) {
            Ok(prepared) => prepared,
            Err(error) => {
                let receipt = ToolReceipt::malformed(call, error.to_string());
                self.record_receipt(thread_id, turn_id, receipt.clone(), false)?;
                return Ok(receipt);
            }
        };
        if prepared.call_id != call.id || prepared.action.tool_name != call.name {
            let receipt =
                ToolReceipt::malformed(call, "tool preparation changed the call id or tool name");
            self.record_receipt(thread_id, turn_id, receipt.clone(), false)?;
            return Ok(receipt);
        }
        self.append(
            thread_id.clone(),
            Some(turn_id.clone()),
            RuntimeEvent::ToolPrepared {
                prepared: prepared.clone(),
            },
        )?;

        let hook_context = HookContext {
            thread_id: thread_id.clone(),
            turn_id: turn_id.clone(),
            iteration,
        };
        if let Err(error) = self.hooks.before_tool(&hook_context, &prepared) {
            self.record_hook_failure(thread_id, turn_id, HookPoint::BeforeTool, &error)?;
            let receipt = ToolReceipt::denied(
                call.id.clone(),
                call.name.clone(),
                Some(prepared.action),
                error.to_string(),
            );
            self.record_receipt(thread_id, turn_id, receipt.clone(), false)?;
            return Ok(receipt);
        }

        if access == Access::Ask {
            let request = ApprovalRequest {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
                call_id: call.id.clone(),
                action: prepared.action.clone(),
                reason: "effective tool policy requires approval".to_owned(),
            };
            self.append(
                thread_id.clone(),
                Some(turn_id.clone()),
                RuntimeEvent::ApprovalRequested {
                    request: request.clone(),
                },
            )?;
            let decision = self
                .approvals
                .request(request)
                .await
                .unwrap_or_else(|error| ApprovalDecision::Denied {
                    reason: error.to_string(),
                });
            self.append(
                thread_id.clone(),
                Some(turn_id.clone()),
                RuntimeEvent::ApprovalResolved {
                    call_id: call.id.clone(),
                    decision: decision.clone(),
                },
            )?;
            let denial = match decision {
                ApprovalDecision::Approved { action } if action == prepared.action => None,
                ApprovalDecision::Approved { .. } => Some(
                    "approval did not match the exact canonical action; execution was denied"
                        .to_owned(),
                ),
                ApprovalDecision::Denied { reason } => Some(reason),
            };
            if let Some(reason) = denial {
                let receipt = ToolReceipt::denied(
                    call.id.clone(),
                    call.name.clone(),
                    Some(prepared.action),
                    reason,
                );
                self.record_receipt(thread_id, turn_id, receipt.clone(), false)?;
                return Ok(receipt);
            }
        }

        if execution_context.cancellation.is_cancelled() {
            let receipt = ToolReceipt::failed(prepared, "turn stopped before execution began");
            self.record_receipt(thread_id, turn_id, receipt.clone(), false)?;
            return Ok(receipt);
        }
        self.append(
            thread_id.clone(),
            Some(turn_id.clone()),
            RuntimeEvent::ToolExecutionStarted {
                prepared: prepared.clone(),
            },
        )?;
        let receipt = match self
            .executor
            .execute(tool, prepared.clone(), execution_context)
            .await
        {
            Ok(output) => ToolReceipt::succeeded(prepared, output.value),
            Err(crate::tool::ToolError::OutcomeUnknown(reason)) => {
                ToolReceipt::unknown(prepared, reason)
            }
            Err(error) => ToolReceipt::failed(prepared, error.to_string()),
        };
        self.record_receipt(thread_id, turn_id, receipt.clone(), true)?;

        if let Err(error) = self.hooks.after_tool(&hook_context, &receipt) {
            self.record_hook_failure(thread_id, turn_id, HookPoint::AfterTool, &error)?;
            self.fail_turn(thread_id, turn_id, error.to_string())?;
            return Err(error.into());
        }
        Ok(receipt)
    }

    fn ensure_thread(&self, thread_id: &ThreadId) -> Result<(), RuntimeError> {
        ensure_journal_thread(&self.store.load_thread(thread_id)?, thread_id)
    }

    fn ensure_turn_unused(
        &self,
        thread_id: &ThreadId,
        turn_id: &TurnId,
    ) -> Result<(), RuntimeError> {
        let duplicate = self
            .store
            .load_thread(thread_id)?
            .iter()
            .any(|event| event.turn_id.as_ref() == Some(turn_id));
        if duplicate {
            Err(RuntimeError::DuplicateTurn {
                thread_id: thread_id.clone(),
                turn_id: turn_id.clone(),
            })
        } else {
            Ok(())
        }
    }

    fn acquire_thread(&self, thread_id: &ThreadId) -> Result<ActiveThread<'_>, RuntimeError> {
        self.thread_guards()
            .try_acquire(thread_id)?
            .ok_or_else(|| RuntimeError::ConcurrentTurn(thread_id.clone()))
    }

    fn thread_guards(&self) -> &ThreadGuards {
        self.store.thread_guards().unwrap_or(&self.active_threads)
    }

    fn cancel_turn<T>(
        &self,
        thread_id: &ThreadId,
        turn_id: &TurnId,
        cancellation: &CancellationToken,
        unhandled_calls: &[ToolCall],
    ) -> Result<T, RuntimeError> {
        for call in unhandled_calls {
            let receipt = ToolReceipt::denied(
                call.id.clone(),
                call.name.clone(),
                None,
                "turn was cancelled before tool preparation",
            );
            self.record_receipt(thread_id, turn_id, receipt, false)?;
        }
        if cancellation.generation_expired() {
            let error = TaskBudgetError::GenerationTime;
            self.fail_turn(thread_id, turn_id, error.to_string())?;
            return Err(error.into());
        }
        self.append(
            thread_id.clone(),
            Some(turn_id.clone()),
            RuntimeEvent::TurnCancelled,
        )?;
        Err(RuntimeError::Cancelled(turn_id.clone()))
    }

    fn fail_turn(
        &self,
        thread_id: &ThreadId,
        turn_id: &TurnId,
        error: String,
    ) -> Result<(), RuntimeError> {
        self.append(
            thread_id.clone(),
            Some(turn_id.clone()),
            RuntimeEvent::TurnFailed { error },
        )?;
        Ok(())
    }

    fn record_receipt(
        &self,
        thread_id: &ThreadId,
        turn_id: &TurnId,
        receipt: ToolReceipt,
        execution_crossed: bool,
    ) -> Result<(), RuntimeError> {
        let result = self.append(
            thread_id.clone(),
            Some(turn_id.clone()),
            RuntimeEvent::ToolReceiptRecorded {
                receipt: receipt.clone(),
            },
        );
        match result {
            Ok(_) => Ok(()),
            Err(RuntimeError::Store(source)) if execution_crossed => {
                Err(RuntimeError::ReceiptPersistenceUnknown {
                    call_id: receipt.call_id,
                    tool_name: receipt.tool_name,
                    source,
                })
            }
            Err(error) => Err(error),
        }
    }

    fn record_hook_failure(
        &self,
        thread_id: &ThreadId,
        turn_id: &TurnId,
        point: HookPoint,
        error: &HookError,
    ) -> Result<(), RuntimeError> {
        self.append(
            thread_id.clone(),
            Some(turn_id.clone()),
            RuntimeEvent::HookFailed {
                hook: error.hook.clone(),
                point,
                reason: error.reason.clone(),
            },
        )?;
        Ok(())
    }

    fn append(
        &self,
        thread_id: ThreadId,
        turn_id: Option<TurnId>,
        event: RuntimeEvent,
    ) -> Result<EventEnvelope, RuntimeError> {
        let envelope = self.store.append(thread_id, turn_id, event)?;
        self.notify(&envelope);
        Ok(envelope)
    }

    fn notify(&self, event: &EventEnvelope) {
        for observer in &self.observers {
            observer.on_event(event);
        }
    }
}

fn transcript_from_events(events: &[EventEnvelope]) -> Vec<TranscriptMessage> {
    events
        .iter()
        .filter_map(|envelope| match &envelope.event {
            RuntimeEvent::UserMessage { content } => Some(TranscriptMessage::User {
                content: content.clone(),
            }),
            RuntimeEvent::AssistantMessage {
                content,
                tool_calls,
                ..
            } => Some(TranscriptMessage::Assistant {
                content: content.clone(),
                tool_calls: tool_calls.clone(),
            }),
            RuntimeEvent::ToolReceiptRecorded { receipt } => Some(TranscriptMessage::Tool {
                receipt: receipt.clone(),
            }),
            _ => None,
        })
        .collect()
}

fn validate_tool_calls(
    calls: &[ToolCall],
    previously_seen: &BTreeSet<CallId>,
) -> Result<(), String> {
    let mut current = BTreeSet::new();
    for call in calls {
        if call.id.as_str().trim().is_empty() {
            return Err("model returned a tool call with an empty id".to_owned());
        }
        if call.name.trim().is_empty() {
            return Err(format!("tool call `{}` has an empty tool name", call.id));
        }
        if previously_seen.contains(&call.id) || !current.insert(call.id.clone()) {
            return Err(format!(
                "tool call id `{}` was reused within the same turn",
                call.id
            ));
        }
    }
    Ok(())
}
