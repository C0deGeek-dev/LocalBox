# LocalBox AutoBest Profile Contract

The guided launcher's auto-tune replay loads saved profiles from:

```text
~/.local-llm/tuner/best-<key>.json
```

Every launch path—including headless `localbox serve <model>`, `launch`, the
guided launcher, and a LocalPilot-triggered serve—consults the same resolver
and applies a compatible saved entry automatically. The entry supplies its
quant/context/mode and tuned launch params; explicit
`--quant`/`--context`/`--mode` remain filters and override those fields.

If no compatible profile is usable, LocalBox shows the exact reason and source
path before it can use catalog/settings defaults. Interactive CLI and guided
launches ask with a default-no choice. A non-interactive caller must pass
`--allow-untuned` after presenting that warning to its user. Use
`--no-auto-best` when defaults are the deliberate policy; the older
`--auto-best` option remains accepted as a strict compatibility spelling and
refuses fallback. When the best match is an older measurement generation, the
guided launcher also offers to adopt its still-runnable settings, and
`--adopt-tune` makes that same explicit choice for `launch` or `serve`. Run
`localbox models` for the concise human catalog or `localbox models --json` for
the versioned schema-1 contract consumed by LocalPilot.

The contract also says what the LocalBox proxy serves right now. `serving`
names the proxy port (the configured one, or `--proxy-port <port>`), the port
that proxy forwards to, the model file the server on that port loaded, and
`model`: the one catalog key whose model file that is. Only the processes that
hold the listening sockets count, and only when exactly one process holds each
port on any address: the LocalBox proxy on the proxy port (its target read from
its own command line, refused unless it is on this computer, and checked
against the proxy's own `/health`), then the model server on the target port. Model files
compare as whole paths, so two models with the same file name stay apart
(separators and case are folded on Windows only). When any step does not lead
to exactly one key, `model` is `null` and `reason` says why, and each entry's
`active` stays unknown; otherwise `active` is `true` for that key and `false`
for the rest.

The current compatibility schema is `localbox-autobest-v1`. The top
level object keeps launcher-owned routing fields and an `entries` array. Each
entry is matched at launch time using:

- `contextKey`
- `mode`
- `profile` (`pure` when omitted)
- `prompt_length` (`short` when omitted)
- `quant`
- `vramGB` within +/- 1 GB
- `tuner_version` (must match the shared current measurement version)
- `vision` (text-only when omitted)

Entries also record `contextTokens` as provenance for the resolved `num_ctx`;
`contextKey` remains the launch-time match key.

Vision and text-only profiles are not interchangeable: the mmproj module takes
VRAM that a text-only placement leaves for the model, so a text tune that fills
the GPU runs out of memory when it is replayed with vision on. A launch that
loads the projector (`--vision`, or Images (vision) on in the guided launcher,
on a model that has one) replays only `vision: true` entries; every other
launch replays only text-only entries. Tune with vision using
`localbench findbest --model <key> --vision`, or the Auto-tune screen's
**Images (vision)** row.

When entries match the launch on everything except `vision`, LocalBox does not
replay them and does not ask: it launches without AutoBest settings, lets
llama.cpp fit the model, and says so — for a vision launch, "No auto-tuned
settings with vision for '<key>'; using automatic fit." The typed reason is
`vision_mismatch`. Only `--auto-best`, which demands a tuned profile, still
cancels the launch.

Entries must include an `overrides` object whose keys map onto the
server-argument builder's parameters. The currently accepted tuning override keys are:

- `KvK`
- `KvV`
- `NGpuLayers`
- `NCpuMoe`
- `Mlock`
- `NoMmap` (both spelled per build — see `--load-mode` in [settings](settings.md))
- `UbatchSize`
- `BatchSize`
- `Threads`
- `ThreadsBatch`
- `FlashAttn`
- `NoOpOffload` (`--no-op-offload`: host tensor operations stay on the CPU;
  keeps a long-context MoE launch inside VRAM)
- `CpuMoe` (`--cpu-moe`: every MoE expert in system memory)
- `MoeCacheMib` (`--moe-cache-mib`: VRAM expert cache, MiB)
- `MoeCacheCpuShare` (`--moe-cache-cpu-share`: CPU share of cache misses)
- `SpecType` and `SpecDraftNMax` (speculative decoding type and draft depth;
  `SpecDraftNMax: 0` means drafting off)
- `SplitMode`

An expert placement (`NCpuMoe`, `CpuMoe`, `MoeCacheMib`) is replayed whole:
settings-file placement keys do not mix into it. The cache flags reach only a
build whose `--help` lists them.

Entries may also record `vramUsedMiB`, the GPU memory the winning server took
(free memory before it started minus the least free while it ran). Before the server starts, LocalBox compares it with the free GPU memory and
warns when the tune no longer fits with a 512 MiB margin. Such a launch fails to
load, or on Windows, with the NVIDIA "CUDA - Sysmem Fallback Policy" left at its
default, runs from system memory far below the tuned speed. When the tune has
an expert cache, the warning names a cache size that would fit, as a
`--server-arg` to pass for that launch.

Tuner version 6 is the current launch-time profile generation. Version-6
measurements use templated chat and the same single-session defaults LocalBox
serves. Version 6 added the expert-cache keys: an older LocalBox silently drops
override keys it does not know, so it would replay such a tune without its
placement, and the version gate is what refuses it. Older and newer entries remain readable and stay on disk, but are not
replayed without a current entry. For an older match only, LocalBox can adopt
the runnable settings into version 6 after explaining that the old score is a
different quantity. It updates only that entry, writes
`localbox_adopted_from_tuner_version` and `localbox_adopted_at`, and preserves
the previous document as `best-<key>.json.bak`. A future-version entry is never
adoptable. The store schema remains version 1 because these are tolerated
provenance fields, not a shared contract change. AutoBest uses
`coding_agent_e2e_tps` by default, so it prefers long-prefill, end-to-end
latency over decode-only generation TPS. Expanded LocalBench entries can be
saved as `pure` or `balanced`; entries without a `profile` field are treated as
`pure` for backwards compatibility.

The `models --json` run-profile object keeps `source: "tuned"` for both kinds
of usable entry and distinguishes them with `origin: "measured"` or
`origin: "adopted"`. Adopted entries also report
`adopted_from_tuner_version` and `adopted_at`.

Replay defaults to the auto preference, which prefers `balanced` entries when available and
falls back to `pure`. The guided launcher's Customize menu forces the selection profile explicitly.

After a saved profile is applied and llama-server is healthy, LocalBox performs
a small Anthropic-compatible `/v1/messages` launch smoke request before handing the session to the agent. The smoke includes the real launch system
prompt and must produce visible response text; output inside `<think>...</think>`
is ignored for this check. For strip-mode models this first
uses the no-think proxy, matching the normal launch route. llama.cpp strip-mode
launches also disable reasoning generation with `--reasoning off` and
`--reasoning-budget 0`; the proxy remains as a defensive cleaner for any leaked
tags. If that proxy route does not produce visible text, LocalBox tries the
direct llama-server route for the same session. If neither route succeeds,
AutoBest launch aborts so a high-throughput profile cannot silently become an
unusable interactive session. The smoke request timeout defaults to 300 seconds
and can be overridden with `LlamaCppSmokeTestTimeoutSec` in `settings.json`.

Every llama.cpp launch path — CLI `launch` and `serve`, the guided launcher,
and the native retry — applies `--parallel 1` and `--cache-reuse 256` by
default, outside the saved tuner override set, through one shared finalizer.
This keeps title/smoke/sidebar requests from competing with the main session
across multiple slots and gives repeated large prompts a stable cache path.
Override these with the `LlamaCppAgentParallel` and `LlamaCppAgentCacheReuse`
keys in `settings.json`; a non-positive value (`0` or `-1`) opts into
llama.cpp's own default for that flag. Beware that llama-server's own parallel
default is multi-slot auto, which allocates the full configured context per
slot — roughly 4× the KV-cache memory the launch was sized for.

Local Claude/LocalPilot launches also set
`CLAUDE_CODE_MAX_OUTPUT_TOKENS` from `LocalModelMaxOutputTokens` (default
`16384`) before starting the client. This prevents local models from silently
accepting the hosted Claude default of 32k output tokens for ordinary turns,
while leaving headroom for long code-heavy replies. A larger cap only makes a
reply that actually needs it take longer to decode locally — it does not
reserve extra VRAM/KV-cache (that is sized by the model's context window, a
separate setting). If replies still stop mid-sentence, raise
`LocalModelMaxOutputTokens` further in `settings.json`, or set it to `0` to
leave the client's own default (32k) untouched.

The guided launcher exposes saved selection profiles directly: when both `balanced` and `pure` entries exist, Customize offers explicit profile choices in addition to the `auto` preference (`balanced`, then `pure`).

LocalBench-compatible exports add provenance without changing the launch-time
reader:

- `source = "localbench"`
- `localbench_version`
- `localbench_profile_path`
- `report_path`
- `launcher_export_version`
- `contextTokens`

Expanded LocalBench exports also store selection metadata and optional
diagnostics:

- `profile`
- `searchStrategy`
- `beamWidth`
- `pureScore`
- `telemetry`
- `scoreBreakdown`

Staleness checks continue to read `gpu_names` and `llamacpp_build` from each
entry.
