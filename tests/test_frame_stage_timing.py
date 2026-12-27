"""Offline tests for frame-anchored single-clock-domain stage timing traces."""

from __future__ import annotations

import asyncio
import io
import json
import math
from typing import AsyncIterator

from PIL import Image

from freefall.agent_trace import MAX_LINE_LEN, format_agent_trace, sanitize_agent_trace_line
from freefall.config import Config
from freefall.live.qwen_direct import QwenDirectLiveAgent
from freefall.server.session import HEADER, Session
from freefall.stardive.action_barrier import StepDispatchClock, compute_step_stage_timing
from freefall.stardive.adapters.base import ModelSessionAdapter, TurnTelemetry
from freefall.types import Frame


def _jpeg(w: int = 1280, h: int = 800, color=(210, 210, 210)) -> bytes:
    buf = io.BytesIO()
    Image.new("RGB", (w, h), color).save(buf, format="JPEG", quality=80)
    return buf.getvalue()


def test_compute_step_stage_timing_keeps_clock_domains_separate():
    # Client clock is near 1000s while gateway session clock is near 5s and monotonic clock is near 500s.
    frame = Frame(
        seq=42,
        t=5.100,
        width=1280,
        height=800,
        jpeg=b"x",
        meta={"captured": 1000.000, "client_ts": 1000.018, "meta_received": True},
    )
    dispatch = StepDispatchClock()
    dispatch.record(dispatch_t=5.320, ack_t=5.355, client_at=1000.312)
    # Subsequent actions in the same step must not overwrite first-action timestamps.
    dispatch.record(dispatch_t=5.900, ack_t=5.999, client_at=1000.999)

    timing = compute_step_stage_timing(
        frame=frame,
        step_session_t=5.125,
        step_t0=500.000,
        model_submit_t=500.012,
        first_tok_t=500.162,
        first_ready_t=500.205,
        step_end_t=500.290,
        dispatch=dispatch,
        adapter_ttft_ms=999.0,
    )
    assert timing.to_trace_fields() == {
        "fseq": 42,
        "cap_send_ms": 18,
        "frame_age_ms": 25,
        "prep_ms": 12,
        "ttft_ms": 150,
        "tok_ready_ms": 43,
        "disp_ack_ms": 35,
        "send_inj_ms": 294,
        "cap_inj_ms": 312,
        "dur_ms": 290,
    }


def test_compute_step_stage_timing_fails_closed_on_invalid_or_inverted_stamps():
    frame = Frame(
        seq=7,
        t=10.0,
        width=640,
        height=400,
        jpeg=b"x",
        meta={"captured": 50.0, "client_ts": 49.5},  # inverted client clock
    )
    dispatch = StepDispatchClock()
    dispatch.record(dispatch_t=10.5, ack_t=10.4, client_at=math.nan)

    timing = compute_step_stage_timing(
        frame=frame,
        step_session_t=9.9,  # inverted gateway session clock
        step_t0=100.0,
        model_submit_t=100.010,
        first_tok_t=None,
        first_ready_t=100.050,
        step_end_t=100.080,
        dispatch=dispatch,
        adapter_ttft_ms=22.6,
    )
    fields = timing.to_trace_fields()
    assert fields == {
        "fseq": 7,
        "prep_ms": 10,
        "ttft_ms": 23,
        "dur_ms": 80,
    }
    assert "cap_send_ms" not in fields
    assert "frame_age_ms" not in fields
    assert "tok_ready_ms" not in fields
    assert "disp_ack_ms" not in fields
    assert "send_inj_ms" not in fields
    assert "cap_inj_ms" not in fields


def test_agent_trace_timing_event_allowlist_and_line_budget():
    line = format_agent_trace(
        ts="2026-12-28T03:20:00Z",
        agent="stardive",
        sid="a1b2c3d4",
        turn=12,
        step=34,
        idx=3,
        ev="timing",
        **{"in": "voice"},
        mode="drive",
        fseq=9999,
        cap_send_ms=14,
        frame_age_ms=22,
        prep_ms=9,
        ttft_ms=180,
        tok_ready_ms=35,
        disp_ack_ms=28,
        send_inj_ms=290,
        cap_inj_ms=304,
        dur_ms=260,
    )
    assert len(line) <= MAX_LINE_LEN
    assert "ev=timing" in line
    assert "fseq=9999" in line
    assert "cap_inj_ms=304" in line
    assert sanitize_agent_trace_line(line) == line

    for bad in (
        "agent.trace ts=2026-12-28T03:20:00Z agent=stardive ev=timing cap_inj_ms=-1",
        "agent.trace ts=2026-12-28T03:20:00Z agent=stardive ev=timing fseq=abc",
        "agent.trace ts=2026-12-28T03:20:00Z agent=stardive ev=timing extra_ms=10",
    ):
        assert sanitize_agent_trace_line(bad) is None, bad


class _TimingStubAdapter(ModelSessionAdapter):
    arch = "realtime_ws"
    model = "qwen3.8-omni-flash-realtime"
    name = "stub:timing"

    def __init__(self, replies: list[str]) -> None:
        super().__init__()
        self._replies = list(replies)

    async def stream_turn(
        self, *, context, frame, user_text, audio_pcm=None, audio_wav=None, cancel_event=None
    ) -> AsyncIterator[str]:
        txt = self._replies.pop(0) if self._replies else "done ok\n"
        self.last_telemetry = TurnTelemetry(
            model=self.model,
            arch=self.arch,
            audio_mode="text",
            ttft_ms=15.0,
            input_tokens=600,
            output_tokens=6,
            image_tokens=frame.tiles if frame else 0,
            raw_text=txt,
        )
        for ch in txt:
            yield ch


class _TimingFakeWS:
    def __init__(self, holder: list[Session | None], *, client_at: float) -> None:
        self._holder = holder
        self._client_at = client_at

    async def send(self, raw) -> None:
        msg = json.loads(raw) if isinstance(raw, str) else {}
        s = self._holder[0]
        if s is None or msg.get("type") != "computer.commands":
            return
        for item in (msg.get("data") or {}).get("cmds") or []:
            s.resolve(item["cmd_id"], {"ok": True, "at": self._client_at, "observed": {"via": "hid-events"}})
            seq = s.ring.seq + 1
            img = _jpeg(1280, 800, color=(40, 140, 220))
            post_t = self._client_at + 0.040

            async def _push_after(seq=seq, img=img, post_t=post_t):
                s.media(HEADER.pack(1, post_t, seq) + img)
                await s.receive(
                    json.dumps(
                        {
                            "type": "media.frame.meta",
                            "id": f"m_{seq}",
                            "session": s.id,
                            "ts": post_t,
                            "data": {
                                "seq": seq,
                                "width": 1280,
                                "height": 800,
                                "display": 1,
                                "scale": 2,
                                "captured": post_t - 0.010,
                            },
                        }
                    )
                )

            asyncio.get_running_loop().create_task(_push_after())


def test_qwen_direct_emits_frame_anchored_timing_trace_and_stats(capsys):
    async def _run():
        holder: list[Session | None] = [None]
        ws = _TimingFakeWS(holder, client_at=10.312)
        s = Session(Config(stt="none"), ws)
        holder[0] = s
        s.owner = True
        s.mode = "drive"
        s.modes.add("drive")
        s.capture_mode = "screen"

        adapter = _TimingStubAdapter(["click 500 500\n", "done clicked\n"])
        agent = QwenDirectLiveAgent(
            s,
            "raixis:qwen3.8-omni-flash-realtime",
            adapter=adapter,
            max_steps=4,
            heartbeat_s=0.15,
        )
        s.live = agent
        await agent.start()

        s.media(HEADER.pack(1, 10.020, 1) + _jpeg())
        await s.receive(
            json.dumps(
                {
                    "type": "media.frame.meta",
                    "id": "m_1",
                    "session": s.id,
                    "ts": 10.020,
                    "data": {
                        "seq": 1,
                        "width": 1280,
                        "height": 800,
                        "display": 1,
                        "scale": 2,
                        "captured": 10.000,
                    },
                }
            )
        )

        await agent._run_utterance(None, "click center", text_input=True)
        await agent.close()
        return agent

    agent = asyncio.run(_run())
    err = capsys.readouterr().err
    traces = [ln for ln in err.splitlines() if ln.startswith("agent.trace ")]
    timing_lines = [ln for ln in traces if "ev=timing" in ln]
    assert len(timing_lines) >= 2
    for ln in timing_lines:
        assert sanitize_agent_trace_line(ln) == ln

    first_line = timing_lines[0]
    assert "fseq=1" in first_line
    assert "cap_send_ms=20" in first_line
    assert "send_inj_ms=292" in first_line
    assert "cap_inj_ms=312" in first_line
    assert "disp_ack_ms=" in first_line
    assert "tok_ready_ms=" in first_line
    assert "prep_ms=" in first_line
    assert "frame_age_ms=" in first_line

    records = list(agent.stats["stage_timings"])
    assert len(records) >= 2
    assert records[0]["fseq"] == 1
    assert records[0]["cap_send_ms"] == 20
    assert records[0]["cap_inj_ms"] == 312
    assert records[0]["send_inj_ms"] == 292
    assert "disp_ack_ms" in records[0]
