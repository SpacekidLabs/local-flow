#!/usr/bin/env python3
"""LocalFlow JSON-lines transcription worker.

The worker loads faster-whisper once and accepts commands on stdin:
{"type":"partial"|"final","recording_id":1,"sequence":1,
 "path":"/tmp/audio.wav","delete_after":true,"hotwords":"optional hints",
 "prompt":"optional preceding text"}

Input is read on a dedicated thread so obsolete partial requests can be
coalesced while the single local model is busy decoding. Final requests are
never coalesced and always take priority over queued partial work.
"""

from __future__ import annotations

import json
import os
import re
import sys
import threading
import time
import traceback
from collections import deque
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, TextIO

try:
    import numpy as np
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
MAX_HOTWORDS_CHARS = 500
MAX_CONTEXT_CHARS = 240
VAD_PARAMETERS = {
    "threshold": 0.5,
    "min_speech_duration_ms": 100,
    "min_silence_duration_ms": 300,
    "speech_pad_ms": 200,
}
WARMUP_SAMPLES = 8_000
FINAL_BEAM_SIZE = 5

_EMIT_LOCK = threading.Lock()


def emit(payload: dict[str, Any]) -> None:
    """Write one complete JSON response even when the reader reports an error."""

    with _EMIT_LOCK:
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


def cleanup(text: str, final: bool | None = None) -> str:
    """Normalize segment joins without inventing casing or punctuation.

    ``final`` remains accepted for compatibility with callers of the previous
    helper, but partial and final text intentionally use identical formatting.
    """

    del final
    return normalize_spacing(text)


def polish_final(text: str) -> str:
    """Apply small, deterministic prose fixes without changing word choice.

    The model remains the authority for the words themselves. This layer only
    repairs spacing, common contraction joins, a standalone lowercase "i", and
    sentence-start casing when the model returned an entirely lowercase word.
    Product names with internal casing (for example eBay) are left untouched.
    """

    text = normalize_spacing(text)
    if not text:
        return text

    text = re.sub(
        r"\b([A-Za-z]+)\s+(['’])\s*(m|re|ve|ll|d|s|t)\b",
        lambda match: f"{match.group(1)}{match.group(2)}{match.group(3)}",
        text,
        flags=re.IGNORECASE,
    )
    text = re.sub(r"(?<![\w'’])i(?![\w'’])", "I", text)

    def capitalize_sentence_word(match: re.Match[str]) -> str:
        prefix, word = match.groups()
        if not word.islower():
            return match.group(0)
        return f"{prefix}{word[0].upper()}{word[1:]}"

    return re.sub(
        r"(^|[.!?]\s+)([a-z][A-Za-z]*)",
        capitalize_sentence_word,
        text,
    )


def _hotword_terms(value: Any) -> list[str]:
    """Return normalized comma-delimited terms without applying a budget."""

    if not isinstance(value, str):
        return []
    printable = "".join(char if char.isprintable() else " " for char in value)
    normalized = " ".join(printable.split()).strip(" ,;")
    if not normalized:
        return []
    return [term.strip() for term in re.split(r"[,;]+", normalized) if term.strip()]


def _fit_hotword_terms(terms: list[str], limit: int) -> str | None:
    """Fit complete terms within ``limit``, preserving first-source priority."""

    selected: list[str] = []
    seen: set[str] = set()
    used = 0
    for term in terms:
        key = term.casefold()
        if key in seen:
            continue
        separator_length = 2 if selected else 0
        if used + separator_length + len(term) > limit:
            continue
        selected.append(term)
        seen.add(key)
        used += separator_length + len(term)
    return ", ".join(selected) or None


def sanitize_hotwords(value: Any, limit: int = MAX_HOTWORDS_CHARS) -> str | None:
    """Return printable, single-line hints without truncating a term."""

    return _fit_hotword_terms(_hotword_terms(value), max(0, limit))


def sanitize_context(value: Any, limit: int = MAX_CONTEXT_CHARS) -> str | None:
    """Return the recent printable context within a small character budget.

    Context is optional and supplied per command. Keeping the suffix gives the
    decoder the words immediately before the new dictation without allowing a
    large document to consume Whisper's prompt budget.
    """

    if not isinstance(value, str) or limit <= 0:
        return None
    printable = "".join(char if char.isprintable() else " " for char in value)
    normalized = " ".join(printable.split())
    if not normalized:
        return None
    return normalized[-limit:]


ENV_HOTWORDS = sanitize_hotwords(os.environ.get("LOCALFLOW_HOTWORDS"))


def combine_hotwords(environment: Any, command: Any) -> str | None:
    """Combine hints within one budget, prioritizing command vocabulary."""

    # Command hints come from the user's personal vocabulary. Put them first so
    # process-wide defaults cannot crowd them out, while still using the entire
    # budget when either source is empty.
    terms = _hotword_terms(command) + _hotword_terms(environment)
    return _fit_hotword_terms(terms, MAX_HOTWORDS_CHARS)


def apply_vocabulary(text: str, hotwords: str | None) -> str:
    """Restore the exact spelling of vocabulary terms already heard by Whisper.

    Hotwords influence decoding, but they do not guarantee product casing or
    separators. This only rewrites an existing case-insensitive alphanumeric
    match (for example ``local flow`` -> ``LocalFlow``); it never inserts a term
    that was not present in the transcript.
    """

    if not text or not hotwords:
        return text

    terms: list[tuple[str, str]] = []
    for term in re.split(r"[,;]+", hotwords):
        term = term.strip()
        key = re.sub(r"[^\w]+", "", term, flags=re.UNICODE).casefold()
        if len(key) >= 2:
            terms.append((key, term))

    for key, term in sorted(terms, key=lambda item: len(item[0]), reverse=True):
        while True:
            tokens = list(re.finditer(r"[\w]+", text, flags=re.UNICODE))
            replacement: tuple[int, int] | None = None
            for start in range(len(tokens)):
                combined = ""
                for end in range(start, min(start + 6, len(tokens))):
                    if end > start:
                        bridge = text[tokens[end - 1].end() : tokens[end].start()]
                        if not re.fullmatch(r"[\s/_.+-]*", bridge):
                            break
                    combined += tokens[end].group(0).casefold()
                    if combined == key:
                        existing = text[tokens[start].start() : tokens[end].end()]
                        if existing != term:
                            replacement = (tokens[start].start(), tokens[end].end())
                        break
                    if not key.startswith(combined):
                        break
                if replacement:
                    break

            if replacement is None:
                break
            start, end = replacement
            text = f"{text[:start]}{term}{text[end:]}"

    return text


@dataclass(frozen=True)
class WorkerCommand:
    kind: str
    recording_id: int
    sequence: int
    path: Path
    delete_after: bool
    hotwords: str | None = None
    context: str | None = None
    enqueued_at: float = field(default_factory=time.perf_counter)


@dataclass(frozen=True)
class TranscriptionResult:
    text: str
    raw_text: str
    decode_ms: float
    audio_seconds: float
    speech_seconds: float
    segment_count: int
    avg_logprob: float | None
    max_no_speech_prob: float | None
    max_compression_ratio: float | None


def maybe_delete(path: Path, delete_after: bool) -> None:
    if delete_after and not DEBUG_KEEP_AUDIO:
        try:
            path.unlink(missing_ok=True)
        except Exception:
            pass


class CommandScheduler:
    """Final-priority queue with one replaceable partial slot."""

    def __init__(self) -> None:
        self._condition = threading.Condition()
        self._finals: deque[WorkerCommand] = deque()
        self._partial: WorkerCommand | None = None
        self._latest_partial_sequence: dict[int, int] = {}
        self._final_recordings: set[int] = set()
        self._latest_recording_id = -1
        self._closed = False

    def submit(self, command: WorkerCommand) -> bool:
        dropped: list[WorkerCommand] = []
        accepted = False

        with self._condition:
            if self._closed:
                dropped.append(command)
            elif command.kind == "final":
                # A recording has one authoritative final result. Duplicate
                # final commands must not cause duplicate text insertion.
                if command.recording_id in self._final_recordings:
                    dropped.append(command)
                else:
                    self._final_recordings.add(command.recording_id)
                    if (
                        self._partial is not None
                        and self._partial.recording_id == command.recording_id
                    ):
                        dropped.append(self._partial)
                        self._partial = None
                    self._finals.append(command)
                    accepted = True
                    self._condition.notify()
            else:
                latest_sequence = self._latest_partial_sequence.get(
                    command.recording_id, -1
                )
                if (
                    command.recording_id in self._final_recordings
                    or command.recording_id < self._latest_recording_id
                    or command.sequence <= latest_sequence
                ):
                    dropped.append(command)
                else:
                    self._latest_recording_id = max(
                        self._latest_recording_id, command.recording_id
                    )
                    self._latest_partial_sequence[command.recording_id] = (
                        command.sequence
                    )
                    if self._partial is not None:
                        dropped.append(self._partial)
                    self._partial = command
                    accepted = True
                    self._condition.notify()

        for obsolete in dropped:
            maybe_delete(obsolete.path, obsolete.delete_after)
        return accepted

    def next(self) -> WorkerCommand | None:
        with self._condition:
            while not self._closed and not self._finals and self._partial is None:
                self._condition.wait()

            if self._finals:
                return self._finals.popleft()
            if self._partial is not None:
                command = self._partial
                self._partial = None
                return command
            return None

    def is_partial_current(self, command: WorkerCommand) -> bool:
        with self._condition:
            return (
                command.kind == "partial"
                and command.recording_id == self._latest_recording_id
                and command.recording_id not in self._final_recordings
                and self._latest_partial_sequence.get(command.recording_id)
                == command.sequence
            )

    def close(self) -> None:
        with self._condition:
            self._closed = True
            self._condition.notify_all()


def _coerce_int(value: Any, name: str) -> int:
    if isinstance(value, bool):
        raise ValueError(f"{name} must be an integer")
    try:
        result = int(value)
    except (TypeError, ValueError) as exc:
        raise ValueError(f"{name} must be an integer") from exc
    if result < 0:
        raise ValueError(f"{name} must not be negative")
    return result


def parse_command(payload: Any, fallback_sequence: int) -> WorkerCommand:
    if not isinstance(payload, dict):
        raise ValueError("Worker command must be a JSON object")

    kind = payload.get("type")
    if kind not in {"partial", "final"}:
        raise ValueError(f"Unsupported worker command: {kind}")

    path_value = payload.get("path")
    if not isinstance(path_value, str) or not path_value:
        raise ValueError("Worker command path must be a non-empty string")

    sequence_value = payload.get("sequence", payload.get("seq", fallback_sequence))
    return WorkerCommand(
        kind=kind,
        recording_id=_coerce_int(payload.get("recording_id", 0), "recording_id"),
        sequence=_coerce_int(sequence_value, "sequence"),
        path=Path(path_value),
        delete_after=bool(payload.get("delete_after", True)),
        hotwords=sanitize_hotwords(payload.get("hotwords")),
        context=sanitize_context(payload.get("context", payload.get("prompt"))),
    )


def _error_payload(
    message: str,
    command: WorkerCommand | None = None,
    *,
    queue_ms: float = 0.0,
    decode_ms: float = 0.0,
    speech_seconds: float = 0.0,
) -> dict[str, Any]:
    return {
        "type": "error",
        "message": message,
        "recording_id": command.recording_id if command else None,
        "sequence": command.sequence if command else None,
        "queue_ms": round(queue_ms, 1),
        "decode_ms": round(decode_ms, 1),
        "speech_seconds": round(speech_seconds, 3),
    }


def read_commands(
    stream: TextIO,
    scheduler: CommandScheduler,
    emit_fn: Callable[[dict[str, Any]], None] = emit,
) -> None:
    fallback_sequence = 0
    try:
        for raw_line in stream:
            raw_line = raw_line.strip()
            if not raw_line:
                continue
            fallback_sequence += 1
            try:
                payload = json.loads(raw_line)
                scheduler.submit(parse_command(payload, fallback_sequence))
            except Exception as exc:
                emit_fn(_error_payload(f"Invalid worker command: {exc}"))
    finally:
        scheduler.close()


def transcribe(
    model: WhisperModel,
    path: Path,
    hotwords: str | None = None,
    context: str | None = None,
    *,
    final: bool = False,
) -> TranscriptionResult:
    started_at = time.perf_counter()
    segments_iter, info = model.transcribe(
        str(path),
        language="en",
        task="transcribe",
        beam_size=FINAL_BEAM_SIZE if final else 1,
        best_of=1,
        vad_filter=True,
        vad_parameters=dict(VAD_PARAMETERS),
        condition_on_previous_text=False,
        temperature=0.0,
        without_timestamps=True,
        hotwords=hotwords,
        initial_prompt=context,
    )
    segments = list(segments_iter)
    decode_ms = (time.perf_counter() - started_at) * 1000.0
    raw_text = cleanup(" ".join(segment.text for segment in segments))
    text = apply_vocabulary(raw_text, hotwords)
    if final:
        text = polish_final(text)

    logprobs = [float(segment.avg_logprob) for segment in segments]
    no_speech_probs = [float(segment.no_speech_prob) for segment in segments]
    compression_ratios = [float(segment.compression_ratio) for segment in segments]

    return TranscriptionResult(
        text=text,
        raw_text=raw_text,
        decode_ms=decode_ms,
        audio_seconds=float(info.duration),
        speech_seconds=float(info.duration_after_vad),
        segment_count=len(segments),
        avg_logprob=sum(logprobs) / len(logprobs) if logprobs else None,
        max_no_speech_prob=max(no_speech_probs) if no_speech_probs else None,
        max_compression_ratio=max(compression_ratios) if compression_ratios else None,
    )


def warm_up_model(model: WhisperModel) -> bool:
    """Run one short silent decode so the first dictation is not the cold pass.

    VAD is disabled deliberately: filtering silence before inference would not
    exercise the encoder and decoder. Warm-up is best effort because a working
    model should remain available even if this optional pass fails.
    """

    if os.environ.get("LOCALFLOW_SKIP_WARMUP") == "1":
        return False

    try:
        segments, _info = model.transcribe(
            np.zeros(WARMUP_SAMPLES, dtype=np.float32),
            language="en",
            task="transcribe",
            beam_size=1,
            best_of=1,
            vad_filter=False,
            condition_on_previous_text=False,
            temperature=0.0,
            without_timestamps=True,
        )
        list(segments)
        return True
    except Exception as exc:
        print(f"LocalFlow model warm-up skipped: {exc}", file=sys.stderr, flush=True)
        return False


def process_command(
    model: WhisperModel,
    command: WorkerCommand,
    scheduler: CommandScheduler,
    emit_fn: Callable[[dict[str, Any]], None] = emit,
) -> None:
    queue_ms = max(0.0, (time.perf_counter() - command.enqueued_at) * 1000.0)
    decode_ms = 0.0
    speech_seconds = 0.0

    try:
        if not command.path.exists():
            raise FileNotFoundError(f"Audio file not found: {command.path}")

        result = transcribe(
            model,
            command.path,
            combine_hotwords(ENV_HOTWORDS, command.hotwords),
            command.context,
            final=command.kind == "final",
        )
        decode_ms = result.decode_ms
        speech_seconds = result.speech_seconds

        # A newer partial or a final may have arrived while this decode was in
        # flight. Do not let obsolete text flash in the overlay.
        if command.kind == "partial" and not scheduler.is_partial_current(command):
            return

        emit_fn(
            {
                "type": command.kind,
                "text": result.text,
                "raw_text": result.raw_text if command.kind == "final" else None,
                "recording_id": command.recording_id,
                "sequence": command.sequence,
                "queue_ms": round(queue_ms, 1),
                "decode_ms": round(result.decode_ms, 1),
                "speech_seconds": round(result.speech_seconds, 3),
                "audio_seconds": round(result.audio_seconds, 3),
                "segment_count": result.segment_count,
                "avg_logprob": (
                    round(result.avg_logprob, 4)
                    if result.avg_logprob is not None
                    else None
                ),
                "max_no_speech_prob": (
                    round(result.max_no_speech_prob, 4)
                    if result.max_no_speech_prob is not None
                    else None
                ),
                "max_compression_ratio": (
                    round(result.max_compression_ratio, 4)
                    if result.max_compression_ratio is not None
                    else None
                ),
            }
        )
    except Exception as exc:
        emit_fn(
            _error_payload(
                f"Transcription failed: {exc}",
                command,
                queue_ms=queue_ms,
                decode_ms=decode_ms,
                speech_seconds=speech_seconds,
            )
        )
        traceback.print_exc(file=sys.stderr)
    finally:
        maybe_delete(command.path, command.delete_after)


def main() -> int:
    try:
        model = load_model()
    except Exception as exc:
        emit({"type": "error", "message": f"Could not load local model: {exc}"})
        return 1

    warm_up_model(model)

    emit({"type": "ready"})
    scheduler = CommandScheduler()
    reader = threading.Thread(
        target=read_commands,
        args=(sys.stdin, scheduler),
        name="localflow-command-reader",
        daemon=True,
    )
    reader.start()

    while True:
        command = scheduler.next()
        if command is None:
            break
        process_command(model, command, scheduler)

    reader.join()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
