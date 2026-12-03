mod options;

use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use agent_harness_context_fs::{FsContextCompiler, FsContextConfig};
use agent_harness_core::{
    Access, AgentRuntime, BoxFuture, CapabilityPolicy, DirectExecutor, JournalTurnStatus,
    JsonlEventStore, ModelAdapter, ModelError, ModelRequest, ModelResponse, PromptLayer,
    PromptSegment, RuntimeConfig, ThreadId, ToolRegistry, TurnId,
};
use agent_harness_executor_process::{
    BubblewrapRunner, LocalProcessRunner, ProcessRunner, register_editing_tools,
    register_workspace_tools,
};
use agent_harness_provider_openai::{CurlTransport, OpenAiCompatibleAdapter};
use agent_harness_tui::{ModelProgressBuffer, TuiConfig, approval_channel, event_channel};

struct DemoModel;

impl ModelAdapter for DemoModel {
    fn complete<'a>(
        &'a self,
        request: ModelRequest,
    ) -> BoxFuture<'a, Result<ModelResponse, ModelError>> {
        Box::pin(async move {
            let input = request
                .context
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    agent_harness_core::TranscriptMessage::User { content } => Some(content),
                    _ => None,
                })
                .cloned()
                .unwrap_or_default();
            Ok(ModelResponse::text(format!("demo response: {input}")))
        })
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments = env::args().skip(1).collect::<Vec<_>>();
    if arguments
        .iter()
        .any(|argument| argument == "--help" || argument == "-h")
    {
        print_help();
        return Ok(());
    }
    if arguments
        .first()
        .is_some_and(|argument| argument == "status")
    {
        return inspect_status(&arguments[1..]);
    }
    let options = options::Options::parse(&arguments, |name| env::var(name).ok())?;
    let workspace = resolve_workspace(options.workspace.as_deref())?;
    let model: Arc<dyn ModelAdapter> = if options.demo {
        Arc::new(DemoModel)
    } else {
        let config = options.provider_config(
            env::var("HARNESS_API_KEY")
                .or_else(|_| env::var("OPENAI_API_KEY"))
                .ok(),
        );
        Arc::new(
            OpenAiCompatibleAdapter::new(config, Arc::new(CurlTransport::new()))
                .with_streaming(!options.no_stream),
        )
    };

    let mut tools = ToolRegistry::new();
    if !options.no_tools {
        let runner: Arc<dyn ProcessRunner> = if options.unsafe_local {
            Arc::new(LocalProcessRunner::new(1_048_576))
        } else {
            Arc::new(BubblewrapRunner::new(&workspace, 1_048_576)?)
        };
        register_workspace_tools(&mut tools, &workspace, runner)?;
        register_editing_tools(&mut tools, &workspace)?;
    }

    let mut context_config = FsContextConfig::new(&workspace, &workspace);
    context_config.stable_segments.push(PromptSegment::new(
        PromptLayer::Stable,
        "agent-harness",
        "You are a coding agent. Inspect before changing files and report verifiable outcomes.",
    ));
    for skill_root in [
        workspace.join(".agents/skills"),
        workspace.join(".codex/skills"),
    ] {
        if skill_root.is_dir() {
            context_config.skill_roots.push(skill_root);
        }
    }
    context_config.max_transcript_groups = Some(options.history_groups);

    let state_directory = workspace.join(".agent-harness");
    fs::create_dir_all(&state_directory)?;
    let (approval_provider, approval_receiver) = approval_channel();
    let (observer, event_receiver) = event_channel();
    let progress = Arc::new(ModelProgressBuffer::open(
        state_directory.join("request-metrics.jsonl"),
    )?);
    let policy = CapabilityPolicy::deny_by_default()
        .grant("read_file", Access::Allow)
        .grant("read_file_page", Access::Allow)
        .grant("search_files", Access::Allow)
        .grant("apply_patch", Access::Ask)
        .grant("write_file", Access::Ask)
        .grant("shell", Access::Ask);
    let runtime = Arc::new(
        AgentRuntime::new(
            model,
            Arc::new(JsonlEventStore::open(state_directory.join("events.jsonl"))?),
            Arc::new(FsContextCompiler::new(context_config)),
            tools,
            Arc::new(policy),
        )
        .with_executor(Arc::new(DirectExecutor))
        .with_approval_provider(approval_provider)
        .with_observer(observer)
        .with_model_observer(progress.clone())
        .with_config(RuntimeConfig {
            workspace: Some(workspace.clone()),
            max_model_iterations: options.max_model_iterations,
            ..RuntimeConfig::default()
        }),
    );
    let thread_id = runtime.start_thread()?;
    agent_harness_tui::run_with_model_progress(
        runtime,
        thread_id,
        event_receiver,
        approval_receiver,
        TuiConfig {
            title: format!("Agent Harness — {}", workspace.display()),
            ..TuiConfig::default()
        },
        progress,
    )?;
    Ok(())
}

fn resolve_workspace(path: Option<&str>) -> io::Result<PathBuf> {
    match path {
        Some(path) => PathBuf::from(path),
        None => env::current_dir()?,
    }
    .canonicalize()
}

fn inspect_status(arguments: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let (thread, turn, workspace) = match arguments {
        [thread, turn] => (thread, turn, None),
        [thread, turn, flag, workspace] if flag == "--workspace" => {
            (thread, turn, Some(workspace.as_str()))
        }
        _ => {
            return Err(
                "usage: agent-harness-tui status <thread-id> <turn-id> [--workspace <path>]".into(),
            );
        }
    };
    let thread_id = ThreadId::from(thread.as_str());
    let turn_id = TurnId::from(turn.as_str());
    let path = resolve_workspace(workspace)?.join(".agent-harness/events.jsonl");
    let status = JournalTurnStatus::inspect_jsonl(&path, &thread_id, &turn_id)
        .map_err(|error| format!("{}: {error}", path.display()))?
        .ok_or_else(|| format!("turn `{turn_id}` does not exist in thread `{thread_id}`"))?;
    let result = serde_json::json!({
        "thread_id": thread_id,
        "turn_id": turn_id,
        "state": status.state,
        "unknown_call_ids": status.unknown_call_ids,
    });
    let mut output = io::stdout().lock();
    serde_json::to_writer_pretty(&mut output, &result)?;
    writeln!(output)?;
    Ok(())
}

fn print_help() {
    println!(
        "agent-harness-tui\n\n\
         agent-harness-tui status <thread-id> <turn-id> [--workspace <path>]\n\
           Inspect a saved turn without starting a session\n\n\
         Options:\n\
           --demo                Use the built-in offline demo model\n\
           --workspace <path>    Workspace and event-store location\n\
           --endpoint <url>      OpenAI-compatible chat completions URL\n\
           --model <name>        Provider model name\n\
           --request-timeout <s> Total model request timeout (1–600; default 120)\n\
           --max-output-tokens <n> Completion cap (1–131072; default 4096)\n\
           --temperature <n>     Sampling temperature (0–2; provider default if absent)\n\
           --max-model-iterations <n> Per-turn request limit (1–128; default 32)\n\
           --history-groups <n>  Retained complete transcript groups (1–2000; default 200)\n\
           --no-stream           Use complete JSON responses instead of SSE\n\
           --no-tools            Disable workspace tools\n\
           --unsafe-local-exec   Run shell on the host instead of Bubblewrap\n\
           -h, --help            Show this help\n\n\
         Environment: HARNESS_API_URL, HARNESS_MODEL, HARNESS_API_KEY, OPENAI_API_KEY,\n\
         HARNESS_REQUEST_TIMEOUT, HARNESS_MAX_OUTPUT_TOKENS, HARNESS_TEMPERATURE,\n\
         HARNESS_MAX_MODEL_ITERATIONS, HARNESS_HISTORY_GROUPS"
    );
}
