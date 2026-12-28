"""Offline verification for Windows foreground Drive single-point UIA receipts."""

from __future__ import annotations

import asyncio
import json
from types import SimpleNamespace

import pytest

from freefall.config import Config
from freefall.live.qwen_direct import QwenDirectLiveAgent
from freefall.server.dispatch import LiveStep
from freefall.server.session import HEADER, Session
from freefall.stardive.adapters.base import ModelSessionAdapter
from freefall.stardive.dsl import ActionCommand
from test_protocol_spec import DEFS, FakeWS, client_says, errors, jpeg


class _DummyAdapter(ModelSessionAdapter):
    arch = "realtime_ws"
    model = "qwen3.8-omni-flash-realtime"
    name = "stub:drive-uia-verify"

    async def stream_turn(self, **kwargs):
        yield "done ok\n"


def _make_windows_drive_session():
    ws = FakeWS()
    s = Session(Config(provider="fake:demo", decider="fake"), ws)
    s.owner = True
    s.owner_proof = "1" * 64
    return ws, s


@pytest.mark.parametrize(
    ("verb", "line", "observed", "expect_click", "expect_text", "expect_verified"),
    [
        ("click", "click 20 15", {"via": "hid-events", "drive_click": "uia_focus"}, "uia_focus", "", False),
        ("click", "click 20 15", {"via": "hid-events", "drive_click": "state_changed"}, "state_changed", "", False),
        ("click", "click 20 15", {"via": "hid-events", "drive_click": "window_changed"}, "window_changed", "", False),
        ("click", "click 20 15", {"via": "hid-events", "drive_click": "bogus"}, "", "", False),
        ("type", 'type "抖音"', {"via": "hid-events", "drive_text": "verified"}, "", "verified", True),
        ("type", 'type "抖音"', {"via": "hid-events", "drive_text": "mixed_old"}, "", "mixed_old", False),
        ("type", 'type "抖音"', {"via": "hid-events", "drive_text": "unchanged"}, "", "unchanged", False),
        ("type", 'type "抖音"', {"via": "hid-events", "drive_text": "partial"}, "", "partial", False),
        ("type", 'type "抖音"', {"via": "hid-events", "drive_text": "unreadable"}, "", "unreadable", False),
        ("type", 'type "抖音"', {"via": "hid-events", "drive_text": "bogus"}, "", "", False),
    ],
)
def test_wire_sink_parses_windows_drive_uia_evidence(
    verb, line, observed, expect_click, expect_text, expect_verified, monkeypatch
):
    from brain_host import as_brain_host

    as_brain_host(monkeypatch, "windows")

    async def run():
        ws, s = _make_windows_drive_session()
        create = DEFS["SessionCreate"]["examples"][0] | {
            "platform": "windows",
            "capabilities": ["draw"],
            "capture": "screen",
            "mode": "drive",
            "modes": ["drive"],
        }
        create.pop("target_app", None)
        sent = []
        await s.create(create)
        s.media(HEADER.pack(1, 0.5, 1) + jpeg())
        await client_says(
            s, "media.frame.meta", sent, seq=1, width=128, height=96, display=1, scale=1.0, changed_rect=[]
        )
        frame = s.ring.newest()
        assert frame is not None
        step = LiveStep(source=frame, mode="drive")

        async def do_act():
            await s.live_act([line], step=step)

        work = asyncio.create_task(do_act())
        try:
            async with asyncio.timeout(5):
                while not work.done():
                    get = asyncio.create_task(ws.queue.get())
                    await asyncio.wait((get, work), return_when=asyncio.FIRST_COMPLETED)
                    if not get.done():
                        get.cancel()
                        break
                    ev = get.result()
                    if ev["type"] == "computer.commands":
                        assert not errors(ev)
                        (item,) = ev["data"]["cmds"]
                        result = {"cmd_id": item["cmd_id"], "ok": True, "at": 0.55, "observed": observed}
                        if observed.get("drive_click") == "bogus" or observed.get("drive_text") == "bogus":
                            await s.receive(
                                json.dumps({"type": "computer.command.results", "data": {"results": [result]}})
                            )
                        else:
                            await client_says(s, "computer.command.results", sent, results=[result])
                await work
            assert step.acknowledged_at is not None
            assert step.drive_click_evidence == expect_click
            assert step.drive_text_evidence == expect_text
            assert step.text_verified is expect_verified
        finally:
            work.cancel()
            await s.close()

    asyncio.run(run())


def test_qwen_direct_prompt_warns_against_clicking_address_bar_after_ctrl_l():
    s = SimpleNamespace(platform="windows", capabilities=(), mode="drive")
    qd = QwenDirectLiveAgent.__new__(QwenDirectLiveAgent)
    qd.s = s
    qd._custom_system_prompt = None
    qd._can_open = lambda: True

    win_prompt = qd._effective_base_prompt()
    assert "key ctrl+l" in win_prompt
    assert "不要再去点击地址栏" in win_prompt
    assert "key ctrl+a" in win_prompt

    s.platform = "macos"
    mac_prompt = qd._effective_base_prompt()
    assert "key cmd+l" in mac_prompt
    assert "key cmd+a" in mac_prompt


@pytest.mark.parametrize(
    ("action", "setup_step", "expected_rcpt", "expected_control"),
    [
        (
            ActionCommand("type", {"text": "抖音"}, raw='type "抖音"'),
            {"drive_text_evidence": "verified", "text_verified": True},
            "field_value_verified",
            "observe",
        ),
        (
            ActionCommand("type", {"text": "抖音"}, raw='type "抖音"'),
            {"drive_text_evidence": "mixed_old", "text_verified": False},
            "drive_text_mixed_old",
            "observe",
        ),
        (
            ActionCommand("type", {"text": "抖音"}, raw='type "抖音"'),
            {"drive_text_evidence": "unchanged", "text_verified": False},
            "drive_text_unchanged",
            "observe",
        ),
        (
            ActionCommand("type", {"text": "抖音"}, raw='type "抖音"'),
            {"drive_text_evidence": "partial", "text_verified": False},
            "drive_text_partial",
            "observe",
        ),
        (
            ActionCommand("click", {"x": 500, "y": 80}, raw="click 500 80"),
            {"drive_click_evidence": "uia_focus"},
            "uia_click_verified",
            "observe",
        ),
        (
            ActionCommand("type", {"text": "抖音"}, raw='type "抖音"'),
            {"not_executed": True, "acknowledged_at": None, "error": "focus_unverified"},
            "focus_unverified_not_editable",
            "observe",
        ),
    ],
)
def test_qwen_direct_dispatch_handles_drive_uia_receipts(action, setup_step, expected_rcpt, expected_control):
    async def run():
        ws, s = _make_windows_drive_session()
        create = DEFS["SessionCreate"]["examples"][0] | {
            "platform": "windows",
            "capabilities": ["draw"],
            "capture": "screen",
            "mode": "drive",
            "modes": ["drive"],
        }
        create.pop("target_app", None)
        sent = []
        await s.create(create)
        s.media(HEADER.pack(1, 0.5, 1) + jpeg())
        await client_says(
            s, "media.frame.meta", sent, seq=1, width=128, height=96, display=1, scale=1.0, changed_rect=[]
        )
        raw_frame = s.ring.newest()
        assert raw_frame is not None

        qd = QwenDirectLiveAgent(
            s,
            adapter=_DummyAdapter(),
            heartbeat_s=0.08,
            enable_roi_guard=False,
        )

        async def fake_live_act(lines, *, step):
            step.sent = True
            if setup_step.get("not_executed"):
                step.not_executed = True
                step.acknowledged_at = None
                step.error = setup_step["error"]
                return
            step.acknowledged_at = s.clock.now()
            step.client_at = 0.55
            step.error = ""
            for k, v in setup_step.items():
                setattr(step, k, v)
            # Deliver one post-action frame (identical JPEG to verify local evidence works even without visual diff).
            s.media(HEADER.pack(1, 0.60, 2) + jpeg())
            await client_says(
                s,
                "media.frame.meta",
                sent,
                seq=2,
                width=128,
                height=96,
                display=1,
                scale=1.0,
                captured=0.60,
                changed_rect=[],
            )

        s.live_act = fake_live_act
        rcpt, ctrl = await qd._dispatch_dsl(action, raw_frame, 0.5)
        assert rcpt == expected_rcpt
        assert ctrl == expected_control
        await s.close()

    asyncio.run(run())
