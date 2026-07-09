#!/usr/bin/env python3
"""LocalFlow JSON-lines transcription worker.

The worker loads faster-whisper once and accepts commands on stdin:
{"type":"partial"|"final","path":"/tmp/audio.wav","delete_after":true}
"""

from __future__ import annotations

import json
import os
import re
import sys
import traceback
from pathlib import Path
from typing import Any

try:
    from faster_whisper import WhisperModel
except Exception as exc:  # pragma: no cover - surfaced to Rust/UI
    print(
        json.dumps(
            {
                "type": "error",
                "message": f"Python dependency missing: {exc}. Install worker/requirements.txt.",
            }
        ),
        flush=True,
    )
    raise


MODEL_PATH = Path(os.environ.get("LOCALFLOW_MODEL_PATH", "models/distil-small.en"))
DEBUG_KEEP_AUDIO = os.environ.get("LOCALFLOW_DEBUG_KEEP_AUDIO") == "1"


def emit(payload: dict[str, Any]) -> None:
    print(json.dumps(payload, ensure_ascii=False), flush=True)


def load_model() -> WhisperModel:
    if not MODEL_PATH.exists():
        raise FileNotFoundError(f"Model directory not found: {MODEL_PATH}")

    # int8 is the safest default for the CPU backend used by the local macOS
    # build. Users can override with LOCALFLOW_COMPUTE_TYPE if their
    # CTranslate2 install supports another faster backend.
    compute_type = os.environ.get("LOCALFLOW_COMPUTE_TYPE", "int8")
    device = os.environ.get("LOCALFLOW_DEVICE", "cpu")
    return WhisperModel(
        str(MODEL_PATH),
        device=device,
        compute_type=compute_type,
        cpu_threads=max(2, os.cpu_count() or 4),
        num_workers=1,
    )


def normalize_spacing(text: str) -> str:
    text = re.sub(r"\s+", " ", text).strip()
    text = re.sub(r"\s+([,.;:!?])", r"\1", text)
    text = re.sub(r"([(\[{])\s+", r"\1", text)
    text = re.sub(r"\s+([)\]}])", r"\1", text)
    return text


def cleanup(text: str, final: bool) -> str:
    text = normalize_spacing(text)
    if not text:
        return ""

    if final:
        text = text[0].upper() + text[1:]
        if text[-1].isalnum() and len(text.split()) >= 3:
            text += "."
    return text


def transcribe(model: WhisperModel, path: Path, final: bool) -> str:
    segments, _info = model.transcribe(
        str(path),
        language="en",
        task="transcribe",
        beam_size=1 if not final else 3,
        best_of=1 if not final else 3,
        vad_filter=final,
        condition_on_previous_text=False,
        temperature=0.0,
        without_timestamps=True,
    )
    text = " ".join(segment.text for segment in segments)
    return cleanup(text, final=final)


def maybe_delete(path: Path, delete_after: bool) -> None:
    if delete_after and not DEBUG_KEEP_AUDIO:
        try:
            path.unlink(missing_ok=True)
        except Exception:
            pass


def main() -> int:
    try:
        model = load_model()
    except Exception as exc:
        emit({"type": "error", "message": f"Could not load local model: {exc}"})
        return 1

    emit({"type": "ready"})

    for raw_line in sys.stdin:
        raw_line = raw_line.strip()
        if not raw_line:
            continue

        try:
            command = json.loads(raw_line)
            kind = command.get("type")
            path = Path(command["path"])
            delete_after = bool(command.get("delete_after", True))

            if kind not in {"partial", "final"}:
                emit({"type": "error", "message": f"Unsupported worker command: {kind}"})
                continue

            if not path.exists():
                emit({"type": "error", "message": f"Audio file not found: {path}"})
                continue

            text = transcribe(model, path, final=kind == "final")
            emit({"type": kind, "text": text})
            maybe_delete(path, delete_after)
        except Exception as exc:
            emit({"type": "error", "message": f"Transcription failed: {exc}"})
            traceback.print_exc(file=sys.stderr)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
