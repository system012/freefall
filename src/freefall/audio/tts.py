"""Pluggable text-to-speech (spoken replies) for the Freefall brain.

Streams raw mono PCM16LE at 24 kHz — the exact payload format of protocol
binary media frame kind 3 (`voice_out`), matching macOS `Speech.swift` so
Windows and Linux clients get first-class OpenAI spoken replies without
duplicating HTTP/auth logic in each client.

Specs:
  openai[:<model>]             OpenAI /v1/audio/speech (default: gpt-4o-mini-tts;
                               also tts-1, tts-1-hd)
  openai-compatible:<model>    local or self-hosted OpenAI-compatible TTS server
                               (key optional)
  fake[:<tag>]                 deterministic PCM16 bytes (tests)
"""

from __future__ import annotations

import argparse
import asyncio
import math
import sys
import time
from typing import Any, AsyncIterator, Protocol

import httpx

from ..config import Config, check_base_url, split_spec
from ..providers._http import _safe_error_text, client
from ..redact import redact
from .stt import KEYLESS_VENDORS, VENDOR_LABELS, pcm_to_wav

DEFAULT_TTS_MODEL = "gpt-4o-mini-tts"
DEFAULT_TTS_SPEC = f"openai:{DEFAULT_TTS_MODEL}"
DEFAULT_TTS_VOICE = "alloy"
OPENAI_VOICES = (
    "alloy",
    "ash",
    "coral",
    "echo",
    "fable",
    "nova",
    "onyx",
    "sage",
    "shimmer",
)
PCM_RATE = 24_000  # OpenAI response_format="pcm": 24 kHz mono PCM16LE
CHUNK_BYTES = 4_800  # 100 ms of PCM16 at 24 kHz (matches Speech.swift)
MAX_INPUT_CHARS = 4_000
MIN_SPEED = 0.25
MAX_SPEED = 4.0


class MissingTTSKey(RuntimeError):
    """The configured text-to-speech vendor has no API key."""

    def __init__(self, name: str):
        super().__init__(f"no API key for TTS {name}")
        vendor = split_spec(name)[0]
        self.vendor_label = VENDOR_LABELS.get(vendor, vendor)


def missing_tts_key(tts: object) -> bool:
    """True when `tts` would refuse every utterance for want of a key."""
    return getattr(tts, "key_missing", False) is True


def normalize_voice(voice: str | None, vendor: str = "openai") -> str:
    """Normalize and validate a voice name. Empty/None defaults to 'alloy'."""
    v = (voice or "").strip().lower()
    if not v:
        return DEFAULT_TTS_VOICE
    if vendor == "openai" and v not in OPENAI_VOICES:
        raise ValueError(f"unknown OpenAI voice {voice!r}; choose from {', '.join(OPENAI_VOICES)}")
    return v


def normalize_speed(speed: float | None) -> float:
    """Validate and clamp playback speed to OpenAI's [0.25, 4.0] range."""
    if speed is None:
        return 1.0
    if isinstance(speed, bool) or not isinstance(speed, (int, float)) or not math.isfinite(speed):
        raise ValueError(f"TTS speed must be a finite number, got {speed!r}")
    return round(min(MAX_SPEED, max(MIN_SPEED, float(speed))), 2)


class TTS(Protocol):
    name: str
    rate: int

    def stream(self, text: str) -> AsyncIterator[bytes]: ...

    async def synthesize(self, text: str) -> bytes: ...


class OpenAITTS:
    """Streaming OpenAI /v1/audio/speech client (24 kHz mono PCM16LE)."""

    rate = PCM_RATE

    def __init__(
        self,
        model: str = DEFAULT_TTS_MODEL,
        api_key: str | None = None,
        base_url: str = "https://api.openai.com/v1",
        *,
        voice: str = DEFAULT_TTS_VOICE,
        speed: float = 1.0,
        vendor: str = "openai",
        timeout_s: float = 20.0,
    ):
        self.vendor = vendor
        self.model = model or (DEFAULT_TTS_MODEL if vendor == "openai" else "")
        self.name = f"{vendor}:{self.model}"
        self._key = (api_key or "").strip() or None
        base = (base_url or "https://api.openai.com/v1").rstrip("/")
        check_base_url(vendor, base)
        self.base_url = base
        self.voice = normalize_voice(voice, vendor)
        self.speed = normalize_speed(speed)
        self.timeout_s = float(timeout_s)
        self.last_ms = 0.0
        self.last_request: dict[str, Any] = {}  # last payload (tests/logs); never the key

    @property
    def key_missing(self) -> bool:
        return not self._key and self.vendor not in KEYLESS_VENDORS

    def payload(self, text: str) -> dict[str, Any]:
        clean = text.strip()[:MAX_INPUT_CHARS]
        return {
            "model": self.model,
            "input": clean,
            "voice": self.voice,
            "response_format": "pcm",
            "speed": self.speed,
        }

    async def stream(self, text: str) -> AsyncIterator[bytes]:
        """Stream even-length 24 kHz mono PCM16LE chunks as they arrive."""
        clean = (text or "").strip()
        if not clean:
            return
        if self.key_missing:
            raise MissingTTSKey(self.name)
        body = self.payload(clean)
        self.last_request = body
        headers = {"authorization": f"Bearer {self._key}"} if self._key else {}
        t0 = time.perf_counter()
        buf = bytearray()
        async with client(self.base_url).stream(
            "POST",
            f"{self.base_url}/audio/speech",
            headers=headers,
            json=body,
            timeout=httpx.Timeout(self.timeout_s, connect=10.0),
        ) as resp:
            if resp.status_code >= 400:
                raw = await resp.aread()
                self.last_ms = (time.perf_counter() - t0) * 1000
                raise RuntimeError(f"TTS HTTP {resp.status_code}: {_safe_error_text(raw, 200)}")
            async for piece in resp.aiter_bytes():
                if not piece:
                    continue
                buf.extend(piece)
                while len(buf) >= CHUNK_BYTES:
                    yield bytes(buf[:CHUNK_BYTES])
                    del buf[:CHUNK_BYTES]
        even = len(buf) - (len(buf) % 2)
        if even > 0:
            yield bytes(buf[:even])
        self.last_ms = (time.perf_counter() - t0) * 1000

    async def synthesize(self, text: str) -> bytes:
        chunks = [chunk async for chunk in self.stream(text)]
        return b"".join(chunks)

    async def synthesize_wav(self, text: str) -> bytes:
        return pcm_to_wav(await self.synthesize(text), self.rate)


class FakeTTS:
    """Deterministic PCM16LE generator for tests."""

    rate = PCM_RATE

    def __init__(self, tag: str = "", *, chunk_bytes: int = CHUNK_BYTES):
        self.name = f"fake:{tag}" if tag else "fake"
        self.chunk_bytes = chunk_bytes - (chunk_bytes % 2) or 2
        self.calls: list[str] = []

    @property
    def key_missing(self) -> bool:
        return False

    async def stream(self, text: str) -> AsyncIterator[bytes]:
        clean = (text or "").strip()
        if not clean:
            return
        self.calls.append(clean)
        # Two 100 ms frames of deterministic non-zero PCM16LE so callers see real chunks.
        sample = b"\x00\x01" * (self.chunk_bytes // 2)
        yield sample
        yield sample

    async def synthesize(self, text: str) -> bytes:
        return b"".join([c async for c in self.stream(text)])


def make_tts(
    spec: str | None,
    config: Config,
    *,
    voice: str = DEFAULT_TTS_VOICE,
    speed: float = 1.0,
) -> TTS:
    """Build a TTS backend from a spec like 'openai:gpt-4o-mini-tts' or 'openai:tts-1'."""
    vendor, model = split_spec(spec or DEFAULT_TTS_SPEC)
    if vendor == "fake":
        return FakeTTS(model)
    if vendor in {"openai", "openai-compatible"}:
        return OpenAITTS(
            model or (DEFAULT_TTS_MODEL if vendor == "openai" else ""),
            config.api_key(vendor),
            config.base_url(vendor),
            voice=voice,
            speed=speed,
            vendor=vendor,
        )
    raise ValueError(f"unknown TTS {spec!r}")


def tts_available(config: Config, spec: str | None = None) -> bool:
    """True when `spec` can synthesize speech with `config` (key present or keyless)."""
    try:
        return not missing_tts_key(make_tts(spec or DEFAULT_TTS_SPEC, config))
    except ValueError:
        return False


def main(argv: list[str] | None = None) -> int:
    """Synthesize text to 24 kHz mono PCM16LE on stdout (used by native clients)."""
    parser = argparse.ArgumentParser(prog="python -m freefall.audio.tts")
    parser.add_argument("--text", required=True, help="Text to synthesize")
    parser.add_argument("--spec", default=DEFAULT_TTS_SPEC, help="TTS spec (e.g. openai:gpt-4o-mini-tts)")
    parser.add_argument("--voice", default=DEFAULT_TTS_VOICE, help="Voice name")
    parser.add_argument("--speed", type=float, default=1.0, help="Playback speed (0.25..4.0)")
    args = parser.parse_args(argv)

    cfg = Config()
    try:
        tts = make_tts(args.spec, cfg, voice=args.voice, speed=args.speed)
        pcm = asyncio.run(tts.synthesize(args.text))
    except MissingTTSKey as exc:
        vendor = split_spec(args.spec)[0]
        envs = cfg.key_envs.get(vendor, [])
        env_hint = f" (set {envs[0]})" if envs else ""
        msg = " ".join(redact(f"{exc}{env_hint}").split())
        sys.stderr.write(f"{msg}\n")
        return 1
    except Exception as exc:
        msg = " ".join(redact(f"{type(exc).__name__}: {exc}").split())
        sys.stderr.write(f"{msg}\n")
        return 1

    sys.stdout.buffer.write(pcm)
    sys.stdout.buffer.flush()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
