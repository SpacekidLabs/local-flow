# LocalFlow

LocalFlow is a fully local macOS dictation app for Apple Silicon.

It is intentionally small: hold the configured shortcut, speak, release, and the
final transcript is pasted into the active text field. `Option + Space` is the
default dependable shortcut, and standalone `Fn` can be enabled alongside it.
Audio, transcription, temporary files, and logs stay on the machine.

## Privacy

LocalFlow has no cloud transcription, telemetry, analytics, accounts, remote
logging, or online services during use. The Python worker loads a local
faster-whisper/CTranslate2 model and all audio is written only to temporary WAV
files that are deleted after transcription unless `LOCALFLOW_DEBUG_KEEP_AUDIO=1`
is set.

Adaptive vocabulary is local and deliberately narrow. After a successful paste,
LocalFlow can watch only the text range it just inserted, plus at most 32
characters of temporary boundary context, for up to 20 seconds; secure fields
and unsupported controls are skipped. The first correction stores only the
corrected term and a salted pair fingerprint as a candidate. After the same
correction occurs in a second dictation, that term is promoted into the active
vocabulary. LocalFlow never persists the surrounding document or the original
mistaken text.

## Architecture

```text
React floating bubble
  -> Tauri events/commands
  -> Rust app layer
  -> Python JSON-lines worker
  -> faster-whisper local model
  -> Rust clipboard + macOS paste event
```

Rust handles the global hotkey, microphone recording, window visibility, worker
process, clipboard fallback, and macOS Accessibility-driven paste simulation.
The Python worker loads the model once and runs an authoritative, higher-quality
final pass on key release. Live preview is optional and off by default, which
keeps changing partial text out of the way and leaves the decoder immediately
available for the final pass. When enabled, partial decoding uses only a bounded
recent window so long dictations do not make every update progressively more
expensive.

## Requirements

- macOS 12 or newer
- Apple Silicon Mac recommended
- Rust/Cargo
- Node.js 20 or newer
- Python 3.10 or newer
- A local faster-whisper/CTranslate2 English model

## Setup

Install frontend dependencies:

```bash
npm install
```

Create a Python environment and install the local worker dependencies:

```bash
python3 -m venv .venv
source .venv/bin/activate
pip install -r worker/requirements.txt
```

Copy a pre-downloaded model into the app. Recommended: `distil-small.en` or an
equivalent fast English CTranslate2/faster-whisper model.

```bash
LOCALFLOW_MODEL_SOURCE=/path/to/distil-small.en python3 scripts/prepare_model.py
```

Run in development:

```bash
npm run tauri dev
```

Build the app:

```bash
npm run tauri build
```

LocalFlow automatically uses `.venv/bin/python` when that virtualenv exists.
Set `LOCALFLOW_PYTHON` only if you want to use a different Python runtime.

## Local Development Signing

macOS Accessibility permission is tied to the app identity. During local
development, repeatedly ad-hoc signing rebuilt apps can make macOS treat each
build as a different app, which prevents automatic paste from working even when
transcription succeeds.

For reliable local testing, sign the installed app with a stable local Code
Signing certificate, then approve that exact app in Accessibility:

```bash
codesign --force --deep --sign "LocalFlow Local Code Signing" \
  --identifier dev.localflow.desktop \
  --entitlements src-tauri/Entitlements.plist \
  /Applications/LocalFlow.app
```

After signing, enable `/Applications/LocalFlow.app` in System Settings ->
Privacy & Security -> Accessibility. Avoid rebuilding or replacing the app
between approving Accessibility and testing paste insertion.

Once the `LocalFlow Local Code Signing` identity exists, use the install script
for every local build. It signs each build with the same designated requirement,
replaces the app in `/Applications`, and relaunches that exact copy:

```bash
scripts/build_and_install_macos.sh
```

macOS should preserve Accessibility trust across these consistently signed
updates. Ad-hoc debug bundles under `src-tauri/target` are intentionally not the
copy to grant Accessibility permission to.

## Usage

1. Launch LocalFlow.
2. Grant microphone permission when macOS asks.
3. Add LocalFlow to System Settings -> Privacy & Security -> Accessibility.
4. Hold `Option + Space`, or enable standalone `Fn` under General.
5. Speak.
6. Release the hotkey.

The fallback shortcut is configurable under **General**. When standalone `Fn`
is enabled, LocalFlow waits briefly to distinguish a clean hold from a normal
`Fn` combination; combinations continue to reach macOS and cancel dictation.
For an `Fn`-only hold without the system emoji/input-source action, set **Press
fn key to** to **Do Nothing** in macOS Keyboard Settings.

While idle, LocalFlow is only a subtle dot-sized pill near the bottom of the
screen. Hover it to reveal press-and-hold Dictate, New Note, and Settings
controls; the panel waits briefly before collapsing if the pointer slips away.
It also expands while recording, transcribing, or showing a result. Clicking the
center idle pill still opens Settings.

The final cleaned transcript is copied to the clipboard and pasted into the
currently focused app. If Accessibility permission is missing or paste fails,
LocalFlow keeps the transcript in the floating bubble and leaves it on the
clipboard.

LocalFlow uses voice activity detection so silence and background noise are not
treated as speech. The final pass uses a wider local decoding beam than the
optional live preview, then applies only conservative spacing, contraction, and
sentence-casing cleanup. It does not rewrite wording or tone. Enable **Live
transcript preview** in General if you prefer to see changing partial text while
speaking.

Add names, acronyms, and product terms under **Personal vocabulary** in the app
settings. These hints are sent only to the local worker, and exact spellings are
restored only when the corresponding words are already present in the decoded
transcript.

Enable **Learn from corrections** to let repeated fixes become vocabulary hints
automatically. Learned terms are reviewable and removable in Settings. Transcript
history is still separately opt-in; when enabled, recent dictations appear in the
main Settings panel rather than the diagnostics log. If conservative cleanup
changed a saved dictation, its unpolished local transcript remains available to
copy from History.

The **Try it here** fields in onboarding and Settings receive their transcript
directly from LocalFlow, so testing dictation does not move, hide, or paste over
the LocalFlow window.

## Permissions

Microphone permission is required for local recording.

Accessibility permission is required to synthesize `Command + V` into the active
application. Without it, LocalFlow still copies the transcript to the clipboard.

Input Monitoring is not required for this v1 implementation unless macOS or a
future hotkey backend requires it.

## Model Notes

The app never downloads a model at runtime. For packaging, `tauri.conf.json`
bundles:

```text
models/distil-small.en
worker/
```

If you prefer a different local model, set `LOCALFLOW_MODEL_PATH` before launch.

Useful worker overrides:

```bash
LOCALFLOW_DEVICE=cpu
LOCALFLOW_COMPUTE_TYPE=int8
LOCALFLOW_HOTWORDS="LocalFlow, UI/UX, GitHub"
LOCALFLOW_DEBUG_KEEP_AUDIO=1
```

`LOCALFLOW_HOTWORDS` provides process-wide vocabulary hints. Vocabulary entered
in the app is combined with it for each dictation. Temporary audio is deleted
after successful and failed decodes unless debug audio retention is explicitly
enabled.

## Troubleshooting

If the bubble reports that the model is missing, copy a complete CTranslate2
model into `models/distil-small.en` or set `LOCALFLOW_MODEL_PATH`.

If transcription fails with a Python dependency error, activate the virtualenv
and run `pip install -r worker/requirements.txt`.

If text is copied but not inserted, enable Accessibility permission for the
built LocalFlow app or for the development Tauri binary.

If the fallback shortcut is already taken, choose another one under **General**.
LocalFlow keeps the existing shortcut active when a replacement cannot be
registered.

If microphone recording fails, confirm that LocalFlow is listed under System
Settings -> Privacy & Security -> Microphone, then relaunch the app.

## V1 Scope

LocalFlow does not include exports, diarization, meeting recording, a transcript
editor, cloud sync, accounts, OCR, or translation. It is only:

```text
hold hotkey -> speak -> local transcription -> insert text
```
