"""TDD contract tests for de-platforming shared Python brain/server code (Step 3 + Step 5)."""

from __future__ import annotations

import asyncio
from contextlib import asynccontextmanager
from functools import partial
import json
from pathlib import Path
import time
import types
from types import SimpleNamespace
from unittest.mock import AsyncMock

import httpx
from PIL import Image
import pytest

import freefall.act.keys as act_keys
from freefall.commands import parse_line
from freefall.config import RAIXIS_STARDIVE, Config
from freefall.live.qwen_direct import QwenDirectLiveAgent, _failure_reply_message, dsl_to_stardive_line
from freefall.live.seed_trace import ERRORS, error_code
from freefall.providers import _http
from freefall.providers.ark import ArkProvider
from freefall.providers.base import ProviderError, StreamTiming, blip_delay
from freefall.providers.openai_compatible import OpenAICompatibleProvider
from freefall.safety.gate import TypedLine
from freefall.server.dispatch import WireGate, WireSink
from freefall.server.session import HEADER, Session
from freefall.stardive.dsl import ActionCommand, parse_dsl_line

ROOT = Path(__file__).resolve().parents[1]


def _jpeg_bytes(w: int = 640, h: int = 400, color: tuple[int, int, int] = (40, 80, 120)) -> bytes:
    import io

    buf = io.BytesIO()
    Image.new("RGB", (w, h), color).save(buf, format="JPEG", quality=85)
    return buf.getvalue()


def test_dead_windows_legacy_modules_and_branches_removed():
    """Step 3: windows_caption, _windows_desktop, ClickHistory, STARDIVE_WINDOWS_ASR, STARDIVE_PACE removed."""
    assert not (ROOT / "src" / "freefall" / "server" / "windows_caption.py").exists()
    assert not (ROOT / "tests" / "test_windows_caption.py").exists()
    assert not (ROOT / "tests" / "test_windows_click_history.py").exists()

    pkg_ps1 = (ROOT / "windows-ui" / "package.ps1").read_text(encoding="utf-8")
    assert "windows_caption" not in pkg_ps1

    dispatch_py = (ROOT / "src" / "freefall" / "server" / "dispatch.py").read_text(encoding="utf-8")
    for dead_token in (
        "windows_caption",
        "_windows_desktop",
        "ClickHistory",
        "click_history",
        "desktop_approval",
        "caption_points",
        "caption_click",
        "STARDIVE_PACE",
    ):
        assert dead_token not in dispatch_py, f"dead token {dead_token!r} remains in dispatch.py"

    session_py = (ROOT / "src" / "freefall" / "server" / "session.py").read_text(encoding="utf-8")
    for dead_token in ("ClickHistory", "click_history", "STARDIVE_WINDOWS_ASR"):
        assert dead_token not in session_py, f"dead token {dead_token!r} remains in session.py"


def test_wire_gate_windows_local_task_requires_owner_proof(monkeypatch):
    """Step 3.2: legacy `s.desktop` object without `owner_proof` no longer grants local approval policy."""
    import brain_host

    brain_host.as_brain_host(monkeypatch, "windows")
    decider = SimpleNamespace(name="structured:ark:test", decide=AsyncMock(return_value=[]))

    unverified_session = SimpleNamespace(
        owner=True,
        owner_proof=None,
        desktop=SimpleNamespace(),
        mode="drive",
        current=1,
        user_tasks={1},
        capabilities=set(),
        platform="windows",
        cfg=Config(),
        state={},
        held=set(),
        typed_line=TypedLine(),
        stopping=False,
        _closed=False,
    )
    gate_unverified = WireGate(unverified_session, decider)
    assert gate_unverified._windows_local_task() is False

    verified_session = SimpleNamespace(**{**unverified_session.__dict__, "owner_proof": "a" * 64, "desktop": None})
    gate_verified = WireGate(verified_session, decider)
    assert gate_verified._windows_local_task() is True


def test_no_stardive_pace_sleep_after_windows_mutating_command(monkeypatch):
    """R-TIME-08: STARDIVE_PACE env var must never add artificial post-write asyncio.sleep in WireSink."""
    import brain_host

    brain_host.as_brain_host(monkeypatch, "windows")
    monkeypatch.setenv("STARDIVE_PACE", "0")

    slept: list[float] = []
    real_sleep = asyncio.sleep

    async def spy_sleep(delay: float):
        slept.append(delay)
        await real_sleep(0)

    monkeypatch.setattr("freefall.server.dispatch.asyncio.sleep", spy_sleep)

    async def run():
        s = Session(Config(provider="fake", decider="fake"), ws=AsyncMock())
        try:
            s.platform = "windows"
            s.owner = True
            s.owner_proof = "a" * 64
            s.mode = "drive"
            s.modes = {"drive"}
            s.cmd_id = "c_1"
            s.request = AsyncMock(return_value={"ok": True, "observed": {"via": "hid-events"}})
            s.media(HEADER.pack(1, 1.0, 1) + _jpeg_bytes())
            frame = s.ring.newest()
            frame.meta.update(display=1, scale=1.0, meta_received=True)
            res = await WireSink(s).execute(parse_line("click 20 20"), frame)
            assert res.error is None
            assert slept == []
        finally:
            await s.close()

    asyncio.run(run())


def test_dsl_to_stardive_line_uses_session_platform_not_host_sys_platform(monkeypatch):
    """P3 / R-CMD-09: dsl_to_stardive_line normalizes delete/backspace by client platform, not host OS."""
    import sys as real_sys

    # 1. Host is macOS ("darwin"), client is Windows ("windows")
    monkeypatch.setattr(real_sys, "platform", "darwin")
    monkeypatch.setattr(act_keys, "sys", types.SimpleNamespace(platform="darwin"))
    assert (
        dsl_to_stardive_line(ActionCommand("key", {"combo": "delete"}), 1280, 800, platform="windows")
        == "press forwarddelete"
    )
    assert (
        dsl_to_stardive_line(ActionCommand("key", {"combo": "shift+delete"}), 1280, 800, platform="windows")
        == "press shift+forwarddelete"
    )
    assert (
        dsl_to_stardive_line(ActionCommand("key", {"combo": "backspace"}), 1280, 800, platform="windows")
        == "press backspace"
    )
    assert (
        dsl_to_stardive_line(ActionCommand("key", {"combo": "del"}), 1280, 800, platform="windows")
        == "press forwarddelete"
    )

    # 2. Host is Windows ("win32"), client is macOS ("macos")
    monkeypatch.setattr(real_sys, "platform", "win32")
    monkeypatch.setattr(act_keys, "sys", types.SimpleNamespace(platform="win32"))
    assert (
        dsl_to_stardive_line(ActionCommand("key", {"combo": "delete"}), 1280, 800, platform="macos") == "press delete"
    )
    assert (
        dsl_to_stardive_line(ActionCommand("key", {"combo": "shift+delete"}), 1280, 800, platform="macos")
        == "press shift+delete"
    )
    assert (
        dsl_to_stardive_line(ActionCommand("key", {"combo": "backspace"}), 1280, 800, platform="macos")
        == "press delete"
    )
    assert (
        dsl_to_stardive_line(ActionCommand("key", {"combo": "del"}), 1280, 800, platform="macos")
        == "press forwarddelete"
    )


def test_no_win32_ctypes_foreground_polling_and_wire_state_tracks_windows_open(monkeypatch):
    """P2: qwen_direct & seed_agent & windows_click have 0 Win32 GetForegroundWindow/user32 calls;
    Windows open verification and focus tracking rely exclusively on wire ax.query + client.state."""
    import brain_host

    brain_host.as_brain_host(monkeypatch, "windows")
    for rel in (
        "src/freefall/live/qwen_direct.py",
        "src/freefall/live/seed_agent.py",
        "src/freefall/server/windows_click.py",
    ):
        path = ROOT / rel
        if not path.exists():
            continue
        src = path.read_text(encoding="utf-8")
        for forbidden in ("GetForegroundWindow", "WinDLL", "windll", "WindowFromPhysicalPoint"):
            assert forbidden not in src, f"forbidden Win32 call {forbidden!r} found in {rel}"
    for rel in ("src/freefall/live/qwen_direct.py", "src/freefall/live/seed_agent.py"):
        assert "windows_click" not in (ROOT / rel).read_text(encoding="utf-8")

    async def run():
        sent_cmds: list[str] = []
        holder: list[Session] = []

        class FakeWS:
            request = None

            async def send(self, raw: str) -> None:
                msg = json.loads(raw)
                s = holder[0]
                if msg["type"] == "ax.query":
                    await s.receive(
                        json.dumps(
                            {
                                "type": "ax.result",
                                "data": {"query_id": msg["data"]["query_id"], "open_state": "foreground"},
                            }
                        )
                    )
                    return
                if msg["type"] == "computer.commands":
                    (item,) = msg["data"]["cmds"]
                    sent_cmds.append(item["line"])
                    at = s.clock.now()
                    observed = (
                        {"via": "windows-app", "open": "app", "opened_app": "Notepad"}
                        if item["line"].startswith("open ")
                        else {"via": "hid-events"}
                    )
                    await s.receive(json.dumps({"type": "client.state", "data": {"frontmost_bundle": "notepad.exe"}}))
                    await s.receive(
                        json.dumps(
                            {
                                "type": "computer.command.results",
                                "data": {
                                    "results": [{"cmd_id": item["cmd_id"], "ok": True, "at": at, "observed": observed}]
                                },
                            }
                        )
                    )
                    seq = len(sent_cmds) + 1
                    s.media(HEADER.pack(1, at + 0.05, seq) + _jpeg_bytes(color=(seq * 30, 80, 120)))
                    await s.receive(
                        json.dumps(
                            {
                                "type": "media.frame.meta",
                                "data": {"seq": seq, "display": 1, "scale": 1.0, "captured": at + 0.04},
                            }
                        )
                    )

        ws = FakeWS()
        s = Session(Config(stt="none", provider="fake", decider="local"), ws)
        holder.append(s)
        s.local = False
        s.platform = "windows"
        s.owner = True
        s.owner_proof = "a" * 64
        s.mode = "drive"
        s.modes = {"drive"}
        s.capabilities.update({"live", "ax.query", "input.open_app", "input.local_confirm"})

        class IdleAdapter:
            async def close(self) -> None:
                return None

        agent = s.live = QwenDirectLiveAgent(s, RAIXIS_STARDIVE, adapter=IdleAdapter(), heartbeat_s=0.2)
        try:
            s.media(HEADER.pack(1, 0.1, 1) + _jpeg_bytes(color=(10, 20, 30)))
            await s.receive(json.dumps({"type": "media.frame.meta", "data": {"seq": 1, "display": 1, "scale": 1.0}}))

            rcpt1, status1 = await agent._dispatch_dsl(
                parse_dsl_line("open Notepad"),
                s.ring.newest(),
                time.monotonic(),
            )
            assert status1 == "observe"
            assert rcpt1 in ("dispatched_check_new_frame", "already_open_foreground")
            assert agent._target_valid() is True

            # Wire client.state reports user switched foreground to another executable -> target invalid!
            await s.receive(json.dumps({"type": "client.state", "data": {"frontmost_bundle": "explorer.exe"}}))
            assert agent._target_valid() is False
            rcpt2, status2 = await agent._dispatch_dsl(
                parse_dsl_line("click 500 500"),
                s.ring.newest(),
                time.monotonic(),
            )
            assert (rcpt2, status2) == ("target_not_frontmost", "observe")
            assert sent_cmds == ['open "Notepad"']
        finally:
            await agent.close()
            await s.close()

    asyncio.run(run())


def test_stardive_desktop_ui_forks_removed_and_planner_timeout_unified(monkeypatch):
    """R-TIME-09: planner timeout and DeepSeek stream error handling no longer fork on STARDIVE_DESKTOP_UI."""
    monkeypatch.delenv("STARDIVE_DESKTOP_UI", raising=False)

    for rel in (
        "src/freefall/providers/_http.py",
        "src/freefall/providers/ark.py",
        "src/freefall/providers/openai_compatible.py",
        "src/freefall/config.py",
        "src/freefall/cli.py",
    ):
        assert "STARDIVE_DESKTOP_UI" not in (ROOT / rel).read_text(encoding="utf-8"), f"fork remains in {rel}"

    seen_timeouts = []

    class FakeClient:
        @asynccontextmanager
        async def stream(self, method, url, **kwargs):
            seen_timeouts.append(kwargs.get("timeout"))
            raise httpx.ReadTimeout("upstream-timeout")
            yield  # pragma: no cover

    monkeypatch.setattr(_http, "client", lambda base: FakeClient())

    async def call_sse():
        source = ArkProvider._stream_responses_once(
            SimpleNamespace(base_url="https://example.invalid"),
            headers={},
            payload={},
            buffered=None,
            timing=StreamTiming(),
            error_prefix="Raixis",
            vendor="raixis",
            sse=partial(_http.sse_json, read_responses_tail=True),
        )
        with pytest.raises(ProviderError, match="^Raixis transport failed$") as exc:
            async for _ in source:
                pass
        return exc.value

    err = asyncio.run(call_sse())
    assert len(seen_timeouts) == 1 and seen_timeouts[0].read == 15.0
    assert blip_delay(err) is not None

    # DeepSeek OpenAICompatibleProvider also sanitizes stream errors without STARDIVE_DESKTOP_UI.
    async def fake_sse(*args, **kwargs):
        assert kwargs.get("map_http_error") is not None
        yield {"error": {"message": "sensitive upstream body", "code": 503}}

    monkeypatch.setattr("freefall.providers.openai_compatible.sse_json", fake_sse)
    ds = OpenAICompatibleProvider("deepseek-chat", "test-key", "https://api.deepseek.com", vendor="deepseek")

    async def collect_ds():
        with pytest.raises(ProviderError) as exc:
            async for _ in ds.stream([]):
                pass
        return exc.value

    ds_err = asyncio.run(collect_ds())
    assert "sensitive upstream body" not in str(ds_err)
    assert ds_err.status == 503


def test_canonical_client_error_codes_and_platform_aware_failure_messages():
    """R-ERR-12: seed_trace.ERRORS includes all canonical error codes and _failure_reply_message is platform-aware."""
    required = {
        "copy_failed",
        "ambiguous_app",
        "unsupported_app",
        "background_focus",
        "user_modifier_held",
        "open_unavailable",
    }
    assert required <= ERRORS
    for code in required:
        assert error_code(code) == code
        assert error_code(f"{code}: extra diagnostic detail") == code

    # Platform-aware post_permission_denied
    win_perm = _failure_reply_message("post_permission_denied", platform="windows")
    assert "macOS" not in win_perm and "辅助功能" not in win_perm
    assert any(tok in win_perm for tok in ("管理员", "UIPI", "UAC", "权限"))

    mac_perm = _failure_reply_message("post_permission_denied", platform="macos")
    assert "macOS" in mac_perm and "辅助功能" in mac_perm
    assert _failure_reply_message("post_permission_denied") == mac_perm

    # Distinct Chinese user messages for new canonical refusal codes
    fallback = _failure_reply_message("totally_unknown_code")
    for code, expected_substr in (
        ("user_modifier_held", "按键"),
        ("ambiguous_app", "应用"),
        ("unsupported_app", "应用"),
        ("background_focus", "后台"),
    ):
        msg = _failure_reply_message(code, platform="windows")
        assert msg != fallback, f"{code} fell through to generic fallback"
        assert expected_substr in msg
