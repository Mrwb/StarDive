"""A late screenshot cannot verify typing or justify sending the text again."""

import asyncio

import pytest

from freefall.decide.fake import FakeDecider
from freefall.types import Frame
from test_brain import DISPLAY, make


def run_typing(captured, *, next_turn=False, timed=True, verify=True, last=False):
    plan = ['type "draft"\n', 'type "duplicate"\ndone "ok"\n'] if next_turn else 'type "draft"\ndone "ok"\n'
    judge = FakeDecider({"risk": 0, "step_done": 0.99, "needs_replan": 0})
    brain, provider, _, _ = make(
        plan, decider=judge, max_turns=1 if last else 2, early_done_threshold=0.8 if last else None, verify_done=verify
    )
    if timed:
        brain.ring.newest().meta.update(captured=10.0, meta_received=True)
    if captured == "missing pair":
        brain.ring.push(Frame(b"middle", 1280, 831, brain.clock.now(), display=DISPLAY))
        captured = None
    execute = brain.executor.execute
    typed = []

    async def acknowledge(cmd, frame):
        result = await execute(cmd, frame)
        if cmd.verb == "type":
            typed.append(cmd.raw)
            result.posted_client_t = 12.0
            if captured != "no frame":
                meta = {"meta_received": True}
                if captured is not None and captured != "evicted":
                    meta["captured"] = captured
                for _ in range(12 if captured == "evicted" else 1):
                    brain.ring.push(
                        Frame(
                            b"updated", frame.width, frame.height, brain.clock.now(), display=DISPLAY, meta=meta.copy()
                        )
                    )
        return result

    brain.executor.execute = acknowledge
    try:
        result = asyncio.run(brain.run("Fill the draft field"))
        checked = any("step_done" in call["questions"] for call in judge.calls)
        return result, typed, len(provider.calls), checked
    finally:
        brain.tasks.close()


@pytest.mark.parametrize("captured", [11.5, 12.0, "no frame", None, "evicted", "missing pair"])
@pytest.mark.parametrize("next_turn,last", [(False, False), (True, False), (True, True)])
def test_unseen_typing_is_not_verified_or_replayed(captured, next_turn, last):
    result, sent, calls, checked = run_typing(captured, next_turn=next_turn, last=last)
    assert result.status == "unverified" and result.verified_p is None
    assert "after" in result.error and "input" in result.error
    assert sent == ['type "draft"'] and calls == 1 and not checked


@pytest.mark.parametrize("captured,timed", [(12.000000001, True), (12.5, True), (None, False)])
def test_typing_still_verifies_on_fresh_frames_or_legacy_streams(captured, timed):
    result, sent, calls, checked = run_typing(captured, timed=timed)
    assert result.status == "done" and result.verified_p == 0.99
    assert sent == ['type "draft"'] and calls == 1 and checked


def test_typing_preserves_explicit_verification_opt_out():
    result, sent, calls, checked = run_typing(11.5, verify=False)
    assert result.status == "done" and result.verified_p is None
    assert sent == ['type "draft"'] and calls == 1 and not checked
