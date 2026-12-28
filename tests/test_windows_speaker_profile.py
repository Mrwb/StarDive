"""Offline regression tests for Windows DPAPI ERes2NetV2 profiles, strict VAD filter, and EOU speedup."""

from __future__ import annotations

import asyncio
import hashlib
import io
import sys
from pathlib import Path
from unittest.mock import AsyncMock

import pytest

np = pytest.importorskip("numpy")

from freefall.audio import speaker_embedding as emb  # noqa: E402
from freefall.audio.silero import SileroDetector  # noqa: E402
from freefall.audio.speaker_profile import (  # noqa: E402
    LEGACY_WINDOWS_CAM_FILE,
    LEGACY_WINDOWS_FILTER_DIR,
    WINDOWS_PROFILE_NAME,
    DpapiProfileBackend,
    MacSpeakerProfileStore,
    MemoryProfileBackend,
    SpeakerProfileError,
    SpeakerProfileStore,
    WindowsVoiceFilter,
    cleanup_legacy_windows_profiles,
    has_legacy_windows_profile,
)
from freefall.config import Config, RAIXIS_SEED, RAIXIS_STARDIVE  # noqa: E402
from freefall.live.speaker_lock import SpeakerExecutionLock  # noqa: E402
from freefall.server import session as session_mod  # noqa: E402
from freefall.stardive.audio_gate import AudioGate  # noqa: E402
from freefall.stardive.eou import EOUController, EOUState, evaluate_semantic_closure  # noqa: E402

OWNER, OTHER = np.eye(emb.DIM, dtype=np.float32)[:2]
ROOT = Path(__file__).resolve().parents[1]


def _xor_protect(data: bytes, *, protect: bool) -> bytes:
    prefix = b"DPAPI-TEST-V1:"
    if protect:
        return prefix + bytes(b ^ 0x5A for b in data)
    if not data.startswith(prefix):
        raise OSError("corrupt dpapi blob")
    return bytes(b ^ 0x5A for b in data[len(prefix) :])


def test_dpapi_backend_round_trip_tamper_mismatch_and_non_regular(tmp_path):
    assert MacSpeakerProfileStore is SpeakerProfileStore
    path = tmp_path / WINDOWS_PROFILE_NAME
    backend = DpapiProfileBackend(path, protect_fn=_xor_protect)
    store = SpeakerProfileStore(backend)

    assert store.status(expected_model_sha256=emb.MODEL_SHA256) == "missing"
    saved = store.save_enrollment(OWNER, model_sha256=emb.MODEL_SHA256, enabled=True)
    assert saved.enabled and path.is_file()
    raw = path.read_bytes()
    assert OWNER.astype("<f4").tobytes() not in raw

    loaded = SpeakerProfileStore(DpapiProfileBackend(path, protect_fn=_xor_protect)).load(
        expected_model_sha256=emb.MODEL_SHA256
    )
    assert loaded is not None and loaded.enabled
    np.testing.assert_array_equal(loaded.vector, OWNER)

    # Model digest mismatch fails closed.
    with pytest.raises(SpeakerProfileError, match="mismatch"):
        store.load(expected_model_sha256="0" * 64)

    # Tampered ciphertext fails closed.
    path.write_bytes(raw[:-2] + bytes([raw[-2] ^ 0xFF, raw[-1]]))
    with pytest.raises(SpeakerProfileError):
        store.load(expected_model_sha256=emb.MODEL_SHA256)

    # Corrupt non-DPAPI bytes fail closed.
    path.write_bytes(b"not-a-valid-dpapi-blob")
    with pytest.raises(SpeakerProfileError):
        store.load(expected_model_sha256=emb.MODEL_SHA256)

    # Delete removes the file and zeroes in-memory vector.
    store.delete()
    assert not path.exists()

    # Non-regular path (directory) is rejected for read/write.
    dir_path = tmp_path / "dir-as-profile"
    dir_path.mkdir()
    dir_backend = DpapiProfileBackend(dir_path, protect_fn=_xor_protect)
    with pytest.raises(SpeakerProfileError, match="non-regular"):
        dir_backend.read()
    with pytest.raises(SpeakerProfileError, match="non-regular"):
        dir_backend.write(b"abc")


@pytest.mark.skipif(sys.platform != "win32", reason="real Windows DPAPI only runs on Windows")
def test_real_windows_dpapi_round_trip(tmp_path):
    path = tmp_path / WINDOWS_PROFILE_NAME
    store = SpeakerProfileStore(DpapiProfileBackend(path))
    saved = store.save_enrollment(OWNER, model_sha256=emb.MODEL_SHA256, enabled=True)
    assert path.is_file()
    assert OWNER.astype("<f4").tobytes() not in path.read_bytes()

    reloaded = SpeakerProfileStore(DpapiProfileBackend(path)).load(expected_model_sha256=emb.MODEL_SHA256)
    assert reloaded is not None and reloaded.enabled
    np.testing.assert_array_equal(reloaded.vector, OWNER)
    store.delete()
    assert not path.exists() and not saved.vector.any()


def test_legacy_windows_profile_detection_and_safe_cleanup(tmp_path):
    assert not has_legacy_windows_profile(tmp_path)

    cam_file = tmp_path / LEGACY_WINDOWS_CAM_FILE
    legacy_dir = tmp_path / LEGACY_WINDOWS_FILTER_DIR
    legacy_dir.mkdir()
    (legacy_dir / "profile.bin").write_bytes(b"old-profile")
    (legacy_dir / "cam.onnx").write_bytes(b"old-cam")
    (legacy_dir / "turns.onnx").write_bytes(b"old-turns")
    cam_file.write_bytes(b"old-cam-profile")
    keep_new = tmp_path / WINDOWS_PROFILE_NAME
    keep_new.write_bytes(b"new-eres2netv2-profile")
    keep_other = tmp_path / "memory-raixis.bin"
    keep_other.write_bytes(b"keep-memory")

    assert has_legacy_windows_profile(tmp_path)
    removed = cleanup_legacy_windows_profiles(tmp_path)
    assert set(removed) == {LEGACY_WINDOWS_CAM_FILE, LEGACY_WINDOWS_FILTER_DIR}
    assert not cam_file.exists() and not legacy_dir.exists()
    assert not has_legacy_windows_profile(tmp_path)
    assert keep_new.read_bytes() == b"new-eres2netv2-profile"
    assert keep_other.read_bytes() == b"keep-memory"


def test_windows_speaker_encoder_hot_reloads_dpapi_changes(tmp_path, monkeypatch):
    """Lazy-loading reads the DPAPI file fresh on each live_start so Settings changes take effect immediately."""
    path = tmp_path / WINDOWS_PROFILE_NAME
    monkeypatch.setattr(
        session_mod,
        "_default_windows_speaker_store",
        lambda data_dir=None: SpeakerProfileStore(DpapiProfileBackend(path, protect_fn=_xor_protect)),
    )
    monkeypatch.setattr(emb, "_sherpa", lambda: object())
    monkeypatch.setattr(emb, "models_ready", lambda root: True)

    assert session_mod._windows_speaker_encoder(None, data_dir=tmp_path) is None

    writer = SpeakerProfileStore(DpapiProfileBackend(path, protect_fn=_xor_protect))
    writer.save_enrollment(OWNER, model_sha256=emb.MODEL_SHA256, enabled=True)
    loaded = session_mod._windows_speaker_encoder(None, data_dir=tmp_path)
    assert loaded is not None
    profile, encoder = loaded
    assert profile.enabled and isinstance(encoder, emb.SpeakerEncoder)

    writer.set_enabled(False, expected_model_sha256=emb.MODEL_SHA256)
    assert session_mod._windows_speaker_encoder(None, data_dir=tmp_path) is None

    writer.set_enabled(True, expected_model_sha256=emb.MODEL_SHA256)
    monkeypatch.setattr(emb, "models_ready", lambda root: False)
    with pytest.raises(emb.SpeakerModelUnavailableError):
        session_mod._windows_speaker_encoder(None, data_dir=tmp_path)


def test_windows_voice_filter_strict_vad_and_owner_check(tmp_path, monkeypatch):
    # 1. Missing FireRedVAD fails closed (zero degradation).
    monkeypatch.setenv("STARDIVE_FIRERED_VAD_DIR", str(tmp_path / "missing"))
    monkeypatch.setattr(emb, "bundled_vad_dirs", lambda: [tmp_path / "no-bundled"])
    pcm24k = b"\x00\x20" * 24000  # 1 second @ 24 kHz
    with pytest.raises(SpeakerProfileError, match="FireRedVAD"):
        WindowsVoiceFilter().process(pcm24k)

    # 2. Silence rejected even when profile is disabled.
    silent_det = SileroDetector(probability=lambda _: 0.1)
    assert WindowsVoiceFilter(detector=silent_det).process(pcm24k) == b""

    # 3. Voiced clip without profile passes through unchanged.
    voiced_det = SileroDetector(probability=lambda _: 0.9)
    assert WindowsVoiceFilter(detector=voiced_det).process(pcm24k) == pcm24k

    # 4. With enabled ERes2NetV2 profile: owner passes, non-owner rejected.
    profile = SpeakerProfileStore(MemoryProfileBackend()).save_enrollment(
        OWNER, model_sha256=emb.MODEL_SHA256, enabled=True
    )
    owner_enc = emb.SpeakerEncoder(extractor=lambda _: OWNER)
    other_enc = emb.SpeakerEncoder(extractor=lambda _: OTHER)
    assert WindowsVoiceFilter(profile=profile, encoder=owner_enc, detector=voiced_det).process(pcm24k) == pcm24k
    assert WindowsVoiceFilter(profile=profile, encoder=other_enc, detector=voiced_det).process(pcm24k) == b""


def test_models_ready_recognizes_bundled_firered_without_silero(tmp_path, monkeypatch):
    bundled = tmp_path / "bundled-firered"
    bundled.mkdir()
    model_root = tmp_path / "models"
    (model_root / "speaker-eres2netv2-v1").mkdir(parents=True)

    for name, content in ((emb.SPEAKER, b"eres"), (emb.FIRERED, b"fr"), (emb.CMVN, b"cmvn")):
        monkeypatch.setitem(emb.MODELS, name, (hashlib.sha256(content).hexdigest(), emb.MODELS[name][1]))

    (model_root / "speaker-eres2netv2-v1" / emb.SPEAKER).write_bytes(b"eres")
    (bundled / emb.FIRERED).write_bytes(b"fr")
    (bundled / emb.CMVN).write_bytes(b"cmvn")
    monkeypatch.setattr(emb, "bundled_vad_dirs", lambda: [bundled])

    # Silero is intentionally absent; bundled FireRedVAD + ERes2NetV2 is ready.
    assert emb.firered_dir(model_root) == bundled
    assert emb.models_ready(model_root) is True

    # prepare_models(..., names=(SPEAKER,)) downloads only the requested subset.
    fresh_root = tmp_path / "fresh-models"
    downloaded_urls: list[str] = []

    def fake_urlopen(url, timeout):
        downloaded_urls.append(url)
        return io.BytesIO(b"eres")

    monkeypatch.setattr(emb, "urlopen", fake_urlopen)
    emb.prepare_models(fresh_root, names=(emb.SPEAKER,))
    assert len(downloaded_urls) == 1 and emb.SPEAKER in downloaded_urls[0]
    assert emb.checked(fresh_root, emb.SPEAKER).is_file()


def test_windows_eou_fast_speculation_and_short_silence():
    def frame(c, pcm=b"", ms=20, epoch=1):
        return c.on_frame(voiced=bool(pcm), chunk_ms=ms, pcm_chunk=pcm or b"_", now_ts=2.0, epoch=epoch, frame_ts=1.5)

    # 1. With speculate_without_probe=True and default_silence_ms=450:
    #    - 200 ms -> probe_asr
    #    - 300 ms -> start_speculation even before probe returns
    #    - 450 ms -> commit_utterance (instead of 600 ms)
    c = EOUController(default_silence_ms=450, speculate_without_probe=True)
    frame(c, b"a")
    [probe] = frame(c, ms=200)
    assert probe.kind == "probe_asr" and c.state == EOUState.PAUSE_PROBING
    [start] = frame(c, ms=100)
    assert start.kind == "start_speculation" and c.state == EOUState.SPECULATIVE_RUNNING
    assert not frame(c, ms=130)
    [commit] = frame(c, ms=20)
    assert commit.kind == "commit_utterance" and commit.spec_id == start.spec_id

    # 2. Late probe returning "extend" postpones commit to 900 ms; resuming cancels speculation cleanly.
    c2 = EOUController(default_silence_ms=450, speculate_without_probe=True)
    frame(c2, b"a")
    [probe2] = frame(c2, ms=200)
    [start2] = frame(c2, ms=100)
    assert not c2.on_semantic_probe(probe2.utterance_id, evaluate_semantic_closure("帮我打开飞书，然后…"))
    assert not frame(c2, ms=200)  # 500 ms silence does NOT prematurely commit an extended clause
    [cancel] = frame(c2, b"b")
    assert cancel.kind == "cancel_speculation_and_merge" and cancel.spec_id == start2.spec_id

    # 3. Late probe returning fast stop aborts speculation and drops held writes.
    c3 = EOUController(default_silence_ms=450, speculate_without_probe=True)
    frame(c3, b"a")
    [probe3] = frame(c3, ms=200)
    frame(c3, ms=100)
    assert c3.hold_mutating_action("delete")
    [abort] = c3.on_semantic_probe(probe3.utterance_id, evaluate_semantic_closure("停，别点"))
    assert abort.kind == "commit_utterance" and not abort.released_actions and c3.run.status == "aborted"


def test_windows_ws_eou_speculation_respects_speaker_lock(monkeypatch, tmp_path):
    """Windows WS fast-brain enables 450 ms EOU + 300 ms speculation while NEVER bypassing SpeakerExecutionLock."""
    from brain_host import as_brain_host
    from test_lazy_transport import Peer

    as_brain_host(monkeypatch, "windows")

    class _FakeWS:
        async def send(self, _raw):
            return None

    async def run():
        monkeypatch.setenv("STARDIVE_NATIVE_VAD", "0")
        cfg = Config(provider=RAIXIS_SEED, live_provider=RAIXIS_STARDIVE, decider="local", stt="none")
        cfg.data_dir = str(tmp_path)
        s = session_mod.Session(cfg, _FakeWS())
        s.owner = True
        s.owner_proof = "a" * 64
        s.platform = "windows"
        s.capabilities.update({"ax.query", "live", "voice.out"})
        store = SpeakerProfileStore(MemoryProfileBackend())
        store.save_enrollment(OWNER, model_sha256=emb.MODEL_SHA256, enabled=True)
        s.windows_speaker_store = store

        peer = Peer()
        monkeypatch.setattr("freefall.stardive.adapters.qwen_realtime.ws_connect", AsyncMock(return_value=peer))
        monkeypatch.setattr(
            session_mod.Session,
            "_make_windows_audio_gate",
            lambda self, settings: AudioGate(
                SileroDetector(probability=lambda _: 1.0),
                profile=settings,
                allow_fallback=False,
            ),
        )
        await s.live_start(RAIXIS_STARDIVE, speak=False)
        try:
            duplex = s.live.duplex
            assert duplex.eou_default_silence_ms == 450
            assert duplex.eou_speculate_without_probe is True
            assert isinstance(duplex.speaker, SpeakerExecutionLock)
            # While speaker lock is collecting (unverified), can_dispatch_action stays False -> preview never runs.
            duplex.speaker.begin_utterance(1, "1")
            assert duplex.speaker.can_dispatch_action(1, "1") is False
        finally:
            await s.close()

    asyncio.run(run())


def test_windows_build_ps1_bundles_firered_and_drops_cam_plus_plus():
    script = (ROOT / "clients/windows-app/build.ps1").read_text(encoding="utf-8")
    assert "firered_vad.onnx" in script
    assert "cmvn.json" in script
    assert "brain/models/firered-vad" in script
    assert "SileroDetector(require_firered=True)" in script
    assert "3dspeaker_speech_campplus_sv_zh-cn_16k-common.onnx" not in script
    assert "windows_speaker" not in script
    assert "windows_frontend" not in script


def test_windows_per_mic_uid_dpapi_isolation_and_cleanup(tmp_path):
    from freefall.audio.speaker_profile import (
        cleanup_all_windows_profiles,
        default_windows_profile_path,
        list_windows_profile_paths,
        windows_profile_name_for_mic,
    )

    assert windows_profile_name_for_mic(None) == WINDOWS_PROFILE_NAME
    assert windows_profile_name_for_mic("") == WINDOWS_PROFILE_NAME
    assert windows_profile_name_for_mic("default") == WINDOWS_PROFILE_NAME

    mic_a = "a" * 64
    mic_b = "b" * 64
    name_a = windows_profile_name_for_mic(mic_a)
    name_b = windows_profile_name_for_mic(mic_b)
    assert name_a.startswith("speaker-eres2netv2-v1-") and name_a.endswith(".bin")
    assert name_a != WINDOWS_PROFILE_NAME and name_a != name_b
    assert mic_a[:8] not in name_a

    path_default = default_windows_profile_path(tmp_path)
    path_a = default_windows_profile_path(tmp_path, mic_uid=mic_a)
    path_b = default_windows_profile_path(tmp_path, mic_uid=mic_b)
    assert path_default.name == WINDOWS_PROFILE_NAME
    assert path_a.name == name_a and path_b.name == name_b

    store_def = SpeakerProfileStore(DpapiProfileBackend(data_dir=tmp_path, protect_fn=_xor_protect))
    store_a = SpeakerProfileStore(DpapiProfileBackend(mic_uid=mic_a, data_dir=tmp_path, protect_fn=_xor_protect))
    store_b = SpeakerProfileStore(DpapiProfileBackend(mic_uid=mic_b, data_dir=tmp_path, protect_fn=_xor_protect))

    store_a.save_enrollment(OWNER, model_sha256=emb.MODEL_SHA256, enabled=True)
    assert store_a.load(expected_model_sha256=emb.MODEL_SHA256) is not None
    assert store_b.load(expected_model_sha256=emb.MODEL_SHA256) is None
    assert store_def.load(expected_model_sha256=emb.MODEL_SHA256) is None

    store_def.save_enrollment(OTHER, model_sha256=emb.MODEL_SHA256, enabled=False)
    keep_memory = tmp_path / "memory-raixis.bin"
    keep_memory.write_bytes(b"keep-memory")

    listed = {p.name for p in list_windows_profile_paths(tmp_path)}
    assert listed == {WINDOWS_PROFILE_NAME, name_a}

    # Deleting mic A leaves default untouched.
    store_a.delete()
    assert store_a.load(expected_model_sha256=emb.MODEL_SHA256) is None
    assert store_def.load(expected_model_sha256=emb.MODEL_SHA256) is not None

    # Re-create mic B and verify full cleanup removes all profile files without touching memory.
    store_b.save_enrollment(OWNER, model_sha256=emb.MODEL_SHA256, enabled=True)
    removed = set(cleanup_all_windows_profiles(tmp_path))
    assert removed == {WINDOWS_PROFILE_NAME, name_b}
    assert list_windows_profile_paths(tmp_path) == []
    assert keep_memory.read_bytes() == b"keep-memory"


def test_windows_speaker_encoder_isolates_by_mic_uid(tmp_path, monkeypatch):
    from freefall.audio.speaker_profile import default_windows_profile_path

    mic_a = "a" * 64
    mic_b = "b" * 64
    monkeypatch.setattr(
        session_mod,
        "_default_windows_speaker_store",
        lambda data_dir=None, *, mic_uid=None: SpeakerProfileStore(
            DpapiProfileBackend(
                default_windows_profile_path(data_dir or tmp_path, mic_uid=mic_uid), protect_fn=_xor_protect
            )
        ),
    )
    monkeypatch.setattr(emb, "_sherpa", lambda: object())
    monkeypatch.setattr(emb, "models_ready", lambda root: True)

    writer_a = SpeakerProfileStore(
        DpapiProfileBackend(default_windows_profile_path(tmp_path, mic_uid=mic_a), protect_fn=_xor_protect)
    )
    writer_a.save_enrollment(OWNER, model_sha256=emb.MODEL_SHA256, enabled=True)

    monkeypatch.delenv("STARDIVE_SPEAKER", raising=False)
    assert session_mod._windows_speaker_encoder(None, data_dir=tmp_path, mic_uid=mic_a) is not None
    assert session_mod._windows_speaker_encoder(None, data_dir=tmp_path, mic_uid=mic_b) is None
    assert session_mod._windows_speaker_encoder(None, data_dir=tmp_path, mic_uid="default") is None

    monkeypatch.setenv("STARDIVE_SPEAKER", "saved")
    assert session_mod._windows_speaker_encoder(None, data_dir=tmp_path, mic_uid=mic_a) is not None
    with pytest.raises(session_mod.LiveStartError):
        session_mod._windows_speaker_encoder(None, data_dir=tmp_path, mic_uid=mic_b)


def test_session_windows_defaults_to_semantic_vad_ec_and_per_mic_voiceprint(monkeypatch, tmp_path):
    """Windows QwenDirectLiveAgent defaults to semantic_vad_ec (1:1 with Mac #700) and resolves speaker profile by mic_uid."""
    from brain_host import as_brain_host
    from freefall.audio.speaker_profile import default_windows_profile_path
    from freefall.live.qwen_native_vad import QwenNativeVadDuplex
    from test_lazy_transport import Peer

    as_brain_host(monkeypatch, "windows")
    mic_a = "a" * 64
    mic_b = "b" * 64

    monkeypatch.setattr(
        session_mod,
        "_default_windows_speaker_store",
        lambda data_dir=None, *, mic_uid=None: SpeakerProfileStore(
            DpapiProfileBackend(
                default_windows_profile_path(data_dir or tmp_path, mic_uid=mic_uid), protect_fn=_xor_protect
            )
        ),
    )
    monkeypatch.setattr(emb, "_sherpa", lambda: object())
    monkeypatch.setattr(emb, "models_ready", lambda root: True)

    SpeakerProfileStore(
        DpapiProfileBackend(default_windows_profile_path(tmp_path, mic_uid=mic_a), protect_fn=_xor_protect)
    ).save_enrollment(OWNER, model_sha256=emb.MODEL_SHA256, enabled=True)

    class _FakeWS:
        async def send(self, _raw):
            return None

    async def run():
        monkeypatch.setattr("freefall.stardive.adapters.qwen_realtime.ws_connect", AsyncMock(return_value=Peer()))
        monkeypatch.setattr(
            session_mod.Session,
            "_make_windows_audio_gate",
            lambda self, settings: AudioGate(
                SileroDetector(probability=lambda _: 1.0),
                profile=settings,
                allow_fallback=False,
            ),
        )

        # 1. Default STARDIVE_NATIVE_VAD unset -> semantic_vad_ec enabled + mic A loads its profile.
        monkeypatch.delenv("STARDIVE_NATIVE_VAD", raising=False)
        monkeypatch.setenv("STARDIVE_WINDOWS_MIC", mic_a)
        monkeypatch.delenv("STARDIVE_SPEAKER", raising=False)
        cfg = Config(provider=RAIXIS_SEED, live_provider=RAIXIS_STARDIVE, decider="local", stt="none")
        cfg.data_dir = str(tmp_path)
        s = session_mod.Session(cfg, _FakeWS())
        s.owner = True
        s.owner_proof = "a" * 64
        s.platform = "windows"
        s.capabilities.update({"ax.query", "live", "voice.out"})
        await s.live_start(RAIXIS_STARDIVE, speak=False)
        try:
            assert isinstance(s.live.native_vad, QwenNativeVadDuplex)
            assert s.live.native_vad.vad_type == "semantic_vad_ec"
            assert s.live.duplex is None
            assert isinstance(s.live.speaker_lock, SpeakerExecutionLock)
            assert s.live.speaker_lock._profile is not None
            assert s.live.speaker_lock.state.status == "idle"
        finally:
            await s.live_stop()

        # 2. Switch to mic B -> mic B has no profile, must NOT inherit mic A's profile.
        monkeypatch.setenv("STARDIVE_WINDOWS_MIC", mic_b)
        await s.live_start(RAIXIS_STARDIVE, speak=False)
        try:
            assert isinstance(s.live.native_vad, QwenNativeVadDuplex)
            assert s.live.speaker_lock._profile is None
            assert s.live.speaker_lock.state.status == "disabled"
        finally:
            await s.live_stop()

        # 3. STARDIVE_NATIVE_VAD=0 falls back cleanly to local duplex.
        monkeypatch.setenv("STARDIVE_NATIVE_VAD", "0")
        await s.live_start(RAIXIS_STARDIVE, speak=False)
        try:
            assert s.live.native_vad is None
            assert s.live.duplex is not None
        finally:
            await s.close()

    asyncio.run(run())


def test_windows_bridge_voice_profile_and_transcribe_isolate_by_mic_uid(tmp_path, monkeypatch):
    """bridge.py isolates voice_profile, speaker, mic_profile(updateSpeaker), and transcribe_voice by micProfile."""
    import base64
    from unittest.mock import Mock

    sys.path.insert(0, str(ROOT / "clients/windows-app"))
    if sys.platform != "win32":
        sys.modules.setdefault("native", Mock())
    import bridge  # noqa: E402
    from freefall.audio.speaker_profile import default_windows_profile_path

    mic_a = "a" * 64
    mic_b = "b" * 64

    monkeypatch.setattr(
        bridge,
        "_voice_profile_store",
        lambda mic_uid=None: SpeakerProfileStore(
            DpapiProfileBackend(default_windows_profile_path(tmp_path, mic_uid=mic_uid), protect_fn=_xor_protect)
        ),
    )
    monkeypatch.setattr(bridge, "_ensure_windows_voice_models", lambda: tmp_path)
    monkeypatch.setattr(bridge, "_windows_voice_models_ready", lambda: True)
    monkeypatch.setattr(emb.SpeakerEncoder, "enroll_16k", lambda self, pcm16k: OWNER.copy())
    monkeypatch.setattr("freefall.audio.speaker_profile.has_legacy_windows_profile", lambda data_dir=None: False)
    monkeypatch.setattr("freefall.audio.speaker_profile.cleanup_legacy_windows_profiles", lambda data_dir=None: [])

    raw_pcm = base64.b64encode(b"\x00\x20" * (24000 * 5)).decode("ascii")

    # Enroll on mic A only.
    st_a = bridge.run({"op": "voice_profile", "action": "enroll", "micProfile": mic_a, "pcm": raw_pcm, "enabled": True})
    assert st_a["enrolled"] is True and st_a["enabled"] is True and st_a["micUid"] == mic_a

    # Mic B and default must stay unenrolled.
    st_b = bridge.run({"op": "voice_profile", "action": "status", "micProfile": mic_b})
    assert st_b["enrolled"] is False and st_b["enabled"] is False and st_b["micUid"] == mic_b
    st_def = bridge.run({"op": "voice_profile", "action": "status"})
    assert st_def["enrolled"] is False and st_def["micUid"] == "default"

    # Invalid micProfile fails closed.
    with pytest.raises(bridge.Failure):
        bridge.run({"op": "voice_profile", "action": "status", "micProfile": "../escape"})

    # Toggle and delete on mic A leave mic B untouched.
    assert (
        bridge.run({"op": "voice_profile", "action": "toggle", "micProfile": mic_a, "enabled": False})["enabled"]
        is False
    )
    assert bridge.run({"op": "voice_profile", "action": "delete", "micProfile": mic_a})["enrolled"] is False

    # transcribe_voice passes micProfile into filter_voice_pcm.
    seen_uids: list[str | None] = []

    def fake_filter(pcm, *, mic_uid=None):
        seen_uids.append(mic_uid)
        return pcm

    monkeypatch.setattr(bridge, "filter_voice_pcm", fake_filter)
    monkeypatch.setattr(bridge, "is_official_build", lambda: False)
    monkeypatch.setattr(bridge, "conversation", lambda *a, **kw: None)
    monkeypatch.setattr("freefall.server.windows_ui.transcribe", AsyncMock(return_value="你好"))
    monkeypatch.setattr(bridge, "local_model", lambda req: "sensevoice:small")
    res = bridge.transcribe_voice(
        {"op": "voice", "speech": "local", "micProfile": mic_a, "pcm": base64.b64encode(b"\x00\x20" * 9600).decode()},
        Mock(),
    )
    assert res == {"text": "你好"}
    assert seen_uids == [mic_a]
