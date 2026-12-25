# Plugin runner and the Autotagger panel

The **Plugins** button in the sidebar or collapsed toolbar lists enabled plugins with a panel.
The badge counts active jobs or, when idle, available panels. **Manage plugins…** opens Settings → Plugins
for installation and the enable switch.

- **Funscript devices** contains the Handy connection key, Application ID, Intiface address and timing.
  The player’s **Device settings…** button opens the same form. Saving does not connect to a device.
- **Suzaku Autotagger** keeps the built-in ID `wd3-auto-tagger` so earlier enable and disable choices apply.
- **Review prompt tags…** reads the selected images' embedded generation prompts and opens a review.
- Other plugins that declare `RunnerPanel` get a panel with their command actions. Each Run button starts
  a job in the plugin’s folder and shows progress, logs and cancellation controls.

## Reviewing tags on selected images

**Preferences → Auto-Tagging → Download and set up WD3** installs
[WD EVA02 Large v3](https://huggingface.co/SmilingWolf/wd-eva02-large-tagger-v3/tree/b25b82a03f7282e41aa2f257a52c7583b710bd1c)
(Apache-2.0) with its vocabulary and the CPU build of
[ONNX Runtime 1.23.2](https://github.com/microsoft/onnxruntime/releases/tag/v1.23.2) (MIT).
The download is about 1.3 GB. Pause keeps the partial download. Resume or retry continues it
when the server supports range requests. The model and vocabulary use the selected models folder.
The platform library and notices live under `onnxruntime` in the app data folder.
Setup checks SHA-256 hashes and runs a sample prediction before showing **Ready**.
**Verify and repair** rechecks installed files. The separate library runner below has its own installation.

**Review image tags…** in the inspector scores the original picture locally. The general and
character thresholds set the minimum scores to display. Predictions can be wrong.
**Plugins → Review prompt tags…** needs no model and uses a different source. It reads PNG
text chunks and supported JPEG and WebP EXIF fields. For ComfyUI it follows known positive
conditioning links to text encoders. For Automatic1111 it stops at the negative prompt or
generation settings. Unknown graphs, broken metadata and ordinary camera notes may yield no
tags. A prompt can mention things that are absent from the picture.

Both reviews show up to 12 items at a time. Deselect individual tags or clear the page.
**Save as suggestions** leaves selected tags pending in the inspector. Turning it off adds
confirmed tags. Saving writes one transaction per page and preserves existing assignments.
Skipping a page or closing the review leaves its unsaved choices out of the library.
Undo applies to one saved page and checks the source, timestamp and suggestion state before
removing any assignment. A new tag is removed from the vocabulary only if it is still unused,
ungrouped and has its original name.

## Jobs (`plugin_jobs.rs`, `phoenix-proc`)

Plugin hooks keep their 10 s timeout. Long work is a **job**: a child process owned by a process-global `JobManager`.

- One job per plugin id. A second `start` is refused while one is running or stopping,
  or while an unfinished selection is waiting to be resumed or discarded.
- Workers start and resume the job, read its output and wait for the child. The panel
  displays a snapshot of the current record and recent log lines. Selection files
  stay out of these snapshots.
- Cancel and normal shutdown stop the process tree through `phoenix-proc`. On Windows a Job Object
  also stops assigned processes when the desktop crashes. On Unix the runner signals a process group.
  A hard crash on Unix can leave workers alive.
- Progress comes from the child's output: `@@runner {json}` event lines (stage, progress, note) and the plain lines today's tagger prints
  (`stage score`, `wd: 5000 to score (0 cached)`, `wd 1200/5000  50.0/s`). The panel shows stage k of n, the part (wd, siglip, pixai),
  done / total, rate and ETA, and a log tail (200 lines in memory; the whole log is also written to `plugin-jobs/<plugin>.log`).
- **Pause** asks the child to stop at the next stop check between stages or batches through a stop file (`data/config/stop`, only when the tagger has the runner
  interface); after the job's grace period (20 s) the process tree is terminated. Without a stop file the tree is terminated at once.
  A paused job is resumable. **Cancel** ends it for good. **Resume** starts the job's resume command (for the tagger: the same pass
  without `--new`, which continues from the pass's saved stage state).
- Every state change is saved to `<data>/plugin-jobs/<plugin>.json`. A job that was running when the app ended (or crashed) comes back as
  *Interrupted* and can be resumed. A kill from outside (exit 143, or no exit code) is *Interrupted* too; any other non-zero exit is *Failed*
  with the last error line.
- On quit the manager requests a pause for active jobs. An earlier cancellation
  stays cancelled, even when the user quits immediately.
- The tagger publishes its list and stage checkpoints by atomic rename. A forced stop can
  restart the current stage. Completed score batches stay in the cache.
- The panel passes the open library path to the tagger. A server for another library
  fails the check before any tagging request. Read-only mode blocks tag writes and
  automatic runs. A pending paused pass keeps its place when the scheduled time arrives.

## The tagger's side (`D:\Suzaku\autotag`, local installation)

The app starts the interpreter under `home\venv` directly, in UTF-8 mode with `HF_HUB_OFFLINE=1`.
It supplies the installation's root, home, data, config and model cache paths, selects the batch
writer (`AUTOTAG_WRITER=delta`) and enables progress messages with `AUTOTAG_RUNNER=1`. The runner
passes the active library as `AUTOTAG_EXPECTED_LIBRARY`. The tagger compares that path with both
the server response and the library associated with its scores in `data\library.json`.

| Run | Command (all under `src\eagle-autotag`) |
|---|---|
| Tag images / videos | `image\local_pass.py [--new]` / `video\local_pass.py [--new]`; the unfinished pass continues without `--new` |
| Malformation check | `malform_run.py run --tag TAG [--limit N] [--write]` (a tag is required: the thresholds were calibrated on one tag's items) |
| Dry run | `dry_run.py N` (never `--write`) |
| Roll back | `rollback.py --since-ms START --until-ms END --ledger data\written.jsonl` (video uses `data\video\written.jsonl`, malformation checks use `data\malform-written.jsonl`), first with `--dry`, then with `--expected-plan SHA256` |
| Set up | `powershell -File src\setup_env.ps1` (Windows; creates `home\venv`) |

The runner interface (tagger commit "Runner interface…", inert unless the variables are set):

- `AUTOTAG_STOP_FILE`: a pass checks between stages and batches (exit 143, resumable).
- `AUTOTAG_SCOPE_DSL` limits the list stage to a Suzaku search. The folder option
  sends `folder:"Name"` and includes subfolders.
- `AUTOTAG_SCOPE_IDS` points to a UTF-8 file with one external item ID per line.
  The tagger filters its list of eligible items against this file before sampling.
  Listing can still take time on a large library, even for a small selection.
- `AUTOTAG_LIMIT=N` requests a deterministic sample of N eligible items. A blank
  limit sends zero for all matches. The desktop sets the limit and both scope
  variables for each image or video pass so shell settings cannot narrow the run.
- `data\config\tagger.json`: the user's overrides, validated and applied at import by `vocab.py` / `malform.py` (`runner_config.py`).
- `runner_info.py`: prints the shipped defaults, the groups, the malformation heads and the overrides in effect as JSON.

A tagger without the interface still runs and reports stage-level and scoring progress; scope, graceful pause and the Thresholds tab
are then unavailable and the panel says so.

## The Autotagger panel

- **Run** shows the installation folder (default `D:\Suzaku\autotag`, saved in
  `desktop_settings.json` under `tagger.install_dir`) and the current job.
  Choose **New items**, **Selection**, **Folder** or **Search**, then **Tag images**
  or **Tag videos**. An optional positive limit samples the matching files.
  The tagger skips files already processed, in the trash, outside a folder or
  modified within the last 30 minutes.
- **Selection** captures the selected IDs when you start the pass. A worker checks
  them against one read-only database snapshot and writes the external IDs to
  `plugin-jobs/<plugin>-<sha256>.input`. An empty selection, a missing or trashed
  file, or an installation without the required filter prevents the pass from starting.
  The job keeps this file across pauses, failures and restarts. **Resume** checks the
  digest and verifies that each remaining work list stays within the saved selection
  and limit. Before the list is complete the runner can rebuild it with the original
  IDs. Resume or discard the selection before starting another job in the panel.
  Completion, cancellation or discard removes the file.
- **Library sample** runs an independent dry run over images from across the library.
  It prints the proposed tags without saving them. The pass scope and limit do
  not control this sample or the nightly schedule.
- **Malformation check** scores images carrying the chosen confirmed tag. With an item limit, the
  selection includes saved scores. A resumed check reuses the selected IDs that still have the tag.
  **Suggest tags for review** is off by default. Enabling it adds suggestions at the configured thresholds.
  The installed classifier has a calibrated threshold only for cloning.
- **Rollback** remembers the last image, video and suggestion-writing malformation pass separately
  in `data\config\runner-history.json`. Dry runs leave this history alone. The preview covers the
  first start through the last end, with an exclusive upper bound one millisecond later.
  **Preview rollback** shows item and tag counts from the ledger. **Remove them** requires the
  original library, installation, pass and matching SHA-256 of the removal plan. The server checks
  provenance and suggestion status, so a suggestion confirmed since the preview survives.
  Resolve pending write receipts by resuming the interrupted pass before attempting rollback.
- **Nightly pass** (off by default): at the chosen local time Suzaku starts a pass over all new images, then optionally videos. It runs
  only while Suzaku is open; a pass missed at that time starts when the app next runs. Once per local day.
- **Thresholds**: per tag group (WD content groups) the threshold with its shipped default and a reset, a switch that stops writing a
  group's tags, the photo bonus, the WD and PixAI character thresholds, and the malformation heads (above 1 = off). SigLIP's per-label
  probe thresholds are calibrated data and not editable.
- **Labels**: the WD label policy (`wd_label_policy.tsv`, about 10,800 rows, 8,100 general labels) with search, a filter and pages of 12
  rows, so no long list is ever built. Drop stops a label from being written; Emit and Admit are both written.
- **Folder rules**: rules added by the user (a normalised folder name → Character) and switches for the shipped rules
  (`folder_char.tsv`).
- Editing never touches the git-tracked `vocab_data`. Saving validates every value (the same ranges and name checks the tagger applies),
  copies the file it replaces to `data\config\backups\` (the newest 20 are kept) and writes atomically. A config the app cannot read is
  left as it is and reported. **Open config folder** reveals `data\config`.
- **Models**: installed models with size and version; missing ones can be downloaded from Hugging Face.

## Model downloads (`model_download.rs`)

The downloader resolves the repository's commit and file list through the Hub API, then fetches each file with the shared
`phoenix_ai::downloader` (the same engine as the AI Models downloads): into `<name>.part` with a `Range` request (a restart resumes; a
server that ignores the range or rejects it with 416 restarts the file), checking size and, for LFS files, the sha256 the Hub reports,
and only then renaming the file. A wrong checksum deletes the partial file; cancel keeps it, so the next start resumes. Two layouts: the Hugging Face cache layout (`models--Org--Name/snapshots/<commit>/` with real files and
`refs/main`), which the tagger reads offline, and a plain folder (PixAI in `home\models\pixai`). It runs on a worker thread; the UI reads
progress snapshots.

Catalogue: WD EVA02-Large v3, SigLIP2 so400m, PixAI v0.9 (gated: needs `HF_TOKEN` in the environment, or a token pasted into the panel, which
is kept in memory only), Qwen2-VL 2B (optional). The malformation classifier and InsightFace `buffalo_l` are shown as "copy by hand":
the first is trained on the cluster and not published, the second's download is not pinned here.

## Environment setup

When the tagger's code is there but `home\venv` is not, the panel offers **Set up environment**, which runs the tagger's `setup_env.ps1`
as a job (progress is its log). It needs `uv` and Python 3.13 and downloads several GB; it is a Windows script and the button is
disabled elsewhere. It runs only after the user selects Set up environment.
