"""Wave 5 server parity tests: all-provider Windows memory and #702 display segment wire format."""

from __future__ import annotations

import hashlib
import io
import json
import struct
from pathlib import Path

import pytest
from PIL import Image

from freefall.server import windows_memory
from freefall.server.display_stream import DisplayInbox, FOREGROUND, REFERENCE, SEGMENT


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
