"""Offline end-to-end tests for thin local FireRedVAD onset + DashScope native `semantic_vad_ec`."""

from __future__ import annotations

import asyncio
import base64
import json
import math
import struct
from contextlib import asynccontextmanager
from unittest.mock import AsyncMock

import pytest

pytest.importorskip("numpy")

from freefall.audio import local_speech  # noqa: E402
from freefall.audio.silero import SileroDetector  # noqa: E402
from freefall.config import Config  # noqa: E402
from freefall.live.qwen_direct import QwenDirectLiveAgent  # noqa: E402
from freefall.live.qwen_native_vad import QwenNativeVadDuplex  # noqa: E402
from freefall.stardive.adapters import qwen_realtime  # noqa: E402
from freefall.stardive.adapters.qwen_realtime import QwenRealtimeAdapter, normalize_native_vad  # noqa: E402
from freefall.stardive.audio_gate import AudioGate  # noqa: E402
from test_mac_speaker_lock import OTHER, OWNER, make_lock  # noqa: E402
from test_qwen_live_control import Client  # noqa: E402


def _tone(level: int) -> bytes:
    return struct.pack("<480h", *(int(level * math.sin(i * math.pi / 30)) for i in range(480)))


VOICE = _tone(3000)
SILENCE = bytes(960)


async def _until(predicate, *, timeout_s: float = 4.0) -> None:
    async with asyncio.timeout(timeout_s):
        while not predicate():
            await asyncio.sleep(0.005)


class _NativeVadPeer:
    """Fake DashScope WebSocket speaking both `semantic_vad_ec` and manual follow-up turns."""

    def __init__(
        self,
        *,
        vad_replies: list[dict[str, object]] | None = None,
        manual_replies: list[str] | None = None,
        reject_vads: set[str] | None = None,
        reject_transcription: bool = False,
        ignore_vad_audio: bool = False,
        vad_trigger_audio_bytes: int = 3200,
        hold_manual_event: asyncio.Event | None = None,
    ) -> None:
        self.vad_replies = list(vad_replies or [])
        self.manual_replies = list(manual_replies or [])
        self.reject_vads = set(reject_vads or ())
        self.reject_transcription = reject_transcription
        self.ignore_vad_audio = ignore_vad_audio
        self.vad_trigger_audio_bytes = vad_trigger_audio_bytes
        self.hold_manual_event = hold_manual_event
        self.sent: list[dict] = []
        self.closed = 0
        self.inbox: asyncio.Queue[str] = asyncio.Queue()
        self.inbox.put_nowait(json.dumps({"type": "session.created"}))
        self.turn_detection: dict | None = None
        self._buf_bytes = 0
        self._vad_triggered = False
        self._item_seq = 0
        self._pending_tasks: list[asyncio.Task] = []

    def _next_item_id(self, prefix: str = "item") -> str:
        self._item_seq += 1
        return f"{prefix}_{self._item_seq}"

    async def send(self, raw: str | bytes) -> None:
        ev = json.loads(raw.decode("utf-8") if isinstance(raw, bytes) else raw)
        self.sent.append(ev)
        et = ev.get("type")
        if et == "session.update":
            sess = ev.get("session") or {}
            td = sess.get("turn_detection")
            asr = sess.get("input_audio_transcription")
            td_type = td.get("type") if isinstance(td, dict) else None
            if td_type in self.reject_vads:
                self.inbox.put_nowait(
                    json.dumps({"type": "error", "error": {"code": "InvalidParameter", "message": f"bad {td_type}"}})
                )
                return
            if asr is not None and self.reject_transcription:
                self.inbox.put_nowait(
                    json.dumps({"type": "error", "error": {"code": "InvalidParameter", "message": "asr disabled"}})
                )
                return
            self.turn_detection = td
            self._buf_bytes = 0
            self._vad_triggered = False
            self.inbox.put_nowait(json.dumps({"type": "session.updated", "session": sess}))
        elif et == "input_audio_buffer.clear":
            self._buf_bytes = 0
            self._vad_triggered = False
        elif et == "input_audio_buffer.append":
            chunk = base64.b64decode(ev["audio"])
            self._buf_bytes += len(chunk)
            if (
                self.turn_detection is not None
                and not self.ignore_vad_audio
                and not self._vad_triggered
                and self._buf_bytes >= self.vad_trigger_audio_bytes
            ):
                self._vad_triggered = True
                # Emit speech_started immediately; trigger speech_stopped + response once
                # either a silent tail arrives or immediately if configured.
                self.inbox.put_nowait(json.dumps({"type": "input_audio_buffer.speech_started"}))
                spec = self.vad_replies.pop(0) if self.vad_replies else {"reply": "done ok\n"}
                if spec.get("trigger_on_silence_bytes"):
                    self._pending_vad_spec = spec
                else:
                    self._emit_vad_completion(spec)
            elif (
                self.turn_detection is not None
                and self._vad_triggered
                and getattr(self, "_pending_vad_spec", None) is not None
            ):
                spec = self._pending_vad_spec
                # Check whether this chunk is silence.
                if not any(chunk):
                    spec["_seen_silence"] = int(spec.get("_seen_silence", 0)) + len(chunk)
                    if spec["_seen_silence"] >= int(spec["trigger_on_silence_bytes"]):
                        self._pending_vad_spec = None
                        self._emit_vad_completion(spec)
        elif et == "input_audio_buffer.commit":
            iid = self._next_item_id("audio")
            self.inbox.put_nowait(json.dumps({"type": "input_audio_buffer.committed", "item_id": iid}))
        elif et == "response.create":
            reply = self.manual_replies.pop(0) if self.manual_replies else "done ok\n"
            if self.hold_manual_event is not None:
                hold = self.hold_manual_event
                self.hold_manual_event = None

                async def _delayed():
                    await hold.wait()
                    self._emit_manual_response(reply)

                self._pending_tasks.append(asyncio.create_task(_delayed()))
            else:
                self._emit_manual_response(reply)
        elif et == "response.cancel":
            for t in self._pending_tasks:
                t.cancel()
            self._pending_tasks.clear()

    def _emit_vad_completion(self, spec: dict[str, object]) -> None:
        iid = self._next_item_id("vad_audio")
        out_id = self._next_item_id("vad_out")
        self.inbox.put_nowait(json.dumps({"type": "input_audio_buffer.speech_stopped"}))
        self.inbox.put_nowait(json.dumps({"type": "input_audio_buffer.committed", "item_id": iid}))
        self.inbox.put_nowait(json.dumps({"type": "conversation.item.created", "item": {"id": iid, "role": "user"}}))
        if transcript := spec.get("transcript"):
            self.inbox.put_nowait(
                json.dumps(
                    {
                        "type": "conversation.item.input_audio_transcription.delta",
                        "item_id": iid,
                        "text": str(transcript)[:2],
                        "stash": str(transcript)[2:],
                    }
                )
            )
            self.inbox.put_nowait(
                json.dumps(
                    {
                        "type": "conversation.item.input_audio_transcription.completed",
                        "item_id": iid,
                        "transcript": str(transcript),
                    }
                )
            )
        self.inbox.put_nowait(json.dumps({"type": "response.created"}))
        reply = str(spec.get("reply") or "")
        if reply:
            self.inbox.put_nowait(json.dumps({"type": "response.text.delta", "delta": reply}))
        self.inbox.put_nowait(
            json.dumps(
                {
                    "type": "response.done",
                    "response": {
                        "status": "completed",
                        "output": [{"id": out_id}],
                        "usage": {"input_tokens": 120, "output_tokens": 12},
                    },
                }
            )
        )

    def _emit_manual_response(self, reply: str) -> None:
        out_id = self._next_item_id("man_out")
        self.inbox.put_nowait(json.dumps({"type": "response.text.delta", "delta": reply}))
        self.inbox.put_nowait(
            json.dumps(
                {
                    "type": "response.done",
                    "response": {
                        "status": "completed",
                        "output": [{"id": out_id}],
                        "usage": {"input_tokens": 140, "output_tokens": 10},
                    },
                }
            )
        )

    async def recv(self) -> str:
        return await self.inbox.get()

    async def close(self) -> None:
        self.closed += 1
        for t in self._pending_tasks:
            t.cancel()
        self._pending_tasks.clear()


class _MicFeeder:
    def __init__(self, agent: QwenDirectLiveAgent) -> None:
        self.agent = agent
        self.now = 0.0

    async def feed(self, count: int, packet: bytes = VOICE) -> None:
        for _ in range(count):
            self.now += 0.02
            self.agent.feed_audio_packet(packet, round(self.now * 50), self.now)
            await asyncio.sleep(0)
        assert self.agent.native_vad is not None
        await self.agent.native_vad.events.join()


class _RecordingClient(Client):
    def __init__(self, outcome: str = "success") -> None:
        super().__init__(outcome)
        self.all_events: list[dict] = []

    async def send(self, raw: str) -> None:
        self.all_events.append(json.loads(raw))
        msg = self.all_events[-1]
        d = msg["data"]
        if msg["type"] == "live.state":
            self.states.append(d)
        if msg["type"] == "live.transcript":
            self.answers.append(d["text"])
        if msg["type"] != "computer.commands":
            return
        for item in d["cmds"]:
            self.commands.append(item["line"])
            self.sent.set()
            if self.outcome == "takeover":
                return
            if self.outcome == "missing":
                self.session.resolve(item["cmd_id"], None)
                return
            failed = self.outcome == "refused"
            result = {"cmd_id": item["cmd_id"], "ok": not failed}
            if failed:
                result["error"] = "stale_target"
            await self.session.receive(json.dumps({"type": "computer.command.results", "data": {"results": [result]}}))
            if self.outcome in {"success", "refused"}:
                next_seq = max(self.session.ring.seq + 1, len(self.commands) + 1)
                asyncio.get_running_loop().call_soon(self.frame, next_seq)


@asynccontextmanager
async def _native_live(
    monkeypatch,
    peers: list[_NativeVadPeer],
    *,
    lock=None,
    client=None,
    vad_type: str = "semantic_vad_ec",
    unstarted_silence_ms: int = 3500,
    frame_sync_interval_s: float = 0.0,
    hot_tail_s: float = 30.0,
):
    dial = AsyncMock(side_effect=peers)
    monkeypatch.setattr(qwen_realtime, "ws_connect", dial)
    # Fail loudly if local SenseVoice is ever touched in native VAD mode.
    monkeypatch.setattr(
        local_speech,
        "LocalTranscription",
        lambda *a, **kw: (_ for _ in ()).throw(AssertionError("local SenseVoice must not run in native VAD mode")),
    )
    client = client or _RecordingClient("success")
    mic_holder: list[_MicFeeder | None] = [None]
    gate = AudioGate(
        SileroDetector(probability=lambda pcm: 1.0 if any(pcm) else 0.0),
        clock=lambda: mic_holder[0].now if mic_holder[0] else 0.0,
    )
    adapter = QwenRealtimeAdapter("offline", max_hot_ws_turns=4)
    agent = client.session.live = QwenDirectLiveAgent(
        client.session,
        adapter=adapter,
        db_path=":memory:",
        audio_gate=gate,
        speaker_lock=lock,
        stream_audio_live=True,
        heartbeat_s=0.1,
        native_vad=vad_type,
    )
    assert agent.duplex is None
    assert isinstance(agent.native_vad, QwenNativeVadDuplex)
    agent.native_vad.unstarted_silence_ms = unstarted_silence_ms
    agent.native_vad.frame_sync_interval_s = frame_sync_interval_s
    agent.native_vad.hot_tail_s = hot_tail_s
    mic = _MicFeeder(agent)
    mic_holder[0] = mic
    await agent.start()
    client.frame(1)
    try:
        async with asyncio.timeout(20):
            yield agent, client, mic, dial
    finally:
        await agent.close()


def test_normalize_native_vad_values():
    assert normalize_native_vad(None) is None
    assert normalize_native_vad(False) is None
    assert normalize_native_vad("0") is None
    assert normalize_native_vad("manual") is None
    assert normalize_native_vad("off") is None
    assert normalize_native_vad(True) == "semantic_vad_ec"
    assert normalize_native_vad("1") == "semantic_vad_ec"
    assert normalize_native_vad("semantic_vad_ec") == "semantic_vad_ec"
    assert normalize_native_vad("semantic_vad") == "semantic_vad"
    assert normalize_native_vad("server_vad") == "server_vad"


def test_quiet_room_zero_dial_and_zero_upload(monkeypatch):
    async def run():
        peer = _NativeVadPeer()
        async with _native_live(monkeypatch, [peer]) as (agent, client, mic, dial):
            await mic.feed(200, SILENCE)
            # Short 4-frame burst (< 100 ms onset requirement) must not open gate or dial.
            await mic.feed(4, VOICE)
            await mic.feed(20, SILENCE)
            assert not dial.called
            assert not peer.sent
            assert agent.stats["turns"] == 0
            assert not client.commands

    asyncio.run(run())


def test_native_semantic_vad_ec_frame_sync_long_pause_and_zero_user_echo(monkeypatch):
    async def run():
        # Wait for 1.2s of silence (60 x 20ms = 38,400 bytes) before server semantic_vad_ec closes,
        # proving local FireRedVAD does NOT truncate mid-sentence pauses at 600 ms.
        peer = _NativeVadPeer(
            vad_replies=[
                {
                    "reply": "click 500 500\ndone 已点击\n",
                    "transcript": "帮我点一下中间那个按钮",
                    "trigger_on_silence_bytes": 38_400,
                }
            ],
            vad_trigger_audio_bytes=3200,
        )
        async with _native_live(monkeypatch, [peer], frame_sync_interval_s=0.0) as (agent, client, mic, dial):
            # Speak 200 ms -> gate opens, WS dials with semantic_vad_ec, sends audio then frame 1.
            await mic.feed(10, VOICE)
            await _until(lambda: any(e["type"] == "input_image_buffer.append" for e in peer.sent))
            assert dial.call_count == 1

            # Verify session.update negotiated semantic_vad_ec + internal qwen3-asr-flash-realtime.
            updates = [e["session"] for e in peer.sent if e["type"] == "session.update"]
            assert updates[0]["modalities"] == ["text"]
            assert updates[0]["turn_detection"] == {"type": "semantic_vad_ec"}
            assert updates[0]["input_audio_transcription"] == {"model": "qwen3-asr-flash-realtime"}

            # Verify first audio append came strictly BEFORE first image append (DashScope rule).
            first_audio_idx = next(i for i, e in enumerate(peer.sent) if e["type"] == "input_audio_buffer.append")
            first_image_idx = next(i for i, e in enumerate(peer.sent) if e["type"] == "input_image_buffer.append")
            assert first_audio_idx < first_image_idx

            # Mid-sentence 800 ms pause (40 silent frames) + screen changes to frame 2 -> must NOT cut off!
            await mic.feed(40, SILENCE)
            client.frame(2)
            await _until(lambda: sum(1 for e in peer.sent if e["type"] == "input_image_buffer.append") >= 2)
            assert not client.commands

            # Continue speaking, then pause long enough for server semantic_vad_ec to emit speech_stopped.
            await mic.feed(10, VOICE)
            await mic.feed(70, SILENCE)
            await _until(lambda: agent.turn is not None and agent.turn.done())

            # Verify single-step native VAD turn completed cleanly without any manual commit/create.
            assert client.commands == ["click 320 200"]
            # ADR 0002: native user transcription is internal only; never echoed as live.transcript(role=user).
            user_transcripts = [
                e
                for e in client.all_events
                if e.get("type") == "live.transcript" and e.get("data", {}).get("role") == "user"
            ]
            assert not user_transcripts
            # Turn 0 itself never sent manual input_audio_buffer.commit before speech_stopped.
            first_vad_turn_end = next(
                i
                for i, e in enumerate(peer.sent)
                if e["type"] == "session.update" and e["session"]["turn_detection"] is None
            )
            assert not any(
                e["type"] in ("input_audio_buffer.commit", "response.create") for e in peer.sent[:first_vad_turn_end]
            )

    asyncio.run(run())


def test_multistep_switches_between_semantic_vad_ec_and_manual_on_same_ws(monkeypatch):
    async def run():
        peer = _NativeVadPeer(
            vad_replies=[
                {"reply": "click 500 500\n", "transcript": "先点这里再继续"},
                {"reply": "ask 还要做别的吗\n", "transcript": "看看结果"},
            ],
            manual_replies=["done 两步已完成\n"],
            vad_trigger_audio_bytes=3200,
        )
        async with _native_live(monkeypatch, [peer]) as (agent, client, mic, dial):
            # Utterance 1: Step 0 (semantic_vad_ec) clicks, Step 1 (manual visual follow-up) finishes.
            await mic.feed(12, VOICE)
            await _until(lambda: agent.turn is not None and agent.turn.done() and agent.stats["steps"] >= 2)
            assert dial.call_count == 1
            assert client.commands == ["click 320 200"]

            updates = [e["session"]["turn_detection"] for e in peer.sent if e["type"] == "session.update"]
            # Handshake -> semantic_vad_ec; Step 1 visual follow-up -> None (manual).
            assert updates == [{"type": "semantic_vad_ec"}, None]

            # Utterance 2 on the SAME warm socket switches back to semantic_vad_ec!
            await mic.feed(12, VOICE)
            await _until(lambda: agent.stats["turns"] >= 2 and agent.turn is not None and agent.turn.done())
            assert dial.call_count == 1
            updates = [e["session"]["turn_detection"] for e in peer.sent if e["type"] == "session.update"]
            assert updates == [{"type": "semantic_vad_ec"}, None, {"type": "semantic_vad_ec"}]

    asyncio.run(run())


def test_handshake_fallback_ladder_when_semantic_vad_ec_unsupported(monkeypatch):
    async def run():
        peer = _NativeVadPeer(
            vad_replies=[{"reply": "done 降级成功\n"}],
            reject_vads={"semantic_vad_ec", "semantic_vad"},
            reject_transcription=True,
            vad_trigger_audio_bytes=3200,
        )
        async with _native_live(monkeypatch, [peer]) as (agent, client, mic, dial):
            await mic.feed(12, VOICE)
            await _until(lambda: agent.turn is not None and agent.turn.done())
            assert dial.call_count == 1
            assert agent.adapter.active_vad_type == "server_vad"
            updates = [e["session"] for e in peer.sent if e["type"] == "session.update"]
            assert updates[-1]["turn_detection"]["type"] == "server_vad"
            assert "input_audio_transcription" not in updates[-1]

    asyncio.run(run())


def test_noise_filtered_by_semantic_vad_ec_clears_buffer_and_idle_disconnects(monkeypatch):
    async def run():
        peer = _NativeVadPeer(ignore_vad_audio=True)
        async with _native_live(
            monkeypatch,
            [peer],
            unstarted_silence_ms=600,
            hot_tail_s=5.0,
        ) as (agent, client, mic, dial):
            # Speed up idle expiry for unit test after clamping in constructor.
            agent.native_vad.hot_tail_s = 0.05
            await mic.feed(8, VOICE)
            await _until(lambda: any(e["type"] == "input_audio_buffer.append" for e in peer.sent))
            # 35 silent frames = 700 ms > 600 ms unstarted_silence_ms -> clear buffer & close local gate.
            await mic.feed(35, SILENCE)
            await _until(lambda: any(e["type"] == "input_audio_buffer.clear" for e in peer.sent))
            assert agent.native_vad.gate.state == "closed"
            assert agent.stats["turns"] == 0
            assert not client.commands
            # Warm WS disconnects after idle tail.
            await _until(lambda: peer.closed >= 1)

    asyncio.run(run())


def test_speaker_lock_blocks_non_owner_zero_upload_and_accepts_owner(monkeypatch):
    async def run():
        current_vec = [OTHER]
        lock = make_lock(lambda _: current_vec[0], upload_policy="strict_zero_upload")
        peer = _NativeVadPeer(vad_replies=[{"reply": "click 500 500\ndone 机主指令\n"}], vad_trigger_audio_bytes=3200)
        async with _native_live(monkeypatch, [peer], lock=lock) as (agent, client, mic, dial):
            # Non-owner speaks 1.2s -> rejected locally with ZERO WS dial and ZERO upload.
            await mic.feed(60, VOICE)
            await mic.feed(10, SILENCE)
            assert not dial.called
            assert not peer.sent
            assert not client.commands

            # Owner speaks 1.2s -> verified, dials WS, uploads, executes click.
            current_vec[0] = OWNER
            await mic.feed(60, VOICE)
            await _until(lambda: agent.turn is not None and agent.turn.done())
            assert dial.call_count == 1
            assert client.commands == ["click 320 200"]

    asyncio.run(run())


def test_barge_in_while_busy_interrupts_in_flight_step_and_steers(monkeypatch):
    async def run():
        hold_step1 = asyncio.Event()
        peer1 = _NativeVadPeer(
            vad_replies=[{"reply": "click 500 500\n"}],
            manual_replies=["click 900 900\n"],
            hold_manual_event=hold_step1,
            vad_trigger_audio_bytes=3200,
        )
        peer2 = _NativeVadPeer(
            vad_replies=[{"reply": "done 已按新指令停止\n"}],
            vad_trigger_audio_bytes=3200,
        )
        async with _native_live(monkeypatch, [peer1, peer2]) as (agent, client, mic, dial):
            # Start Turn 1 -> Step 0 clicks, then stalls in Step 1 waiting on hold_step1.
            await mic.feed(12, VOICE)
            await _until(lambda: any(e["type"] == "response.create" for e in peer1.sent))
            assert client.commands == ["click 320 200"]
            assert agent._busy is True

            # User barges in while Step 1 is in-flight!
            await mic.feed(12, VOICE)
            await _until(lambda: agent.stats["turns"] >= 2 and not agent._busy)

            # Step 1's stale `click 900 900` never executed, and barge-in turn ran cleanly.
            assert client.commands == ["click 320 200"]
            assert agent.stats["barge_ins"] >= 1
            all_created_texts = [
                c.get("text", "")
                for p in (peer1, peer2)
                for e in p.sent
                if e["type"] == "conversation.item.create"
                for c in (e.get("item") or {}).get("content") or ()
            ]
            assert any("VOICE BARGE-IN" in t for t in all_created_texts)

    asyncio.run(run())


def test_pending_confirm_isolates_pixels_in_native_vad(monkeypatch):
    async def run():
        from freefall.live.qwen_direct import _PendingConfirm
        from freefall.stardive.dsl import ActionCommand

        peer = _NativeVadPeer(vad_replies=[{"reply": "confirm_deny\n"}], vad_trigger_audio_bytes=3200)
        async with _native_live(monkeypatch, [peer]) as (agent, client, mic, dial):
            agent._pending_confirm = _PendingConfirm(
                token="tok-1",
                summary="点击删除按钮",
                cmd=ActionCommand(verb="click", args={"x": 500, "y": 500}, raw="click 500 500"),
                line="click 320 200",
                mode="drive",
                sensitive_intent=True,
                goal_text="删除",
                created_at=0.0,
            )
            await mic.feed(12, VOICE)
            await _until(lambda: agent.turn is not None and agent.turn.done())

            # Strictly zero screen frames sent while confirmation was pending.
            assert not any(e["type"] == "input_image_buffer.append" for e in peer.sent)
            assert agent._pending_confirm is None
            assert not client.commands

    asyncio.run(run())


def test_session_macos_enables_native_vad_by_default_and_env_override(monkeypatch, tmp_path):
    async def run():
        s = Client("success").session
        s.owner = True
        s.platform = "macos"
        s.capabilities.add("seed.direct")
        s.cfg.data_dir = str(tmp_path)
        monkeypatch.setattr(Config, "api_key", lambda *args: "offline")

        monkeypatch.delenv("STARDIVE_NATIVE_VAD", raising=False)
        await s.live_start("qwen-direct:qwen3.8-omni-flash-realtime")
        try:
            assert isinstance(s.live.native_vad, QwenNativeVadDuplex)
            assert s.live.native_vad.vad_type == "semantic_vad_ec"
            assert s.live.duplex is None
        finally:
            await s.live_stop()

        monkeypatch.setenv("STARDIVE_NATIVE_VAD", "0")
        await s.live_start("qwen-direct:qwen3.8-omni-flash-realtime")
        try:
            assert s.live.native_vad is None
            assert s.live.duplex is not None
        finally:
            await s.live_stop()

    asyncio.run(run())
