# Third-Party Notices

LocalFlow depends on open-source libraries and local speech models.

## Distil-Whisper / faster-distil-whisper-small.en

The recommended bundled model is `Systran/faster-distil-whisper-small.en`, a
CTranslate2 conversion of `distil-whisper/distil-small.en`.

- Source: https://huggingface.co/Systran/faster-distil-whisper-small.en
- Original model: https://huggingface.co/distil-whisper/distil-small.en
- License shown on Hugging Face: MIT

Model files are not committed to this repository. Release bundles may include
the model locally so LocalFlow can transcribe offline after installation.

## faster-whisper

- Source: https://github.com/SYSTRAN/faster-whisper
- Used by the local Python transcription worker.

## CTranslate2

- Source: https://github.com/OpenNMT/CTranslate2
- Used by faster-whisper for local inference.

## Tauri

- Source: https://github.com/tauri-apps/tauri
- Used for the macOS desktop shell.

## React

- Source: https://github.com/facebook/react
- Used for the LocalFlow UI.
