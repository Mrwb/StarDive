"""Offline push-to-talk fallback stops when the first loaded model receives PCM."""

import asyncio
import threading
from unittest.mock import AsyncMock

import pytest

from freefall import raixis_auth
from freefall.audio import local_speech
from freefall.config import Config
from freefall.server.session import Session

FIRST = "sensevoice:small"
NEXT = "qwen3-asr:1.7b"
PCM = b"\x00\x18\x00\xe8" * 4000


@pytest.mark.parametrize(
    "fail_load,fail_decode,named,official,loads,receives",
    [
        ({FIRST}, False, False, False, [FIRST, NEXT], [NEXT]),
        ({FIRST, NEXT}, False, False, False, [FIRST, NEXT], []),
        ({FIRST}, False, True, False, [FIRST], []),
        (set(), True, False, False, [FIRST], [FIRST]),
        (set(), False, False, False, [FIRST], [FIRST]),
        (set(), False, False, True, [], []),
    ],
)
def test_local_startup(monkeypatch, tmp_path, capsys, fail_load, fail_decode, named, official, loads, receives):
    initialized, decoded = [], []
    main = threading.current_thread()

    class SyntheticModel:
        def __init__(self, spec):
            assert threading.current_thread() is not main
            initialized.append(spec)
            self.spec = spec
            if spec in fail_load:
                raise OSError("private-model-path")

        def transcribe(self, pcm, rate, language_hint):
            decoded.append((self.spec, pcm, rate, language_hint))
            if fail_decode:
                raise RuntimeError("private-decoder-error")
            return "sample request"

        def current(self):
            return True

        def close(self):
            pass

    monkeypatch.setattr(raixis_auth, "is_official_build", lambda: official)
    monkeypatch.setattr(local_speech, "_model", None)
    monkeypatch.setattr(local_speech, "Model", SyntheticModel)
    monkeypatch.setattr(local_speech, "installed", lambda spec: spec in {FIRST, NEXT})
    monkeypatch.setattr(local_speech, "runtime_available", lambda spec: True)
    monkeypatch.setattr(local_speech, "problem", lambda spec: None)
    cfg = Config(stt="off", stt_language="zh-CN", data_dir=str(tmp_path))
    if named:
        cfg.named = frozenset({"stt"})

    async def run():
        session = Session(cfg)
        session.capabilities.add("audio.fallback_id")
        session.emit = AsyncMock()
        session.start = AsyncMock()
        try:
            await session.listen(PCM, audio_end_id="synthetic-recording")
            assert initialized == loads
            assert decoded == [(spec, PCM, 24000, "zh") for spec in receives]
            if receives and not fail_decode:
                session.start.assert_awaited_once_with("sample request", user=True)
                session.emit.assert_not_awaited()
            else:
                session.start.assert_not_awaited()
                session.emit.assert_awaited_once()
                error = session.emit.await_args.kwargs
                assert error["speech_fallback"] and error["audio_end_id"] == "synthetic-recording"
                assert "speech model" in error["message"]
        finally:
            await session.close()

    asyncio.run(run())
    assert "private-" not in capsys.readouterr().err


@pytest.mark.parametrize("change", ["stop", "close", "replaced"])
def test_stale_automatic_startup_never_gets_the_recording(monkeypatch, tmp_path, change):
    async def run():
        session = Session(Config(stt="off", data_dir=str(tmp_path)))
        session.start = AsyncMock()
        session.emit = AsyncMock()

        async def warm(model):
            if change == "stop":
                session.stopping = True
            elif change == "close":
                session._closed = True
            else:
                session.transcription = None

        decode = AsyncMock(return_value="old request")
        monkeypatch.setattr(raixis_auth, "is_official_build", lambda: False)
        monkeypatch.setattr(local_speech, "downloaded", lambda exclude: FIRST)
        monkeypatch.setattr(local_speech.LocalTranscription, "warm", warm)
        monkeypatch.setattr(local_speech.LocalTranscription, "transcribe", decode)
        try:
            task = session.transcription = asyncio.create_task(session.listen(PCM))
            with pytest.raises(asyncio.CancelledError):
                await task
            decode.assert_not_awaited()
            session.start.assert_not_awaited()
            session.emit.assert_not_awaited()
        finally:
            session.stopping = session._closed = False
            await session.close()

    asyncio.run(run())
