"""Tests for Windows brain, CLI doctor, live prompt, and local_speech parity."""

from __future__ import annotations

import asyncio
import json
import sys
from types import SimpleNamespace

from freefall.audio import local_speech
from freefall.cli import (
    _windows_app_selection,
    cmd_doctor,
    doctor_fixes,
    pointer_check,
    selected_key_report,
)
from freefall.config import Config
from freefall.live.agent import LIVE_PROMPT, LiveAgent, live_prompt
from freefall.point import PointerError


class TestLivePromptPlatform:
    def test_windows_vs_macos_vs_linux(self):
        win = live_prompt("windows")
        mac = live_prompt("macos")
        lin = live_prompt("linux")

        assert "Windows PC" in win
        assert "press ctrl+a" in win
        assert "press cmd+a" not in win

        assert "Mac" in mac
        assert "press cmd+a" in mac
        assert "press ctrl+a" not in mac

        assert "Linux PC" in lin
        assert "press ctrl+a" in lin

        assert isinstance(LIVE_PROMPT, str) and len(LIVE_PROMPT) > 50

    def test_live_agent_uses_session_platform(self):
        seen: list[str] = []

        class _Backend:
            max_fps = 1.0
            prefers_crops = False
            name = "fake-live"
            model = "fake"

            async def connect(self, prompt: str, tools) -> None:
                seen.append(prompt)

            async def close(self) -> None:
                pass

            async def events(self):
                if False:
                    yield None

        class _Clock:
            def now(self) -> float:
                return 0.0

        class _Ring:
            async def wait_for(self, _pred, timeout=5):
                await asyncio.sleep(timeout)
                return None

            def newest(self):
                return None

        session = SimpleNamespace(platform="windows", clock=_Clock(), ring=_Ring(), live=None)

        async def run():
            agent = LiveAgent(session, _Backend(), None, None)
            await agent.start()
            await agent.close()

        asyncio.run(run())
        assert len(seen) == 1
        assert "Windows PC" in seen[0]
        assert "press ctrl+a" in seen[0]


class TestLocalSpeechWindowsMessages:
    def test_windows_messages_avoid_macos_instructions(self, monkeypatch):
        monkeypatch.setattr(sys, "platform", "win32")
        no_rt = local_speech.no_runtime_message()
        unsup = local_speech.unsupported_message()

        for msg in (no_rt, unsup):
            assert 'pip install -e ".[local-stt]"' in msg
            assert "openai:gpt-4o-mini-transcribe" in msg
            assert "Freefall.dmg" not in msg
            assert "make app" not in msg

        monkeypatch.setattr(local_speech, "python_supported", lambda: True)
        monkeypatch.setattr(local_speech, "runtime_available", lambda: False)
        assert local_speech.problem("parakeet:v3") == no_rt

        monkeypatch.setattr(local_speech, "python_supported", lambda: False)
        assert local_speech.problem("parakeet:v3") == unsup


class TestWindowsDoctorParity:
    def test_windows_app_selection_reads_settings_json(self, monkeypatch, tmp_path):
        settings_dir = tmp_path / "Freefall"
        settings_dir.mkdir()
        (settings_dir / "settings.json").write_text(
            json.dumps({"provider": "openai", "model": "gpt-5.4-mini"}),
            encoding="utf-8",
        )
        monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))

        provider, saved = _windows_app_selection()
        assert provider == "openai (gpt-5.4-mini)"
        assert saved is None

        # Missing or invalid settings returns (None, None).
        assert _windows_app_selection(tmp_path / "missing.json") == (None, None)
        bad = tmp_path / "bad.json"
        bad.write_text("{not-json", encoding="utf-8")
        assert _windows_app_selection(bad) == (None, None)

    def test_selected_key_report_windows_copy(self, monkeypatch):
        monkeypatch.setattr(sys, "platform", "win32")
        cfg = Config(provider="fake:demo")
        lines = selected_key_report(cfg, "openai (gpt-5.4-mini)", None)
        joined = "\n".join(lines)
        assert "Windows Credential Manager" in joined
        assert "Freefall.app" not in joined

    def test_doctor_fixes_windows_key_hint(self, monkeypatch):
        monkeypatch.setattr(sys, "platform", "win32")
        cfg = Config(provider="openai:gpt-5.4")
        fixes = doctor_fixes([], set(), set(), cfg)
        assert fixes
        hint = fixes[0]
        assert "Freefall Settings (Windows Credential Manager)" in hint
        assert "$env:OPENAI_API_KEY" in hint
        assert "$env:OPENROUTER_API_KEY" in hint
        assert "Ollama" in hint

    def test_pointer_check_omits_mlx_on_windows(self, monkeypatch):
        monkeypatch.setattr(sys, "platform", "win32")
        cfg = Config(pointer="dexter", dexter_url="ws://127.0.0.1:8770/ws")

        async def _fail(_url, _key):
            raise PointerError("connection refused")

        status, fix = pointer_check(cfg, probe=_fail)
        assert "NOT REACHABLE" in status
        assert fix is not None
        assert "--device mlx" not in fix
        assert "dexter-server serve --host 127.0.0.1 --port 8770" in fix

    def test_cmd_doctor_windows_heading_and_settings(self, monkeypatch, tmp_path, capsys):
        monkeypatch.setattr(sys, "platform", "win32")
        settings_dir = tmp_path / "Freefall"
        settings_dir.mkdir()
        (settings_dir / "settings.json").write_text(
            json.dumps({"provider": "anthropic", "model": "claude-sonnet-4-5"}),
            encoding="utf-8",
        )
        monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))

        import freefall.cli as cli_mod

        async def _no_local(_cfg):
            return [("ollama", "not running")]

        monkeypatch.setattr(cli_mod, "_perm_checks", lambda: [])
        monkeypatch.setattr(cli_mod, "_local_servers", _no_local)
        monkeypatch.setattr(cli_mod, "_port_open", lambda _h, _p: False)
        monkeypatch.setattr(cli_mod, "agent_accounts_check", lambda: ["none"])
        monkeypatch.setattr(cli_mod, "voice_check", lambda _cfg: ("fake:stt", None))
        monkeypatch.setattr(cli_mod, "chatgpt_plan_check", lambda _cfg: ("not found", None))

        args = SimpleNamespace(
            provider="fake:demo",
            decider="local",
            stt=None,
            stt_language=None,
            pointer="off",
            ping=False,
            ping_spec=None,
        )
        assert cmd_doctor(args) == 0
        out = capsys.readouterr().out
        assert "Agent CLIs signed in on this PC (their own status command only):" in out
        assert "on this Mac" not in out
        assert "anthropic (claude-sonnet-4-5)" in out
        assert "Windows Credential Manager" in out
