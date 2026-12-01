//! Launch orchestration: execute a resolved launch plan end to end —
//! download-on-miss → server spawn → readiness → proxy lifecycle → smoke
//! test → agent — plus stop-everything and a health status report.
//!
//! The plan itself is resolved read-only by the launcher library; this module
//! is the one place its effects actually happen.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use localbox_launcher::env::ProcessEnv;
use localbox_launcher::launcher::LlamaLauncher;
use localbox_launcher::orchestrate::{LaunchPlan, LaunchRequest};
use localbox_launcher::permissions::{
    claude_permission_args, codex_bypass_args, localpilot_bypass_toml, resolve_gate, AgentGate,
    GateSource, JsonSettingsStore, Prompter,
};
use localbox_launcher::proxy::{ensure_proxy, ProxyLifecycleError, ProxyOps};
use localbox_launcher::smoke::{evaluate_smoke_reply, format_smoke_failure};
use localx_llama_core::{BackendSession, Launcher, LauncherError};
use localx_llama_runtime::health::{classify_health, health_description, remediation};
use localx_llama_runtime::net::is_port_listening;

use crate::exec::{run_interactive, spawn_server, EnvGuard, LiveProxyOps};
use crate::fetch::{DownloadKind, ModelFetchError, ProgressPrinter};

/// What runs after the model is up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentKind {
    /// Claude Code through the no-think proxy.
    Claude,
    /// LocalPilot (writes `.localpilot.toml` in the working directory).
    LocalPilot,
    /// Codex CLI.
    Codex,
    /// No agent: leave the server (and proxy) serving.
    ServeOnly,
}

impl AgentKind {
    /// The command this agent kind launches, when any.
    #[must_use]
    pub fn program(self) -> Option<&'static str> {
        match self {
            Self::Claude => Some("claude"),
            Self::LocalPilot => Some("localpilot"),
            Self::Codex => Some("codex"),
            Self::ServeOnly => None,
        }
    }
}

/// A live-launch failure, in plain user-facing terms.
#[derive(Debug, thiserror::Error)]
pub enum LiveError {
    /// Resolution failed (model, binary, port, ...).
    #[error("{0}")]
    Launcher(#[from] LauncherError),
    /// A model file could not be downloaded.
    #[error("{0}")]
    Fetch(#[from] ModelFetchError),
    /// The no-think proxy could not be brought up.
    #[error("{0}")]
    Proxy(#[from] ProxyLifecycleError),
    /// The server process failed to start or become ready.
    #[error("the model server did not start: {0}")]
    Server(String),
    /// The model answered the smoke test with degenerate output.
    #[error("{0}")]
    Smoke(String),
    /// The agent could not be launched.
    #[error("could not start {agent}: {reason}")]
    Agent { agent: String, reason: String },
    /// Local file I/O failed.
    #[error("{0}")]
    Io(String),
    /// The operator declined the launch. Not a failure: nothing was started
    /// and nothing was stopped.
    #[error("{0}")]
    Cancelled(String),
    /// Processes that were told to stop were still present after the wait, so
    /// nothing new was started next to them.
    #[error("{0}")]
    StopIncomplete(String),
}

/// What a live launch brought up.
#[derive(Debug, Clone, Default)]
pub struct LaunchOutcome {
    /// The spawned server PID.
    pub server_pid: Option<u32>,
    /// A freshly started proxy PID (`None` = reused or direct).
    pub proxy_pid: Option<u32>,
    /// The smoke reply's visible text (empty when the smoke was skipped).
    pub smoke_text: String,
}

/// Whether the plan routes the agent through the no-think proxy (the
/// endpoint origin points at the proxy listen port rather than the server).
#[must_use]
pub fn uses_proxy(plan: &LaunchPlan) -> bool {
    plan.base_url
        .ends_with(&format!(":{}", plan.proxy.listen_port))
}

/// The permission gate an agent launch is subject to (`ServeOnly` has none).
#[must_use]
fn agent_gate(agent: AgentKind) -> Option<AgentGate> {
    match agent {
        AgentKind::Claude => Some(AgentGate::ClaudeSkipPermissions),
        AgentKind::Codex => Some(AgentGate::CodexBypass),
        AgentKind::LocalPilot => Some(AgentGate::LocalPilotBypass),
        AgentKind::ServeOnly => None,
    }
}

/// A short phrase describing how a gate decision was reached, for the posture
/// line.
fn describe_source(source: &GateSource) -> String {
    match source {
        GateSource::Env(var) => format!("from {var}, this launch only"),
        GateSource::Setting => "from your saved setting".to_string(),
        GateSource::Prompted => "you chose just now (saved)".to_string(),
        GateSource::DefaultOff => "safe default".to_string(),
    }
}

/// A llama-server already running on this host, as far as the process table
/// can describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningModel {
    /// The server process id.
    pub pid: u32,
    /// The port from its own argv, when it carries one.
    pub port: Option<u16>,
    /// The model file it was started with, file name only.
    pub model: Option<String>,
    /// The model path exactly as its argv names it.
    pub path: Option<String>,
    /// Its whole command line, for settings the fields above do not carry.
    pub argv: Vec<String>,
}

/// What to do about a model that is already running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunningModelChoice {
    /// Start this one too.
    Continue,
    /// Stop what is running, then start this one.
    StopFirst,
    /// Start nothing.
    Cancel,
}

/// How a launch decides. `Ask` prompts on a terminal and falls back to the
/// safe answer without one; the rest are preselected, which is what the
/// native-engine retry and a scripted launch need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunningModelPolicy {
    Ask,
    Continue,
    StopFirst,
    Cancel,
}

/// The answer a non-interactive launch gets. Cancelling is the only safe
/// default: a script that silently killed whatever model a colleague — or an
/// agent session — was using would be far worse than one that stops and says
/// why.
pub const NON_INTERACTIVE_RUNNING_CHOICE: RunningModelChoice = RunningModelChoice::Cancel;

/// The model file name from a llama-server argv, if it names one.
fn model_from_argv(argv: &[String]) -> Option<String> {
    let path = model_path_from_argv(argv)?;
    std::path::Path::new(&path)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
}

/// The model path a llama-server argv names, as written.
fn model_path_from_argv(argv: &[String]) -> Option<String> {
    let index = argv.iter().position(|a| a == "-m" || a == "--model")?;
    argv.get(index + 1).cloned()
}

/// The port from a llama-server argv, if it names one.
fn port_from_argv(argv: &[String]) -> Option<u16> {
    let index = argv.iter().position(|a| a == "--port")?;
    argv.get(index + 1)?.parse().ok()
}

/// Describe running models for the prompt, one per line.
#[must_use]
pub fn describe_running(running: &[RunningModel]) -> String {
    running
        .iter()
        .map(|model| {
            let name = model.model.as_deref().unwrap_or("an unnamed model");
            match model.port {
                Some(port) => format!("  {name} on port {port} (pid {})", model.pid),
                None => format!("  {name} (pid {})", model.pid),
            }
        })
        .collect::<Vec<_>>()
        .join(
            "
",
        )
}

/// Read an answer to the already-running prompt.
#[must_use]
pub fn parse_running_answer(input: &str) -> Option<RunningModelChoice> {
    match input.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(RunningModelChoice::Continue),
        "s" | "stop" => Some(RunningModelChoice::StopFirst),
        "n" | "no" | "" => Some(RunningModelChoice::Cancel),
        _ => None,
    }
}

/// Every llama-server running on this host, minus LocalMind's embedding
/// server.
///
/// Deliberately a process scan rather than a port probe: a model started on a
/// non-default `--server-port` is still a model competing for the same GPU,
/// and `LlamaLauncher::current_session` cannot help because it lives in the
/// memory of the process that started it — a second `localbox` cannot see it.
/// The embedding server is a llama-server too and is spared here for the same
/// reason `stop_all` spares it: LocalMind depends on it surviving.
#[must_use]
pub fn running_models(home: &Path) -> Vec<RunningModel> {
    let embed_pid = crate::embed::read_embed_state(home).and_then(|state| state.pid);
    running_models_among(host_processes(), embed_pid)
}

/// One process-table row: enough to recognise a llama-server and describe it.
#[derive(Debug, Clone)]
struct ProcessRow {
    pid: u32,
    name: String,
    argv: Vec<String>,
    /// Process start time (seconds since the epoch), the identity check that
    /// tells a recorded launch from a later program that reused its PID.
    start_time: u64,
}

/// Every process on this host with its command line.
///
/// The command line must be requested explicitly: sysinfo's plain
/// `refresh_processes` leaves it empty, which would make every running model
/// "unnamed" and hide an embedding server's `--embedding` flag.
fn host_processes() -> Vec<ProcessRow> {
    let mut system = sysinfo::System::new();
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::new().with_cmd(sysinfo::UpdateKind::Always),
    );
    system
        .processes()
        .values()
        .map(|process| ProcessRow {
            pid: process.pid().as_u32(),
            name: process.name().to_string_lossy().to_string(),
            argv: process
                .cmd()
                .iter()
                .map(|a| a.to_string_lossy().to_string())
                .collect(),
            start_time: process.start_time(),
        })
        .collect()
}

/// The chat models among `rows`: llama-server processes that are neither the
/// recorded embedding server nor any other embedding server. An embedding
/// server answers `/v1/embeddings`, not chat, so it never makes a launch ask
/// whether to share the machine — whoever started it.
fn running_models_among(rows: Vec<ProcessRow>, embed_pid: Option<u32>) -> Vec<RunningModel> {
    let mut found: Vec<RunningModel> = rows
        .into_iter()
        .filter(|row| is_server_process_name(&row.name))
        .filter(|row| !is_spared_embed_pid(row.pid, embed_pid))
        .filter(|row| !is_embedding_argv(&row.argv))
        .map(|row| RunningModel {
            pid: row.pid,
            port: port_from_argv(&row.argv),
            model: model_from_argv(&row.argv),
            path: model_path_from_argv(&row.argv),
            argv: row.argv,
        })
        .collect();
    found.sort_by_key(|model| model.pid);
    found
}

/// Whether a llama-server argv starts an embedding server.
fn is_embedding_argv(argv: &[String]) -> bool {
    argv.iter()
        .any(|arg| arg == "--embedding" || arg == "--embeddings")
}

/// Ask what to do about the models already running, on a terminal.
///
/// Returns the non-interactive answer without a TTY, and re-asks an
/// unrecognised reply rather than guessing at it.
fn ask_about_running(running: &[RunningModel]) -> RunningModelChoice {
    use std::io::Write;
    if !std::io::stdin().is_terminal() {
        return NON_INTERACTIVE_RUNNING_CHOICE;
    }
    let plural = if running.len() == 1 {
        "model"
    } else {
        "models"
    };
    eprintln!(
        "It looks like you already have a {plural} running:
{}",
        describe_running(running)
    );
    loop {
        eprint!("Start this one anyway [y], stop the running {plural} first [s], or cancel [N]? ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return NON_INTERACTIVE_RUNNING_CHOICE;
        }
        if let Some(choice) = parse_running_answer(&line) {
            return choice;
        }
        eprintln!("Please answer y, s, or n.");
    }
}

/// Settle what happens when a model is already running, before anything is
/// spawned.
///
/// Every entry point that starts a model funnels through `execute_launch`, so
/// this is the one place the question needs asking — the guided picker reaches
/// it as surely as `launch` and `serve` do.
///
/// # Errors
/// [`LiveError::Cancelled`] when the launch is declined; nothing has been
/// started or stopped at that point.
fn settle_running_models(
    policy: RunningModelPolicy,
    home: &Path,
    proxy_port: u16,
) -> Result<(), LiveError> {
    settle_running(policy, &running_models(home), home, proxy_port)
}

/// Apply a running-model policy to an already-scanned list.
fn settle_running(
    policy: RunningModelPolicy,
    running: &[RunningModel],
    home: &Path,
    proxy_port: u16,
) -> Result<(), LiveError> {
    if running.is_empty() {
        // Nothing alive, so nothing to ask about. A server that died leaves no
        // process behind and must not produce a prompt.
        return Ok(());
    }
    let choice = match policy {
        RunningModelPolicy::Ask => ask_about_running(running),
        RunningModelPolicy::Continue => RunningModelChoice::Continue,
        RunningModelPolicy::StopFirst => RunningModelChoice::StopFirst,
        RunningModelPolicy::Cancel => RunningModelChoice::Cancel,
    };
    match choice {
        RunningModelChoice::Continue => Ok(()),
        RunningModelChoice::StopFirst => {
            let report = stop_all(home, &[proxy_port]);
            eprintln!("Stopped {} running model server(s).", report.stopped);
            if report.remaining.is_empty() {
                Ok(())
            } else {
                Err(LiveError::StopIncomplete(describe_stop_remaining(&report)))
            }
        }
        RunningModelChoice::Cancel => Err(LiveError::Cancelled(format!(
            concat!(
                "a model is already running and this launch was cancelled; nothing ",
                "was started or stopped:\n{}"
            ),
            describe_running(running)
        ))),
    }
}

/// The first-run permission prompt for a live launch: asks once on an
/// interactive terminal, declines silently when there is no TTY (a
/// non-interactive session never enables a bypass or persists a choice).
struct TerminalPrompter;

impl Prompter for TerminalPrompter {
    fn ask(&mut self, gate: AgentGate) -> Option<bool> {
        use std::io::Write;
        if !std::io::stdin().is_terminal() {
            return None;
        }
        eprint!(
            "Let {} run without asking permission for each action \
             ({})?\nThis removes the human-in-the-loop that guards against \
             prompt injection — recommended OFF for local models. [y/N]: ",
            gate.label(),
            gate.flag_summary(),
        );
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return None;
        }
        Some(matches!(
            line.trim().to_ascii_lowercase().as_str(),
            "y" | "yes"
        ))
    }
}

/// Resolve the agent's permission gate (env → saved setting → one-time prompt,
/// default OFF), print the posture line, and return the launch args + the extra
/// `.localpilot.toml` block the decision implies. A settings-read failure is
/// treated as the safe default (gated), never as a reason to abort the launch.
fn resolve_agent_gate(agent: AgentKind, home: &Path) -> (Vec<String>, String) {
    let Some(gate) = agent_gate(agent) else {
        return (Vec::new(), String::new());
    };
    let settings_path = home.join(".local-llm").join("settings.json");
    let Ok(mut settings) = JsonSettingsStore::open(&settings_path) else {
        return (Vec::new(), String::new());
    };
    let env = ProcessEnv;
    let mut prompter = TerminalPrompter;
    let decision = resolve_gate(gate, &env, &mut settings, &mut prompter, false);
    eprintln!(
        "Permission posture — {}: {} ({}).",
        gate.label(),
        if decision.enabled {
            "bypass ENABLED"
        } else {
            "approvals required"
        },
        describe_source(&decision.source),
    );
    match gate {
        AgentGate::ClaudeSkipPermissions => (claude_permission_args(&decision), String::new()),
        AgentGate::CodexBypass => (codex_bypass_args(&decision), String::new()),
        AgentGate::LocalPilotBypass => (Vec::new(), localpilot_bypass_toml(&decision)),
    }
}

/// The server log path for a launch.
#[must_use]
pub fn server_log_path(home: &Path, server_port: u16) -> PathBuf {
    home.join(".local-llm")
        .join("logs")
        .join(format!("llama-server-{server_port}.log"))
}

/// The artifacts a resolved plan still has to fetch before its server can
/// start: the GGUF when missing, and the projector/drafter only when the plan
/// loads one and it is not on disk yet.
#[must_use]
pub fn launch_download_kinds(plan: &LaunchPlan) -> Vec<DownloadKind> {
    let mut kinds = Vec::new();
    if !plan.gguf_downloaded {
        kinds.push(DownloadKind::Gguf);
    }
    if plan.vision_module.is_some() && !plan.vision_module_downloaded {
        kinds.push(DownloadKind::VisionModule);
    }
    if plan.draft_module.is_some() && !plan.draft_module_downloaded {
        kinds.push(DownloadKind::DraftModule);
    }
    kinds
}

fn block_on<F: std::future::Future>(future: F) -> Result<F::Output, LiveError> {
    let runtime = tokio::runtime::Runtime::new().map_err(|e| LiveError::Io(e.to_string()))?;
    Ok(runtime.block_on(future))
}

async fn post_smoke(
    base_url: &str,
    model: &str,
    timeout_secs: u32,
    api_key: Option<&str>,
) -> Result<String, String> {
    let body = serde_json::json!({
        "model": model,
        "max_tokens": 64,
        "messages": [{"role": "user", "content": "Reply with the single word: ready"}],
    });
    let client = reqwest::Client::new();
    let mut request = client
        .post(format!("{base_url}/v1/messages"))
        .json(&body)
        .timeout(std::time::Duration::from_secs(u64::from(timeout_secs)));
    if let Some(key) = api_key {
        // A keyed gateway enforces its key on every forwarding request —
        // the smoke test must authenticate like the agent will.
        request = request.bearer_auth(key);
    }
    let response = request.send().await.map_err(|e| e.to_string())?;
    response.text().await.map_err(|e| e.to_string())
}

/// A failed reply check must not strand what this launch just started: the
/// spawned server always goes down; the proxy only when this launch started
/// it (a reused proxy belongs to an earlier launch and keeps serving).
fn cleanup_after_failed_smoke(
    ops: &mut dyn localbox_launcher::proxy::ProxyOps,
    started_proxy: Option<u32>,
    kill_server: impl FnOnce(),
) {
    eprintln!("Stopping what this launch started (the reply check failed).");
    if started_proxy.is_some() {
        localbox_launcher::proxy::stop_owned(ops, started_proxy);
    }
    kill_server();
}

/// Make the model-specific runtime available to both launches and benchmarks.
pub fn ensure_inkling2_runtime(binary: &Path) -> Result<(), LiveError> {
    if !binary.is_file() {
        let root = binary.parent().ok_or_else(|| {
            LiveError::Server(format!(
                "invalid Inkling 2 runtime path {}",
                binary.display()
            ))
        })?;
        eprintln!("Installing the Inkling 2 CUDA runtime …");
        block_on(crate::update::install_inkling2_runtime(root))?.map_err(LiveError::Server)?;
    }
    let devices = localx_llama_runtime::tool::run_tool(
        binary,
        &["--list-devices".into()],
        std::time::Duration::from_secs(15),
    );
    if !devices.is_some_and(|output| {
        output.success
            && output
                .stdout
                .lines()
                .any(|line| line.trim_start().starts_with("CUDA"))
    }) {
        return Err(LiveError::Server(format!(
            "the Inkling 2 runtime at {} detected no CUDA device; check your NVIDIA driver and CUDA runtime libraries",
            binary.display()
        )));
    }
    Ok(())
}

/// Execute a resolved launch plan: download the model when missing, spawn
/// the server and wait for readiness, bring up the proxy when the plan
/// routes through it, smoke-test the reply path, then hand off to the agent
/// (environment applied for the session and restored afterwards).
///
/// # Errors
/// A [`LiveError`] naming the failed stage in plain language.
pub fn execute_launch(
    launcher: &LlamaLauncher,
    plan: &LaunchPlan,
    request: &LaunchRequest,
    agent: AgentKind,
    home: &Path,
    running_policy: RunningModelPolicy,
) -> Result<LaunchOutcome, LiveError> {
    // Ask before anything is downloaded or spawned: a declined launch must
    // cost nothing, and a second model loading into a full GPU is exactly what
    // the operator is being warned about.
    settle_running_models(running_policy, home, plan.proxy.listen_port)?;

    let mut outcome = LaunchOutcome::default();

    // Fetch exactly what this launch needs — the GGUF, plus the projector or
    // drafter only when the plan loads one — through the launcher's own
    // downloader (resumable, `.partial` sidecar), the same path every other
    // consumer of the launcher contract uses.
    let needed = launch_download_kinds(plan);
    if !needed.is_empty() {
        let mut printer = ProgressPrinter::default();
        block_on(launcher.fetch_model_files(
            &plan.key,
            request.quant.as_deref(),
            &needed,
            &mut |progress| printer.report(progress),
        ))??;
    }

    let binary = if let Some(binary) = &plan.inkling2_binary {
        ensure_inkling2_runtime(binary)?;
        eprintln!("Using the Inkling 2 runtime at {}.", binary.display());
        binary.clone()
    } else {
        launcher.server_binary(request.mode, true)?
    };
    let log = server_log_path(home, plan.server_port);
    eprintln!("Starting the model server — log: {}", log.display());
    let child = spawn_server(&binary, &plan.argv, &log)
        .map_err(|e| LiveError::Server(format!("{}: {e}", binary.display())))?;
    outcome.server_pid = Some(child.id());
    // Until the reply check passes, the server this launch started is its own
    // to clean up: every failure path below ends it and waits for it to exit,
    // so a failed launch never leaves a half-loaded model holding GPU memory
    // or the engine's files.
    let mut child = OwnedServer::new(child);

    eprintln!("Loading the model into memory … (this can take a few minutes)");
    // Wait for /health readiness, but fail fast if the server process exits first
    // (e.g. it OOMs while loading the model) instead of polling the full timeout
    // for a port that will never open. Short readiness probes reuse the launcher's
    // real health check; the child is reaped between them.
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_secs(u64::from(launcher.health_check_timeout_secs()));
    loop {
        if launcher.wait_server(plan.server_port, 2).is_ok() {
            break;
        }
        if let Some(status) = child.exited() {
            // Only the managed native engine is replaced by `localbox update
            // --mode native`; a custom or Inkling 2 binary is not.
            let managed_native = request.mode == localx_llama_core::Mode::Native
                && plan.inkling2_binary.is_none()
                && launcher
                    .install_root(request.mode)
                    .join(".build-stamp")
                    .is_file();
            let server_log = managed_native
                .then(|| std::fs::read_to_string(&log).ok())
                .flatten()
                .unwrap_or_default();
            let mut hint = crate::update::cuda_driver_mismatch_hint(&server_log)
                .map(|hint| format!("; {hint}"))
                .unwrap_or_default();
            hint.push_str(&probe_fallback_hint(
                managed_native,
                crate::update::read_stamp_variant(&launcher.install_root(request.mode)).as_deref(),
                &server_log,
                &plan.key,
            ));
            return Err(LiveError::Server(format!(
                "the model server exited before it was ready ({status}) — the server log is at {}{hint}",
                log.display()
            )));
        }
        if std::time::Instant::now() >= deadline {
            return Err(LiveError::Server(format!(
                "the model server did not become ready within {}s — the server log is at {}",
                launcher.health_check_timeout_secs(),
                log.display()
            )));
        }
    }
    eprintln!("Model ready on 127.0.0.1:{}.", plan.server_port);
    // Remember that this launch started the server, so `localbox stop` ends it
    // and leaves servers somebody else started alone. On Windows the process
    // that ends up holding the port is not always the direct child, so the
    // listener is recorded as well.
    if let Some(pid) = outcome.server_pid {
        crate::ownership::record_launch(home, pid, plan.server_port);
    }
    for pid in crate::exec::os_listener_pids(plan.server_port) {
        crate::ownership::record_launch(home, pid, plan.server_port);
    }
    // llama-server treats a failed speculative-decoding init (e.g. a drafter
    // whose vocab type does not match the target) as a warning and continues
    // WITHOUT speculation — a requested drafter would otherwise silently cost
    // its VRAM while speeding up nothing. Say so out loud.
    if plan.draft_module.is_some() {
        if let Ok(server_log) = std::fs::read_to_string(&log) {
            if server_log.contains("failed to initialize speculative decoding") {
                eprintln!(
                    "Warning: the server rejected the draft model for speculation (see the \
                     log above for the reason, typically a vocab/tokenizer mismatch) and is \
                     running WITHOUT it. Relaunch without --draft to reclaim the drafter's \
                     memory."
                );
            }
        }
    }
    launcher.set_backend_session(&BackendSession {
        key: plan.key.clone(),
        mode: request.mode,
        port: plan.server_port,
        pid: outcome.server_pid,
    });

    if uses_proxy(plan) {
        let mut ops = LiveProxyOps::new(home);
        let ensured = ensure_proxy(&mut ops, &plan.proxy)?;
        outcome.proxy_pid = ensured.started_pid;

        eprintln!("Checking the reply path (a one-word test question) …");
        let reply = match block_on(post_smoke(
            &plan.base_url,
            &plan.key,
            launcher.smoke_timeout_secs(),
            plan.proxy.api_key.as_deref(),
        ))? {
            Ok(reply) => reply,
            Err(e) => {
                cleanup_after_failed_smoke(&mut ops, ensured.started_pid, || {
                    child.terminate();
                });
                return Err(LiveError::Smoke(format!("the model did not answer: {e}")));
            }
        };
        let smoke = evaluate_smoke_reply(&reply);
        if !smoke.ok {
            cleanup_after_failed_smoke(&mut ops, ensured.started_pid, || {
                child.terminate();
            });
            return Err(LiveError::Smoke(format_smoke_failure(&smoke)));
        }
        outcome.smoke_text = smoke.visible_text;
        eprintln!("Reply check passed.");
    }
    // The model is up and answering: from here it keeps serving whatever
    // happens to the agent.
    child.release();

    // Resolve the permission gate once (may prompt): the decision feeds both the
    // LocalPilot config file and the Claude/Codex argv below.
    let (gate_args, bypass_toml) = resolve_agent_gate(agent, home);

    if agent == AgentKind::LocalPilot {
        let toml = format!("{}{}", plan.provider_toml, bypass_toml);
        let existing = std::fs::read_to_string(".localpilot.toml").ok();
        let merged =
            localbox_launcher::localpilot_config::merge_localpilot_toml(existing.as_deref(), &toml)
                .map_err(|e| {
                    LiveError::Io(format!(
                        "existing .localpilot.toml has invalid TOML, refusing to overwrite it \
                 blindly (fix or delete the file, then relaunch): {e}"
                    ))
                })?;
        std::fs::write(".localpilot.toml", merged)
            .map_err(|e| LiveError::Io(format!("could not write .localpilot.toml: {e}")))?;
    }

    if let Some(program) = agent.program() {
        eprintln!("Starting {program} — exit it to return here; the model keeps serving.");
        // `plan.env_plan` is already agent-correct (Anthropic for Claude/LocalPilot,
        // OpenAI for Codex — set by the caller so the dry-run preview matches).
        let _env = EnvGuard::apply(&plan.env_plan);
        let status = run_interactive(program, &gate_args).map_err(|e| LiveError::Agent {
            agent: program.to_string(),
            reason: e.to_string(),
        })?;
        if !status.success() {
            eprintln!("{program} exited with {status}; the model is still serving.");
        }
    }

    Ok(outcome)
}

/// End a process and wait (up to 15 s) until the process table no longer
/// lists it, so its memory and files are free when this returns.
pub fn stop_and_wait(pid: u32) {
    crate::exec::kill_pid(pid);
    let spid = sysinfo::Pid::from_u32(pid);
    let mut system = sysinfo::System::new();
    for _ in 0..60 {
        system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[spid]), true);
        if system.process(spid).is_none() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// The exact command that tries another engine build, when a managed CUDA
/// build failed for a reason the server log ties to the build itself (never
/// for running out of memory, which another build would not fix).
#[must_use]
pub fn probe_fallback_hint(
    managed_native: bool,
    stamp_variant: Option<&str>,
    server_log: &str,
    model: &str,
) -> String {
    let cuda = stamp_variant.is_some_and(|v| v.starts_with("cuda"));
    if managed_native
        && cuda
        && crate::fallback::classify_failure(server_log, "")
            == crate::fallback::FailureCause::Backend
    {
        format!("; to try the Vulkan, then the CPU build: localbox probe {model} --fallback")
    } else {
        String::new()
    }
}

/// A model server this process started and still answers for. Dropped before
/// [`OwnedServer::release`], it is killed and waited for, so it has exited —
/// and freed its memory and files — by the time the caller moves on.
pub struct OwnedServer {
    child: Option<std::process::Child>,
}

impl OwnedServer {
    #[must_use]
    pub fn new(child: std::process::Child) -> Self {
        Self { child: Some(child) }
    }

    /// The exit status, when the server has already exited on its own.
    pub fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.child
            .as_mut()
            .and_then(|c| c.try_wait().ok().flatten())
    }

    /// End the server and wait for it to exit. Idempotent.
    pub fn terminate(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Let the server keep running after this value is gone.
    pub fn release(&mut self) {
        self.child = None;
    }
}

impl Drop for OwnedServer {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Whether a process name is a llama-server (any mode's fork included).
#[must_use]
pub fn is_server_process_name(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    lowered
        .strip_suffix(".exe")
        .unwrap_or(&lowered)
        .starts_with("llama-server")
}

/// Whether a llama-server PID must be spared from `stop_all` because it is the
/// recorded embedding server (which must survive a chat-model stop). With no
/// embed server recorded, nothing is spared.
#[must_use]
fn is_spared_embed_pid(pid: u32, embed_pid: Option<u32>) -> bool {
    embed_pid == Some(pid)
}

/// What kind of process a stop is about to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopKind {
    /// A llama-server.
    Server,
    /// The no-think proxy (or whatever listens on its port).
    Proxy,
}

/// One process [`stop_all`] ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopTarget {
    pub pid: u32,
    pub kind: StopKind,
    /// The port it serves, when known.
    pub port: Option<u16>,
}

impl StopTarget {
    /// `llama-server (pid 30628, port 8080)`.
    #[must_use]
    pub fn describe(&self) -> String {
        let name = match self.kind {
            StopKind::Server => "llama-server",
            StopKind::Proxy => "no-think proxy",
        };
        match self.port {
            Some(port) => format!("{name} (pid {}, port {port})", self.pid),
            None => format!("{name} (pid {})", self.pid),
        }
    }
}

/// What a stop found and what became of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StopReport {
    /// Everything that was running and told to stop.
    pub found: Vec<StopTarget>,
    /// How many of those actually exited.
    pub stopped: usize,
    /// What was still present (or still listening) when the wait ran out.
    pub remaining: Vec<StopTarget>,
    /// Model servers (or a listener on the proxy port) LocalBox did not start,
    /// named and left running. Always empty for [`StopScope::All`].
    pub left_alone: Vec<StopTarget>,
}

/// Which processes a stop may end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopScope {
    /// Only what LocalBox started: servers a launch recorded (and that still
    /// match that record) and the no-think proxy LocalBox itself hosts.
    Owned,
    /// Every llama-server and whatever listens on the proxy port, whoever
    /// started it.
    All,
}

/// A step of a stop, for a caller that wants to show progress.
#[derive(Debug, Clone, Copy)]
pub enum StopProgress<'a> {
    /// The processes about to be stopped (possibly none).
    Found(&'a [StopTarget]),
    /// Another poll found something still alive.
    Waiting,
}

/// The process table, as a stop needs it. A seam so the waiting logic is tested
/// without killing anything.
trait StopHost {
    /// Ask a process to end; whether the request was accepted.
    fn terminate(&mut self, pid: u32) -> bool;
    fn is_running(&mut self, pid: u32) -> bool;
    fn is_listening(&mut self, port: u16) -> bool;
    fn sleep_ms(&mut self, ms: u64);
}

/// How often a stop re-checks the process table.
const STOP_POLL_MS: u64 = 250;
/// How long a stop waits for the processes to exit. A llama-server holding
/// tens of GB of weights and a CUDA context needs seconds, not milliseconds.
const STOP_TIMEOUT_MS: u64 = 30_000;

struct SystemStopHost;

impl StopHost for SystemStopHost {
    fn terminate(&mut self, pid: u32) -> bool {
        let mut system = sysinfo::System::new();
        let target = sysinfo::Pid::from_u32(pid);
        system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[target]), true);
        system.process(target).is_some_and(sysinfo::Process::kill)
    }

    fn is_running(&mut self, pid: u32) -> bool {
        let mut system = sysinfo::System::new();
        let target = sysinfo::Pid::from_u32(pid);
        system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[target]), true);
        // A zombie has exited; it only waits for its parent to collect it.
        system
            .process(target)
            .is_some_and(|process| process.status() != sysinfo::ProcessStatus::Zombie)
    }

    fn is_listening(&mut self, port: u16) -> bool {
        is_port_listening(port)
    }

    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// Terminate `targets`, then poll until each has left the process table and its
/// port no longer listens, or `timeout_ms` passes.
fn stop_targets(
    host: &mut dyn StopHost,
    targets: Vec<StopTarget>,
    timeout_ms: u64,
    progress: &mut dyn FnMut(StopProgress<'_>),
) -> StopReport {
    progress(StopProgress::Found(&targets));
    // A refused request needs no handling here: the process then stays in the
    // table and is reported as remaining rather than counted as stopped.
    for target in &targets {
        host.terminate(target.pid);
    }
    let mut waited = 0;
    loop {
        let remaining: Vec<StopTarget> = targets
            .iter()
            .filter(|target| {
                host.is_running(target.pid)
                    || target.port.is_some_and(|port| host.is_listening(port))
            })
            .cloned()
            .collect();
        if remaining.is_empty() || waited >= timeout_ms {
            return StopReport {
                stopped: targets.len() - remaining.len(),
                found: targets,
                remaining,
                left_alone: Vec::new(),
            };
        }
        progress(StopProgress::Waiting);
        host.sleep_ms(STOP_POLL_MS);
        waited += STOP_POLL_MS;
    }
}

/// Whether a process is the no-think proxy LocalBox itself hosts
/// (`localbox nothink-proxy …`), which makes it LocalBox's own by construction.
fn is_localbox_proxy(row: &ProcessRow) -> bool {
    row.argv.iter().any(|arg| arg == "nothink-proxy")
}

/// What a stop ends and what it names and leaves running.
///
/// Under [`StopScope::Owned`] a llama-server is ours only when a launch record
/// names it and its start time still matches, and a listener on the proxy port
/// is ours only when it is LocalBox's own proxy. Anything else goes in the
/// second list. Under [`StopScope::All`] the second list is empty.
fn split_stop_targets(
    rows: &[ProcessRow],
    embed_pid: Option<u32>,
    embed_port: Option<u16>,
    ports: &[u16],
    mut listeners: impl FnMut(u16) -> Vec<u32>,
    scope: StopScope,
    records: &[crate::ownership::LaunchRecord],
) -> (Vec<StopTarget>, Vec<StopTarget>) {
    let ours = |row: &ProcessRow| {
        scope == StopScope::All || crate::ownership::is_launched(records, row.pid, row.start_time)
    };
    let mut targets = Vec::new();
    let mut left_alone = Vec::new();
    for row in rows
        .iter()
        .filter(|row| is_server_process_name(&row.name))
        .filter(|row| !is_spared_embed_pid(row.pid, embed_pid))
    {
        let target = StopTarget {
            pid: row.pid,
            kind: StopKind::Server,
            port: port_from_argv(&row.argv),
        };
        if ours(row) {
            targets.push(target);
        } else {
            left_alone.push(target);
        }
    }
    for &port in ports {
        if Some(port) == embed_port {
            continue;
        }
        for pid in listeners(port) {
            if targets.iter().any(|target| target.pid == pid)
                || left_alone.iter().any(|target| target.pid == pid)
            {
                continue;
            }
            let target = StopTarget {
                pid,
                kind: StopKind::Proxy,
                port: Some(port),
            };
            let own_proxy = rows
                .iter()
                .find(|row| row.pid == pid)
                .is_some_and(is_localbox_proxy);
            if scope == StopScope::All || own_proxy {
                targets.push(target);
            } else {
                left_alone.push(target);
            }
        }
    }
    targets.sort_by_key(|target| target.pid);
    left_alone.sort_by_key(|target| target.pid);
    (targets, left_alone)
}

/// Stop every llama-server process — except the recorded embedding server — and
/// whatever serves the given loopback ports (the no-think proxy), then wait
/// until they have actually exited. `progress` is told what was found and, on
/// every poll that still finds something alive, that the wait continues.
///
/// Spares LocalMind's embedding server: it is a llama-server too, but stopping
/// the chat model must not take it down. Its recorded PID is skipped and its
/// port is never reaped, even if a caller passes it.
pub fn stop_all_with(
    home: &Path,
    ports: &[u16],
    progress: &mut dyn FnMut(StopProgress<'_>),
) -> StopReport {
    stop_with(home, ports, StopScope::All, progress)
}

/// [`stop_all_with`] for a chosen [`StopScope`]. With [`StopScope::Owned`] the
/// servers and listeners LocalBox did not start are named in
/// [`StopReport::left_alone`] and keep running, and the launch records of what
/// was stopped are removed.
pub fn stop_with(
    home: &Path,
    ports: &[u16],
    scope: StopScope,
    progress: &mut dyn FnMut(StopProgress<'_>),
) -> StopReport {
    let embed = crate::embed::read_embed_state(home);
    let embed_pid = embed.as_ref().and_then(|s| s.pid);
    let embed_port = embed.as_ref().map(|s| s.port);
    let rows = host_processes();
    // A record whose process is gone (or whose PID now belongs to another
    // program) says nothing and is dropped, so the folder does not grow.
    let mut records = crate::ownership::read_records(home);
    records.retain(|record| {
        let alive = rows
            .iter()
            .any(|row| row.pid == record.pid && record.started_at.abs_diff(row.start_time) <= 1);
        if !alive {
            crate::ownership::forget(home, record.pid);
        }
        alive
    });
    let mut ops = LiveProxyOps::new(home);
    let (targets, left_alone) = split_stop_targets(
        &rows,
        embed_pid,
        embed_port,
        ports,
        |port| ops.listener_pids(port),
        scope,
        &records,
    );
    let mut report = stop_targets(&mut SystemStopHost, targets, STOP_TIMEOUT_MS, progress);
    for target in &report.found {
        if !report.remaining.contains(target) {
            crate::ownership::forget(home, target.pid);
        }
    }
    report.left_alone = left_alone;
    report
}

/// [`stop_all_with`] without progress output.
#[must_use]
pub fn stop_all(home: &Path, ports: &[u16]) -> StopReport {
    stop_all_with(home, ports, &mut |_| {})
}

/// Name what a stop could not end, for an error.
#[must_use]
pub fn describe_stop_remaining(report: &StopReport) -> String {
    let still: Vec<String> = report.remaining.iter().map(StopTarget::describe).collect();
    format!(
        "{}/{} processes stopped; still present after {} s: {}",
        report.stopped,
        report.found.len(),
        STOP_TIMEOUT_MS / 1000,
        still.join(", ")
    )
}

/// A one-line serve health report: state, ports, and the remedy when down.
#[must_use]
pub fn status_report(proxy_port: u16, server_port: u16) -> String {
    let state = classify_health(
        is_port_listening(proxy_port),
        is_port_listening(server_port),
    );
    let description = health_description(state, proxy_port, server_port);
    let remedy = remediation(state);
    if remedy.is_empty() {
        description
    } else {
        format!("{description}\n  remedy: {remedy}")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {

    #[test]
    fn a_cuda_build_failure_names_the_exact_fallback_command() {
        let log = "CUDA error: the provided PTX was compiled with an unsupported toolchain";
        assert_eq!(
            probe_fallback_hint(true, Some("cuda-13.5"), log, "qwen"),
            "; to try the Vulkan, then the CPU build: localbox probe qwen --fallback"
        );
        assert!(probe_fallback_hint(true, Some("vulkan"), log, "qwen").is_empty());
        assert!(probe_fallback_hint(false, Some("cuda-13.5"), log, "qwen").is_empty());
        assert!(
            probe_fallback_hint(
                true,
                Some("cuda-13.5"),
                "cudaMalloc failed: out of memory",
                "qwen"
            )
            .is_empty(),
            "running out of memory never points at another build"
        );
    }

    #[test]
    fn a_failed_launch_ends_its_server_and_waits_for_it_before_returning() {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "live::tests::sleeping_server_child", "--ignored"])
            .env("LOCALBOX_TEST_SLEEPING_SERVER", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = sysinfo::Pid::from_u32(child.id());
        let mut owned = OwnedServer::new(child);
        assert!(
            owned.exited().is_none(),
            "the stand-in server is still running"
        );
        drop(owned);
        let mut system = sysinfo::System::new();
        system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
        assert!(
            system.process(pid).is_none(),
            "the server must be gone once a failed launch returns"
        );
    }

    #[test]
    fn a_released_server_keeps_running() {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "live::tests::sleeping_server_child", "--ignored"])
            .env("LOCALBOX_TEST_SLEEPING_SERVER", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut owned = OwnedServer::new(child);
        owned.release();
        drop(owned);
        let mut system = sysinfo::System::new();
        let spid = sysinfo::Pid::from_u32(pid);
        system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[spid]), true);
        assert!(
            system.process(spid).is_some(),
            "a released server outlives its owner"
        );
        crate::exec::kill_pid(pid);
    }

    #[test]
    #[ignore = "stand-in server process for the owned-server tests"]
    fn sleeping_server_child() {
        if std::env::var_os("LOCALBOX_TEST_SLEEPING_SERVER").is_some() {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }

    use super::*;
    use localbox_launcher::proxy::EnsureProxyConfig;

    fn running(pid: u32, port: Option<u16>, model: Option<&str>) -> RunningModel {
        RunningModel {
            argv: Vec::new(),
            pid,
            port,
            model: model.map(str::to_string),
            path: model.map(str::to_string),
        }
    }

    /// "A model is running" alone does not tell an operator whether it is the
    /// one they care about, so the prompt names each one.
    #[test]
    fn the_prompt_names_the_model_its_port_and_its_pid() {
        let described = describe_running(&[
            running(4321, Some(8080), Some("Ornith-1.5-35B-Q6_K.gguf")),
            running(99, None, None),
        ]);
        assert!(
            described.contains("Ornith-1.5-35B-Q6_K.gguf on port 8080 (pid 4321)"),
            "{described}"
        );
        // A process whose argv we cannot read is still worth naming by pid.
        assert!(
            described.contains("an unnamed model (pid 99)"),
            "{described}"
        );
    }

    #[test]
    fn every_answer_maps_to_one_of_the_three_choices() {
        for yes in ["y", "Y", "yes", " yes "] {
            assert_eq!(
                parse_running_answer(yes),
                Some(RunningModelChoice::Continue)
            );
        }
        for stop in ["s", "stop", "STOP"] {
            assert_eq!(
                parse_running_answer(stop),
                Some(RunningModelChoice::StopFirst)
            );
        }
        // Enter is the safe answer, not a silent yes.
        for no in ["n", "no", "", "   "] {
            assert_eq!(parse_running_answer(no), Some(RunningModelChoice::Cancel));
        }
        // Anything else is re-asked rather than guessed at.
        assert_eq!(parse_running_answer("maybe"), None);
        assert_eq!(parse_running_answer("yolo"), None);
    }

    /// A script that silently killed whatever model a colleague — or an agent
    /// session — was using would be worse than one that stops and says why.
    #[test]
    fn a_non_interactive_launch_cancels_rather_than_stopping_anything() {
        assert_eq!(NON_INTERACTIVE_RUNNING_CHOICE, RunningModelChoice::Cancel);
    }

    #[test]
    fn argv_parsing_reads_the_model_and_port_a_server_was_started_with() {
        let argv: Vec<String> = [
            "llama-server",
            "-m",
            "C:/models/Ornith-1.5-35B-Q6_K.gguf",
            "--port",
            "8091",
            "-c",
            "16384",
        ]
        .iter()
        .map(|a| (*a).to_string())
        .collect();
        assert_eq!(
            model_from_argv(&argv).as_deref(),
            Some("Ornith-1.5-35B-Q6_K.gguf")
        );
        assert_eq!(port_from_argv(&argv), Some(8091));

        // A truncated or unfamiliar argv yields nothing rather than a wrong
        // answer; the pid still identifies the process.
        let bare: Vec<String> = vec!["llama-server".to_string(), "-m".to_string()];
        assert_eq!(model_from_argv(&bare), None);
        assert_eq!(port_from_argv(&bare), None);
    }

    /// Nothing running means no question. A server that died must not leave a
    /// prompt behind, which is why detection reads the process table rather
    /// than a state file.
    #[test]
    fn no_running_model_means_no_prompt_whatever_the_policy() {
        let home = tempfile::tempdir().unwrap();
        for policy in [
            RunningModelPolicy::Ask,
            RunningModelPolicy::Cancel,
            RunningModelPolicy::StopFirst,
            RunningModelPolicy::Continue,
        ] {
            // With no llama-server alive this returns without prompting or
            // stopping; under `cargo test` there is no TTY, so an `Ask` that
            // reached the prompt would answer Cancel and fail here. The empty
            // list is injected: the host may well be running a model.
            let settled = settle_running(policy, &[], home.path(), 11_435);
            assert!(
                settled.is_ok(),
                "policy {policy:?} must be a no-op when nothing is running"
            );
        }
    }

    fn row(pid: u32, name: &str, argv: &[&str]) -> ProcessRow {
        ProcessRow {
            pid,
            name: name.to_string(),
            argv: argv.iter().map(|a| (*a).to_string()).collect(),
            start_time: 1_000,
        }
    }

    #[test]
    fn a_chat_server_is_named_from_its_own_argv() {
        let found = running_models_among(
            vec![
                row(
                    40,
                    "llama-server.exe",
                    &["llama-server", "-m", "/m/Chat-Q4.gguf", "--port", "8080"],
                ),
                row(7, "explorer.exe", &["explorer"]),
            ],
            None,
        );
        assert_eq!(
            found,
            vec![RunningModel {
                argv: ["llama-server", "-m", "/m/Chat-Q4.gguf", "--port", "8080"]
                    .map(String::from)
                    .to_vec(),
                pid: 40,
                port: Some(8080),
                model: Some("Chat-Q4.gguf".to_string()),
                path: Some("/m/Chat-Q4.gguf".to_string()),
            }]
        );
    }

    #[test]
    fn embedding_servers_never_count_as_a_running_model() {
        let embed = [
            "llama-server",
            "-m",
            "/m/Qwen3-Embedding-0.6B-Q8_0.gguf",
            "--port",
            "8090",
            "--embedding",
            "--pooling",
            "last",
            "-ngl",
            "0",
        ];
        // Recorded in this home or not, an embedding server is not a chat model.
        assert!(running_models_among(vec![row(11, "llama-server", &embed)], Some(11)).is_empty());
        assert!(running_models_among(vec![row(11, "llama-server", &embed)], None).is_empty());
        // The recorded PID alone still spares a server whose argv is unreadable.
        assert!(running_models_among(vec![row(12, "llama-server.exe", &[])], Some(12)).is_empty());
        // Any other server with an unreadable argv is still reported, unnamed.
        assert_eq!(
            running_models_among(vec![row(13, "llama-server.exe", &[])], Some(12)),
            vec![RunningModel {
                argv: Vec::new(),
                pid: 13,
                port: None,
                model: None,
                path: None,
            }]
        );
    }

    #[test]
    fn a_launch_fetches_only_what_the_plan_loads_and_lacks() {
        let mut plan = plan_with("http://127.0.0.1:11435", 11_435);
        assert!(
            launch_download_kinds(&plan).is_empty(),
            "everything present"
        );

        plan.gguf_downloaded = false;
        assert_eq!(launch_download_kinds(&plan), vec![DownloadKind::Gguf]);

        // A configured-but-unrequested projector/drafter is not in the plan at
        // all, so it is never fetched; a planned one is fetched only when absent.
        plan.vision_module = Some(PathBuf::from("mmproj.gguf"));
        plan.vision_module_downloaded = true;
        plan.draft_module = Some(PathBuf::from("draft.gguf"));
        plan.draft_module_downloaded = false;
        assert_eq!(
            launch_download_kinds(&plan),
            vec![DownloadKind::Gguf, DownloadKind::DraftModule]
        );
    }

    fn plan_with(base_url: &str, listen_port: u16) -> LaunchPlan {
        LaunchPlan {
            inkling2_binary: None,
            key: "m".into(),
            context_key: String::new(),
            context_tokens: 65_536,
            gguf_path: PathBuf::from("m.gguf"),
            gguf_downloaded: true,
            vision_module: None,
            vision_module_downloaded: false,
            draft_module: None,
            draft_module_downloaded: false,
            argv: vec![],
            server_port: 8080,
            proxy: EnsureProxyConfig::new(listen_port, 8080),
            base_url: base_url.to_string(),
            provider_toml: String::new(),
            env_plan: vec![],
            notes: vec![],
        }
    }

    #[test]
    fn proxy_use_is_read_off_the_endpoint_origin() {
        assert!(uses_proxy(&plan_with("http://127.0.0.1:11435", 11_435)));
        // Direct-to-server plans never touch the proxy lifecycle.
        assert!(!uses_proxy(&plan_with("http://127.0.0.1:8080", 11_435)));
    }

    #[test]
    fn stop_all_spares_the_recorded_embed_pid() {
        // The embedding server (LocalMind's endpoint) survives `localbox stop`.
        assert!(is_spared_embed_pid(4242, Some(4242)));
        assert!(!is_spared_embed_pid(4242, Some(9999)));
        // No embed server recorded → nothing is spared.
        assert!(!is_spared_embed_pid(4242, None));
    }

    /// A process table that lets a process outlive its `terminate` by a number
    /// of polls, the way a llama-server unloading its weights does.
    struct FakeHost {
        /// pid → polls it stays alive after the request; `None` = never exits.
        lingering: std::collections::BTreeMap<u32, Option<u32>>,
        listening: std::collections::BTreeSet<u16>,
        terminated: Vec<u32>,
        slept: u64,
    }

    impl FakeHost {
        fn new(lingering: &[(u32, Option<u32>)]) -> Self {
            Self {
                lingering: lingering.iter().copied().collect(),
                listening: std::collections::BTreeSet::new(),
                terminated: Vec::new(),
                slept: 0,
            }
        }
    }

    impl StopHost for FakeHost {
        fn terminate(&mut self, pid: u32) -> bool {
            self.terminated.push(pid);
            self.lingering.contains_key(&pid)
        }

        fn is_running(&mut self, pid: u32) -> bool {
            match self.lingering.get_mut(&pid) {
                Some(Some(0)) | None => false,
                Some(Some(polls)) => {
                    *polls -= 1;
                    true
                }
                Some(None) => true,
            }
        }

        fn is_listening(&mut self, port: u16) -> bool {
            self.listening.contains(&port)
        }

        fn sleep_ms(&mut self, ms: u64) {
            self.slept += ms;
        }
    }

    fn server(pid: u32, port: u16) -> StopTarget {
        StopTarget {
            pid,
            kind: StopKind::Server,
            port: Some(port),
        }
    }

    /// The reported bug: a stop returned while the server was still unloading,
    /// so the next stop counted it again.
    #[test]
    fn a_stop_waits_until_the_slow_process_has_exited() {
        let mut host = FakeHost::new(&[(30628, Some(12)), (4120, Some(0))]);
        let mut waits = 0_u64;
        let report = stop_targets(
            &mut host,
            vec![server(30628, 8080), server(4120, 11_435)],
            STOP_TIMEOUT_MS,
            &mut |step| {
                if matches!(step, StopProgress::Waiting) {
                    waits += 1;
                }
            },
        );
        assert_eq!(report.stopped, 2);
        assert!(report.remaining.is_empty());
        assert_eq!(host.terminated, vec![30628, 4120]);
        assert!(waits >= 12, "it must have polled while the server lingered");
        assert_eq!(host.slept, waits * STOP_POLL_MS);
    }

    #[test]
    fn a_stop_that_runs_out_of_time_names_what_is_still_there() {
        let mut host = FakeHost::new(&[(30628, None), (4120, Some(0))]);
        let report = stop_targets(
            &mut host,
            vec![server(30628, 8080), server(4120, 11_435)],
            1_000,
            &mut |_| {},
        );
        assert_eq!(report.found.len(), 2);
        assert_eq!(report.stopped, 1, "only the process that exited counts");
        assert_eq!(report.remaining, vec![server(30628, 8080)]);
        let text = describe_stop_remaining(&report);
        assert!(text.starts_with("1/2 processes stopped"), "{text}");
        assert!(
            text.contains("llama-server (pid 30628, port 8080)"),
            "{text}"
        );
        assert_eq!(host.slept, 1_000, "the wait is bounded by the timeout");
    }

    /// A gone process whose port still listens has not released its VRAM or
    /// its socket, so a new server could not take its place yet.
    #[test]
    fn a_port_that_still_listens_keeps_the_stop_waiting() {
        let mut host = FakeHost::new(&[(4120, Some(0))]);
        host.listening.insert(11_435);
        let proxy = StopTarget {
            pid: 4120,
            kind: StopKind::Proxy,
            port: Some(11_435),
        };
        let report = stop_targets(&mut host, vec![proxy.clone()], 500, &mut |_| {});
        assert_eq!(report.stopped, 0);
        assert_eq!(report.remaining, vec![proxy]);
    }

    #[test]
    fn nothing_to_stop_is_reported_as_nothing_found() {
        let mut host = FakeHost::new(&[]);
        let mut found = None;
        let report = stop_targets(&mut host, Vec::new(), STOP_TIMEOUT_MS, &mut |step| {
            if let StopProgress::Found(list) = step {
                found = Some(list.len());
            }
        });
        assert_eq!(found, Some(0));
        assert_eq!(report, StopReport::default());
        assert_eq!(host.slept, 0);
    }

    #[test]
    fn the_targets_are_servers_and_proxy_listeners_without_the_spared_embed_server() {
        let rows = vec![
            row(
                30628,
                "llama-server.exe",
                &["llama-server", "--port", "8080"],
            ),
            row(555, "llama-server.exe", &["llama-server", "--port", "8090"]),
            row(1, "explorer.exe", &[]),
        ];
        // The embed server is spared by pid, and its port is never reaped.
        let (targets, left_alone) = split_stop_targets(
            &rows,
            Some(555),
            Some(8090),
            &[11_435, 8090],
            |port| match port {
                // The proxy listener, plus a duplicate of a server pid.
                11_435 => vec![4120, 30628],
                _ => vec![555],
            },
            StopScope::All,
            &[],
        );
        assert!(
            left_alone.is_empty(),
            "stop --all names nothing and spares nothing"
        );
        assert_eq!(
            targets,
            vec![
                StopTarget {
                    pid: 4120,
                    kind: StopKind::Proxy,
                    port: Some(11_435)
                },
                server(30628, 8080),
            ]
        );
        assert_eq!(
            targets[0].describe(),
            "no-think proxy (pid 4120, port 11435)"
        );
    }

    #[test]
    fn an_owned_stop_ends_only_what_a_launch_recorded_and_names_the_rest() {
        use crate::ownership::LaunchRecord;
        let mut ours = row(100, "llama-server.exe", &["llama-server", "--port", "8081"]);
        ours.start_time = 5_000;
        let mut reused = row(200, "llama-server.exe", &["llama-server", "--port", "8082"]);
        reused.start_time = 9_000;
        let by_hand = row(300, "llama-server.exe", &["llama-server", "--port", "8083"]);
        let own_proxy = row(400, "localbox.exe", &["localbox.exe", "nothink-proxy"]);
        let foreign = row(500, "python.exe", &["python", "-m", "http.server"]);
        let rows = vec![ours, reused, by_hand, own_proxy, foreign];
        let records = vec![
            LaunchRecord {
                pid: 100,
                port: 8081,
                started_at: 5_000,
            },
            // Recorded, but the PID now belongs to a program that started later.
            LaunchRecord {
                pid: 200,
                port: 8082,
                started_at: 1_000,
            },
        ];
        let (targets, left_alone) = split_stop_targets(
            &rows,
            None,
            None,
            &[11_435],
            |_| vec![400],
            StopScope::Owned,
            &records,
        );
        assert_eq!(
            targets.iter().map(|t| t.pid).collect::<Vec<_>>(),
            vec![100, 400],
            "the recorded server and LocalBox's own proxy"
        );
        assert_eq!(
            left_alone.iter().map(|t| t.pid).collect::<Vec<_>>(),
            vec![200, 300],
            "a reused PID and a hand-started server are left running"
        );

        // Something else holding the proxy port is not ours to end.
        let (targets, left_alone) = split_stop_targets(
            &rows,
            None,
            None,
            &[11_435],
            |_| vec![500],
            StopScope::Owned,
            &records,
        );
        assert_eq!(targets.iter().map(|t| t.pid).collect::<Vec<_>>(), vec![100]);
        assert!(left_alone
            .iter()
            .any(|t| t.pid == 500 && t.kind == StopKind::Proxy));
    }

    #[test]
    fn an_owned_stop_with_no_records_ends_no_server() {
        let rows = vec![row(
            300,
            "llama-server.exe",
            &["llama-server", "--port", "8083"],
        )];
        let (targets, left_alone) = split_stop_targets(
            &rows,
            None,
            None,
            &[],
            |_| Vec::new(),
            StopScope::Owned,
            &[],
        );
        assert!(targets.is_empty());
        assert_eq!(left_alone.len(), 1);
    }

    #[test]
    fn agent_gate_maps_each_agent_to_its_gate() {
        assert_eq!(
            agent_gate(AgentKind::Claude),
            Some(AgentGate::ClaudeSkipPermissions)
        );
        assert_eq!(agent_gate(AgentKind::Codex), Some(AgentGate::CodexBypass));
        assert_eq!(
            agent_gate(AgentKind::LocalPilot),
            Some(AgentGate::LocalPilotBypass)
        );
        assert_eq!(agent_gate(AgentKind::ServeOnly), None);
    }

    #[test]
    fn a_persisted_localpilot_bypass_flows_into_the_config_block() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".local-llm");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"LocalPilotBypass": true}"#).unwrap();
        let (args, toml) = resolve_agent_gate(AgentKind::LocalPilot, home.path());
        assert!(args.is_empty());
        assert!(
            toml.contains("[permissions]") && toml.contains("bypass"),
            "a persisted bypass must reach the config block, got {toml:?}"
        );
    }

    #[test]
    fn a_persisted_codex_bypass_flows_into_the_argv() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".local-llm");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"CodexBypassApprovalsAndSandbox": true}"#,
        )
        .unwrap();
        let (args, toml) = resolve_agent_gate(AgentKind::Codex, home.path());
        assert!(toml.is_empty());
        assert_eq!(
            args,
            vec!["--dangerously-bypass-approvals-and-sandbox".to_string()]
        );
    }

    #[test]
    fn an_undecided_gate_defaults_off_and_serveonly_is_never_gated() {
        // No env override, no persisted setting, non-interactive test stdin: the
        // launch must fall to the safe default (approvals required), never a
        // silent bypass. This is the wiring's fail-closed guarantee.
        let home = tempfile::tempdir().unwrap();
        let (args, toml) = resolve_agent_gate(AgentKind::Claude, home.path());
        assert!(args.is_empty(), "an undecided claude gate must stay gated");
        assert!(toml.is_empty());
        assert_eq!(
            resolve_agent_gate(AgentKind::ServeOnly, home.path()),
            (Vec::new(), String::new())
        );
    }

    #[test]
    fn server_process_matching_covers_forks_and_windows_suffix() {
        assert!(is_server_process_name("llama-server"));
        assert!(is_server_process_name("llama-server.exe"));
        assert!(is_server_process_name("LLAMA-SERVER.EXE"));
        assert!(!is_server_process_name("llama-bench.exe"));
        assert!(!is_server_process_name("localbox.exe"));
    }

    #[test]
    fn status_report_names_the_remedy_when_everything_is_down() {
        // Ports chosen from the dynamic range with nothing listening.
        let report = status_report(59_998, 59_999);
        assert!(!report.trim().is_empty());
        assert!(report.contains("remedy:"));
    }

    /// A minimal scripted ProxyOps for the abort-cleanup legs.
    struct RecordingOps {
        killed: Vec<u32>,
    }

    impl localbox_launcher::proxy::ProxyOps for RecordingOps {
        fn health(&mut self, _: u16) -> Option<localbox_launcher::proxy::ProxyHealth> {
            None
        }
        fn posture(&mut self, _: u16) -> Option<localbox_launcher::proxy::ProxyPosture> {
            None
        }
        fn port_listening(&mut self, _: u16) -> bool {
            false
        }
        fn listener_pids(&mut self, _: u16) -> Vec<u32> {
            Vec::new()
        }
        fn kill(&mut self, pid: u32) {
            self.killed.push(pid);
        }
        fn start(&mut self, _: &EnsureProxyConfig) -> Result<u32, String> {
            Err("not scripted".to_string())
        }
        fn sleep_ms(&mut self, _: u64) {}
    }

    #[test]
    fn a_failed_smoke_tears_down_what_this_launch_started() {
        // Fresh proxy: both the proxy and the server go down.
        let mut ops = RecordingOps { killed: Vec::new() };
        let mut server_killed = false;
        cleanup_after_failed_smoke(&mut ops, Some(4242), || server_killed = true);
        assert_eq!(ops.killed, vec![4242]);
        assert!(server_killed);

        // Reused proxy (started_pid None): it belongs to an earlier launch
        // and keeps serving; only the server this launch spawned goes down.
        let mut ops = RecordingOps { killed: Vec::new() };
        let mut server_killed = false;
        cleanup_after_failed_smoke(&mut ops, None, || server_killed = true);
        assert!(ops.killed.is_empty());
        assert!(server_killed);
    }

    /// The composed keyed-LAN seam: a key-enforcing gateway (the real shared
    /// proxy) in front of a scripted upstream. The smoke request must
    /// authenticate exactly like the agent env will — this is the flow all
    /// unit suites missed while it was broken end-to-end.
    #[test]
    fn a_keyed_plan_smokes_through_a_key_enforcing_proxy_and_the_env_matches() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            // Scripted upstream: answers any request with a real reply body.
            let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let upstream_port = upstream.local_addr().unwrap().port();
            tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = upstream.accept().await else {
                        return;
                    };
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 65_536];
                        let _ = sock.read(&mut buf).await;
                        let body = r#"{"content":[{"type":"text","text":"ready"}]}"#;
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                             content-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(reply.as_bytes()).await;
                    });
                }
            });

            // The real shared proxy, key-enforcing, on an ephemeral port.
            let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let proxy_port = holder.local_addr().unwrap().port();
            drop(holder);
            tokio::spawn(localx_llama_runtime::proxy::serve_proxy_on(
                "127.0.0.1",
                proxy_port,
                localx_llama_runtime::proxy::ProxyConfig {
                    target_host: "127.0.0.1".to_string(),
                    target_port: upstream_port,
                    merge_system: true,
                    api_key: Some("sesame".to_string()),
                },
            ));
            let base_url = format!("http://127.0.0.1:{proxy_port}");
            let health = format!("{base_url}/health");
            let mut ready = false;
            for _ in 0..100 {
                if reqwest::get(&health).await.is_ok() {
                    ready = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert!(ready, "proxy never became ready");

            // Unkeyed smoke: the gateway refuses it — the pre-fix abort.
            let unkeyed = post_smoke(&base_url, "m", 10, None).await.unwrap();
            assert!(
                !evaluate_smoke_reply(&unkeyed).ok,
                "an unauthenticated smoke must not pass a keyed gateway: {unkeyed}"
            );

            // Keyed smoke: passes end-to-end.
            let keyed = post_smoke(&base_url, "m", 10, Some("sesame"))
                .await
                .unwrap();
            let smoke = evaluate_smoke_reply(&keyed);
            assert!(smoke.ok, "keyed smoke failed: {keyed}");
            assert_eq!(smoke.visible_text, "ready");

            // And the emitted agent env authenticates with the same key.
            let mut plan = localbox_launcher::env::claude_env_plan(
                &localbox_launcher::env::EnvPlanInputs::new(base_url.clone(), "m"),
            );
            localbox_launcher::env::set_auth_token(&mut plan, "sesame");
            let token = plan
                .iter()
                .find(|(n, _)| *n == "ANTHROPIC_AUTH_TOKEN")
                .map(|(_, v)| v.clone());
            assert_eq!(token.as_deref(), Some("sesame"));
        });
    }
}
