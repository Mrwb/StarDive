"""Event-driven post-action verification lifecycle regressions.

Covers:
1. Quiet post-action frames must not chop the observation window so short that a
   real UI repaint is missed.
2. Multi-frame UI transitions settle onto the completed frame before handing off
   to the model.
3. Confirmed (`confirm_token`) actions are not truncated by early quiet frames.
4. Slow app launches (`open`, > 1.5s) wait dynamically instead of prematurely
   emitting `effect_unknown` ("无法核实上一步是否生效").
5. Planner `_verify_done` and Dispatch `control_step` recheck a newer completed
   frame arriving during verification before declaring `unverified`.
"""

import asyncio
import time

import brain_host
from freefall.brain import Brain, BrainConfig
from freefall.capture.ring import FrameRing
from freefall.clock import SessionClock
from freefall.decide.base import Answer
from freefall.decide.fake import FakeDecider
from freefall.live.qwen_direct import QwenDirectLiveAgent
from freefall.providers.fake import FakeProvider
from freefall.safety.gate import SafetyGate
from freefall.safety.killswitch import KillSwitch
from freefall.stardive.dsl import parse_dsl_line
from freefall.types import DisplayGeometry, Frame
from test_stardive_gate_convergence import _FakeMacWS, _ScriptedAdapter, _jpeg, _make_mac_session, _push_frame

DISPLAY = DisplayGeometry(1, 0, 0, 1512, 982, 2.0)


def test_quiet_frame_does_not_truncate_late_ui_change_into_stale_frame(monkeypatch):
    """An unchanged quiet frame at +50ms must not chop the wait to +230ms and miss a +340ms UI repaint."""
    brain_host.as_brain_host(monkeypatch, "macos")
    base = _jpeg(640, 400, (240, 240, 240))
    done_view = _jpeg(640, 400, (40, 120, 220))

    async def run():
        loop = asyncio.get_running_loop()

        def on_command(ws, session, cmd):
            at = session.clock.now()
            session.resolve(cmd["cmd_id"], {"ok": True, "at": at, "observed": {"via": "hid-events"}})
            # Client sends an unchanged liveness frame at +50ms; actual UI completes at +340ms.
            loop.call_later(0.05, lambda: _push_frame(session, 2, 640, 400, base, ts=at + 0.05))
            loop.call_later(0.34, lambda: _push_frame(session, 3, 640, 400, done_view, ts=at + 0.34))

        holder = []
        ws = _FakeMacWS(holder, on_command=on_command)
        session = _make_mac_session(ws)
        holder.append(session)
        agent = session.live = QwenDirectLiveAgent(session, adapter=_ScriptedAdapter([]), heartbeat_s=1.5)
        evidence = []
        monkeypatch.setattr(agent, "_trace", lambda kind, **data: evidence.append(data.get("evidence_seq")))
        try:
            raw = _push_frame(session, 1, 640, 400, base)
            result = await agent._dispatch_dsl(parse_dsl_line("click 500 500"), raw, time.monotonic())
            assert result == ("dispatched_check_new_frame", "observe")
            assert evidence[-1] == 3
        finally:
            await agent.close()

    asyncio.run(run())


def test_multi_frame_transition_settles_to_completed_screenshot(monkeypatch):
    """When an action triggers an intermediate paint followed immediately by the final view, settle onto the final view."""
    brain_host.as_brain_host(monkeypatch, "macos")
    base = _jpeg(640, 400, (240, 240, 240))
    intermediate = _jpeg(640, 400, (160, 160, 160))
    completed = _jpeg(640, 400, (30, 180, 90))

    async def run():
        loop = asyncio.get_running_loop()

        def on_command(ws, session, cmd):
            at = session.clock.now()
            session.resolve(cmd["cmd_id"], {"ok": True, "at": at, "observed": {"via": "hid-events"}})
            # Intermediate hover/transition frame at +40ms, completed page at +75ms.
            loop.call_later(0.04, lambda: _push_frame(session, 2, 640, 400, intermediate, ts=at + 0.04))
            loop.call_later(0.075, lambda: _push_frame(session, 3, 640, 400, completed, ts=at + 0.075))

        holder = []
        ws = _FakeMacWS(holder, on_command=on_command)
        session = _make_mac_session(ws)
        holder.append(session)
        agent = session.live = QwenDirectLiveAgent(session, adapter=_ScriptedAdapter([]), heartbeat_s=1.5)
        evidence = []
        monkeypatch.setattr(agent, "_trace", lambda kind, **data: evidence.append(data.get("evidence_seq")))
        try:
            raw = _push_frame(session, 1, 640, 400, base)
            result = await agent._dispatch_dsl(parse_dsl_line("click 500 500"), raw, time.monotonic())
            assert result == ("dispatched_check_new_frame", "observe")
            assert evidence[-1] == 3
        finally:
            await agent.close()

    asyncio.run(run())


def test_confirm_token_action_not_truncated_by_early_quiet_frame(monkeypatch):
    """A user-confirmed action must not let an early quiet frame cut off its post-action observation."""
    brain_host.as_brain_host(monkeypatch, "macos")
    base = _jpeg(640, 400, (240, 240, 240))
    sent_view = _jpeg(640, 400, (50, 90, 180))

    async def run():
        loop = asyncio.get_running_loop()

        def on_command(ws, session, cmd):
            at = session.clock.now()
            session.resolve(cmd["cmd_id"], {"ok": True, "at": at, "observed": {"via": "hid-events"}})
            loop.call_later(0.05, lambda: _push_frame(session, 2, 640, 400, base, ts=at + 0.05))
            loop.call_later(0.65, lambda: _push_frame(session, 3, 640, 400, sent_view, ts=at + 0.65))

        holder = []
        ws = _FakeMacWS(holder, on_command=on_command)
        session = _make_mac_session(ws)
        holder.append(session)
        agent = session.live = QwenDirectLiveAgent(session, adapter=_ScriptedAdapter([]), heartbeat_s=1.5)
        evidence = []
        monkeypatch.setattr(agent, "_trace", lambda kind, **data: evidence.append(data.get("evidence_seq")))
        try:
            raw = _push_frame(session, 1, 640, 400, base)
            result = await agent._dispatch_dsl(
                parse_dsl_line("click 500 500"), raw, time.monotonic(), confirm_token="a" * 64
            )
            assert result == ("dispatched_check_new_frame", "observe")
            assert evidence[-1] == 3
        finally:
            await agent.close()

    asyncio.run(run())


def test_open_app_slow_launch_over_1_5s_does_not_falsely_emit_effect_unknown(monkeypatch):
    """macOS `open` taking 1.75s (> 1.5s heartbeat_s) must wait dynamically rather than prematurely failing effect_unknown."""
    brain_host.as_brain_host(monkeypatch, "macos")
    desktop = _jpeg(640, 400, (240, 240, 240))
    safari = _jpeg(640, 400, (40, 100, 220))

    async def run():
        loop = asyncio.get_running_loop()

        def on_command(ws, session, cmd):
            at = session.clock.now()
            observed = {"via": "workspace", "open": "app", "opened_app": "Safari", "opened_bundle": "com.apple.Safari"}
            session.resolve(cmd["cmd_id"], {"ok": True, "at": at, "observed": observed})
            loop.call_later(0.15, lambda: _push_frame(session, 2, 640, 400, desktop, ts=at + 0.15))
            loop.call_later(
                1.70, lambda: session.state.update(frontmost_app="Safari", frontmost_bundle="com.apple.Safari")
            )
            loop.call_later(1.75, lambda: _push_frame(session, 3, 640, 400, safari, ts=at + 1.75))

        holder = []
        ws = _FakeMacWS(holder, on_command=on_command)
        session = _make_mac_session(ws)
        session.state.update(frontmost_app="Finder", frontmost_bundle="com.apple.finder")
        holder.append(session)
        agent = session.live = QwenDirectLiveAgent(session, adapter=_ScriptedAdapter([]), heartbeat_s=1.5)
        evidence = []
        monkeypatch.setattr(agent, "_trace", lambda kind, **data: evidence.append(data.get("evidence_seq")))
        try:
            raw = _push_frame(session, 1, 640, 400, desktop)
            result = await agent._dispatch_dsl(parse_dsl_line("open Safari"), raw, time.monotonic())
            assert result == ("dispatched_check_new_frame", "observe")
            assert evidence[-1] == 3
            assert agent.stats["last_error"] == ""
        finally:
            await agent.close()

    asyncio.run(run())


def test_brain_verify_done_rechecks_completed_frame_arriving_during_verification():
    """If the completed screenshot arrives while step_done is judging an intermediate frame, recheck it instead of popping unverified."""
    from freefall.act.executor import Executor
    from freefall.act.quartz import RecordingBackend

    clock = SessionClock()
    ring = FrameRing()
    before_jpeg = b"\xff\xd8before"
    mid_jpeg = b"\xff\xd8intermediate"
    done_jpeg = b"\xff\xd8completed"
    ring.push(Frame(before_jpeg, 1280, 831, clock.now(), display=DISPLAY))

    class LateFrameDecider(FakeDecider):
        async def decide(self, questions, *, text="", images=None):
            if questions and questions[0].name == "step_done":
                img = images[0] if images else None
                if img is not None and img.jpeg == mid_jpeg:
                    # Completed screenshot lands while the verifier is still evaluating the intermediate frame.
                    ring.push(Frame(done_jpeg, 1280, 831, clock.now() + 0.05, display=DISPLAY, changed=True))
                    return [Answer("step_done", "predicate", probability=0.10, latency_ms=1.0, backend="fake")]
                if img is not None and img.jpeg == done_jpeg:
                    return [Answer("step_done", "predicate", probability=0.96, latency_ms=1.0, backend="fake")]
            return await super().decide(questions, text=text, images=images)

    backend = RecordingBackend()
    ks = KillSwitch()
    orig_post = backend.post

    def post_with_mid_frame(event):
        orig_post(event)
        if event.kind == "mouse_up":
            ring.push(Frame(mid_jpeg, 1280, 831, clock.now() + 0.01, display=DISPLAY, changed=True))

    backend.post = post_with_mid_frame
    brain = Brain(
        provider=FakeProvider(script=['click 100 100\ndone "opened"\n'], chunk=64, delay_s=0.0),
        decider=LateFrameDecider({"risk": 0.0}),
        ring=ring,
        executor=Executor(backend, clock, ks),
        gate=SafetyGate(FakeDecider({"risk": 0.0})),
        clock=clock,
        killswitch=ks,
        config=BrainConfig(max_turns=1, app_response_timeout_s=0.05, early_done_threshold=None),
        printer=lambda _msg: None,
    )
    result = asyncio.run(brain.run("Open target"))
    assert result.status == "done", (
        f"Expected done after rechecking completed frame, got {result.status}: {result.error}"
    )
    assert result.verified_p is not None and result.verified_p >= 0.9


def test_brain_early_done_rechecks_completed_frame_arriving_during_check():
    """If a newer completed screenshot arrives while `_early_done` is judging an intermediate frame, recheck it once."""
    from freefall.act.executor import Executor
    from freefall.act.quartz import RecordingBackend

    clock = SessionClock()
    ring = FrameRing()
    mid_jpeg = b"\xff\xd8intermediate_early"
    done_jpeg = b"\xff\xd8completed_early"
    ring.push(Frame(mid_jpeg, 1280, 831, clock.now(), display=DISPLAY, changed=True))

    class LateEarlyDecider(FakeDecider):
        async def decide(self, questions, *, text="", images=None):
            if questions and questions[0].name == "step_done":
                img = images[0] if images else None
                if img is not None and img.jpeg == mid_jpeg:
                    ring.push(Frame(done_jpeg, 1280, 831, clock.now() + 0.05, display=DISPLAY, changed=True))
                    return [Answer("step_done", "predicate", probability=0.15, latency_ms=1.0, backend="fake")]
                if img is not None and img.jpeg == done_jpeg:
                    return [Answer("step_done", "predicate", probability=0.95, latency_ms=1.0, backend="fake")]
            return await super().decide(questions, text=text, images=images)

    ks = KillSwitch()
    brain = Brain(
        provider=FakeProvider(script=[]),
        decider=LateEarlyDecider({"risk": 0.0}),
        ring=ring,
        executor=Executor(RecordingBackend(), clock, ks),
        gate=SafetyGate(FakeDecider({"risk": 0.0})),
        clock=clock,
        killswitch=ks,
        config=BrainConfig(max_turns=1, early_done_threshold=0.8),
        printer=lambda _msg: None,
    )
    brain.task = "Open target"
    score = asyncio.run(brain._early_done())
    assert score is not None and score >= 0.9, f"Expected rechecked early_done >= 0.9, got {score}"
