# Per-machine settings (settings.json)

Part of the [LocalBox documentation](README.md).

`llm-models.json` is the model **catalog** — sharable, yours to edit. Per-machine
paths and preferences belong in a sibling `settings.json` at
`~/.local-llm/settings.json`. It overlays top-level scalars from
`defaults.json` at load time, so you don't have to hand-edit `llm-models.json`
to fix paths on a fresh machine. Precedence is always
`defaults.json` < `llm-models.json` < `settings.json`, and the catalog-only
keys (`Models`, `CommandAliases`) can never be overridden from settings.

`settings.json` is a flat JSON object. Common keys:

```jsonc
{
  "VRAMGB": 32,                          // override nvidia-smi auto-detect
  "LlamaCppGgufRoot": "~/.local-llm/gguf",   // where model weights live (~ and %VAR% ok)
  "LlamaCppNCpuMoe": 35,                 // MoE expert CPU offload (0 disables)
  "LlamaCppCpuMoe": false,               // keep every MoE expert in system memory
  "LlamaCppMoeCacheMiB": 6144,           // VRAM cache for those experts (MiB)
  "LlamaCppMoeCacheCpuShare": 0.0,       // share of cache misses the CPU computes
  "LlamaCppFitTargetMiB": 1536,          // VRAM llama.cpp's --fit leaves free when it
                                          // places an untuned model (unset = 1024)
  "LlamaCppMlock": true,                 // lock the model in RAM
  "LlamaCppNoMmap": true,                // load into RAM instead of memory-mapping
  "LlamaCppAgentParallel": 1,            // server slots, every launch incl. serve
                                          // (unset = 1; 0 or -1 = llama.cpp auto —
                                          // auto allocates the FULL context per slot,
                                          // multiplying KV-cache memory)
  "LlamaCppAgentCacheReuse": 256,        // prompt-cache reuse chunk (unset = 256,
                                          // 0 or -1 = llama.cpp default)
  "LocalModelMaxOutputTokens": 16384,    // cap agent completions; raise if replies
                                          // truncate mid-word, 0 = tool default (32k)
  "NoThinkProxyPort": 11435
}
```

**Untuned launches are placed by llama.cpp.** When nothing chooses a placement —
no tuned profile, no catalog `NGpuLayers` / `NCpuMoe` / `CpuMoe` / `MoeCacheMib`,
no `LlamaCppNCpuMoe` / `LlamaCppCpuMoe` / `LlamaCppMoeCacheMiB`, no
`-ngl`/`-ot`/`--n-cpu-moe`/`--cpu-moe` in extra args — and the installed build has `--fit`,
LocalBox leaves `-ngl` out so llama.cpp fits the model into free VRAM itself
(offloading MoE experts or layers to the CPU as needed) instead of trying every
layer on the GPU. `LlamaCppFitTargetMiB` sets the free VRAM it keeps; a vision
projector or draft model, which the fitter cannot see, widens that margin by its
file size. Any explicit placement is used as given, and a build without `--fit`
keeps `-ngl 999`.

**MoE expert placement settings are one choice.** `LlamaCppNCpuMoe`,
`LlamaCppCpuMoe` and `LlamaCppMoeCacheMiB` apply only when neither a saved tune
nor a flag chose an expert placement; a tuned placement is replayed whole, so a
settings-file cache never lands on a tuned layer split it was not sized for. See
[model management](model-management.md) for what the expert cache does.

`LlamaCppMlock` and `LlamaCppNoMmap` (and the `Mlock` / `NoMmap` catalog and
tune fields) state an intent; LocalBox spells it the way the installed
`llama-server` accepts. It reads the binary's `--help` once per build: builds
that list `--load-mode` (current mainline, the prism fork) get `--load-mode none`
for no mmap, `mmap+mlock` for locking alone, and `mlock` for both; builds without
it (the turboquant fork) keep `--no-mmap` / `--mlock`. Current mainline rejects
the old flags outright, so this is what lets those settings work on the native
engine. `localbox launch --dry-run` shows the spelling a launch will use.

The guided launcher's Customize → save-as-default flow persists a recipe for
**each model** in `DefaultLaunchByModel`, keyed by the catalog model key. Each
recipe includes target, engine, Auto-tune, quant, context, KV cache, strict output,
and vision. Saving another model or updating one recipe leaves the others intact.
Explicit choices for the current launch take precedence over its saved recipe.

Existing `DefaultLaunch` settings remain readable. On the first save, that legacy
recipe is retained under its model key. `DefaultLaunch` also keeps the most recent
recipe for older builds and the existing target/engine/Auto-tune/KV fallback for
models without saved recipes; quant, context, strict output and vision never leak
onto another model. Catalog-only keys are refused on every write path.

### Launch permission and bypass decisions

LocalBox launches other agents (Claude Code, LocalPilot, Codex) against a local
model. Those agents have a "bypass everything" mode that hands the model full
command/file authority with no per-action approval. Less-aligned local models
make that authority riskier, so **LocalBox never enables bypass by default** —
each is a conscious, persisted decision, and a **non-interactive session always
fails closed (bypass off)**:

| Setting | Agent / flag | First-run behaviour | Env override (this launch only) |
|---|---|---|---|
| `LocalModelSkipPermissions` | Claude Code `--dangerously-skip-permissions` | asks once, defaults off, persists | `LOCAL_LLM_SKIP_PERMISSIONS` |
| `LocalPilotBypass` | LocalPilot bypass profile | asks once, defaults off, persists | `LOCAL_LLM_LOCALPILOT_BYPASS` |
| `CodexBypassApprovalsAndSandbox` | Codex `--dangerously-bypass-approvals-and-sandbox` | asks once, defaults off, persists | `LOCAL_LLM_CODEX_BYPASS` |

The active posture is shown in every `--dry-run` launch plan. An env override
(`0`/`false`/`no`/`off` = off, anything else = on) wins for a single launch
without changing the persisted answer; clear a persisted choice by editing
`~/.local-llm/settings.json`.

### Verified binary downloads

LocalBox downloads `llama-server` binaries from third-party GitHub releases.
Out of the box, every binary download is pinned and verified:

- **`defaults.json` ships baseline release tags** (`LlamaCppPinnedTag` for
  llama.cpp, `LlamaCppTurboquantPinnedTag` for turboquant, and
  `LlamaCppPrismPinnedTag` for PrismML) **and a
  `LlamaCppDownloadPins` table** with the SHA-256 of every asset those tags can
  install. A checksum mismatch deletes the file and aborts the install.
- **`LlamaCppRequireDownloadPins` defaults to `true`**: an asset with no
  recorded pin is a hard failure. To opt out of pinning (trust-on-first-use),
  set it to `false` in `settings.json`.

**Which native build is installed.** Three keys in `settings.json` describe
it; LocalBox writes them, and only the first is meant to be set by hand:

- `LlamaCppNativeVariant` (`cuda`, `vulkan` or `cpu`) — your own choice,
  written by `localbox update --variant <v>` and removed by `--variant auto`.
  Updates keep that build whatever the driver.
- `LlamaCppNativeFallback` — the build `localbox probe <model> --fallback`
  moved to, the build that failed, the model it was verified with, and the
  NVIDIA driver version at the time. Updates keep the fallback build only
  while the driver is the same; after a driver change they install the
  driver-checked build again and remove this record.
- `LlamaCppVerifiedBackend` — the release, build and model of the last
  passing `localbox probe`. An update that installs a different native build
  removes it.

`LOCALBOX_TEST_FAIL_BACKEND` (environment, testing only; one value or a
comma-separated list such as `cuda,vulkan`) makes a probe of a build whose
variant starts with one of the values fail as a backend failure, so the
fallback path can be exercised on a machine whose GPU works. Never set it in
normal use.

**Updates always track the latest release.** A normal update resolves each
downloadable mode's newest GitHub release, selects this host's assets, installs
them, and records the new tag and SHA-256 hashes in
`~/.local-llm/settings.json`:

```
localbox update --check                 # preview every mode without writes
localbox update                         # update and pin every release mode
localbox update --mode turboquant       # update and pin only turboquant
```

This is also the path used by `localx install engine`, so that command always
gets the latest available engine releases. Only the relevant tag and pin keys
are touched.

"Latest" means the newest release carrying an asset this host can install, not
GitHub's latest-release flag — llama.cpp marks a version-numbered marker
release holding only `nightly-tag.txt` as latest, so releases are walked
newest-first until one fits. An update never moves *backwards*: if the newest
usable release is older than the installed build (upstream withdrew or retagged
one), the update refuses and leaves the engine in place unless
`--allow-downgrade` is passed.

A newly recorded pin is verified against the GitHub release's published
`sha256` digest — a mismatch refuses to install or record. The old
`--refresh-pins` spelling remains accepted for script compatibility but is no
longer necessary. Every mode installs from pin-verified release assets; none is
built from source.

For split CUDA packages, the pin table must cover both the server and matching
runtime companion. `--check` shows every selected asset and its expected size.
Live updates stage and verify that identical set, including its build stamp,
then replace the engine directory as one unit; a partial or corrupt companion
cannot replace a working install.

**A staged build must prove it can run.** Checksums say the archive is
byte-for-byte what upstream published, which is not the same as saying it works
here: an archive that links a runtime library dynamically and does not package
it extracts perfectly and then cannot start. Before the swap, the staged
`llama-server` is asked for its version, and the reported build is printed. If
it cannot load, the staged tree is discarded and the working engine and its
build stamp are left untouched — the failure costs a download, not an install.
This is a load probe, not a smoke test: no model is loaded and no port is
bound. `--skip-load-probe` waives it, which is a last resort for a host where
the probe itself is wrong.

The same keys in `settings.json` always win over `defaults.json`, and automatic
updates keep those machine pins current. `defaults.json` is a *shipped* layer:
it refreshes to match the installed binary (so shipped pins never go stale on
an existing install) — never edit it directly; overrides belong in
`settings.json`. The one file that refresh will not write is a symlink: if
`defaults.json` or `llm-models.example.json` is a link (a developer pointing
the live tree at a checkout), it is left alone with a warning rather than
written through into a working tree.

### Per-workspace default model

Drop a `.llm-default` file in any directory containing a single line — a model
key or its on-disk folder name. The guided launcher walks up from the working
directory and preselects the nearest match in the model picker; without one it
starts at the top of the list.

```
echo q36plus > .llm-default        # this workspace prefers Qwen 3.6 Plus
```

---
