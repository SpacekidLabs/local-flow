from __future__ import annotations

import tempfile
import threading
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from worker import transcriber


class FakeModel:
    def __init__(self) -> None:
        self.calls: list[tuple[str, dict[str, object]]] = []

    def transcribe(self, path: str, **kwargs: object):
        self.calls.append((path, kwargs))
        segments = [
            SimpleNamespace(
                text=" iPhone  ships ?  eBay stays.",
                avg_logprob=-0.25,
                no_speech_prob=0.05,
                compression_ratio=1.1,
            )
        ]
        info = SimpleNamespace(duration=3.0, duration_after_vad=2.25)
        return iter(segments), info


class BrokenModel:
    def transcribe(self, _path: str, **_kwargs: object):
        raise RuntimeError("decoder exploded")


class BlockingModel(FakeModel):
    def __init__(self, started: threading.Event, release: threading.Event) -> None:
        super().__init__()
        self.started = started
        self.release = release

    def transcribe(self, path: str, **kwargs: object):
        self.started.set()
        if not self.release.wait(timeout=2):
            raise TimeoutError("test did not release decoder")
        return super().transcribe(path, **kwargs)


class TranscriberTests(unittest.TestCase):
    def command(
        self,
        path: Path,
        *,
        kind: str = "partial",
        recording_id: int = 1,
        sequence: int = 1,
        delete_after: bool = True,
        hotwords: str | None = None,
        context: str | None = None,
    ) -> transcriber.WorkerCommand:
        path.write_bytes(b"audio")
        return transcriber.WorkerCommand(
            kind=kind,
            recording_id=recording_id,
            sequence=sequence,
            path=path,
            delete_after=delete_after,
            hotwords=hotwords,
            context=context,
        )

    def test_cleanup_preserves_model_casing_and_punctuation(self) -> None:
        self.assertEqual(
            transcriber.cleanup("  iPhone  works ?  eBay stays.  ", final=True),
            "iPhone works? eBay stays.",
        )
        self.assertEqual(transcriber.cleanup("three word fragment"), "three word fragment")

    def test_final_polish_is_conservative_and_preserves_word_choice(self) -> None:
        self.assertEqual(
            transcriber.polish_final("i think we ' re ready. this works"),
            "I think we're ready. This works",
        )
        self.assertEqual(
            transcriber.polish_final("eBay stays as written. the war ended."),
            "eBay stays as written. The war ended.",
        )

    def test_hotwords_are_sanitized_combined_and_bounded(self) -> None:
        combined = transcriber.combine_hotwords(
            " LocalFlow\nCTranslate2\x00 ", " OpenAI\tGitHub "
        )
        self.assertEqual(combined, "OpenAI GitHub, LocalFlow CTranslate2")
        self.assertLessEqual(
            len(transcriber.combine_hotwords("a" * 1000, "b" * 1000) or ""),
            transcriber.MAX_HOTWORDS_CHARS,
        )
        self.assertIsNone(transcriber.combine_hotwords(None, "  \n "))

    def test_single_hotword_source_can_use_the_full_budget(self) -> None:
        environment = "e" * transcriber.MAX_HOTWORDS_CHARS
        command = "c" * transcriber.MAX_HOTWORDS_CHARS

        self.assertEqual(transcriber.combine_hotwords(environment, None), environment)
        self.assertEqual(transcriber.combine_hotwords(None, command), command)

    def test_context_is_printable_normalized_and_keeps_recent_suffix(self) -> None:
        self.assertEqual(
            transcriber.sanitize_context("  Earlier\ncontext\x00 current\tphrase  "),
            "Earlier context current phrase",
        )
        long_context = "discarded " + ("x" * (transcriber.MAX_CONTEXT_CHARS + 10))
        sanitized = transcriber.sanitize_context(long_context)
        self.assertEqual(sanitized, "x" * transcriber.MAX_CONTEXT_CHARS)
        self.assertIsNone(transcriber.sanitize_context(" \n\t "))

    def test_hotword_merge_prioritizes_manual_terms_without_splitting(self) -> None:
        primary_manual_term = "m" * 490
        excluded_manual_term = "second-manual-term"
        environment_term = "env"

        combined = transcriber.combine_hotwords(
            environment_term,
            f"{primary_manual_term}, {excluded_manual_term}",
        )

        self.assertEqual(combined, f"{primary_manual_term}, {environment_term}")
        self.assertNotIn(excluded_manual_term, combined)

    def test_vocabulary_restores_exact_spelling_without_inserting_terms(self) -> None:
        self.assertEqual(
            transcriber.apply_vocabulary(
                "Local flow uses UIUX on MacOS with github.",
                "LocalFlow, UI/UX, macOS, GitHub",
            ),
            "LocalFlow uses UI/UX on macOS with GitHub.",
        )
        self.assertEqual(
            transcriber.apply_vocabulary("A completely unrelated sentence.", "LocalFlow"),
            "A completely unrelated sentence.",
        )

    def test_partial_transcribe_uses_fast_consistent_vad_configuration(self) -> None:
        model = FakeModel()
        result = transcriber.transcribe(
            model, Path("sample.wav"), "LocalFlow", "Previous sentence."
        )

        self.assertEqual(result.text, "iPhone ships? eBay stays.")
        self.assertEqual(result.raw_text, "iPhone ships? eBay stays.")
        self.assertEqual(result.speech_seconds, 2.25)
        self.assertEqual(result.segment_count, 1)
        kwargs = model.calls[0][1]
        self.assertEqual(kwargs["beam_size"], 1)
        self.assertEqual(kwargs["best_of"], 1)
        self.assertEqual(kwargs["temperature"], 0.0)
        self.assertFalse(kwargs["condition_on_previous_text"])
        self.assertTrue(kwargs["vad_filter"])
        self.assertEqual(kwargs["vad_parameters"], transcriber.VAD_PARAMETERS)
        self.assertEqual(kwargs["hotwords"], "LocalFlow")
        self.assertEqual(kwargs["initial_prompt"], "Previous sentence.")

    def test_final_transcribe_uses_quality_beam_and_polishing(self) -> None:
        model = FakeModel()
        result = transcriber.transcribe(
            model,
            Path("sample.wav"),
            "LocalFlow",
            "Previous sentence.",
            final=True,
        )

        self.assertEqual(result.text, "iPhone ships? eBay stays.")
        self.assertEqual(result.raw_text, "iPhone ships? eBay stays.")
        self.assertEqual(model.calls[0][1]["beam_size"], transcriber.FINAL_BEAM_SIZE)

    def test_model_warmup_forces_a_short_decoder_pass(self) -> None:
        model = FakeModel()

        with mock.patch.dict(transcriber.os.environ, {}, clear=True):
            self.assertTrue(transcriber.warm_up_model(model))

        self.assertEqual(len(model.calls), 1)
        audio, kwargs = model.calls[0]
        self.assertEqual(audio.shape, (transcriber.WARMUP_SAMPLES,))
        self.assertEqual(audio.dtype, transcriber.np.float32)
        self.assertFalse(kwargs["vad_filter"])
        self.assertEqual(kwargs["beam_size"], 1)
        self.assertEqual(kwargs["best_of"], 1)
        self.assertEqual(kwargs["temperature"], 0.0)
        self.assertFalse(kwargs["condition_on_previous_text"])
        self.assertTrue(kwargs["without_timestamps"])

    def test_model_warmup_can_be_disabled(self) -> None:
        model = FakeModel()

        with mock.patch.dict(
            transcriber.os.environ, {"LOCALFLOW_SKIP_WARMUP": "1"}, clear=True
        ):
            self.assertFalse(transcriber.warm_up_model(model))

        self.assertEqual(model.calls, [])

    def test_scheduler_keeps_only_latest_partial_and_rejects_old_sequence(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scheduler = transcriber.CommandScheduler()
            first = self.command(root / "first.wav", sequence=1)
            latest = self.command(root / "latest.wav", sequence=3)
            stale = self.command(root / "stale.wav", sequence=2)

            self.assertTrue(scheduler.submit(first))
            self.assertTrue(scheduler.submit(latest))
            self.assertFalse(first.path.exists())
            self.assertFalse(scheduler.submit(stale))
            self.assertFalse(stale.path.exists())
            self.assertEqual(scheduler.next(), latest)
            self.assertTrue(scheduler.is_partial_current(latest))

    def test_final_has_priority_and_drops_same_recording_partial(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scheduler = transcriber.CommandScheduler()
            partial = self.command(root / "partial.wav", sequence=1)
            final = self.command(root / "final.wav", kind="final", sequence=2)

            scheduler.submit(partial)
            scheduler.submit(final)
            self.assertFalse(partial.path.exists())
            self.assertEqual(scheduler.next(), final)
            scheduler.close()
            self.assertIsNone(scheduler.next())

    def test_final_priority_does_not_discard_newer_recording_partial(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scheduler = transcriber.CommandScheduler()
            newer_partial = self.command(
                root / "newer.wav", recording_id=2, sequence=1
            )
            older_final = self.command(
                root / "older-final.wav",
                kind="final",
                recording_id=1,
                sequence=2,
            )

            scheduler.submit(newer_partial)
            scheduler.submit(older_final)
            self.assertEqual(scheduler.next(), older_final)
            self.assertEqual(scheduler.next(), newer_partial)
            self.assertTrue(scheduler.is_partial_current(newer_partial))

    def test_inflight_partial_output_is_suppressed_when_newer_one_arrives(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scheduler = transcriber.CommandScheduler()
            first = self.command(root / "first.wav", sequence=1)
            second = self.command(root / "second.wav", sequence=2)
            scheduler.submit(first)
            in_flight = scheduler.next()
            self.assertEqual(in_flight, first)

            started = threading.Event()
            release = threading.Event()
            model = BlockingModel(started, release)
            replies: list[dict[str, object]] = []
            thread = threading.Thread(
                target=transcriber.process_command,
                args=(model, in_flight, scheduler, replies.append),
            )
            thread.start()
            self.assertTrue(started.wait(timeout=1))
            scheduler.submit(second)
            release.set()
            thread.join(timeout=2)

            self.assertFalse(thread.is_alive())
            self.assertEqual(replies, [])
            self.assertFalse(first.path.exists())
            self.assertEqual(scheduler.next(), second)

    def test_process_reply_has_protocol_metadata_and_combined_hotwords(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scheduler = transcriber.CommandScheduler()
            command = self.command(
                root / "partial.wav",
                recording_id=7,
                sequence=12,
                hotwords="OpenAI",
                context="Previous sentence.",
            )
            scheduler.submit(command)
            in_flight = scheduler.next()
            model = FakeModel()
            replies: list[dict[str, object]] = []

            with mock.patch.object(transcriber, "ENV_HOTWORDS", "LocalFlow"):
                transcriber.process_command(model, in_flight, scheduler, replies.append)

            self.assertFalse(command.path.exists())
            self.assertEqual(len(replies), 1)
            reply = replies[0]
            self.assertEqual(reply["type"], "partial")
            self.assertEqual(reply["recording_id"], 7)
            self.assertEqual(reply["sequence"], 12)
            self.assertIn("queue_ms", reply)
            self.assertIn("decode_ms", reply)
            self.assertEqual(reply["speech_seconds"], 2.25)
            self.assertEqual(model.calls[0][1]["hotwords"], "OpenAI, LocalFlow")
            self.assertEqual(
                model.calls[0][1]["initial_prompt"], "Previous sentence."
            )

    def test_final_reply_keeps_raw_text_for_local_review(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scheduler = transcriber.CommandScheduler()
            command = self.command(
                root / "final.wav", kind="final", recording_id=8, sequence=13
            )
            scheduler.submit(command)
            replies: list[dict[str, object]] = []

            transcriber.process_command(
                FakeModel(), scheduler.next(), scheduler, replies.append
            )

            self.assertEqual(replies[0]["raw_text"], "iPhone ships? eBay stays.")
            self.assertEqual(replies[0]["text"], "iPhone ships? eBay stays.")

    def test_audio_is_deleted_in_finally_after_decoder_failure(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scheduler = transcriber.CommandScheduler()
            command = self.command(
                root / "final.wav", kind="final", recording_id=3, sequence=8
            )
            scheduler.submit(command)
            in_flight = scheduler.next()
            replies: list[dict[str, object]] = []

            with mock.patch.object(transcriber.traceback, "print_exc"):
                transcriber.process_command(
                    BrokenModel(), in_flight, scheduler, replies.append
                )

            self.assertFalse(command.path.exists())
            self.assertEqual(replies[0]["type"], "error")
            self.assertEqual(replies[0]["recording_id"], 3)
            self.assertEqual(replies[0]["sequence"], 8)
            self.assertIn("decode_ms", replies[0])
            self.assertIn("speech_seconds", replies[0])

    def test_parse_command_accepts_seq_alias_hotwords_and_prompt(self) -> None:
        command = transcriber.parse_command(
            {
                "type": "partial",
                "recording_id": 4,
                "seq": 9,
                "path": "/tmp/example.wav",
                "hotwords": " LocalFlow\nOpenAI ",
                "prompt": " Previous\n sentence. ",
            },
            fallback_sequence=1,
        )
        self.assertEqual(command.sequence, 9)
        self.assertEqual(command.recording_id, 4)
        self.assertEqual(command.hotwords, "LocalFlow OpenAI")
        self.assertEqual(command.context, "Previous sentence.")


if __name__ == "__main__":
    unittest.main()
