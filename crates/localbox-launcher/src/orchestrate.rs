//! Launch planning: resolve model → GGUF → argv → ports → provider config →
//! env, producing one inspectable [`LaunchPlan`].
//!
//! Planning is **read-only by construction**: it downloads nothing, spawns
//! nothing, and commits no session state — the same plan object serves DryRun
//! (print it) and the live launch (execute it). Vision is opt-in and honest:
//! `--mmproj` enters the argv only when a projector actually resolved, and
//! only then is `supports_vision` declared to the agent.

use std::path::PathBuf;

use localx_llama_core::args::{build_llama_server_args, LaunchParams, MTP_SPEC_TYPES};
use localx_llama_core::{LauncherError, Mode};

use crate::env::{claude_env_plan, EnvPlanInputs};
use crate::launcher::LlamaLauncher;
use crate::localpilot_config::{localpilot_config_toml, LocalPilotConfigInputs, ProviderKind};
use crate::proxy::EnsureProxyConfig;

/// Default no-think proxy port when the merged catalog does not configure one.
pub const DEFAULT_PROXY_PORT: u16 = 11_435;

/// What a launch was asked to do.
#[derive(Debug, Clone)]
pub struct LaunchRequest {
    pub key: String,
    pub context_key: String,
    pub mode: Mode,
    /// Quant override; `None` uses the catalog default.
    pub quant: Option<String>,
    /// Vision opt-in: the projector loads only when requested AND resolvable.
    pub use_vision: bool,
    /// Drafter opt-in: classic speculative decoding loads only when requested
    /// AND the catalog configures a `DraftModule`.
    pub use_draft: bool,
    /// Route thinking through the model instead of the no-think strip.
    pub keep_thinking: bool,
    /// The (persisted, opt-in) LocalPilot bypass decision.
    pub bypass: bool,
    /// An explicitly requested no-think proxy listen port. `None` means the
    /// caller expressed no preference, so the configured `NoThinkProxyPort`
    /// decides and [`DEFAULT_PROXY_PORT`] is the floor. A sentinel value would
    /// make "the user asked for 11435" indistinguishable from "nobody asked".
    pub proxy_port: Option<u16>,
    /// The server port search start.
    pub server_port_start: u16,
    /// Tunable launch parameters (AutoBest overrides re-hydrate into these).
    pub params: LaunchParams,
}

impl LaunchRequest {
    /// The standard proxied launch for a model key.
    #[must_use]
    pub fn new(key: impl Into<String>, context_key: impl Into<String>, mode: Mode) -> Self {
        Self {
            key: key.into(),
            context_key: context_key.into(),
            mode,
            quant: None,
            use_vision: false,
            use_draft: false,
            keep_thinking: false,
            bypass: false,
            proxy_port: None,
            server_port_start: 8080,
            params: LaunchParams::default(),
        }
    }

    /// Fold the settings-file launch params under any explicit/AutoBest values,
    /// then default to a single-session server — one slot plus a
    /// prompt-cache-reuse window — when nothing above chose otherwise.
    ///
    /// Every launch path (agent, guided, headless serve) must call this.
    /// llama-server's own `--parallel` default became `-1 = auto`, which
    /// allocates the **full configured context per slot** (4 slots on auto),
    /// multiplying KV-cache memory several-fold over the single slot these
    /// launches were sized for — enough to OOM a model tuned to fit the GPU.
    /// A launch that wants the server's auto slot count can set the
    /// `LlamaCppAgentParallel` setting to `-1`: a non-positive value is kept
    /// here and the argv builder then omits `--parallel`, leaving the server
    /// default in charge.
    pub fn apply_session_defaults(&mut self, overlay: &LaunchParams) {
        let params = &mut self.params;
        params.parallel = params.parallel.or(overlay.parallel);
        params.cache_reuse = params.cache_reuse.or(overlay.cache_reuse);
        // A tuned or explicit MoE placement is taken whole: settings fill in
        // the expert placement only when nothing above chose one, so a tuned
        // layer split never picks up a settings-file `--cpu-moe` (a conflict)
        // or a cache sized for another placement.
        let placed = params.n_cpu_moe.is_some()
            || params.cpu_moe.is_some()
            || params.moe_cache_mib.is_some();
        if !placed {
            params.n_cpu_moe = overlay.n_cpu_moe;
            params.cpu_moe = overlay.cpu_moe;
            params.moe_cache_mib = overlay.moe_cache_mib;
            params.moe_cache_cpu_share = params.moe_cache_cpu_share.or(overlay.moe_cache_cpu_share);
        }
        params.mlock = params.mlock.or(overlay.mlock);
        params.no_mmap = params.no_mmap.or(overlay.no_mmap);
        if params.parallel.is_none() {
            params.parallel = Some(1);
        }
        if params.cache_reuse.is_none() {
            params.cache_reuse = Some(256);
        }
    }
}

/// llama.cpp's own `--fit` default margin, MiB.
const LLAMA_FIT_DEFAULT_MIB: u32 = 1024;

/// The `--fit-target` margin for a launch that lets llama.cpp place the model.
///
/// The fitter cannot see a vision projector or a draft model (they load after
/// it has placed the main model), so their on-disk size is added to the margin
/// it keeps free. `None` leaves llama.cpp's default when nothing needs widening.
fn fit_target_mib(setting: Option<u32>, companions: [Option<&std::path::Path>; 2]) -> Option<u32> {
    let companion_mib: u64 = companions
        .into_iter()
        .flatten()
        .filter_map(|path| std::fs::metadata(path).ok())
        .map(|meta| meta.len().div_ceil(1024 * 1024))
        .sum();
    if setting.is_none() && companion_mib == 0 {
        return None;
    }
    let base = u64::from(setting.unwrap_or(LLAMA_FIT_DEFAULT_MIB));
    u32::try_from(base + companion_mib).ok()
}

/// Everything a launch resolved, ready to print (DryRun) or execute (live).
#[derive(Debug, Clone)]
pub struct LaunchPlan {
    pub key: String,
    /// The canonical context key.
    pub context_key: String,
    pub context_tokens: u32,
    /// The GGUF's expected on-disk path (no download happened).
    pub gguf_path: PathBuf,
    /// Whether the GGUF — every shard of a split one — is already on disk (a
    /// live launch downloads first when false; DryRun just reports it).
    pub gguf_downloaded: bool,
    /// The resolved or planned projector when vision was requested.
    pub vision_module: Option<PathBuf>,
    /// Whether the planned projector is already present locally.
    pub vision_module_downloaded: bool,
    /// The resolved or planned drafter when draft speculation was requested.
    pub draft_module: Option<PathBuf>,
    /// Whether the planned drafter is already present locally.
    pub draft_module_downloaded: bool,
    /// Dedicated Unsloth runtime for the original Inkling 2 GGUF layout.
    pub inkling2_binary: Option<PathBuf>,
    /// The full llama-server argv.
    pub argv: Vec<String>,
    pub server_port: u16,
    /// The proxy the agent routes through.
    pub proxy: EnsureProxyConfig,
    /// The agent-facing endpoint origin.
    pub base_url: String,
    /// The generated `.localpilot.toml` content.
    pub provider_toml: String,
    /// The agent env plan (also the DryRun env preview).
    pub env_plan: Vec<(&'static str, String)>,
    /// Human-readable resolution notes (e.g. vision requested but absent).
    pub notes: Vec<String>,
}

/// Inkling's template takes an effort setting. Forcing a zero-token budget
/// makes the runtime re-enter the thinking tags repeatedly.
pub fn apply_inkling2_launch_defaults(
    def: &mut localx_llama_core::ModelDef,
    params: &mut localx_llama_core::args::LaunchParams,
    keep_thinking: bool,
) {
    params.batch_size.get_or_insert(256);
    params.ubatch_size.get_or_insert(256);
    if !keep_thinking
        && params
            .thinking_policy
            .as_deref()
            .or(def.thinking_policy.as_deref())
            != Some("keep")
    {
        def.thinking_policy = Some("keep".into());
        params.thinking_policy = None;
        def.extra_args
            .splice(0..0, ["--reasoning-effort".into(), "none".into()]);
    }
}

/// Resolve a launch request into a plan. Read-only: no download, no spawn, no
/// session mutation — safe to call for DryRun and reused verbatim by the live
/// path.
///
/// # Errors
/// A [`LauncherError`] when the model/context/quant cannot be resolved or the
/// argv cannot be built.
pub fn plan_launch(
    launcher: &LlamaLauncher,
    request: &LaunchRequest,
) -> Result<LaunchPlan, LauncherError> {
    use localx_llama_core::Launcher;

    let mut def = launcher.model_def(&request.key)?;
    let inkling2_binary = launcher
        .inkling2_runtime_root(&request.key)
        .map(|root| root.join(localx_llama_runtime::server::server_exe_name()));
    if let Some(required) = launcher.required_mode(&request.key) {
        if request.mode != required {
            let label = |mode: Mode| {
                if mode == Mode::PrismMl {
                    "prism"
                } else {
                    mode.as_str()
                }
            };
            return Err(LauncherError::Unavailable(format!(
                "{} requires the '{}' engine; requested '{}'",
                request.key,
                label(required),
                label(request.mode)
            )));
        }
    }
    let context_key = launcher.resolve_context_key(&def, &request.context_key)?;
    let context_tokens = launcher.context_value(&def, &context_key).unwrap_or(0);

    let gguf_path = launcher.expected_gguf_path(&def, request.quant.as_deref())?;
    // The server opens every shard of a split GGUF from the primary, so the
    // model is on disk only when all of them are: a finished first shard with
    // the rest missing would otherwise launch straight into a load error.
    let gguf_downloaded =
        localx_llama_core::quant::shard_files_from_primary(&gguf_path.to_string_lossy())
            .iter()
            .all(|shard| std::path::Path::new(shard).is_file());

    let mut notes = Vec::new();
    let vision_module = if request.use_vision {
        let resolved = launcher.expected_vision_module_path(&request.key, &def);
        if resolved.is_none() {
            notes.push(format!(
                "vision requested but no mmproj found for {}; launching text-only",
                request.key
            ));
        }
        resolved
    } else {
        None
    };
    let vision_module_downloaded = vision_module.as_ref().is_some_and(|path| path.is_file());

    // A separate MTP head belongs to the model: a catalog MTP spec-type with a
    // `DraftModule` loads it on every launch, like an MTP head built into the
    // GGUF. Other drafters stay opt-in (`--draft`).
    let mtp_head = def.draft_module.is_some()
        && def.spec_type.as_deref().is_some_and(|spec| {
            MTP_SPEC_TYPES.contains(&spec.trim().to_ascii_lowercase().as_str())
        });
    let draft_module = if request.use_draft || mtp_head {
        let resolved = launcher.expected_draft_module_path(&request.key, &def);
        if resolved.is_none() {
            notes.push(format!(
                "draft speculation requested but {} configures no DraftModule; launching without it",
                request.key
            ));
        }
        resolved
    } else {
        None
    };
    let draft_module_downloaded = draft_module.as_ref().is_some_and(|path| path.is_file());

    let server_port = launcher.free_port(request.server_port_start)?;

    // --mmproj enters argv for an existing projector or one planned for download.
    let mut params = request.params.clone();
    if inkling2_binary.is_some() {
        apply_inkling2_launch_defaults(&mut def, &mut params, request.keep_thinking);
    }
    // Memory-mapping flags are spelled the way the binary that will run
    // accepts them: mainline rejects `--no-mmap`/`--mlock`, the forks keep them.
    // A build with `--fit` places an unplaced model itself instead of the
    // `-ngl 999` that would overflow VRAM for anything larger than the card.
    let capabilities = inkling2_binary.as_ref().map_or_else(
        || launcher.server_capabilities(request.mode),
        |binary| {
            if binary.is_file() {
                launcher.capabilities_for_binary(binary)
            } else {
                // Matches the pinned Unsloth build on first launch or dry-run.
                localx_llama_core::ServerCapabilities {
                    fit: true,
                    load_mode: true,
                    lazy_mode: true,
                    moe_cache: true,
                    moe_cache_cpu_share: true,
                }
            }
        },
    );
    params.load_flags = capabilities.load_flags();
    params.auto_fit = capabilities.fit;
    params.moe_cache_support = capabilities.moe_cache_support();
    params.vision_module_path = vision_module
        .as_ref()
        .and_then(|p| p.to_str().map(str::to_string));
    // The drafter likewise enters argv when resolved or planned for download.
    params.draft_module_path = draft_module
        .as_ref()
        .and_then(|p| p.to_str().map(str::to_string));
    let dspark = inkling2_binary.is_some()
        && draft_module.as_ref().is_some_and(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(crate::catalog::is_dspark_gguf)
        });
    if dspark {
        params.spec_type = Some("draft-dspark".to_string());
        params.spec_draft_n_max.get_or_insert(3);
    }
    params.fit_target_mib = fit_target_mib(
        launcher.fit_target_mib_setting(),
        [vision_module.as_deref(), draft_module.as_deref()],
    );
    if request.keep_thinking {
        params.thinking_policy = Some("keep".to_string());
    }
    let omit_default_gpu_layers = params.n_gpu_layers.is_none()
        && def.n_gpu_layers.is_none()
        && fit_is_enabled(&def.extra_args, &params.extra_args);
    let mut argv = build_llama_server_args(
        &def,
        &context_key,
        request.mode,
        &gguf_path.to_string_lossy(),
        i64::from(server_port),
        &params,
    )
    .map_err(|e| LauncherError::Unavailable(e.to_string()))?;
    if omit_default_gpu_layers {
        if let Some(index) = argv.iter().position(|arg| arg == "-ngl") {
            argv.drain(index..index + 2);
        }
    }

    // `--keep-thinking` routes the agent straight at the server: the no-think
    // proxy strips `<think>` unconditionally, so keeping thinking means bypassing
    // it (the tradeoff is losing the proxy's system-message merge). Otherwise the
    // agent talks to the proxy, which strips and merges.
    let proxy_port = request
        .proxy_port
        .or_else(|| launcher.configured_no_think_proxy_port())
        .unwrap_or(DEFAULT_PROXY_PORT);
    let base_url = if request.keep_thinking {
        format!("http://127.0.0.1:{server_port}")
    } else {
        format!("http://127.0.0.1:{proxy_port}")
    };
    let proxy = EnsureProxyConfig::new(proxy_port, server_port);

    let max_output_tokens = launcher.max_output_tokens();
    let provider_kind = if request.keep_thinking {
        ProviderKind::OpenaiCompatible
    } else {
        ProviderKind::Anthropic
    };
    let provider_toml = localpilot_config_toml(&LocalPilotConfigInputs {
        provider_kind,
        base_url: base_url.clone(),
        model: request.key.clone(),
        // Vision is declared to the agent only when the projector resolved.
        supports_vision: vision_module.is_some(),
        max_tokens: max_output_tokens,
        context_tokens,
        bypass: request.bypass,
    });

    let mut env_inputs = EnvPlanInputs::new(base_url.clone(), request.key.clone());
    env_inputs.keep_thinking = request.keep_thinking;
    env_inputs.context_tokens = context_tokens;
    env_inputs.max_output_tokens = max_output_tokens;
    let env_plan = claude_env_plan(&env_inputs);

    Ok(LaunchPlan {
        key: request.key.clone(),
        context_key,
        context_tokens,
        gguf_path,
        gguf_downloaded,
        vision_module,
        vision_module_downloaded,
        draft_module,
        draft_module_downloaded,
        inkling2_binary,
        argv,
        server_port,
        proxy,
        base_url,
        provider_toml,
        env_plan,
        notes,
    })
}

fn fit_is_enabled(model_args: &[String], call_args: &[String]) -> bool {
    let mut enabled = false;
    let mut args = model_args.iter().chain(call_args);
    while let Some(arg) = args.next() {
        if matches!(arg.as_str(), "-fit" | "--fit") {
            enabled = args
                .next()
                .is_some_and(|value| value.eq_ignore_ascii_case("on"));
        }
    }
    enabled
}

/// What to do after a failed smoke test: a non-native mode retries the whole
/// launch on native llama.cpp (with AutoBest off — its overrides were tuned
/// for the failing fork); native failing is a hard stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmokeFallback {
    /// Retry on native llama.cpp, AutoBest disabled.
    RetryNative,
    /// Nothing left to fall back to — fail with the smoke detail.
    Fail,
}

/// The fallback decision for a failed smoke on `mode`.
#[must_use]
pub fn smoke_fallback(mode: Mode) -> SmokeFallback {
    match mode {
        Mode::Native => SmokeFallback::Fail,
        Mode::Turboquant => SmokeFallback::RetryNative,
        Mode::PrismMl => SmokeFallback::Fail,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use serde_json::{Map, Value};

    fn launcher(dir: &std::path::Path) -> LlamaLauncher {
        launcher_with_proxy_port(dir, None)
    }

    fn launcher_with_proxy_port(dir: &std::path::Path, proxy_port: Option<u16>) -> LlamaLauncher {
        let catalog: Map<String, Value> = serde_json::from_str(
            r#"{
            "Models": {
                "q36apex": {
                    "Root": "q36apex",
                    "Repo": "mudler/apex",
                    "Quants": { "apex-i-quality": "APEX-I-Quality.gguf" },
                    "Quant": "apex-i-quality",
                    "Contexts": { "": 32768, "64k": 65536 }
                },
                "bonsai": {
                    "Root": "bonsai",
                    "Repo": "prism-ml/bonsai",
                    "File": "bonsai.gguf",
                    "RequiredMode": "prism",
                    "VisionModule": "mmproj-Q8_0.gguf",
                    "DraftModule": "bonsai-dspark-Q4_1.gguf",
                    "Contexts": { "": 65536 }
                },
                "fit": {
                    "Root": "fit",
                    "Repo": "owner/fit",
                    "File": "fit.gguf",
                    "Contexts": { "": 65536 },
                    "ExtraArgs": ["-fit", "on", "-fitt", "1536"]
                },
                "mtphead": {
                    "Root": "mtphead",
                    "Repo": "owner/mtphead",
                    "File": "model.gguf",
                    "SpecType": "draft-mtp",
                    "DraftModule": "mtp-model-Q8_0.gguf",
                    "CpuMoe": true,
                    "MoeCacheMib": 4096,
                    "Contexts": { "": 65536 }
                },
                "split": {
                    "Root": "split",
                    "Repo": "owner/split",
                    "Quants": { "iq1m": "IQ1_M/Split-IQ1_M-00001-of-00002.gguf" },
                    "Quant": "iq1m",
                    "Contexts": { "": 32768 }
                },
                "inkling": {
                    "Root": "inkling",
                    "Repo": "JoaoZaokk/Inkling-2-Mini-Heretic-GGUF",
                    "Quants": {
                        "q4kxl": "Inkling-2-Mini-Heretic-UD-Q4_K_XL.gguf",
                        "q80": "dspark-Inkling-2-Mini-Q8_0.gguf"
                    },
                    "Quant": "q4kxl",
                    "Contexts": { "": 65536 }
                },
                "inkling-mainline": {
                    "Root": "inkling-mainline",
                    "Repo": "unsloth/Inkling-2-Mini-GGUF",
                    "File": "Mainline_Support/Inkling-2-Mini-UD-Q4_K_XL.gguf",
                    "Contexts": { "": 65536 }
                }
            }
        }"#,
        )
        .unwrap();
        // Scalars ride the settings layer — the catalog file is Models-only.
        let mut settings: Map<String, Value> = serde_json::from_str(&format!(
            r#"{{ "LlamaCppGgufRoot": {root} }}"#,
            root = Value::from(dir.to_str().unwrap())
        ))
        .unwrap();
        if let Some(proxy_port) = proxy_port {
            settings.insert("NoThinkProxyPort".to_string(), proxy_port.into());
        }
        let catalog = Catalog::from_layers(&Map::new(), &catalog, &settings).unwrap();
        LlamaLauncher::new(catalog, "1.2.1", dir.join("home"), 24)
    }

    #[test]
    fn a_separate_mtp_head_loads_without_draft_and_runs_as_draft_mtp() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = launcher(dir.path());
        let request = LaunchRequest::new("mtphead", "", Mode::Native);
        let plan = plan_launch(&launcher, &request).unwrap();
        assert!(plan
            .draft_module
            .as_ref()
            .is_some_and(|path| path.ends_with("mtp-model-Q8_0.gguf")));
        let joined = plan.argv.join(" ");
        assert!(
            joined.contains("--spec-type draft-mtp --spec-draft-model "),
            "{joined}"
        );
        assert!(joined.contains("--spec-draft-n-max 1"), "{joined}");
        // An expert placement is explicit: -ngl, no fit margin.
        assert!(joined.contains("-ngl 999 --cpu-moe"), "{joined}");
        assert!(!joined.contains("--fit-target"), "{joined}");
        // No build is installed here, so its help is unknown and the cache flag
        // is left out rather than risked.
        assert!(!joined.contains("--moe-cache-mib"), "{joined}");

        // A tuned "drafting off" keeps the head out of the argv.
        let mut off = LaunchRequest::new("mtphead", "", Mode::Native);
        off.params.spec_draft_n_max = Some(0);
        let plan = plan_launch(&launcher, &off).unwrap();
        assert!(!plan.argv.iter().any(|arg| arg.starts_with("--spec-")));
    }

    #[test]
    fn a_tuned_placement_is_taken_whole_over_the_settings_file() {
        let settings = LaunchParams {
            n_cpu_moe: Some(20),
            moe_cache_mib: Some(2048),
            ..LaunchParams::default()
        };
        let mut tuned = LaunchRequest::new("m", "", Mode::Native);
        tuned.params.cpu_moe = Some(true);
        tuned.apply_session_defaults(&settings);
        assert_eq!(tuned.params.n_cpu_moe, None);
        assert_eq!(tuned.params.moe_cache_mib, None);

        let mut untuned = LaunchRequest::new("m", "", Mode::Native);
        untuned.apply_session_defaults(&settings);
        assert_eq!(untuned.params.n_cpu_moe, Some(20));
        assert_eq!(untuned.params.moe_cache_mib, Some(2048));
    }

    #[test]
    fn inkling_uses_its_runtime_and_only_loads_dspark_on_request() {
        use localx_llama_core::Launcher;

        let dir = tempfile::tempdir().unwrap();
        let launcher = launcher(dir.path());
        let mut request = LaunchRequest::new("inkling", "", Mode::Native);
        let text = plan_launch(&launcher, &request).unwrap();
        assert_eq!(
            text.inkling2_binary,
            Some(
                dir.path()
                    .join("home/.local-llm/llama-cpp-inkling2")
                    .join(localx_llama_runtime::server::server_exe_name())
            )
        );
        assert!(text.draft_module.is_none());
        assert!(text
            .argv
            .windows(2)
            .any(|args| args == ["--reasoning-effort", "none"]));
        assert!(text
            .argv
            .windows(2)
            .any(|args| args == ["--cache-type-k", "q4_0"]));
        assert!(text
            .argv
            .windows(2)
            .any(|args| args == ["--cache-type-v", "q4_0"]));
        assert!(!launcher
            .model_def("inkling")
            .unwrap()
            .quants
            .contains_key("q80"));

        request.use_draft = true;
        request.params.batch_size = Some(128);
        let draft = plan_launch(&launcher, &request).unwrap();
        assert!(draft
            .draft_module
            .unwrap()
            .ends_with("dspark-Inkling-2-Mini-Q8_0.gguf"));
        assert!(draft
            .argv
            .windows(2)
            .any(|args| args == ["--spec-type", "draft-dspark"]));
        assert!(draft
            .argv
            .windows(2)
            .any(|args| args == ["--batch-size", "128"]));

        request.mode = Mode::Turboquant;
        assert!(plan_launch(&launcher, &request).is_err());
        let mainline = LaunchRequest::new("inkling-mainline", "", Mode::Native);
        assert!(plan_launch(&launcher, &mainline)
            .unwrap()
            .inkling2_binary
            .is_none());
    }

    fn mainline_help(_binary: &std::path::Path, _timeout: std::time::Duration) -> Option<String> {
        Some(
            "-fit,  --fit [on|off]                   whether to adjust unset arguments
-lm,   --load-mode MODE                 model loading mode (default: auto)
"
            .into(),
        )
    }

    fn fork_help(_binary: &std::path::Path, _timeout: std::time::Duration) -> Option<String> {
        Some(
            "--mmap, --no-mmap                       whether to memory-map model.
"
            .into(),
        )
    }

    fn silent_help(_binary: &std::path::Path, _timeout: std::time::Duration) -> Option<String> {
        None
    }

    /// A launcher whose native build is "installed" (an empty file is enough:
    /// only its help is read, through `reader`).
    fn launcher_with_native_build(
        dir: &std::path::Path,
        reader: crate::launcher::HelpReader,
    ) -> LlamaLauncher {
        use localx_llama_core::Launcher;
        let launcher = launcher(dir).with_help_reader(reader);
        let root = launcher.install_root(Mode::Native);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join(localx_llama_runtime::server::server_exe_name()),
            b"",
        )
        .unwrap();
        launcher
    }

    fn plan_without_mmap(launcher: &LlamaLauncher) -> Vec<String> {
        let mut request = LaunchRequest::new("q36apex", "64k", Mode::Native);
        request.params.no_mmap = Some(true);
        plan_launch(launcher, &request).expect("plan").argv
    }

    #[test]
    fn a_build_with_load_mode_gets_load_mode_instead_of_no_mmap() {
        let dir = tempfile::tempdir().unwrap();
        let argv = plan_without_mmap(&launcher_with_native_build(dir.path(), mainline_help));
        let joined = argv.join(" ");
        assert!(joined.contains("--load-mode none"), "{joined}");
        assert!(!argv.iter().any(|a| a == "--no-mmap"), "{joined}");
    }

    #[test]
    fn an_unplaced_launch_on_a_fit_build_is_placed_by_llama_cpp() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = launcher_with_native_build(dir.path(), mainline_help);
        let request = LaunchRequest::new("q36apex", "64k", Mode::Native);
        let argv = plan_launch(&launcher, &request).expect("plan").argv;
        assert!(!argv.iter().any(|a| a == "-ngl"), "{argv:?}");
        // A tuned placement still wins.
        let mut placed = LaunchRequest::new("q36apex", "64k", Mode::Native);
        placed.params.n_cpu_moe = Some(12);
        let argv = plan_launch(&launcher, &placed)
            .expect("plan")
            .argv
            .join(" ");
        assert!(argv.contains("-ngl 999 --n-cpu-moe 12"), "{argv}");
        // A build without --fit keeps -ngl 999.
        let dir = tempfile::tempdir().unwrap();
        let fork = launcher_with_native_build(dir.path(), fork_help);
        let argv = plan_launch(&fork, &request).expect("plan").argv.join(" ");
        assert!(argv.contains("-ngl 999"), "{argv}");
    }

    #[test]
    fn the_fit_margin_makes_room_for_a_projector_it_cannot_see() {
        let dir = tempfile::tempdir().unwrap();
        let projector = dir.path().join("mmproj.gguf");
        std::fs::write(&projector, vec![0u8; 3 * 1024 * 1024]).unwrap();
        assert_eq!(fit_target_mib(None, [None, None]), None);
        assert_eq!(fit_target_mib(Some(2048), [None, None]), Some(2048));
        assert_eq!(fit_target_mib(None, [Some(&projector), None]), Some(1027));
        assert_eq!(
            fit_target_mib(Some(1536), [Some(&projector), Some(&projector)]),
            Some(1542)
        );
    }

    #[test]
    fn a_build_without_load_mode_keeps_the_legacy_flag() {
        let dir = tempfile::tempdir().unwrap();
        let argv = plan_without_mmap(&launcher_with_native_build(dir.path(), fork_help));
        assert!(argv.iter().any(|a| a == "--no-mmap"));
        assert!(!argv.iter().any(|a| a == "--load-mode"));
    }

    #[test]
    fn an_unreadable_or_missing_build_keeps_the_legacy_flag() {
        let dir = tempfile::tempdir().unwrap();
        let argv = plan_without_mmap(&launcher_with_native_build(dir.path(), silent_help));
        assert!(argv.iter().any(|a| a == "--no-mmap"));
        let dir = tempfile::tempdir().unwrap();
        let argv = plan_without_mmap(&launcher(dir.path()).with_help_reader(mainline_help));
        assert!(
            argv.iter().any(|a| a == "--no-mmap"),
            "nothing installed: nothing to ask"
        );
    }

    #[test]
    fn a_split_gguf_counts_as_downloaded_only_with_every_shard_on_disk() {
        // The first shard finished and the second never started: the plan
        // must ask for a download instead of launching into a load error.
        let dir = tempfile::tempdir().unwrap();
        let launcher = launcher(dir.path());
        let request = LaunchRequest::new("split", "", Mode::Native);
        let folder = dir.path().join("split").join("IQ1_M");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Split-IQ1_M-00001-of-00002.gguf"), b"one").unwrap();

        let plan = plan_launch(&launcher, &request).expect("plan");
        assert!(plan.gguf_path.ends_with("Split-IQ1_M-00001-of-00002.gguf"));
        assert!(!plan.gguf_downloaded, "one of two shards is not the model");

        std::fs::write(folder.join("Split-IQ1_M-00002-of-00002.gguf"), b"two").unwrap();
        let plan = plan_launch(&launcher, &request).expect("plan");
        assert!(plan.gguf_downloaded);
    }

    #[test]
    fn planning_resolves_without_downloading_or_touching_session_state() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = launcher(dir.path());
        let request = LaunchRequest::new("q36apex", "64k", Mode::Turboquant);
        let plan = plan_launch(&launcher, &request).expect("plan");

        // The GGUF path resolved WITHOUT a download (file absent, path known).
        assert!(plan.gguf_path.ends_with("APEX-I-Quality.gguf"));
        assert!(!plan.gguf_downloaded);
        assert!(!plan.gguf_path.exists(), "planning downloads nothing");
        // No session state was committed and no files were created.
        assert!(launcher.current_session().is_none());
        assert!(!dir.path().join("home").exists());

        // The plan is fully wired: argv carries the model and port, the
        // provider config carries the context carry-fix, the env plan the
        // paired caps.
        assert!(plan.argv.contains(&"-m".to_string()));
        assert_eq!(plan.context_tokens, 65_536);
        assert!(plan.provider_toml.contains("context_window = 65536"));
        assert!(plan
            .env_plan
            .iter()
            .any(|(n, v)| *n == "CLAUDE_CODE_MAX_CONTEXT_TOKENS" && v == "65536"));
        assert_eq!(plan.proxy.target_port, plan.server_port);
        assert!(plan.base_url.starts_with("http://127.0.0.1:"));
    }

    #[test]
    fn fit_can_adjust_the_synthetic_gpu_layer_default() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = launcher(dir.path());
        let request = LaunchRequest::new("fit", "", Mode::Native);
        let plan = plan_launch(&launcher, &request).expect("fit plan");
        assert!(plan.argv.windows(2).any(|args| args == ["-fit", "on"]));
        assert!(!plan.argv.iter().any(|arg| arg == "-ngl"));

        let mut explicit = LaunchRequest::new("fit", "", Mode::Native);
        explicit.params.n_gpu_layers = Some(40);
        let plan = plan_launch(&launcher, &explicit).expect("explicit GPU layers");
        assert!(plan.argv.windows(2).any(|args| args == ["-ngl", "40"]));
    }

    #[test]
    fn planning_uses_the_configured_proxy_port_or_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let configured = launcher_with_proxy_port(dir.path(), Some(11_500));
        let request = LaunchRequest::new("q36apex", "64k", Mode::Turboquant);
        let plan = plan_launch(&configured, &request).expect("configured plan");
        assert_eq!(plan.proxy.listen_port, 11_500);
        assert!(plan.base_url.ends_with(":11500"));

        let fallback = launcher(dir.path());
        let plan = plan_launch(&fallback, &request).expect("fallback plan");
        assert_eq!(plan.proxy.listen_port, DEFAULT_PROXY_PORT);
        assert!(plan.base_url.ends_with(":11435"));
    }

    /// An explicit request wins over the configured value, including when it
    /// happens to equal the default. A sentinel comparison would silently
    /// hand this launch the catalog's port instead.
    #[test]
    fn an_explicit_request_port_outranks_the_configured_one() {
        let dir = tempfile::tempdir().unwrap();
        let configured = launcher_with_proxy_port(dir.path(), Some(11_500));
        let mut request = LaunchRequest::new("q36apex", "64k", Mode::Turboquant);
        request.proxy_port = Some(DEFAULT_PROXY_PORT);
        let plan = plan_launch(&configured, &request).expect("explicit plan");
        assert_eq!(plan.proxy.listen_port, DEFAULT_PROXY_PORT);
    }

    #[test]
    fn vision_is_honest_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = launcher(dir.path());
        let mut request = LaunchRequest::new("q36apex", "", Mode::Native);
        request.use_vision = true;

        // Requested but absent: text-only, noted, never declared.
        let plan = plan_launch(&launcher, &request).expect("plan");
        assert!(plan.vision_module.is_none());
        assert!(!plan.argv.contains(&"--mmproj".to_string()));
        assert!(!plan.provider_toml.contains("supports_vision"));
        assert!(plan.notes.iter().any(|n| n.contains("text-only")));

        // Projector on disk: --mmproj + supports_vision, together.
        let folder = dir.path().join("q36apex");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("mmproj-f16.gguf"), "x").unwrap();
        let plan = plan_launch(&launcher, &request).expect("plan");
        assert!(plan.vision_module.is_some());
        assert!(plan.argv.contains(&"--mmproj".to_string()));
        assert!(plan.provider_toml.contains("supports_vision = true"));

        // Not requested: a present projector stays unused (opt-in).
        request.use_vision = false;
        let plan = plan_launch(&launcher, &request).expect("plan");
        assert!(plan.vision_module.is_none());
        assert!(!plan.argv.contains(&"--mmproj".to_string()));
    }

    #[test]
    fn configured_projector_is_planned_for_download_and_required_mode_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = launcher(dir.path());

        let wrong = LaunchRequest::new("bonsai", "", Mode::Native);
        let err = plan_launch(&launcher, &wrong).unwrap_err();
        assert!(err.to_string().contains("requires the 'prism' engine"));

        let mut request = LaunchRequest::new("bonsai", "", Mode::PrismMl);
        request.use_vision = true;
        let plan = plan_launch(&launcher, &request).unwrap();
        assert!(plan
            .vision_module
            .as_ref()
            .is_some_and(|path| path.ends_with("mmproj-Q8_0.gguf")));
        assert!(!plan.vision_module_downloaded);
        assert!(plan.argv.contains(&"--mmproj".to_string()));
        assert!(plan.provider_toml.contains("supports_vision = true"));
    }

    #[test]
    fn draft_speculation_is_opt_in_and_honest() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = launcher(dir.path());

        // Requested on a model with no DraftModule: launched without, noted.
        let mut request = LaunchRequest::new("q36apex", "", Mode::Native);
        request.use_draft = true;
        let plan = plan_launch(&launcher, &request).expect("plan");
        assert!(plan.draft_module.is_none());
        assert!(!plan.argv.contains(&"--spec-draft-model".to_string()));
        assert!(plan.notes.iter().any(|n| n.contains("no DraftModule")));

        // Configured drafter: planned for download, argv wired as draft-simple.
        let mut request = LaunchRequest::new("bonsai", "", Mode::PrismMl);
        request.use_draft = true;
        let plan = plan_launch(&launcher, &request).expect("plan");
        assert!(plan
            .draft_module
            .as_ref()
            .is_some_and(|path| path.ends_with("bonsai-dspark-Q4_1.gguf")));
        assert!(!plan.draft_module_downloaded);
        let argv = plan.argv.join(" ");
        assert!(argv.contains("--spec-type draft-simple"));
        assert!(argv.contains("--spec-draft-model"));

        // Not requested: a configured drafter stays unused (opt-in).
        let request = LaunchRequest::new("bonsai", "", Mode::PrismMl);
        let plan = plan_launch(&launcher, &request).expect("plan");
        assert!(plan.draft_module.is_none());
        assert!(!plan.argv.contains(&"--spec-draft-model".to_string()));
    }

    #[test]
    fn keep_thinking_routes_direct_to_the_server_not_the_proxy() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = launcher(dir.path());

        // Default: the agent endpoint is the no-think proxy port.
        let request = LaunchRequest::new("q36apex", "64k", Mode::Turboquant);
        let proxied = plan_launch(&launcher, &request).unwrap();
        assert!(proxied
            .base_url
            .ends_with(&format!(":{}", proxied.proxy.listen_port)));
        let reasoning_idx = proxied
            .argv
            .iter()
            .position(|a| a == "--reasoning")
            .unwrap();
        assert_eq!(proxied.argv[reasoning_idx + 1], "off");
        assert!(proxied.provider_toml.contains("kind = \"anthropic\""));

        // keep_thinking: the endpoint is the server port, so the stripping proxy
        // is bypassed (uses_proxy will be false at launch).
        let mut request = LaunchRequest::new("q36apex", "64k", Mode::Turboquant);
        request.keep_thinking = true;
        let direct = plan_launch(&launcher, &request).unwrap();
        assert_eq!(
            direct.base_url,
            format!("http://127.0.0.1:{}", direct.server_port)
        );
        assert!(!direct
            .base_url
            .ends_with(&format!(":{}", direct.proxy.listen_port)));
        let reasoning_idx = direct.argv.iter().position(|a| a == "--reasoning").unwrap();
        assert_eq!(direct.argv[reasoning_idx + 1], "on");
        assert!(direct
            .provider_toml
            .contains("kind = \"openai-compatible\""));
    }

    #[test]
    fn the_smoke_fallback_rule_is_native_or_nothing() {
        assert_eq!(smoke_fallback(Mode::Turboquant), SmokeFallback::RetryNative);
        assert_eq!(smoke_fallback(Mode::Native), SmokeFallback::Fail);
        assert_eq!(smoke_fallback(Mode::PrismMl), SmokeFallback::Fail);
    }

    #[test]
    fn session_defaults_pin_one_slot_unless_something_chose_otherwise() {
        // Nothing chosen anywhere: the single-session defaults apply. Relying
        // on llama-server's own default instead is a several-fold KV-cache
        // memory multiplier now that its `--parallel` default is multi-slot
        // auto with the full context allocated per slot.
        let mut request = LaunchRequest::new("m", "", Mode::Native);
        request.apply_session_defaults(&LaunchParams::default());
        assert_eq!(request.params.parallel, Some(1));
        assert_eq!(request.params.cache_reuse, Some(256));

        // An explicit value (flag or AutoBest) outranks the settings overlay,
        // and the overlay outranks the default.
        let mut request = LaunchRequest::new("m", "", Mode::Native);
        request.params.parallel = Some(2);
        let overlay = LaunchParams {
            parallel: Some(4),
            cache_reuse: Some(512),
            n_cpu_moe: Some(9),
            ..LaunchParams::default()
        };
        request.apply_session_defaults(&overlay);
        assert_eq!(request.params.parallel, Some(2));
        assert_eq!(request.params.cache_reuse, Some(512));
        assert_eq!(request.params.n_cpu_moe, Some(9));

        // The escape hatch: a non-positive setting is kept, and the argv
        // builder omits `--parallel` for it, restoring the server's auto
        // slot count for the launch that genuinely wants it.
        let mut request = LaunchRequest::new("m", "", Mode::Native);
        let auto = LaunchParams {
            parallel: Some(-1),
            ..LaunchParams::default()
        };
        request.apply_session_defaults(&auto);
        assert_eq!(request.params.parallel, Some(-1));
    }

    #[test]
    fn unknown_keys_and_contexts_fail_the_plan_actionably() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = launcher(dir.path());
        assert!(plan_launch(&launcher, &LaunchRequest::new("nope", "", Mode::Native)).is_err());
        let err = plan_launch(
            &launcher,
            &LaunchRequest::new("q36apex", "999k", Mode::Native),
        )
        .unwrap_err();
        assert!(err.to_string().to_lowercase().contains("context"));
    }
}
