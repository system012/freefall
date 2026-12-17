"""LAN Phone Microphone bridge for Freefall (HTTPS + WSS on one port).

Lets an iPhone (or any phone) act as a high-quality 24 kHz mono PCM16LE
microphone for Freefall using only Safari — no phone app and no Windows
virtual audio driver required.

Architecture:
- Single HTTPS + WSS server on ``0.0.0.0:<port>`` (default 7339) with a
  cached self-signed TLS certificate (SAN includes the machine's LAN IPv4
  address(es) and ``localhost``) so iOS Safari allows ``getUserMedia`` after
  accepting the cert once.
- Plain loopback-only TCP bridge on ``127.0.0.1:<bridge_port>`` (default 7340)
  for the native Freefall client, using simple 5-byte framed messages:
    ``<uint32_le payload_len><uint8 tag><payload>``
  Tags (server -> client):
    0x01: PCM16LE 24 kHz mono audio chunk
    0x02: Phone UI toggled mic ON
    0x03: Phone UI toggled mic OFF
    0x04: UTF-8 status string (e.g. ``connected`` / ``disconnected``)
  Tags (client -> server):
    0x10: PC listening ON (syncs phone UI & enables streaming)
    0x11: PC listening OFF (syncs phone UI & mutes streaming)
"""

from __future__ import annotations

import argparse
import asyncio
import datetime
import http
import ipaddress
import json
import os
import socket
import ssl
import struct
import sys
from pathlib import Path

from websockets.asyncio.server import ServerConnection, serve
from websockets.datastructures import Headers
from websockets.http11 import Response

TAG_AUDIO_PCM = 0x01
TAG_PHONE_TOGGLE_ON = 0x02
TAG_PHONE_TOGGLE_OFF = 0x03
TAG_PHONE_STATUS = 0x04
TAG_PC_START = 0x10
TAG_PC_STOP = 0x11

DEFAULT_PORT = 7339
DEFAULT_BRIDGE_PORT = 7340


def detect_lan_ipv4() -> str:
    """Return the primary local LAN IPv4 address (no packets actually sent)."""
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
            s.connect(("192.0.2.1", 80))
            ip = s.getsockname()[0]
            if ip and not ip.startswith("127."):
                return ip
    except OSError:
        pass
    try:
        host_ip = socket.gethostbyname(socket.gethostname())
        if host_ip and not host_ip.startswith("127."):
            return host_ip
    except OSError:
        pass
    return "127.0.0.1"


def default_cert_dir() -> Path:
    local = os.environ.get("LOCALAPPDATA")
    if local:
        return Path(local) / "Freefall"
    return Path.home() / ".config" / "freefall"


def ensure_self_signed_cert(cert_dir: Path, lan_ip: str) -> tuple[Path, Path]:
    """Generate (or reuse) a self-signed TLS cert valid for ``lan_ip`` and localhost."""
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import rsa
    from cryptography.x509.oid import NameOID

    cert_dir.mkdir(parents=True, exist_ok=True)
    cert_path = cert_dir / "phone_mic_cert.pem"
    key_path = cert_dir / "phone_mic_key.pem"
    meta_path = cert_dir / "phone_mic_ip.txt"

    if cert_path.is_file() and key_path.is_file() and meta_path.is_file():
        if meta_path.read_text(encoding="utf-8").strip() == lan_ip:
            return cert_path, key_path

    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    subject = issuer = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "Freefall Phone Mic")])
    now = datetime.datetime.now(datetime.timezone.utc)
    san_entries: list[x509.GeneralName] = [
        x509.DNSName("localhost"),
        x509.IPAddress(ipaddress.ip_address("127.0.0.1")),
    ]
    try:
        parsed_ip = ipaddress.ip_address(lan_ip)
        if lan_ip != "127.0.0.1":
            san_entries.append(x509.IPAddress(parsed_ip))
    except ValueError:
        pass

    cert = (
        x509.CertificateBuilder()
        .subject_name(subject)
        .issuer_name(issuer)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(minutes=5))
        .not_valid_after(now + datetime.timedelta(days=365))
        .add_extension(x509.SubjectAlternativeName(san_entries), critical=False)
        .sign(key, hashes.SHA256())
    )
    key_path.write_bytes(
        key.private_bytes(
            encoding=serialization.Encoding.PEM,
            format=serialization.PrivateFormat.TraditionalOpenSSL,
            encryption_algorithm=serialization.NoEncryption(),
        )
    )
    cert_path.write_bytes(cert.public_bytes(serialization.Encoding.PEM))
    meta_path.write_text(lan_ip, encoding="utf-8")
    return cert_path, key_path


def pack_frame(tag: int, payload: bytes = b"") -> bytes:
    return struct.pack("<IB", len(payload), tag) + payload


_MOBILE_HTML = r"""<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, maximum-scale=1, user-scalable=no">
<title>Freefall Phone Mic</title>
<style>
  :root { --bg: #0f1115; --card: #181c24; --accent: #ff6b4a; --ok: #34d399; --muted: #8b95a5; --ink: #f3f5f8; }
  * { box-sizing: border-box; -webkit-tap-highlight-color: transparent; }
  body {
    margin: 0; min-height: 100dvh; display: flex; flex-direction: column;
    align-items: center; justify-content: center; gap: 28px; padding: 24px;
    background: var(--bg); color: var(--ink);
    font-family: -apple-system, BlinkMacSystemFont, "SF Pro Display", system-ui, sans-serif;
  }
  .badge {
    display: inline-flex; align-items: center; gap: 8px; padding: 8px 16px;
    border-radius: 999px; background: var(--card); font-size: 14px; color: var(--muted);
  }
  .dot { width: 9px; height: 9px; border-radius: 50%; background: var(--muted); }
  .dot.ok { background: var(--ok); }
  .dot.live { background: var(--accent); box-shadow: 0 0 12px var(--accent); }
  .ring {
    width: 210px; height: 210px; border-radius: 50%;
    display: flex; align-items: center; justify-content: center;
    background: radial-gradient(circle, rgba(255,107,74,0.18) 0%, rgba(255,107,74,0) 70%);
    transition: transform 80ms ease-out;
  }
  button.mic {
    width: 156px; height: 156px; border-radius: 50%; border: 3px solid var(--accent);
    background: var(--card); color: var(--ink); font-size: 18px; font-weight: 600;
    display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 8px;
    cursor: pointer; transition: background 150ms, transform 120ms, box-shadow 150ms;
  }
  button.mic.on {
    background: var(--accent); color: #fff;
    box-shadow: 0 0 36px rgba(255,107,74,0.55);
  }
  button.mic:active { transform: scale(0.95); }
  svg { width: 42px; height: 42px; fill: currentColor; }
  .hint { color: var(--muted); font-size: 14px; text-align: center; max-width: 300px; line-height: 1.45; }
  .err { color: #fca5a5; font-size: 13px; text-align: center; max-width: 320px; min-height: 18px; }
</style>
</head>
<body>
  <div class="badge"><span id="dot" class="dot"></span><span id="status">Connecting…</span></div>
  <div id="ring" class="ring">
    <button id="micBtn" class="mic" type="button" aria-label="Toggle microphone">
      <svg viewBox="0 0 24 24"><path d="M12 14a3 3 0 0 0 3-3V5a3 3 0 1 0-6 0v6a3 3 0 0 0 3 3zm5-3a1 1 0 1 0-2 0 3 3 0 0 1-6 0 1 1 0 1 0-2 0 5 5 0 0 0 4 4.9V19H8a1 1 0 1 0 0 2h8a1 1 0 1 0 0-2h-3v-3.1A5 5 0 0 0 17 11z"/></svg>
      <span id="btnLabel">Tap to Talk</span>
    </button>
  </div>
  <div class="hint">Tap to toggle audio ON / OFF.<br>You can also toggle from Freefall on your PC.</div>
  <div id="err" class="err"></div>
<script>
const TARGET_SR = 24000;
const CHUNK_SAMPLES = 960; // 40ms @ 24kHz
let ws = null;
let audioCtx = null;
let stream = null;
let processor = null;
let streaming = false;
let pending = [];

const dot = document.getElementById('dot');
const statusEl = document.getElementById('status');
const micBtn = document.getElementById('micBtn');
const btnLabel = document.getElementById('btnLabel');
const ring = document.getElementById('ring');
const errEl = document.getElementById('err');

function setStatus(text, cls) {
  statusEl.textContent = text;
  dot.className = 'dot' + (cls ? ' ' + cls : '');
}

function setStreamingUI(on) {
  streaming = on;
  micBtn.classList.toggle('on', on);
  btnLabel.textContent = on ? 'Listening…' : 'Tap to Talk';
  if (ws && ws.readyState === WebSocket.OPEN) {
    setStatus(on ? 'Listening (24 kHz)' : 'Connected to PC', on ? 'live' : 'ok');
  }
  if (!on) ring.style.transform = 'scale(1)';
}

function downsampleTo24k(input, inRate) {
  if (inRate === TARGET_SR) {
    const out = new Int16Array(input.length);
    for (let i = 0; i < input.length; i++) {
      const s = Math.max(-1, Math.min(1, input[i]));
      out[i] = s < 0 ? s * 0x8000 : s * 0x7fff;
    }
    return out;
  }
  const ratio = inRate / TARGET_SR;
  const outLen = Math.floor(input.length / ratio);
  const out = new Int16Array(outLen);
  for (let i = 0; i < outLen; i++) {
    const pos = i * ratio;
    const idx = Math.floor(pos);
    const frac = pos - idx;
    const a = input[idx] || 0;
    const b = input[Math.min(idx + 1, input.length - 1)] || 0;
    const s = Math.max(-1, Math.min(1, a + (b - a) * frac));
    out[i] = s < 0 ? s * 0x8000 : s * 0x7fff;
  }
  return out;
}

async function ensureAudio() {
  if (audioCtx && stream) {
    if (audioCtx.state === 'suspended') await audioCtx.resume();
    return;
  }
  stream = await navigator.mediaDevices.getUserMedia({
    audio: { channelCount: 1, echoCancellation: true, noiseSuppression: true, autoGainControl: true }
  });
  const AC = window.AudioContext || window.webkitAudioContext;
  audioCtx = new AC();
  if (audioCtx.state === 'suspended') await audioCtx.resume();
  const src = audioCtx.createMediaStreamSource(stream);
  processor = audioCtx.createScriptProcessor(2048, 1, 1);
  processor.onaudioprocess = (ev) => {
    if (!streaming || !ws || ws.readyState !== WebSocket.OPEN) return;
    const ch = ev.inputBuffer.getChannelData(0);
    let sum = 0;
    for (let i = 0; i < ch.length; i++) sum += ch[i] * ch[i];
    const rms = Math.sqrt(sum / ch.length);
    const scale = 1 + Math.min(0.28, rms * 2.2);
    ring.style.transform = `scale(${scale.toFixed(3)})`;
    const pcm = downsampleTo24k(ch, audioCtx.sampleRate);
    for (let i = 0; i < pcm.length; i++) pending.push(pcm[i]);
    while (pending.length >= CHUNK_SAMPLES) {
      const slice = new Int16Array(pending.splice(0, CHUNK_SAMPLES));
      ws.send(slice.buffer);
    }
  };
  const silentGain = audioCtx.createGain();
  silentGain.gain.value = 0;
  src.connect(processor);
  processor.connect(silentGain);
  silentGain.connect(audioCtx.destination);
}

function connectWs() {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  ws = new WebSocket(`${proto}//${location.host}/ws`);
  ws.binaryType = 'arraybuffer';
  ws.onopen = () => {
    errEl.textContent = '';
    setStatus(streaming ? 'Listening (24 kHz)' : 'Connected to PC', streaming ? 'live' : 'ok');
  };
  ws.onmessage = async (ev) => {
    if (typeof ev.data !== 'string') return;
    try {
      const msg = JSON.parse(ev.data);
      if (msg.cmd === 'start') {
        await ensureAudio();
        pending = [];
        setStreamingUI(true);
      } else if (msg.cmd === 'stop') {
        pending = [];
        setStreamingUI(false);
      }
    } catch (e) {
      errEl.textContent = String(e);
    }
  };
  ws.onclose = () => {
    setStreamingUI(false);
    setStatus('Reconnecting…', '');
    setTimeout(connectWs, 1500);
  };
  ws.onerror = () => { errEl.textContent = 'WebSocket error — retrying…'; };
}

micBtn.addEventListener('click', async () => {
  errEl.textContent = '';
  try {
    await ensureAudio();
    const next = !streaming;
    pending = [];
    setStreamingUI(next);
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ event: next ? 'toggle_on' : 'toggle_off' }));
    }
  } catch (e) {
    setStreamingUI(false);
    errEl.textContent = 'Microphone permission denied or unavailable: ' + e.message;
  }
});

connectWs();
</script>
</body>
</html>
""".encode("utf-8")


class PhoneMicBridge:
    """Bridges one Safari phone client (WSS) to local Freefall app (loopback TCP)."""

    def __init__(self, lan_ip: str, port: int = DEFAULT_PORT, bridge_port: int = DEFAULT_BRIDGE_PORT):
        self.lan_ip = lan_ip
        self.port = port
        self.bridge_port = bridge_port
        self.phone_ws: ServerConnection | None = None
        self.pc_writers: set[asyncio.StreamWriter] = set()
        self.pc_listening: bool = False

    def url(self) -> str:
        return f"https://{self.lan_ip}:{self.port}"

    async def broadcast_to_pc(self, tag: int, payload: bytes = b"") -> None:
        frame = pack_frame(tag, payload)
        dead: list[asyncio.StreamWriter] = []
        for w in list(self.pc_writers):
            try:
                w.write(frame)
                await w.drain()
            except OSError:
                dead.append(w)
        for w in dead:
            self.pc_writers.discard(w)
            try:
                w.close()
            except OSError:
                pass

    async def send_phone_cmd(self, cmd: str) -> None:
        ws = self.phone_ws
        if ws is None:
            return
        try:
            await ws.send(json.dumps({"cmd": cmd}))
        except Exception:
            pass

    def process_http_request(self, _conn: ServerConnection, request) -> Response | None:
        if request.path in ("/", "/index.html"):
            return Response(
                http.HTTPStatus.OK,
                "OK",
                Headers([("Content-Type", "text/html; charset=utf-8"), ("Cache-Control", "no-store")]),
                _MOBILE_HTML,
            )
        if request.path == "/health":
            body = json.dumps({"ok": True, "url": self.url(), "phone_connected": self.phone_ws is not None}).encode()
            return Response(
                http.HTTPStatus.OK,
                "OK",
                Headers([("Content-Type", "application/json")]),
                body,
            )
        return None

    async def handle_phone_ws(self, ws: ServerConnection) -> None:
        self.phone_ws = ws
        await self.broadcast_to_pc(TAG_PHONE_STATUS, b"connected")
        if self.pc_listening:
            await self.send_phone_cmd("start")
        try:
            async for message in ws:
                if isinstance(message, (bytes, bytearray)):
                    if message:
                        await self.broadcast_to_pc(TAG_AUDIO_PCM, bytes(message))
                elif isinstance(message, str):
                    try:
                        data = json.loads(message)
                    except json.JSONDecodeError:
                        continue
                    ev = data.get("event")
                    if ev == "toggle_on":
                        self.pc_listening = True
                        await self.broadcast_to_pc(TAG_PHONE_TOGGLE_ON)
                    elif ev == "toggle_off":
                        self.pc_listening = False
                        await self.broadcast_to_pc(TAG_PHONE_TOGGLE_OFF)
        except Exception:
            pass
        finally:
            if self.phone_ws is ws:
                self.phone_ws = None
                await self.broadcast_to_pc(TAG_PHONE_STATUS, b"disconnected")

    async def handle_pc_client(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        self.pc_writers.add(writer)
        status = b"connected" if self.phone_ws is not None else b"disconnected"
        try:
            writer.write(pack_frame(TAG_PHONE_STATUS, status))
            await writer.drain()
            while True:
                hdr = await reader.readexactly(5)
                length, tag = struct.unpack("<IB", hdr)
                if length > 1_048_576:
                    break
                if length:
                    await reader.readexactly(length)
                if tag == TAG_PC_START:
                    self.pc_listening = True
                    await self.send_phone_cmd("start")
                elif tag == TAG_PC_STOP:
                    self.pc_listening = False
                    await self.send_phone_cmd("stop")
        except (asyncio.IncompleteReadError, ConnectionError, OSError):
            pass
        finally:
            self.pc_writers.discard(writer)
            try:
                writer.close()
            except OSError:
                pass


async def run_server(
    port: int = DEFAULT_PORT,
    bridge_port: int = DEFAULT_BRIDGE_PORT,
    cert_dir: Path | None = None,
) -> None:
    lan_ip = detect_lan_ipv4()
    cert_path, key_path = ensure_self_signed_cert(cert_dir or default_cert_dir(), lan_ip)
    ssl_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ssl_ctx.load_cert_chain(certfile=str(cert_path), keyfile=str(key_path))

    bridge = PhoneMicBridge(lan_ip=lan_ip, port=port, bridge_port=bridge_port)
    tcp_server = await asyncio.start_server(bridge.handle_pc_client, "127.0.0.1", bridge_port)
    async with (
        tcp_server,
        serve(
            bridge.handle_phone_ws,
            "0.0.0.0",
            port,
            ssl=ssl_ctx,
            process_request=bridge.process_http_request,
        ),
    ):
        print(f"FREEFALL_PHONE_MIC_URL={bridge.url()}", flush=True)
        await asyncio.Future()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Freefall LAN Phone Microphone HTTPS+WSS server")
    parser.add_argument("--port", type=int, default=DEFAULT_PORT)
    parser.add_argument("--bridge-port", type=int, default=DEFAULT_BRIDGE_PORT)
    args = parser.parse_args(argv)
    try:
        asyncio.run(run_server(port=args.port, bridge_port=args.bridge_port))
    except KeyboardInterrupt:
        return 0
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
