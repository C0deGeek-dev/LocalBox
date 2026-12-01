# llama.cpp modes

Part of the [LocalBox documentation](README.md).

The launcher supports three flavors of `llama-server`:

- **`native`** — upstream `llama-server.exe`. Mainline KV types only
  (`q8_0`, `f16`, `q5_1`, `q5_0`, `q4_1`, `q4_0`, `iq4_nl`, `bf16`, `f32`).
  Supports `--spec-type draft-mtp` for native Multi-Token Prediction
  speculative decoding on MTP-capable GGUFs.
- **`turboquant`** — the [C0deGeek-dev llama.cpp turboquant fork](https://github.com/C0deGeek-dev/llama-cpp-turboquant), which
  ships `turbo3` and `turbo4` KV cache types (more aggressive than `q4_0` but
  with a quality cliff that's a function of context length). Only available
  through the fork binary. Auto-downloaded from GitHub releases on first use.
  Does **not** support MTP — LocalBox rejects `--spec-type draft-mtp` up front
  in this mode. The pin (`LlamaCppTurboquantPinnedTag`) is `tqp-v0.3.1`, built
  from fork commit `7f1a8b13` — upstream
  [`TheTom/llama-cpp-turboquant`](https://github.com/TheTom/llama-cpp-turboquant)
  tag `tqp-v0.3.0` (`30d6881`) plus two commits that touch only the release
  workflow: one adds the Windows CUDA 13.3 build that upstream does not publish,
  the other links BoringSSL statically so the archive carries no external
  OpenSSL dependency (upstream's own archives do — TheTom#346). Neither commit
  changes engine source. Fork tags carry upstream-shaped names but not
  upstream's commits, so match a server log's `build_info` against the fork tag,
  never against the upstream release notes.
- **`prism`** — the pinned [PrismML llama.cpp fork](https://github.com/PrismML-Eng/llama.cpp)
  with the group-128 low-bit kernels required by Bonsai. LocalBox installs the
  Windows x64 CUDA 12.4 binary plus its CUDA runtime DLL bundle, the regular
  Apple Silicon Metal archive, or a Linux archive (CUDA matched to the
  driver's major with the newest toolkit build within it, Vulkan on an AMD
  GPU, CPU otherwise; x64 and arm64). The KleidiAI archive is deliberately
  not used: KleidiAI accelerates the Arm CPU backend, while normal Apple
  launches use Metal; the rocm archive is likewise not selected — AMD routes
  to Vulkan, matching native mode. When the only available CUDA build's major
  does not match the driver's, the installer warns that the pairing can emit
  garbage output; the launch smoke test is the backstop. Not installed on
  Windows CPU/Vulkan/HIP or Intel macOS.

### Inkling 2 Mini GGUFs

LocalBox recognizes the original looped GGUF layout from
[Inkling 2 Mini Heretic](https://huggingface.co/JoaoZaokk/Inkling-2-Mini-Heretic-GGUF)
and the root of [Unsloth's Inkling 2 Mini repository](https://huggingface.co/unsloth/Inkling-2-Mini-GGUF).
Select the model normally or use `localbox serve inkling-2-mini-heretic-gguf`.
On Windows x64 with NVIDIA CUDA 13, first launch installs a SHA-256-pinned
[Unsloth build](https://github.com/unslothai/llama.cpp/releases/tag/b12588-mix-c0c3de8)
and its CUDA runtime libraries into `~/.local-llm/llama-cpp-inkling2/`.
An installed compatible CUDA build can also be supplied in that directory.
For Unsloth GGUFs cataloged under `Mainline_Support/`, use an updated
mainline llama.cpp with the [NVFP4 scale fix](https://github.com/ggml-org/llama.cpp/pull/32704).

The launch defaults use Flash Attention, Q4_0 KV cache, and batch and
microbatch sizes of 256. A saved tune or explicit settings can override those
defaults. Heretic supports `--draft` to fetch and use its DSpark companion
with a default draft length of three, and `--vision` to use the configured
projector. Start with a shorter context if you run out of memory.
LocalBox Auto-tune and `localbench findbest` use the same dedicated runtime.
LocalBench measures text generation and saves the balanced profile by default
for these GGUFs. LocalPilot's `/localbox <model> benchmark` action uses the
same LocalBench path.
The author reports that Q3_K_XL saves 3.72 GiB on disk relative to Q4_K_XL
with similar perplexity. Their long-context and throughput figures use a
custom Ampere build on an RTX 3090. See the
[model card](https://huggingface.co/JoaoZaokk/Inkling-2-Mini-Heretic-GGUF#7-quickstart-usage)
for the tested quant, context, and draft combinations.

### Retired: `mtpturbo`

`mtpturbo` was a fourth mode — a combined build offering MTP spec-decode and the
turbo KV cache in one binary — and it is gone. LocalBox never actually built it:
the 1.x PowerShell product did, the Rust rewrite kept only a staleness *report*,
so the mode downloaded nothing, pinned nothing, and left the operator to supply
their own binary. Its upstream source, the personal fork branch
`EsmaeelNabil/llama.cpp@feat/mtp-turboquant-kv-cache`, published no releases and
last moved on 2026-05-12; it was also the one mode outside the pinned,
SHA-256-verified download posture the other three share, because the
`LlamaCppMtpTurboCommit` pin it documented was never read by any code.

What that costs is real and worth naming: MTP and turbo KV can no longer be
combined. Use `native` for mainline MTP (`--spec-type draft-mtp`) or
`turboquant` for `turbo3`/`turbo4`. Bringing the combination back means a
maintained fork publishing release assets, resolved the way `turboquant` and
`prism` already are — not another bring-your-own-binary path.

Upgrading is non-destructive. An existing `~/.local-llm/llama-cpp-mtpturbo/`
tree is left exactly where it is. A saved launch recipe naming the mode keeps
its model, quant, context and KV cache and loses only the engine choice; a
tuner store holding an `mtpturbo` entry still serves its `native` and
`turboquant` entries. `--mode mtpturbo` and a catalog `RequiredMode` of
`mtpturbo` both fail saying the mode was retired, not that it was misspelled.

All three modes start a native `llama-server` process on a free port (default
search starts at `8080`), wait for readiness, then point the agent at
`http://127.0.0.1:<port>` (through the no-think proxy when thinking is
stripped).

```text
# Guided route — pick mode one level down in Customize
localbox

# Direct
localbox launch q3635ba3bapex --context 256k --mode turboquant

# Classic draft-model speculation (any mode): the catalog's DraftModule
# downloads on demand and runs as --spec-type draft-simple. Distinct from
# MTP — one speculation engine per launch; combining them is refused.
# The drafter must share the main model's tokenizer: on a mismatch the
# server logs the incompatibility and keeps running WITHOUT speculation,
# and the launcher warns so a --draft launch never silently costs the
# drafter's memory for nothing.
localbox launch tbonsai27b --context 64k --draft

# The catalog requires Prism automatically for this model; --mode is optional.
localbox launch tbonsai27b --context 64k --vision

localbox status               # serve health (proxy + server) and the remedy
localbox log                  # tail the most recent server log
localbox stop                 # stop the servers LocalBox started and the proxy (--all: every llama-server)
```

---
