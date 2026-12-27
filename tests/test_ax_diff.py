"""Cross-platform parity and behavior tests for 9-step AX pruning and incremental diff."""

from __future__ import annotations

import asyncio
import io
import json
from pathlib import Path
from typing import AsyncIterator

from PIL import Image

from freefall.config import Config
from freefall.elements import ElementTable
from freefall.live.qwen_direct import QwenDirectLiveAgent
from freefall.server.session import HEADER, Session
from freefall.stardive.adapters.base import ModelSessionAdapter, TurnTelemetry
from freefall.stardive.ax_diff import AXDiffTracker, prune_ax_tree, prune_element_table

FIXTURE = Path(__file__).resolve().parent / "fixtures" / "ax_diff_parity.json"


def test_ax_diff_matches_cross_platform_golden_fixture():
    data = json.loads(FIXTURE.read_text(encoding="utf-8"))
    fw, fh = data["frame"]
    max_nodes = data["max_nodes"]

    pruned_1 = prune_ax_tree(data["snapshot_1"], frame_width=fw, frame_height=fh, max_nodes=max_nodes)
    assert [n.to_dict() for n in pruned_1] == data["expected_pruned_1"]

    # Password field, its value, its descendants, and raw link query tokens must never survive.
    rendered_1 = json.dumps([n.to_dict() for n in pruned_1])
    for forbidden in ("SuperSecret123", "HiddenChild", "Password", "token=abc", "Hidden Offscreen", "Invisible Zero"):
        assert forbidden not in rendered_1

    tracker = AXDiffTracker(move_threshold_norm=data["move_threshold_norm"])
    diff_1 = tracker.update(pruned_1)
    assert diff_1 == data["expected_diff_1"]

    # Repeating the identical snapshot produces zero diff lines.
    assert tracker.update(pruned_1) == []

    pruned_2 = prune_ax_tree(data["snapshot_2"], frame_width=fw, frame_height=fh, max_nodes=max_nodes)
    diff_2 = tracker.update(pruned_2)
    assert diff_2 == data["expected_diff_2"]


def test_ax_diff_prompt_block_and_flat_element_table_projection():
    table = ElementTable(
        table="e1",
        frame_seq=5,
        width=1000,
        height=500,
        elements={
            1: {"role": "AXButton", "title": "Submit", "x": 450, "y": 200, "w": 100, "h": 50},
            2: {"role": "AXSecureTextField", "title": "Pin", "value": "9999", "x": 100, "y": 100, "w": 100, "h": 30},
            3: {
                "role": "AXLink",
                "title": "Help",
                "value": "https://secret.local?k=1",
                "x": 10,
                "y": 10,
                "w": 60,
                "h": 20,
            },
        },
    )
    pruned = prune_element_table(table.elements, frame_width=table.width, frame_height=table.height)
    assert len(pruned) == 2
    assert all("9999" not in n.value and "secret.local" not in n.value for n in pruned)

    tracker = AXDiffTracker()
    block_1 = tracker.format_prompt_block(pruned)
    assert block_1.startswith("[AX snapshot (0..1000)]\n")
    assert 'link "[Help](link)" @40,40' in block_1
    assert 'button "Submit" @500,450' in block_1
    assert "1000" not in block_1.splitlines()[1]

    # Second identical table emits minimal unchanged marker (prefix-cache friendly).
    assert tracker.format_prompt_block(pruned) == "[AX: unchanged]"
    tracker.reset()
    assert tracker.format_prompt_block(pruned).startswith("[AX snapshot (0..1000)]\n")


def _jpeg(w: int = 1000, h: int = 500, color=(200, 200, 200)) -> bytes:
    buf = io.BytesIO()
    Image.new("RGB", (w, h), color).save(buf, format="JPEG", quality=80)
    return buf.getvalue()


class _AXStubAdapter(ModelSessionAdapter):
    arch = "realtime_ws"
    model = "qwen3.8-omni-flash-realtime"
    name = "stub:ax"

    def __init__(self, replies: list[str]) -> None:
        super().__init__()
        self._replies = list(replies)
        self.seen_texts: list[str] = []

    async def stream_turn(
        self, *, context, frame, user_text, audio_pcm=None, audio_wav=None, cancel_event=None
    ) -> AsyncIterator[str]:
        self.seen_texts.append(user_text)
        txt = self._replies.pop(0) if self._replies else "done ok\n"
        self.last_telemetry = TurnTelemetry(
            model=self.model,
            arch=self.arch,
            audio_mode="text",
            ttft_ms=10.0,
            raw_text=txt,
        )
        for ch in txt:
            yield ch


class _AXFakeWS:
    def __init__(self, holder: list[Session | None]) -> None:
        self._holder = holder

    async def send(self, raw) -> None:
        msg = json.loads(raw) if isinstance(raw, str) else {}
        s = self._holder[0]
        if s is None or msg.get("type") != "computer.commands":
            return
        for item in (msg.get("data") or {}).get("cmds") or []:
            s.resolve(item["cmd_id"], {"ok": True, "at": 1.5, "observed": {"via": "pid-events"}})
            seq = s.ring.seq + 1

            async def _push_next(seq=seq):
                s.media(HEADER.pack(1, float(seq), seq) + _jpeg(1000, 500, color=(40 * seq % 255, 100, 180)))
                await s.receive(
                    json.dumps(
                        {
                            "type": "media.frame.meta",
                            "id": f"m_{seq}",
                            "session": s.id,
                            "ts": float(seq),
                            "data": {"seq": seq, "width": 1000, "height": 500, "display": 1, "scale": 1},
                        }
                    )
                )
                await s.receive(
                    json.dumps(
                        {
                            "type": "ax.elements",
                            "id": f"e_{seq}",
                            "session": s.id,
                            "ts": float(seq),
                            "data": {
                                "table": f"t_{seq}",
                                "frame_seq": seq,
                                "frame": [1000, 500],
                                "elements": [
                                    {
                                        "n": 1,
                                        "role": "AXButton",
                                        "title": "Save",
                                        "x": 200,
                                        "y": 100,
                                        "w": 100,
                                        "h": 40,
                                        "enabled": False,
                                    },
                                    {
                                        "n": 2,
                                        "role": "AXButton",
                                        "title": "Done",
                                        "x": 400,
                                        "y": 100,
                                        "w": 100,
                                        "h": 40,
                                    },
                                ],
                            },
                        }
                    )
                )

            asyncio.get_running_loop().create_task(_push_next())


def test_qwen_direct_attaches_incremental_ax_diff_for_bound_single_app():
    async def _run():
        holder: list[Session | None] = [None]
        ws = _AXFakeWS(holder)
        s = Session(Config(stt="none"), ws)
        holder[0] = s
        s.owner = True
        s.mode = "background"
        s.modes.add("background")
        s.capture_mode = "app"
        s.target_app = "FixtureApp"

        adapter = _AXStubAdapter(["click 250 240\n", "done saved\n"])
        agent = QwenDirectLiveAgent(
            s, "raixis:qwen3.8-omni-flash-realtime", adapter=adapter, max_steps=4, heartbeat_s=0.15
        )
        s.live = agent
        await agent.start()

        s.media(HEADER.pack(1, 1.0, 1) + _jpeg(1000, 500))
        await s.receive(
            json.dumps(
                {
                    "type": "media.frame.meta",
                    "id": "m_1",
                    "session": s.id,
                    "ts": 1.0,
                    "data": {"seq": 1, "width": 1000, "height": 500, "display": 1, "scale": 1},
                }
            )
        )
        await s.receive(
            json.dumps(
                {
                    "type": "ax.elements",
                    "id": "e_1",
                    "session": s.id,
                    "ts": 1.0,
                    "data": {
                        "table": "t_1",
                        "frame_seq": 1,
                        "frame": [1000, 500],
                        "elements": [
                            {"n": 1, "role": "AXButton", "title": "Save", "x": 200, "y": 100, "w": 100, "h": 40},
                            {
                                "n": 2,
                                "role": "AXSecureTextField",
                                "title": "Secret",
                                "value": "PW999",
                                "x": 10,
                                "y": 10,
                                "w": 50,
                                "h": 20,
                            },
                        ],
                    },
                }
            )
        )

        await agent._run_utterance(None, "click save", text_input=True)
        await agent.close()

        assert len(adapter.seen_texts) == 2
        assert "[AX snapshot (0..1000)]" in adapter.seen_texts[0]
        assert '+c1 button "Save" @250,240' in adapter.seen_texts[0]
        assert "PW999" not in adapter.seen_texts[0]
        assert "1000x500" not in adapter.seen_texts[0]

        assert "[AX diff (0..1000)]" in adapter.seen_texts[1]
        assert '~c1 button "Save" (disabled) @250,240' in adapter.seen_texts[1]
        assert '+c2 button "Done" @450,240' in adapter.seen_texts[1]

    asyncio.run(_run())
