"""Unit tests for the LAN Phone Microphone HTTPS+WSS bridge."""

from __future__ import annotations

import asyncio
import json
import ssl
import struct

import websockets

from freefall.audio import phone_mic


def test_ensure_self_signed_cert_generates_and_reuses(tmp_path):
    cert1, key1 = phone_mic.ensure_self_signed_cert(tmp_path, "192.168.1.50")
    assert cert1.is_file() and key1.is_file()
    mtime1 = cert1.stat().st_mtime_ns
    cert2, key2 = phone_mic.ensure_self_signed_cert(tmp_path, "192.168.1.50")
    assert cert2 == cert1 and key2 == key1
    assert cert2.stat().st_mtime_ns == mtime1


def test_pack_frame_format():
    raw = phone_mic.pack_frame(phone_mic.TAG_AUDIO_PCM, b"\x01\x02\x03\x04")
    length, tag = struct.unpack("<IB", raw[:5])
    assert length == 4
    assert tag == phone_mic.TAG_AUDIO_PCM
    assert raw[5:] == b"\x01\x02\x03\x04"


def test_phone_mic_bridge_end_to_end(tmp_path):
    async def go():
        cert_path, key_path = phone_mic.ensure_self_signed_cert(tmp_path, "127.0.0.1")
        server_ssl = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        server_ssl.load_cert_chain(certfile=str(cert_path), keyfile=str(key_path))
        client_ssl = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        client_ssl.check_hostname = False
        client_ssl.verify_mode = ssl.CERT_NONE

        bridge = phone_mic.PhoneMicBridge(lan_ip="127.0.0.1", port=0, bridge_port=0)
        tcp_server = await asyncio.start_server(bridge.handle_pc_client, "127.0.0.1", 0)
        bridge_port = tcp_server.sockets[0].getsockname()[1]

        async with (
            tcp_server,
            websockets.asyncio.server.serve(
                bridge.handle_phone_ws,
                "127.0.0.1",
                0,
                ssl=server_ssl,
                process_request=bridge.process_http_request,
            ) as ws_server,
        ):
            ws_port = ws_server.sockets[0].getsockname()[1]

            # Connect loopback PC client.
            reader, writer = await asyncio.open_connection("127.0.0.1", bridge_port)
            hdr = await reader.readexactly(5)
            length, tag = struct.unpack("<IB", hdr)
            assert tag == phone_mic.TAG_PHONE_STATUS
            assert await reader.readexactly(length) == b"disconnected"

            # Connect simulated iPhone Safari WSS client.
            async with websockets.connect(f"wss://127.0.0.1:{ws_port}/ws", ssl=client_ssl) as phone_ws:
                hdr = await reader.readexactly(5)
                length, tag = struct.unpack("<IB", hdr)
                assert tag == phone_mic.TAG_PHONE_STATUS
                assert await reader.readexactly(length) == b"connected"

                # Phone toggles ON and sends PCM chunk.
                await phone_ws.send(json.dumps({"event": "toggle_on"}))
                hdr = await reader.readexactly(5)
                length, tag = struct.unpack("<IB", hdr)
                assert length == 0 and tag == phone_mic.TAG_PHONE_TOGGLE_ON

                pcm = b"\x10\x00" * 960
                await phone_ws.send(pcm)
                hdr = await reader.readexactly(5)
                length, tag = struct.unpack("<IB", hdr)
                assert tag == phone_mic.TAG_AUDIO_PCM and length == len(pcm)
                assert await reader.readexactly(length) == pcm

                # PC sends STOP -> phone receives JSON {"cmd": "stop"}.
                writer.write(phone_mic.pack_frame(phone_mic.TAG_PC_STOP))
                await writer.drain()
                msg = json.loads(await asyncio.wait_for(phone_ws.recv(), timeout=2.0))
                assert msg == {"cmd": "stop"}

            writer.close()
            await writer.wait_closed()

    asyncio.run(go())
