#![cfg(target_os = "linux")]

use agent_harness_core::{
    AgentRuntime, ApprovalDecision, ApprovalError, ApprovalProvider, ApprovalRequest, BoxFuture,
    CancellationToken, DirectExecutor, JournalTurnState, JsonlEventStore, LayeredContextCompiler,
    ModelAdapter, ModelError, ModelRequest, ModelResponse, PreparedToolCall, ReceiptStatus,
    RuntimeError, RuntimeEvent, Tool, ToolCall, ToolError, ToolExecutionContext, ToolExecutor,
    ToolOutput, ToolRegistry, TurnId,
};
use ohmu_core::{ChangeProposal, ContentHash, PageChange, PageId};
use ohmu_engine::Wiki;
use ohmu_nausicaa::{maintenance_policy, register_maintenance_tools};
use serde_json::json;
use std::os::unix::{fs::MetadataExt, process::ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{env, fs, thread};
use tempfile::tempdir;

const CONTENT: &str = "# Note\n\nRestart fixture.\n";
const FIXTURE_DIR: &str = "NAUSICAA_PUBLICATION_FIXTURE_DIR";
const CUT_POINT: &str = "NAUSICAA_PUBLICATION_CUT_POINT";

struct Publisher(ContentHash);

impl ModelAdapter for Publisher {
    fn complete<'a>(
        &'a self,
        request: ModelRequest,
    ) -> BoxFuture<'a, Result<ModelResponse, ModelError>> {
        Box::pin(async move {
            assert!(request.tools.iter().any(|tool| tool.name == "ohmu_apply"));
            Ok(ModelResponse::tool_calls(vec![ToolCall::new(
                "ohmu_apply",
                json!({ "draft_id": self.0 }),
            )]))
        })
    }
}

struct ApprovePublication(ContentHash);

impl ApprovalProvider for ApprovePublication {
    fn request<'a>(
        &'a self,
        request: ApprovalRequest,
    ) -> BoxFuture<'a, Result<ApprovalDecision, ApprovalError>> {
        Box::pin(async move {
            assert_eq!(request.action.tool_name, "ohmu_apply");
            assert_eq!(request.action.arguments["operation_id"], json!(self.0));
            Ok(ApprovalDecision::Approved {
                action: request.action,
            })
        })
    }
}

struct RecoveryOnly;

impl ModelAdapter for RecoveryOnly {
    fn complete<'a>(&'a self, _: ModelRequest) -> BoxFuture<'a, Result<ModelResponse, ModelError>> {
        panic!("recovery called the model");
    }
}

impl ToolExecutor for RecoveryOnly {
    fn execute<'a>(
        &'a self,
        _: Arc<dyn Tool>,
        _: PreparedToolCall,
        _: ToolExecutionContext,
    ) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        panic!("recovery called the executor");
    }
}

struct StopAtBoundary {
    marker: PathBuf,
    after_commit: bool,
}

impl ToolExecutor for StopAtBoundary {
    fn execute<'a>(
        &'a self,
        tool: Arc<dyn Tool>,
        prepared: PreparedToolCall,
        context: ToolExecutionContext,
    ) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        Box::pin(async move {
            // The runtime has persisted execution-start before entering this method.
            if self.after_commit {
                let output = DirectExecutor.execute(tool, prepared, context).await?;
                assert_eq!(output.value["state"], "committed");
            }
            fs::write(&self.marker, []).unwrap();
            std::future::pending().await
        })
    }
}

#[tokio::test]
#[ignore = "launched and killed by the parent test"]
async fn publication_worker() {
    let root = PathBuf::from(env::var_os(FIXTURE_DIR).unwrap());
    let wiki = Arc::new(Wiki::init(root.join("wiki"), "restart fixture").unwrap());
    let draft = wiki
        .stage(ChangeProposal {
            summary: "Create note".into(),
            pages: vec![PageChange {
                page_id: PageId::new("note").unwrap(),
                expected_revision: None,
                content: CONTENT.into(),
                citations: vec![],
            }],
        })
        .unwrap();
    let expected_operation = wiki.prepare_apply(&draft.id).unwrap().operation_id;
    let mut tools = ToolRegistry::new();
    register_maintenance_tools(&mut tools, wiki).unwrap();
    let runtime = AgentRuntime::new(
        Arc::new(Publisher(draft.id)),
        Arc::new(JsonlEventStore::open(root.join("events.jsonl")).unwrap()),
        Arc::new(LayeredContextCompiler::new()),
        tools,
        Arc::new(maintenance_policy()),
    )
    .with_approval_provider(Arc::new(ApprovePublication(expected_operation)))
    .with_executor(Arc::new(StopAtBoundary {
        marker: root.join("ready"),
        after_commit: env::var(CUT_POINT).unwrap() == "after-commit",
    }));
    let thread = runtime.start_thread().unwrap();
    runtime
        .run_resumable_turn(
            &thread,
            TurnId::new(),
            "Publish the note",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    panic!("the worker must stop at the execution boundary");
}

struct Worker(Child);

impl Worker {
    fn kill_at_marker(mut self, marker: &Path) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !marker.exists() {
            assert_eq!(self.0.try_wait().unwrap(), None, "worker exited early");
            assert!(
                Instant::now() < deadline,
                "worker did not reach the boundary"
            );
            thread::sleep(Duration::from_millis(10));
        }
        self.0.kill().unwrap();
        assert_eq!(self.0.wait().unwrap().signal(), Some(9));
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None) | Err(_)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[tokio::test]
async fn publication_restart_preserves_unknown_or_reconciles_by_operation_id() {
    for cut_point in ["before-effect", "after-commit"] {
        let root = tempdir().unwrap();
        let root = root.path();
        let worker = Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", "publication_worker", "--nocapture"])
            .env(FIXTURE_DIR, root)
            .env(CUT_POINT, cut_point)
            .spawn()
            .unwrap();
        Worker(worker).kill_at_marker(&root.join("ready"));

        let journal = root.join("events.jsonl");
        let original_bytes = fs::read(&journal).unwrap();
        let first: agent_harness_core::EventEnvelope =
            serde_json::from_slice(original_bytes.split(|&byte| byte == b'\n').next().unwrap())
                .unwrap();
        let thread = first.thread_id;
        let wiki = Arc::new(Wiki::open(root.join("wiki")).unwrap());
        let mut tools = ToolRegistry::new();
        register_maintenance_tools(&mut tools, wiki.clone()).unwrap();
        let runtime = AgentRuntime::new(
            Arc::new(RecoveryOnly),
            Arc::new(JsonlEventStore::open(&journal).unwrap()),
            Arc::new(LayeredContextCompiler::new()),
            tools,
            Arc::new(maintenance_policy()),
        )
        .with_executor(Arc::new(RecoveryOnly));
        assert_eq!(fs::read(&journal).unwrap(), original_bytes);
        let events = runtime.events(&thread).unwrap();
        let last = events.last().unwrap();
        let RuntimeEvent::ToolExecutionStarted { prepared } = &last.event else {
            panic!("expected an execution-start without a receipt");
        };
        let turn = last.turn_id.as_ref().unwrap();
        let operation: ContentHash =
            serde_json::from_value(prepared.action.arguments["operation_id"].clone()).unwrap();
        let status = runtime.turn_status(&thread, turn).unwrap().unwrap();
        assert!(matches!(
            status.state,
            JournalTurnState::RecoveryRequired { .. }
        ));
        assert_eq!(status.unknown_call_ids, [prepared.call_id.clone()]);
        assert!(matches!(
            runtime
                .resume_turn(&thread, turn.clone(), CancellationToken::new())
                .await,
            Err(RuntimeError::TurnNotResumable { .. })
        ));

        let page = root.join("wiki/pages/note.md");
        let published_inode = fs::metadata(&page).ok().map(|metadata| metadata.ino());
        let report = runtime.recover(&thread).unwrap();
        assert_eq!(report.turns_marked_failed, [turn.clone()]);
        assert_eq!(report.receipts_recorded.len(), 1);
        let receipt = &report.receipts_recorded[0];
        assert_eq!(receipt.call_id, prepared.call_id);
        assert_eq!(receipt.action.as_ref(), Some(&prepared.action));
        assert_eq!(receipt.status, ReceiptStatus::Unknown);
        let status = runtime.turn_status(&thread, turn).unwrap().unwrap();
        assert!(matches!(status.state, JournalTurnState::Failed { .. }));
        assert_eq!(status.unknown_call_ids, [prepared.call_id.clone()]);

        // Reconciliation is a host lookup against Ohmu's durable operation ledger.
        let operations = wiki.operations().unwrap();
        if cut_point == "after-commit" {
            assert_eq!(operations.len(), 1);
            assert_eq!(wiki.operation(&operation).unwrap()["state"], "committed");
            assert_eq!(fs::read_to_string(&page).unwrap(), CONTENT);
            assert_eq!(Some(fs::metadata(&page).unwrap().ino()), published_inode);
        } else {
            assert!(operations.is_empty());
            assert!(wiki.operation(&operation).is_err());
            assert!(!page.try_exists().unwrap());
        }
        let recovered = runtime.events(&thread).unwrap();
        assert_eq!(&recovered[..events.len()], events);
        assert_eq!(recovered.len(), events.len() + 2);
        let recovered_bytes = fs::read(&journal).unwrap();
        assert_eq!(runtime.recover(&thread).unwrap(), Default::default());
        assert_eq!(fs::read(&journal).unwrap(), recovered_bytes);
    }
}
