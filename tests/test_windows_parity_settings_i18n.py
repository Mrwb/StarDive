"""Wave 5 parity tests: all-provider Windows memory, official feedback submit, OSS chatgpt/fake, and #702 wire format."""

from __future__ import annotations

import hashlib
import importlib
import io
import json
import struct
import sys
import types
from pathlib import Path
from unittest.mock import patch

import pytest
from PIL import Image

from freefall.server import windows_memory
from freefall.server.display_stream import DisplayInbox, FOREGROUND, REFERENCE, SEGMENT

ROOT = Path(__file__).resolve().parents[1]
WINDOWS_APP_DIR = ROOT / "clients" / "windows-app"


def _load_bridge(monkeypatch):
    monkeypatch.syspath_prepend(str(WINDOWS_APP_DIR))
    if "native" not in sys.modules:
        stub = types.ModuleType("native")
        stub.apps = lambda: []
        stub.screens = lambda: []
        stub.dismissible_dialog = lambda *a, **k: False
        stub.focus_bound_app = lambda *a, **k: None
        stub.prepare_bound_app = lambda *a, **k: None
        stub.u = types.SimpleNamespace()
        monkeypatch.setitem(sys.modules, "native", stub)
    if "bridge" in sys.modules:
        return sys.modules["bridge"]
    mod = importlib.import_module("bridge")
    sys.modules.pop("bridge", None)
    monkeypatch.setitem(sys.modules, "bridge", mod)
    return mod


def _fake_dpapi(raw: bytes, *, protect: bool = True) -> bytes:
    prefix = b"DPAPI:"
    if protect:
        return prefix + raw
    if not raw.startswith(prefix):
        raise ValueError("bad dpapi")
    return raw[len(prefix) :]


def test_windows_memory_supports_all_real_providers_and_rejects_fake_or_traversal(tmp_path, monkeypatch):
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: tmp_path))
    monkeypatch.setattr(windows_memory, "_windows_session_bytes", _fake_dpapi)

    for provider in (
        "raixis",
        "ark",
        "ollama",
        "openai-compatible",
        "deepseek",
        "bailian",
        "openai",
        "anthropic",
        "gemini",
        "openrouter",
        "chatgpt",
    ):
        store = windows_memory.Memory(provider)
        assert store.enabled is True
        snap = store.update({"action": "add", "text": f"prefer {provider}"})
        assert snap["preferences"] == [f"prefer {provider}"]

    for bad in ("fake", "", "../escape", "bad/name", "UPPER", None, 123, [], {}):
        with pytest.raises(ValueError):
            windows_memory.Memory(bad)


def test_frontend_rust_and_python_memory_providers_stay_aligned():
    """Python ALLOWED_PROVIDERS, Rust is_memory_provider, and UI app.js isMemoryProvider stay 1:1 aligned."""
    app_js = (WINDOWS_APP_DIR / "ui" / "app.js").read_text(encoding="utf-8")
    session_host_rs = (WINDOWS_APP_DIR / "src-tauri" / "src" / "session_host.rs").read_text(encoding="utf-8")

    assert 'const isMemoryProvider=provider=>provider==="raixis"||provider==="ark";' not in app_js
    assert 'Object.hasOwn(providers,provider)&&provider!=="fake"&&(!official||provider==="raixis")' in app_js

    for provider in windows_memory.ALLOWED_PROVIDERS:
        assert f'"{provider}"' in session_host_rs, f"missing {provider} in session_host.rs"
        assert f"{provider}:" in app_js or f'"{provider}":' in app_js, f"missing {provider} in app.js providers"


def test_bridge_supports_official_feedback_submit_and_chatgpt_fake_recipients(monkeypatch):
    bridge = _load_bridge(monkeypatch)
    assert "chatgpt" in bridge.RECIPIENTS
    assert "fake" in bridge.RECIPIENTS

    with (
        patch.object(bridge, "is_official_build", return_value=True),
        patch("freefall.raixis_auth.submit_feedback", return_value={"id": "fb-123", "message": "ok"}) as mock_submit,
    ):
        res = bridge.run(
            {
                "op": "feedback_submit",
                "category": "functional",
                "title": "窗口焦点异常",
                "description": "复现步骤说明",
                "email": "user@example.com",
            },
            b"",
        )
        assert res == {"id": "fb-123", "message": "ok"}
        mock_submit.assert_called_once()
        kwargs = mock_submit.call_args.kwargs
        assert kwargs["category"] == "functional"
        assert kwargs["title"] == "窗口焦点异常"
        assert kwargs["description"] == "复现步骤说明"
        assert kwargs["email"] == "user@example.com"

    # Open-source build without Raixis sign-in refuses in-app feedback and directs to GitHub (never hits live API).
    with (
        patch.object(bridge, "is_official_build", return_value=False),
        patch("freefall.raixis_auth.get_access_token", return_value=None),
        patch("freefall.raixis_auth.submit_feedback") as mock_oss_submit,
    ):
        with pytest.raises(bridge.Failure, match="GitHub"):
            bridge.run({"op": "feedback_submit", "title": "t", "description": "d"}, b"")
        mock_oss_submit.assert_not_called()


def test_bridge_memory_allows_oss_providers_and_blocks_non_raixis_on_official(tmp_path, monkeypatch):
    bridge = _load_bridge(monkeypatch)
    monkeypatch.setattr(Path, "home", classmethod(lambda cls: tmp_path))
    monkeypatch.setattr(windows_memory, "_windows_session_bytes", _fake_dpapi)

    with patch.object(bridge, "is_official_build", return_value=False):
        snap = bridge.run({"op": "memory", "provider": "ollama", "action": "read"}, b"")
        assert snap["enabled"] is True

    with patch.object(bridge, "is_official_build", return_value=True):
        with pytest.raises(bridge.Failure):
            bridge.run({"op": "memory", "provider": "ollama", "action": "read"}, b"")


def test_display_segment_wire_format_round_trips_through_display_inbox():
    """Verify the exact binary segment contract shared between Rust media.rs and Brain DisplayInbox."""
    displays = [
        {"id": 1, "origin": [0, 0], "width_pt": 1920, "height_pt": 1080, "scale": 1.0},
        {"id": 2, "origin": [1920, 0], "width_pt": 1920, "height_pt": 1080, "scale": 1.0},
    ]
    inbox = DisplayInbox(displays)

    buf = io.BytesIO()
    Image.new("RGB", (64, 36), (12, 34, 56)).save(buf, format="JPEG")
    jpeg = buf.getvalue()

    def build_segments(source: int, priority: int, source_seq: int, seq: int) -> list[bytes]:
        meta = json.dumps(
            {"seq": seq, "display": source, "width": 64, "height": 36, "scale": 1.0, "captured": 1.0},
            separators=(",", ":"),
        ).encode("utf-8")
        body = struct.pack(">H", len(meta)) + meta + jpeg
        digest = hashlib.sha256(body).digest()
        chunks = []
        offset = 0
        while offset < len(body):
            piece = body[offset : offset + 256]
            header = SEGMENT.pack(source, offset, len(body), priority, source_seq)
            payload = header + (digest if offset == 0 else b"") + piece
            chunks.append(payload)
            offset += len(piece)
        return chunks

    fg_frame = None
    for payload in build_segments(1, FOREGROUND, 1, 10):
        fg_frame = inbox.receive(payload, seq=10, stamp=1.0, now=1.1, generation=1)
    assert fg_frame is not None
    assert fg_frame.width == 64 and fg_frame.height == 36

    ref_frame = None
    for payload in build_segments(2, REFERENCE, 1, 11):
        ref_frame = inbox.receive(payload, seq=11, stamp=1.0, now=1.1, generation=1)
    assert ref_frame is None
    assert 2 in inbox.references
    assert inbox.references[2].seq == 11
