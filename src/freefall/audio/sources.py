"""Audio sources yielding mono PCM16 chunks: WAV files (real-time paced or
fast) and the live microphone (optional `voice` extra)."""

from __future__ import annotations

import array
import asyncio
import os
import sys
import wave
from pathlib import Path
from typing import AsyncIterator

CHUNK_MS = 30


def _mix_wav(data: bytes, channels: int, rate: int) -> bytes:
    """Keep the normal average unless the channels cancel into near silence."""
    from .utterance import heard_speech

    samples = memoryview(data).cast("h")
    frames = range(0, len(samples), channels)
    mixed = array.array("h", (sum(samples[i : i + channels]) // channels for i in frames)).tobytes()
    if not mixed or heard_speech(mixed, rate):
        return mixed

    # Choose once for the recording by total energy, keeping the first
    # channel on a tie. A peak or a level change must not switch polarity.
    energy = [sum(x * x for x in samples[c::channels]) for c in range(channels)]
    loudest = max(range(channels), key=energy.__getitem__)
    if not energy[loudest]:
        return mixed
    # Compare the sum before averaging so quiet or unused channels cannot
    # trigger a fallback by dilution alone. Require at least 20 dB of loss.
    residual = sum(sum(samples[i : i + channels]) ** 2 for i in frames)
    if residual * 100 > energy[loudest]:
        return mixed
    selected = samples[loudest::channels].tobytes()
    return selected if heard_speech(selected, rate) else mixed


class _WaveReader311(wave.Wave_read):
    """Adapt only the format chunk on Python 3.11. Python 3.12 added native extensible PCM."""

    def _read_fmt_chunk(self, chunk):
        import struct
        from io import BytesIO

        # wave owns RIFF framing, padding, seeking and sample reads. Give its
        # PCM parser the common 16-byte prefix only for a verified PCM subtype.
        header = chunk.read(16)
        if header[:2] == b"\xfe\xff":  # WAVE_FORMAT_EXTENSIBLE
            header += chunk.read(24)
            pcm = bytes.fromhex("01000000 0000 1000 8000 00aa00389b71")  # KSDATAFORMAT_SUBTYPE_PCM
            if len(header) != 40 or header[24:] != pcm:
                raise wave.Error("expected an extensible PCM WAV")
            channels, rate, byte_rate, align, bits, extra, valid = struct.unpack_from("<HIIHHHH", header, 2)
            if extra < 22 or 18 + extra > chunk.chunksize or bits != 16 or valid != 16:
                raise wave.Error("expected a 16-bit extensible PCM WAV")
            if align != channels * 2 or byte_rate != rate * align:
                raise wave.Error("invalid extensible PCM frame size or byte rate")
            header = b"\x01\x00" + header[2:16]
        # This hook is internal to Python 3.11 and absent from the public wave stubs.
        read_pcm_format = getattr(super(), "_read_fmt_chunk", None)
        if not callable(read_pcm_format):
            raise wave.Error("expected a PCM format reader")
        read_pcm_format(BytesIO(header))


def _open_wav(source) -> wave.Wave_read:
    if sys.version_info < (3, 12):
        return _WaveReader311(source)
    return wave.open(source, "rb")


def read_wav(path: str | Path, *, require_mono: bool = False) -> tuple[bytes, int]:
    """Return (mono PCM16LE bytes, sample_rate). Reject incomplete frames before transcription."""
    with _open_wav(str(path)) as w:
        if w.getsampwidth() != 2:
            raise ValueError("only 16-bit PCM WAV is supported")
        rate = w.getframerate()
        if rate <= 0:
            raise ValueError("WAV sample rate must be positive")
        ch = w.getnchannels()
        if require_mono and ch != 1:
            raise ValueError("need 16-bit mono WAV")
        frames = w.getnframes()
        data = w.readframes(frames)
        if len(data) != frames * ch * 2:
            raise ValueError("truncated PCM WAV: audio ends before the declared frame count")
        # getnframes() rounds down. A further read stays inside the WAV data chunk.
        if w.readframes(1):
            raise ValueError("truncated PCM WAV: incomplete final frame")
    return (data if ch == 1 else _mix_wav(data, ch, rate)), rate


def write_wav(path: str | Path, pcm: bytes, rate: int) -> None:
    if rate <= 0:
        raise ValueError("WAV sample rate must be positive")
    if len(pcm) % 2:
        raise ValueError("PCM16 audio must contain whole samples")
    with wave.open(str(path), "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(pcm)


def resample(pcm: bytes, src: int, dst: int) -> bytes:
    """Linear resampling of mono PCM16, good enough for speech."""
    if src <= 0 or dst <= 0:
        raise ValueError("sample rates must be positive")
    if len(pcm) % 2:
        raise ValueError("PCM16 audio must contain whole samples")
    if src == dst:
        return pcm
    s = array.array("h")
    s.frombytes(pcm)
    n = int(len(s) * dst / src)
    if src > dst > 0 and src % dst == 0:
        # Every output lands on an input sample. Keep the same floor length.
        step = src // dst
        return s[: n * step : step].tobytes()
    out = array.array("h", [0]) * n
    if 2 * src == 3 * dst:
        # 24 kHz to 16 kHz: each triple yields its first sample and the midpoint
        # of the other two. A trailing pair contributes only its first sample.
        out[::2] = s[:-1:3]
        for i, a, b in zip(range(1, n, 2), s[1::3], s[2::3]):
            out[i] = int((a + b) / 2)  # truncate toward zero, including negative halves
        return out.tobytes()
    for i in range(n):
        pos = i * src / dst
        j = int(pos)
        frac = pos - j
        a = s[j] if j < len(s) else 0
        b = s[j + 1] if j + 1 < len(s) else a
        out[i] = int(a + (b - a) * frac)
    return out.tobytes()


async def wav_chunks(
    path: str | Path, realtime: bool = True, chunk_ms: int = CHUNK_MS
) -> AsyncIterator[tuple[bytes, int]]:
    # PowerShell can pass ~ through to --voice-file. Keep explicit ./~/ paths literal.
    source = Path(path).expanduser() if str(path).startswith(("~/", "~" + os.sep)) else path
    try:
        pcm, rate = read_wav(source)
    except OSError as exc:
        # Keep the user's spelling in errors so a profile name cannot break redirected output.
        if exc.filename == str(source):
            exc.filename = str(path)
        raise
    if rate <= 0 or chunk_ms <= 0:
        raise ValueError("WAV sample rate and chunk duration must be positive")
    step = max(1, rate * chunk_ms // 1000) * 2
    loop = asyncio.get_running_loop()
    deadline = loop.time()
    for i in range(0, len(pcm), step):
        if realtime:
            # Sleep to an absolute schedule so a slow consumer can't drag the
            # stream behind the audio clock; a late wakeup shortens the next
            # gap instead of delaying the schedule. Each deadline is the
            # cumulative audio time of the samples delivered so far, so a
            # chunk size that floors to whole samples (22.05 kHz, 30 ms ->
            # 661) ends the stream at the file's own duration, not a grid.
            deadline += min(step, len(pcm) - i) / 2 / rate
            delay = deadline - loop.time()
            if delay > 0:
                await asyncio.sleep(delay)
        yield pcm[i : i + step], rate


async def mic_chunks(rate: int = 16000, chunk_ms: int = CHUNK_MS) -> AsyncIterator[tuple[bytes, int]]:
    """Live microphone via sounddevice (pip install 'stardive[voice]')."""
    try:
        import sounddevice as sd
    except ImportError as exc:  # pragma: no cover - optional
        raise RuntimeError("live mic needs the voice extra: pip install 'stardive[voice]'") from exc
    loop = asyncio.get_running_loop()
    q: asyncio.Queue[bytes] = asyncio.Queue()

    def cb(indata, frames, t, status):  # pragma: no cover - needs hardware
        loop.call_soon_threadsafe(q.put_nowait, bytes(indata))

    blocksize = rate * chunk_ms // 1000
    with sd.RawInputStream(samplerate=rate, channels=1, dtype="int16", blocksize=blocksize, callback=cb):
        while True:
            yield await q.get(), rate
