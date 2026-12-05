# Model management

Part of the [LocalBox documentation](README.md).

The model catalog is `~/.local-llm/llm-models.json` — an ordinary JSON file
that is yours to edit. The first run seeds it from the shipped example, so you
always have a working template with real entries next to it
(`llm-models.example.json`; that example copy refreshes to match the
installed binary, your catalog never does).

When a newer LocalBox ships models your catalog predates, `localbox update`
lists them, and:

```
localbox update --merge-models --check   # preview: which keys would be added
localbox update --merge-models           # add them (additive only)
```

Fields the catalog format has retired are reported on every load and removed
only when you ask:

```
localbox update --prune-models --check   # preview: which fields would be dropped
localbox update --prune-models           # drop them
```

`LimitTools` and `SourceType` are the retired ones today — `SourceType` was
written by LocalBox's own guided installer, so a catalog can carry it without
anyone having typed it. Pruning touches those fields and nothing else: an
unrecognised field with no retirement history stays, because it may be a typo
worth seeing or a field a newer LocalBox reads.

The merge only *adds* missing model keys from the shipped set — an entry you
already have is never rewritten, and everything else in the file
(`CommandAliases`, your edits) stays as it was. Note for source checkouts: the
checkout's `local-llm/` is the live catalog only when `LOCALBOX_DEV_CATALOG=1`
is set and you run from the repo root; otherwise every command, wherever it
runs, uses `~/.local-llm/llm-models.json` — the same list LocalPilot and
LocalBench read.

Beside `VisionModule` (a multimodal projector loaded with `--vision`), an
entry may name a `DraftModule` — a small drafter GGUF in the same repo for
classic speculative decoding, loaded with `--draft` and downloaded on demand.
The drafter must share the main model's tokenizer — on a mismatch the server
logs the incompatibility and runs without speculation, and the launcher warns
about it. A drafter runs as `draft-simple` unless `SpecType` names another
`draft-*` type; an n-gram `SpecType` cannot combine with it (one speculation
engine per launch).

A model whose multi-token-prediction (MTP) head ships as a separate
`mtp-*.gguf` sets `"SpecType": "draft-mtp"` and names the head as its
`DraftModule`. That head belongs to the model, so it loads on every launch,
without `--draft`, and downloads on demand like the projector. An MTP head built
into the model GGUF needs only the `SpecType`. `SpecDraftNMax` sets the draft
depth (tokens proposed per step). An MTP type without it drafts 1 token,
because depth 2 and up crashes some llama.cpp builds. `0` turns drafting off,
and a saved tune sets the depth it measured.

MoE models can keep their expert weights in system memory instead of VRAM.
`NCpuMoe` keeps the experts of the first N layers there. `"CpuMoe": true` keeps
all of them there; set one of the two, not both. Either can add a VRAM expert
cache: `MoeCacheMib` (MiB) keeps the most-used experts on the GPU, and
`MoeCacheCpuShare` (0 to 1) sets the share of cache misses the CPU computes
instead of uploading. The share helps mostly when the model is memory-mapped;
with `--load-mode none` or `mlock` the experts upload at full speed, so 0 is
usually best. The cache speeds up generation, not prompt processing. LocalBox
passes each cache flag only to a build whose `--help` lists it (the prism
build has the cache but not the share). Any of these settings is an explicit
placement, so llama.cpp's `--fit` does not re-place the model. An inconsistent
combination, such as a cache with no experts in system memory, fails catalog
validation.

A catalog entry:

```jsonc
"q36plus": {
  "DisplayName": "Qwen 3.6 Plus",
  "Description": "General coding model.",       // shown in the picker
  "Tier": "recommended",                        // picker shows this tier first
  "Repo": "owner/name",                         // Hugging Face repo id
  "Root": "q36plus",                            // folder under the GGUF root
  "Quants": {
    "q4kp":  { "File": "model-Q4_K_P.gguf", "SizeGB": 18.1,
                "Note": "Higher quality for roomy GPUs" },
    "iq4xs": { "File": "model-IQ4_XS.gguf", "SizeGB": 14.2,
                "Note": "More context headroom" }
  },
  "Quant": "q4kp",                              // default quant
  "Contexts": { "": 32768, "64k": 65536, "128k": 131072 }
}
```

Models whose weight format needs a specific engine can add
`"RequiredMode": "prism"`; LocalBox then selects and locks that engine.

The GGUF itself downloads from Hugging Face on first launch (resumable,
verified against the expected destination). When `--vision` is requested and
`VisionModule` names a missing file in the same repo, that projector downloads
the same way before the server starts; `--draft` does the same for
`DraftModule`. `localbox download <model> [--quant <key>] [--vision] [--draft]`
performs exactly those fetches without starting anything — a way to pre-fetch a
model, and the same downloader every consumer of the launcher library uses (the
LocalBench tuner fetches a missing GGUF through it before its first trial, so
tuning no longer needs a prior launch). `localbox info <model>` shows the entry
as LocalBox resolved it; unknown names list the known keys.

### Interrupted downloads

A download writes to `<file>.partial` and takes its real name only once every
byte is there. Beside it, `<file>.partial.json` records which remote file the
bytes came from: the server's strong `ETag` (a content hash on Hugging Face's
CDN) and the file size. A later download of the same file continues the
partial only when the server reports that same identity for the range;
otherwise — the file was replaced upstream, or the partial predates the record
— it starts again from zero rather than append a different file's bytes to an
old prefix. A finished transfer whose size differs from the size the server
declared is not put in place: a short one stays as a partial to continue, a
long one is discarded.

### Partial downloads and cleanup

`localbox models` lists every partial download under the GGUF root, and
`localbox info <model>` lists that model's: how far it got, how long since it
last grew, and what it is to LocalBox. A download prints one line when some of
them are taking space for nothing. They are decided in this order:

| State | When | Cleaned |
|---|---|---|
| superseded | the finished file with the same name is already there | yes, unless written to in the last 10 minutes |
| active | grew in the last 24 hours, or belongs to a quant in use, the projector or the drafter | never |
| cannot resume safely | no `.partial.json` record, so a download starts it over | yes |
| other quant | a quant of the model that is not in use | yes |
| orphan | no catalog model uses the file, including folders no entry points at | yes |

The quants in use for a model are its catalog `Quant` — what
`localbox download <key>`, a launch without saved defaults, and LocalBench
`findbest` without `--quant` fetch — plus the quant in its saved launch
defaults. A model with no catalog `Quant` keeps every quant.

Nothing is removed on its own. `localbox clean --partials --check` lists what
would go and how much space it frees; `localbox clean --partials` removes it.
An abandoned quant takes the finished shards of its incomplete set with it,
since they cannot load without the missing shard; the finished shards of a
quant in use stay. A candidate idle for 14 days or more is marked stale, but
age alone never makes a partial a candidate.

## A starter model for this machine

No model yet? `localbox starter` recommends one small, known model sized to
this machine's memory and shows its download size before anything downloads:

```
localbox starter              # recommendation, download size, and why
localbox starter --download   # fetch it (resumable) and check it
localbox starter --json       # one JSON object for scripts
```

The starters are Qwen3.5 2B, 4B and 9B (Q4_K_M, about 1.2, 2.6 and 5.3 GB).
Each one's memory need was measured with a running server — weights, cache and
buffers together — at the 64k catalog context and at 32k:

| Model | 64k | 32k |
|---|---|---|
| Qwen3.5 2B | 2.3 GB | 2.0 GB |
| Qwen3.5 4B | 4.5 GB | 3.8 GB |
| Qwen3.5 9B | 6.7 GB | 6.0 GB |

With a GPU, the largest one that fits the GPU memory *free now*, less 0.5 GB of
headroom, is chosen, at 64k when it fits and otherwise at 32k: the display,
browsers and games hold GPU memory, and the starter counts only what is left.
Model servers already running on the GPU, LocalBox's included, are not
credited back: the GPU does not report per-process use everywhere, and a
server may sit partly on the CPU or another device, so any figure would be a
guess. The reason line names how many are running (`localbox stop` stops
LocalBox's for a reading without them). When the GPU does not report free memory
(`nvidia-smi` is the source today), the rule falls back to the total less
1 GB, and the reason line says that figure was assumed rather than measured. A GPU too
small for the 2B means a CPU run: then RAM *available now*, less 2 GB for the
system, decides, and the CPU tops out at the 4B for speed. When even the 2B
does not fit, `localbox starter` says so with the numbers and exits with an
error rather than offering a model that cannot run. The reason line always
names the figure that decided. `--vram-gb`, `--vram-free-gb`, `--ram-gb` and
`--ram-available-gb` replace the probed figures, to see what another machine
would get; `--vram-gb` alone leaves free GPU memory unknown.

`--json` names the offer as `offer` (`<repo>:<quant>:<mode>:<context>`).
`--download --expect <offer>` downloads only when the recommendation is still
that offer, and otherwise stops before fetching anything, so a caller that
showed one offer and got a yes never downloads a different model.

`--download` installs the starter through the same path as
`localbox download owner/repo` and prints the command that starts it the way
it was sized: `localbox serve <key> --quant <downloaded quant> --context
<64k|32k> --no-auto-best`, plus `--server-arg --n-gpu-layers --server-arg 0`
for a CPU recommendation so a GPU build does not put it on a too-small GPU.
`--no-auto-best` is deliberate: it reproduces the catalog defaults the memory
need was measured with and skips any saved tune. If you have tuned the model
with LocalBench, drop it to use the tune. If your catalog entry for that repo
lacks the sized context, or sets it to more tokens than were measured, no
command is printed; the message says what to set under `Contexts`. A vision projector
you already chose for the repo is kept; the starter suggests `mmproj-F16.gguf`
only for a new entry, and fetches only the model file.

The JSON form carries `mode` (`gpu` or `cpu`), `context` and, after a
download, `serve_args` (or `limitation`), `files` and `verified` (the files
actually hashed against a published digest). With `--download`, status lines
go to stderr and stdout holds only the JSON. Any failure under `--json` still
prints one object — `"status": "no_fit"` with the numbers, or `"status":
"error"` with `stage` (`setup` or `download`) and `error` — and exits
non-zero.

The guided launcher offers the same model as **[Starter model for this
machine]**, with its exact size and the reason, and downloads only after you
choose it. It then shows the same start command; picking the model from the
list uses the catalog's launch defaults instead.

### Downloads checked against the Hub's SHA-256

For a model installed from a Hugging Face repo — `localbox starter`,
`localbox download owner/repo`, or the guided Add flow — the Hub publishes each
large file's SHA-256. The finished file is checked against it, resumed bytes
included, before it is put in place; a file that does not match is discarded,
partial and all, and the error says so. A digest is matched by the file's
exact download location (repository and path within it), so a file in a
subfolder keeps its digest and a catalog entry pointing at another repository
never borrows one. `localbox starter --download` also
checks a starter that is already on disk, and leaves a mismatching one in place
with instructions instead of deleting it. A download by catalog key, where no
published digest is at hand, is checked by size and server identity as before.

## Adding a Hugging Face model interactively

Run `localbox` and choose **[Add a Hugging Face model]**. Paste an
`owner/repo` id or Hugging Face model URL. LocalBox reads the repository's GGUF
listing and shows every discovered quant with its combined size and a
**fits / tight / over** estimate for your graphics memory. No model file is
downloaded during discovery.

Any description supplied by the Hub is treated as untrusted display input:
entities are decoded, HTML plus script/style bodies are removed, whitespace is
normalized, and the result is length-bounded before it reaches the catalog or
`localbox info`. Raw model-card markup is never rendered or executed.

The preselected recommendation is a conservative weight/headroom estimate, not
a benchmark result. LocalBox prefers Q4_K_M when it leaves the normal 7 GB
headroom; otherwise it recommends the largest variant that still fits, then the
smallest tight or over-budget option when necessary. You remain in control:

- choosing a quant registers every variant, makes that quant the default for a
  new entry, and downloads only the chosen variant;
- choosing **[Register only — download later]** registers every variant with
  the recommendation as a new entry's default, but downloads no model files;
- cancelling or going back writes nothing and downloads nothing.

Root-level `mmproj*.gguf` files are discovered separately from model quants.
A single projector is registered automatically as `VisionModule`. With multiple
projectors, choose a filename (and see its size), skip vision, or cancel before
anything is registered. An existing configured projector is reused.

Vision stays opt-in: adding a model downloads only its selected quant. Enable
**Images (vision)** when launching to download the saved projector from the same
Hugging Face repository and load it with the model. Register-only downloads
neither model nor projector; a dry-run only previews the projector path.

For a repository already in the catalog, registration adds missing quant keys
and a missing `VisionModule`, preserving existing fields and the default.
Legacy entries with only `File` remain unchanged. After a successful add,
LocalBox returns to the all-tiers model list so the new experimental entry is
visible.

## Downloading straight from a Hugging Face repo

For scripts or an already-decided download, give `localbox download` a Hugging
Face repo id (or a repo URL) instead of a catalog name:

```
localbox download mradermacher/Some-Model-i1-GGUF
localbox download https://huggingface.co/bartowski/Some-Model-GGUF --quant q4km
```

LocalBox reads the repo's file list from the Hugging Face API, groups the GGUF
files into quant variants, and picks one — your `--quant` if given, otherwise a
sensible default (`q4km`, else the middle by size). It then:

1. registers **every discovered quant** in
   `~/.local-llm/llm-models.json`, with a key derived from the repo name, and
2. downloads **only the selected quant** into that model's folder under the
   GGUF root, resumably, through the same path a later catalog-key download or
   launch uses. A selected multi-part quant downloads every one of its shards.

A single root-level projector is saved automatically but fetched only with
`--vision`. If several exist, the command lists their filenames and asks you to
select one with `--mmproj <filename>` (or use the guided Add action). An ambiguous
or invalid selection stops before catalog changes or model transfers:

```text
localbox download owner/Model-GGUF --mmproj mmproj-F16.gguf --vision
```

`--mmproj` selects during repository import; for an existing catalog key, edit
`VisionModule` to change the selection. Re-import preserves the saved choice.
The repository path now honors `--vision` and `--draft` just like catalog-key
downloads; a draft still needs to be configured separately.

This command is explicitly download intent, so it starts the selected transfer
without a second prompt. Use the guided Add Model action when you want to inspect
the choices or register the catalog entry without downloading weights.

List the quant keys a repo offers by running the command with a `--quant` that
does not exist — the error names the available keys. After the install the model
is an ordinary catalog entry: launch it by its new key (shown in the output), and
it appears in `localbox info` / `localbox models` like any other. To fetch another
registered variant later, use `localbox download <catalog-key> --quant <key>`.
Re-running the repo refreshes its listing and adds any newly discovered quant
keys and a missing vision projector. Existing fields, quant mappings, and the
default quant remain untouched;
already-present files are skipped and partial downloads resume.

Two limits today: a **gated or private** repo (one that needs a Hugging Face
access token) is detected and reported, not downloaded — add such a model by
other means; and only `.gguf` files are installed (no `safetensors`/GPTQ). A
repo id is only tried as a Hugging Face repo when it is *not* already a catalog
name, so a catalog key always wins.

> Design note: LocalBox keeps the scripting surface small: there is no separate
> CLI `add` command. Registration without transfer lives in the guided launcher,
> while `download owner/repo` expresses immediate download intent; the catalog is
> also a plain JSON file you can edit by hand (above). A synthesised entry is
> written additively and never
> overwrites an existing model; a repo already present receives only missing
> quant keys, and a name collision with an unrelated model gets a suffixed key
> rather than clobbering it. LocalBox records decisions in this doc and the
> `CHANGELOG`, not a separate ADR file.

`localbox remove <model>` deletes a model's downloaded files and removes it
from your catalog, along with the command aliases that point at it.
`--quant <q>` deletes only that quant's weights, `--keep-entry` deletes the
files and keeps the model listed, and `--check` prints the plan and deletes
nothing. A file another catalog model also uses is kept, a file a running
server has loaded stops the removal before anything is deleted, and nothing
outside the GGUF root is touched. Folders the removal leaves empty go too.
The guided launcher's **Remove models / free disk space** row offers the same
choices per model, shows the exact files and sizes, and deletes only after an
explicit confirm (Cancel is preselected).

`localbox purge` stops servers and deletes every downloaded model folder
under the GGUF root (models stay listed and download again on the next
launch); the guided launcher offers it as **Delete ALL downloaded models**. To reclaim only the space of partial
downloads LocalBox will not continue, use `localbox clean --partials` (above).

---

## VRAM-aware tradeoffs

The launcher reads your GPU's VRAM and uses it to tag every quant as
fits / tight / over in the guided launcher, so you can see at a glance which
builds will load fully on your card.

VRAM resolves in this order:

1. `VRAMGB` set in `settings.json` (top-level).
2. `nvidia-smi --query-gpu=memory.total` auto-detect.
3. Fallback to 24.

Per-quant tradeoffs come from `SizeGB` (drives the fit badge) and `Note`
(human-readable quality/use-case context) on each structured `Quants` entry.
The guided row keeps the quant, size, and explicit fit verdict visible, removes
note fragments that only repeat the quant/size, and ellipsizes the remaining
note on narrow terminals. Legacy string quants plus `QuantSizesGB`/
`QuantNotes` still migrate without overwriting user values, but new entries and
the shipped fresh-profile catalog use `{File,SizeGB,Note}` throughout.

---
