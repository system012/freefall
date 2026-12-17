"""Comprehensive tests for OpenAI Voice (STT, TTS, Realtime/Live) and Decision Model
support on Windows (and cross-platform).

No network calls, no OS input, no real API keys.
"""

from __future__ import annotations

import asyncio
import json
import math
import os
import struct
import subprocess
import sys
from contextlib import contextmanager
from unittest.mock import AsyncMock, patch

import httpx
import pytest

from freefall.audio.sources import read_wav
from freefall.audio.stt import (
    MissingSTTKey,
    OpenAITranscription,
    make_stt,
    missing_key,
)
from freefall.audio.tts import (
    CHUNK_BYTES,
    DEFAULT_TTS_MODEL,
    MAX_INPUT_CHARS,
    OPENAI_VOICES,
    PCM_RATE,
    FakeTTS,
    MissingTTSKey,
    OpenAITTS,
    make_tts,
    missing_tts_key,
    normalize_speed,
    normalize_voice,
    tts_available,
)
from freefall.cli import _vendor_has_key
from freefall.config import Config
from freefall.decide import Question, get_decider
from freefall.decide.openai_decisions import OpenAIDecisions
from freefall.live import make_backend
from freefall.live.openai import OpenAIRealtimeBackend
from freefall.live.resolve import match_ax
from freefall.providers.base import Message, ProviderError
from freefall.providers.openai_realtime import OpenAIRealtime, _realtime_ws_url
from freefall.providers.openai_responses import OpenAIResponses
from freefall.server.session import HEADER, Session

FAKE_KEY = "sk-proj-testSecretKeyValue1234567890abcdef"


def _voiced_pcm(rate: int = 24_000, ms: int = 250, amp: int = 8000) -> bytes:
    """Generate a simple 440 Hz PCM16LE tone loud enough to pass heard_speech()."""
    n = rate * ms // 1000
    samples = [int(amp * math.sin(2 * math.pi * 440 * i / rate)) for i in range(n)]
    return struct.pack(f"<{n}h", *samples)


@contextmanager
def _mock_http(handler):
    c = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    with (
        patch("httpx.AsyncClient", return_value=c),
        patch("freefall.decide.openai_decisions.client", return_value=c),
        patch("freefall.audio.stt.client", return_value=c),
        patch("freefall.audio.tts.client", return_value=c),
    ):
        yield c


class _FakeWS:
    def __init__(self):
        self.sent: list[str | bytes] = []

    async def send(self, msg: str | bytes) -> None:
        self.sent.append(msg)

    @property
    def text_events(self) -> list[dict]:
        return [json.loads(m) for m in self.sent if isinstance(m, str)]

    @property
    def binary_frames(self) -> list[tuple[int, float, int, bytes]]:
        out = []
        for m in self.sent:
            if isinstance(m, bytes):
                kind, ts, seq = HEADER.unpack_from(m)
                out.append((kind, ts, seq, m[HEADER.size :]))
        return out


# ---------------------------------------------------------------------------
# 1. OpenAI Decision Model & Windows defaults/fallbacks
# ---------------------------------------------------------------------------
class TestOpenAIDecisions:
    def test_defaults_and_specs(self, monkeypatch):
        monkeypatch.setenv("OPENAI_API_KEY", FAKE_KEY)
        cfg = Config()
        assert cfg.decider == "openai:gpt-6-luna"
        assert _vendor_has_key(cfg, cfg.decider) is True

        for spec in ("openai:gpt-6-luna", "openai", "openai-decisions", "decisions"):
            d = get_decider(spec, cfg)
            assert isinstance(d, OpenAIDecisions)
            assert d.api_key == FAKE_KEY

        structured = get_decider("structured:openai:gpt-6-luna", cfg)
        assert structured.provider.name == "openai:gpt-6-luna"

        with pytest.raises(ValueError, match="gpt-6-luna"):
            get_decider("openai:gpt-4o-mini", cfg)

    def test_fallback_when_key_missing(self, monkeypatch):
        monkeypatch.delenv("OPENAI_API_KEY", raising=False)
        cfg = Config()
        assert _vendor_has_key(cfg, cfg.decider) is False
        assert _vendor_has_key(cfg, "local") is True

    def test_missing_key_raises_provider_error(self, monkeypatch):
        monkeypatch.delenv("OPENAI_API_KEY", raising=False)
        q = Question("risk", "predicate", "Risky?")

        async def run():
            with pytest.raises(ProviderError, match="OPENAI_API_KEY"):
                await OpenAIDecisions().decide([q], text="click send")

        asyncio.run(run())

    def test_http_error_scrubs_api_key(self):
        q = Question("risk", "predicate", "Risky?")

        def handle(_request):
            return httpx.Response(
                401,
                json={"error": {"message": f"Invalid key {FAKE_KEY}", "code": "invalid_api_key"}},
            )

        async def run():
            with _mock_http(handle):
                with pytest.raises(ProviderError) as exc_info:
                    await OpenAIDecisions(api_key=FAKE_KEY).decide([q], text="test")
            msg = str(exc_info.value)
            assert "HTTP 401" in msg
            assert FAKE_KEY not in msg

        asyncio.run(run())

    def test_malformed_json_and_missing_answers_raise_value_error(self):
        q = Question("done", "predicate", "Done?")

        async def run():
            for resp in (
                httpx.Response(200, content=b"<html>bad gateway</html>"),
                httpx.Response(200, json={"unexpected": []}),
            ):
                with _mock_http(lambda _req, r=resp: r):
                    with pytest.raises(ValueError):
                        await OpenAIDecisions(api_key=FAKE_KEY).decide([q], text="check")

        asyncio.run(run())


# ---------------------------------------------------------------------------
# 2. OpenAI Voice STT & Windows WebSocket PCM streaming
# ---------------------------------------------------------------------------
class TestOpenAISTT:
    def test_make_stt_models_and_language(self, monkeypatch):
        monkeypatch.setenv("OPENAI_API_KEY", FAKE_KEY)
        cfg = Config(stt_language="it-IT")

        for spec, expected_model in (
            ("openai:gpt-4o-mini-transcribe", "gpt-4o-mini-transcribe"),
            ("openai:whisper-1", "whisper-1"),
            ("openai:gpt-4o-transcribe", "gpt-4o-transcribe"),
            ("openai", "gpt-4o-mini-transcribe"),
        ):
            stt = make_stt(spec, cfg)
            assert isinstance(stt, OpenAITranscription)
            assert stt.model == expected_model
            assert stt.form() == {
                "model": expected_model,
                "response_format": "json",
                "language": "it",
            }
            assert missing_key(stt) is False

        local_stt = make_stt("whisper-local", cfg)
        assert local_stt.name.startswith("whisper-local:")

        # Regression guard: Windows settings previously passed raw "cloud", which make_stt rejects.
        with pytest.raises(ValueError, match="unknown STT"):
            make_stt("cloud", cfg)

    def test_missing_key_and_scrubbed_http_error(self, monkeypatch):
        monkeypatch.delenv("OPENAI_API_KEY", raising=False)
        stt = make_stt("openai:gpt-4o-mini-transcribe", Config())
        assert missing_key(stt) is True

        async def run():
            with pytest.raises(MissingSTTKey):
                await stt.transcribe(_voiced_pcm(), 24_000)

            def handle(_request):
                return httpx.Response(401, json={"error": {"message": f"Rejected {FAKE_KEY}"}})

            stt_with_key = OpenAITranscription("gpt-4o-mini-transcribe", FAKE_KEY, "https://api.openai.com/v1")
            with _mock_http(handle):
                with pytest.raises(RuntimeError) as exc_info:
                    await stt_with_key.transcribe(_voiced_pcm(), 24_000)
            assert "STT HTTP 401" in str(exc_info.value)
            assert FAKE_KEY not in str(exc_info.value)

        asyncio.run(run())

    def test_windows_client_websocket_pcm_audio_in_to_openai_stt(self, monkeypatch):
        import brain_host

        brain_host.as_brain_host(monkeypatch, "windows")
        monkeypatch.setenv("OPENAI_API_KEY", FAKE_KEY)

        async def run():
            cfg = Config(provider="fake:done", decider="local", stt="openai:gpt-4o-mini-transcribe")
            ws = _FakeWS()
            session = Session(cfg, ws=ws)
            await session.create(
                {
                    "client": "freefall-windows/0.2",
                    "mode": "dry-run",
                    "modes": ["dry-run"],
                    "platform": "windows",
                    "capabilities": ["voice.out"],
                }
            )

            captured_wav: list[bytes] = []

            def handle(request):
                assert request.url.path == "/v1/audio/transcriptions"
                assert request.headers["authorization"] == f"Bearer {FAKE_KEY}"
                captured_wav.append(request.content)
                return httpx.Response(200, json={"text": "open calculator"})

            pcm = _voiced_pcm(rate=24_000, ms=300)
            # Send in two kind-2 binary frames (matching Windows client protocol).
            mid = len(pcm) // 2
            mid -= mid % 2
            with _mock_http(handle):
                await session.receive(HEADER.pack(2, 0.1, 1) + pcm[:mid])
                await session.receive(HEADER.pack(2, 0.25, 2) + pcm[mid:])
                await session.receive(json.dumps({"type": "input.audio.end", "data": {}}))
                assert session.transcription is not None
                await session.transcription
                if session.job is not None:
                    await session.job

            assert len(captured_wav) == 1
            assert b"RIFF" in captured_wav[0]
            task_events = [e for e in ws.text_events if e["type"] == "task.updated"]
            assert any(e["data"]["title"] == "open calculator" for e in task_events)
            await session.close()

        asyncio.run(run())


# ---------------------------------------------------------------------------
# 3. OpenAI Voice TTS (Spoken Replies) & Session integration
# ---------------------------------------------------------------------------
class TestOpenAITTS:
    def test_voice_and_speed_validation(self):
        assert normalize_voice(None) == "alloy"
        assert normalize_voice("  Nova ") == "nova"
        for v in OPENAI_VOICES:
            assert normalize_voice(v) == v
        with pytest.raises(ValueError, match="unknown OpenAI voice"):
            normalize_voice("not-a-voice")
        assert normalize_voice("custom-local", vendor="openai-compatible") == "custom-local"

        assert normalize_speed(None) == 1.0
        assert normalize_speed(0.1) == 0.25
        assert normalize_speed(9.0) == 4.0
        assert normalize_speed(1.256) == 1.26
        for bad in (float("nan"), float("inf"), True):
            with pytest.raises(ValueError):
                normalize_speed(bad)

    def test_base_url_security_and_make_tts(self, monkeypatch):
        monkeypatch.setenv("OPENAI_API_KEY", FAKE_KEY)
        cfg = Config()
        assert tts_available(cfg) is True

        tts_default = make_tts("openai", cfg)
        assert isinstance(tts_default, OpenAITTS)
        assert tts_default.model == DEFAULT_TTS_MODEL

        tts_1 = make_tts("openai:tts-1", cfg, voice="coral", speed=1.2)
        assert tts_1.model == "tts-1"
        assert tts_1.voice == "coral"
        assert tts_1.speed == 1.2

        # Cleartext non-loopback refused; credentials in URL refused; loopback allowed.
        with pytest.raises(ValueError, match="cleartext"):
            OpenAITTS(api_key=FAKE_KEY, base_url="http://example.com/v1")
        with pytest.raises(ValueError, match="credentials"):
            OpenAITTS(api_key=FAKE_KEY, base_url="https://user:pass" + "@api.openai.com/v1")
        local = OpenAITTS(api_key=None, base_url="http://127.0.0.1:8880/v1", vendor="openai-compatible")
        assert local.key_missing is False

        monkeypatch.delenv("OPENAI_API_KEY", raising=False)
        assert tts_available(Config()) is False
        assert missing_tts_key(make_tts("openai:gpt-4o-mini-tts", Config())) is True

    def test_streaming_pcm_chunking_and_payload(self):
        # Emit odd-sized HTTP pieces summing to 10,001 bytes ->
        # two 4800-byte chunks + one trailing 400-byte even chunk (total 10,000 bytes).
        pieces = [b"\x01\x02" * 1500 + b"\x03", b"\x04" + b"\x05\x06" * 3499 + b"\x07"]
        assert sum(len(p) for p in pieces) == 10_001

        class _ChunkStream(httpx.AsyncByteStream):
            async def __aiter__(self):
                for p in pieces:
                    yield p

        seen_requests: list[dict] = []

        def handle(request):
            assert request.url.path == "/v1/audio/speech"
            assert request.headers["authorization"] == f"Bearer {FAKE_KEY}"
            seen_requests.append(json.loads(request.content))
            return httpx.Response(200, stream=_ChunkStream())

        async def run():
            tts = OpenAITTS("gpt-4o-mini-tts", FAKE_KEY, voice="sage", speed=1.1)
            with _mock_http(handle):
                # Blank input makes no HTTP request.
                assert [c async for c in tts.stream("   ")] == []
                assert not seen_requests

                chunks = [c async for c in tts.stream("Hello Windows " + ("x" * 5000))]

            assert len(seen_requests) == 1
            req = seen_requests[0]
            assert req["model"] == "gpt-4o-mini-tts"
            assert req["voice"] == "sage"
            assert req["response_format"] == "pcm"
            assert req["speed"] == 1.1
            assert len(req["input"]) == MAX_INPUT_CHARS

            assert [len(c) for c in chunks] == [CHUNK_BYTES, CHUNK_BYTES, 400]
            assert all(len(c) % 2 == 0 for c in chunks)

        asyncio.run(run())

    def test_tts_http_error_scrubs_key_and_missing_key_raises(self):
        async def run():
            tts_no_key = OpenAITTS("gpt-4o-mini-tts", api_key=None)
            with pytest.raises(MissingTTSKey):
                await tts_no_key.synthesize("Hello")

            def handle(_request):
                return httpx.Response(401, json={"error": {"message": f"Bad key {FAKE_KEY}"}})

            tts = OpenAITTS("tts-1", api_key=FAKE_KEY)
            with _mock_http(handle):
                with pytest.raises(RuntimeError) as exc_info:
                    await tts.synthesize("Hello")
            assert "TTS HTTP 401" in str(exc_info.value)
            assert FAKE_KEY not in str(exc_info.value)

        asyncio.run(run())

    def test_synthesize_wav_produces_valid_24khz_wav(self, tmp_path):
        raw = b"\x00\x01" * 2400

        def handle(_request):
            return httpx.Response(200, content=raw)

        async def run():
            tts = OpenAITTS("gpt-4o-mini-tts", api_key=FAKE_KEY)
            with _mock_http(handle):
                return await tts.synthesize_wav("Ready")

        wav = asyncio.run(run())
        p = tmp_path / "reply.wav"
        p.write_bytes(wav)
        pcm, rate = read_wav(p)
        assert rate == PCM_RATE
        assert pcm == raw

    def test_session_say_streams_voice_out_for_windows_tts_client(self, monkeypatch):
        monkeypatch.setenv("OPENAI_API_KEY", FAKE_KEY)

        async def run():
            ws = _FakeWS()
            session = Session(Config(), ws=ws)
            await session.create(
                {
                    "client": "freefall-windows/0.2",
                    "mode": "dry-run",
                    "modes": ["dry-run"],
                    "platform": "windows",
                    "capabilities": ["voice.out", "tts"],
                }
            )
            assert session.tts_enabled is True

            raw_pcm = b"\x10\x20" * (CHUNK_BYTES // 2)

            def handle(_request):
                return httpx.Response(200, content=raw_pcm)

            with _mock_http(handle):
                await session.emit("say", text="Done opening Notepad.")
                assert session._tts_tasks
                await asyncio.gather(*list(session._tts_tasks))

            assert any(e["type"] == "say" and e["data"]["text"] == "Done opening Notepad." for e in ws.text_events)
            frames = ws.binary_frames
            assert len(frames) == 1
            kind, _ts, seq, payload = frames[0]
            assert kind == 3  # voice_out
            assert seq == 1
            assert payload == raw_pcm
            await session.close()

        asyncio.run(run())

    def test_session_does_not_stream_tts_without_opt_in_and_falls_back_gracefully(self, monkeypatch):
        monkeypatch.delenv("FREEFALL_TTS", raising=False)
        monkeypatch.delenv("OPENAI_API_KEY", raising=False)

        async def run():
            # 1) macOS-style client (voice.out without tts): no brain TTS triggered.
            ws_mac = _FakeWS()
            s_mac = Session(Config(), ws=ws_mac)
            await s_mac.create(
                {"mode": "dry-run", "modes": ["dry-run"], "platform": "macos", "capabilities": ["voice.out"]}
            )
            assert s_mac.tts_enabled is False
            await s_mac.emit("say", text="Hello Mac")
            assert ws_mac.binary_frames == []
            await s_mac.close()

            # 2) Windows client with tts capability but missing OPENAI_API_KEY: graceful fallback.
            ws_win = _FakeWS()
            s_win = Session(Config(), ws=ws_win)
            await s_win.create(
                {"mode": "dry-run", "modes": ["dry-run"], "platform": "windows", "capabilities": ["voice.out", "tts"]}
            )
            ok = await s_win.speak_text("Fallback test")
            assert ok is False
            assert ws_win.binary_frames == []
            await s_win.close()

        asyncio.run(run())

    def test_session_stop_cancels_inflight_tts(self, monkeypatch):
        monkeypatch.setenv("FREEFALL_TTS", "fake:slow")

        async def run():
            ws = _FakeWS()
            session = Session(Config(), ws=ws)
            await session.create(
                {"mode": "dry-run", "modes": ["dry-run"], "platform": "windows", "capabilities": ["voice.out"]}
            )
            started = asyncio.Event()
            cancelled = asyncio.Event()

            class _SlowTTS(FakeTTS):
                async def stream(self, text: str):
                    started.set()
                    try:
                        await asyncio.sleep(10)
                        yield b"\x00\x00"
                    except asyncio.CancelledError:
                        cancelled.set()
                        raise

            with patch("freefall.server.session.make_tts", return_value=_SlowTTS()):
                await session.emit("say", text="Long reply")
                await asyncio.wait_for(started.wait(), timeout=2.0)
                await session.stop(notify=False)
                assert cancelled.is_set()
            await session.close()

        asyncio.run(run())

    def test_tts_cli_fake_outputs_pcm_and_missing_key_exits_cleanly(self):
        env = {k: v for k, v in os.environ.items() if k != "OPENAI_API_KEY"}

        ok = subprocess.run(
            [sys.executable, "-m", "freefall.audio.tts", "--spec", "fake:ok", "--text", "hello"],
            capture_output=True,
            env=env,
            check=False,
        )
        assert ok.returncode == 0, ok.stderr.decode("utf-8", errors="replace")
        assert len(ok.stdout) > 0
        assert len(ok.stdout) % 2 == 0

        missing = subprocess.run(
            [sys.executable, "-m", "freefall.audio.tts", "--spec", "openai:gpt-4o-mini-tts", "--text", "hello"],
            capture_output=True,
            env=env,
            check=False,
        )
        assert missing.returncode == 1
        assert missing.stdout == b""
        err = missing.stderr.decode("utf-8", errors="replace").strip()
        assert "OPENAI_API_KEY" in err
        assert "\n" not in err
        assert FAKE_KEY not in err


# ---------------------------------------------------------------------------
# 4. OpenAI Responses, OpenAI Realtime & Live on Windows
# ---------------------------------------------------------------------------
class TestOpenAIResponsesAndRealtime:
    def test_responses_missing_key_and_scrubbed_error(self, monkeypatch):
        monkeypatch.delenv("OPENAI_API_KEY", raising=False)

        async def run():
            with pytest.raises(ProviderError, match="OPENAI_API_KEY"):
                async for _ in OpenAIResponses().stream([Message("user", "hi")]):
                    pass

            def handle(_request):
                return httpx.Response(401, json={"error": {"message": f"Invalid {FAKE_KEY}"}})

            with _mock_http(handle):
                with pytest.raises(ProviderError) as exc_info:
                    async for _ in OpenAIResponses(api_key=FAKE_KEY).stream([Message("user", "hi")]):
                        pass
            assert FAKE_KEY not in str(exc_info.value)

        asyncio.run(run())

    def test_realtime_provider_missing_key_loopback_ws_and_error_scrub(self, monkeypatch):
        monkeypatch.delenv("OPENAI_API_KEY", raising=False)

        async def run():
            with pytest.raises(ProviderError, match="OPENAI_API_KEY"):
                async for _ in OpenAIRealtime().stream([Message("user", "hi")]):
                    pass

            assert _realtime_ws_url("https://api.openai.com/v1", "gpt-realtime-2.1").startswith("wss://")
            assert _realtime_ws_url("http://127.0.0.1:8080/v1", "gpt-realtime-2.1").startswith(
                "ws://127.0.0.1:8080/v1/"
            )

            ws = AsyncMock()
            ws.recv.side_effect = [
                json.dumps({"type": "error", "error": {"code": "auth", "message": f"bad {FAKE_KEY}"}})
            ]
            with patch("freefall.providers.openai_realtime.connect") as conn:
                conn.return_value.__aenter__.return_value = ws
                with pytest.raises(ProviderError) as exc_info:
                    async for _ in OpenAIRealtime(api_key=FAKE_KEY, base_url="http://127.0.0.1:8080/v1").stream(
                        [Message("user", "hi")]
                    ):
                        pass
            assert conn.call_args.kwargs["ssl"] is None
            assert FAKE_KEY not in str(exc_info.value)

        asyncio.run(run())

    def test_live_openai_speak_propagated_and_audio_streamed_on_windows(self, monkeypatch):
        monkeypatch.setenv("OPENAI_API_KEY", FAKE_KEY)

        async def run():
            cfg = Config(decider="local", grounder="", live_provider="openai-realtime:gpt-realtime-2.1")
            ws_client = _FakeWS()
            session = Session(cfg, ws=ws_client)
            await session.create(
                {
                    "client": "freefall-windows/0.2",
                    "mode": "dry-run",
                    "modes": ["dry-run"],
                    "platform": "windows",
                    "capabilities": ["ax.query", "live", "voice.out"],
                }
            )

            # Verify OpenAIRealtimeBackend url & output_modalities
            be = make_backend("openai-realtime:gpt-realtime-2.1", cfg, speak=True)
            assert isinstance(be, OpenAIRealtimeBackend)
            assert be.url().startswith("wss://api.openai.com/v1/realtime?")
            assert be.session_update("sys", [])["session"]["output_modalities"] == ["audio"]

            be_local = OpenAIRealtimeBackend(api_key=FAKE_KEY, base_url="http://127.0.0.1:9999/v1")
            assert be_local.url().startswith("ws://127.0.0.1:9999/v1/realtime?")

            # Verify Session.live_start propagates speak=True to OpenAIRealtimeBackend
            sent_updates: list[dict] = []

            async def fake_connect(self, system, tools):
                sent_updates.append(self.session_update(system, tools))

            async def fake_events(self):
                if False:
                    yield  # pragma: no cover

            with (
                patch.object(OpenAIRealtimeBackend, "connect", fake_connect),
                patch.object(OpenAIRealtimeBackend, "events", fake_events),
            ):
                await session.live_start("openai-realtime:gpt-realtime-2.1", speak=True)
                assert session.live is not None
                assert session.live.backend.speak is True
                assert sent_updates[0]["session"]["output_modalities"] == ["audio"]
                await session.live_stop()
            await session.close()

        asyncio.run(run())

    def test_live_openai_error_event_scrubs_key(self):
        async def run():
            be = OpenAIRealtimeBackend(api_key=FAKE_KEY)
            fake_ws = AsyncMock()
            fake_ws.recv.side_effect = [
                json.dumps({"type": "error", "error": {"message": f"leaked {FAKE_KEY}"}}),
            ]
            be._ws = fake_ws
            ev = await anext(be.events())
            assert ev.kind == "error"
            assert FAKE_KEY not in ev.text

        asyncio.run(run())

    def test_live_resolver_matches_windows_uia_short_roles(self):
        candidates = [
            {"role": "field", "placeholder": "Search", "x": 100, "y": 40, "w": 240, "h": 28},
            {"role": "button", "title": "Search", "x": 360, "y": 40, "w": 80, "h": 28},
            {"role": "row", "title": "Result alpha", "x": 100, "y": 100, "w": 300, "h": 24},
            {"role": "row", "title": "Result beta", "x": 100, "y": 130, "w": 300, "h": 24},
            {"role": "link", "title": "Documentation", "x": 100, "y": 200, "w": 120, "h": 20},
        ]
        btn = match_ax("the Search button", candidates)
        assert btn is not None and btn[0]["role"] == "button"

        fld = match_ax("the search field", candidates)
        assert fld is not None and fld[0]["role"] == "field"

        row2 = match_ax("the second result", candidates)
        assert row2 is not None and row2[0]["title"] == "Result beta"

        lnk = match_ax("Documentation link", candidates)
        assert lnk is not None and lnk[0]["role"] == "link"
