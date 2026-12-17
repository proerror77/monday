"""Minimal zero-dependency RFC-6455 asyncio WebSocket client (pure Python stdlib)."""

from __future__ import annotations

import asyncio
import base64
import os
import ssl
import struct
import urllib.parse
from typing import Optional

_WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
_MAX_FRAME_BYTES = 8 * 1024 * 1024


def rfc6455_accept_key(sec_websocket_key: str) -> str:
    """Compute RFC 6455 Section 1.3 Sec-WebSocket-Accept handshake framing digest."""
    msg = bytearray((sec_websocket_key + _WS_GUID).encode("ascii"))
    bit_len = len(msg) * 8
    msg.append(0x80)
    while (len(msg) % 64) != 56:
        msg.append(0)
    msg.extend(struct.pack(">Q", bit_len))

    h0, h1, h2, h3, h4 = (
        0x67452301,
        0xEFCDAB89,
        0x98BADCFE,
        0x10325476,
        0xC3D2E1F0,
    )
    for offset in range(0, len(msg), 64):
        w = list(struct.unpack(">16I", msg[offset : offset + 64]))
        for i in range(16, 80):
            x = w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]
            w.append(((x << 1) | (x >> 31)) & 0xFFFFFFFF)
        a, b, c, d, e = h0, h1, h2, h3, h4
        for i in range(80):
            if i < 20:
                f = (b & c) | ((~b) & d)
                k = 0x5A827999
            elif i < 40:
                f = b ^ c ^ d
                k = 0x6ED9EBA1
            elif i < 60:
                f = (b & c) | (b & d) | (c & d)
                k = 0x8F1BBCDC
            else:
                f = b ^ c ^ d
                k = 0xCA62C1D6
            temp = ((((a << 5) | (a >> 27)) & 0xFFFFFFFF) + f + e + k + w[i]) & 0xFFFFFFFF
            e, d, c, b, a = d, c, ((b << 30) | (b >> 2)) & 0xFFFFFFFF, a, temp
        h0 = (h0 + a) & 0xFFFFFFFF
        h1 = (h1 + b) & 0xFFFFFFFF
        h2 = (h2 + c) & 0xFFFFFFFF
        h3 = (h3 + d) & 0xFFFFFFFF
        h4 = (h4 + e) & 0xFFFFFFFF

    digest = struct.pack(">5I", h0, h1, h2, h3, h4)
    return base64.b64encode(digest).decode("ascii")


class WebSocketError(RuntimeError):
    """Raised on RFC-6455 protocol or transport failure."""


class AsyncWebSocketClient:
    """Zero-dependency TLS WebSocket client for Bybit V5 public streams."""

    def __init__(
        self,
        url: str,
        *,
        allowed_hosts: Optional[frozenset[str]] = None,
        connect_timeout: float = 10.0,
    ) -> None:
        parsed = urllib.parse.urlparse(url)
        if parsed.scheme not in ("wss", "ws"):
            raise WebSocketError(f"unsupported WebSocket scheme: {parsed.scheme!r}")
        if not parsed.hostname:
            raise WebSocketError(f"missing WebSocket hostname in {url!r}")
        if allowed_hosts is not None and parsed.hostname not in allowed_hosts:
            raise WebSocketError(f"disallowed WebSocket host: {parsed.hostname!r}")
        if parsed.scheme == "ws" and parsed.hostname not in ("127.0.0.1", "localhost", "::1"):
            raise WebSocketError("plaintext ws:// is permitted only on localhost for tests")

        self.url = url
        self.scheme = parsed.scheme
        self.host = parsed.hostname
        self.port = parsed.port or (443 if parsed.scheme == "wss" else 80)
        self.path = parsed.path or "/"
        if parsed.query:
            self.path = f"{self.path}?{parsed.query}"
        self.connect_timeout = connect_timeout
        self._reader: Optional[asyncio.StreamReader] = None
        self._writer: Optional[asyncio.StreamWriter] = None
        self._closed = False

    async def connect(self) -> None:
        ssl_ctx = ssl.create_default_context() if self.scheme == "wss" else None
        self._reader, self._writer = await asyncio.wait_for(
            asyncio.open_connection(
                self.host,
                self.port,
                ssl=ssl_ctx,
                server_hostname=self.host if ssl_ctx is not None else None,
                limit=_MAX_FRAME_BYTES,
            ),
            timeout=self.connect_timeout,
        )
        key_b64 = base64.b64encode(os.urandom(16)).decode("ascii")
        expected_accept = rfc6455_accept_key(key_b64)

        host_hdr = (
            self.host
            if (self.scheme == "wss" and self.port == 443) or (self.scheme == "ws" and self.port == 80)
            else f"{self.host}:{self.port}"
        )
        req = (
            f"GET {self.path} HTTP/1.1\r\n"
            f"Host: {host_hdr}\r\n"
            f"Upgrade: websocket\r\n"
            f"Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key_b64}\r\n"
            f"Sec-WebSocket-Version: 13\r\n"
            f"User-Agent: monday-deep-wick-live/1.0\r\n"
            f"\r\n"
        ).encode("ascii")
        self._writer.write(req)
        await asyncio.wait_for(self._writer.drain(), timeout=self.connect_timeout)

        try:
            raw_hdr = await asyncio.wait_for(
                self._reader.readuntil(b"\r\n\r\n"), timeout=self.connect_timeout
            )
        except (asyncio.IncompleteReadError, EOFError) as exc:
            raise WebSocketError(f"WebSocket handshake EOF: {exc}") from exc
        lines = raw_hdr.decode("latin-1").split("\r\n")
        if not lines or " 101 " not in lines[0]:
            raise WebSocketError(f"WebSocket handshake rejected: {lines[0] if lines else 'empty'}")
        headers = {}
        for ln in lines[1:]:
            if ":" in ln:
                k, v = ln.split(":", 1)
                headers[k.strip().lower()] = v.strip()
        if headers.get("sec-websocket-accept") != expected_accept:
            raise WebSocketError("WebSocket Sec-WebSocket-Accept validation failed")
        self._closed = False

    async def _send_frame(self, opcode: int, payload: bytes) -> None:
        if self._writer is None or self._closed:
            raise WebSocketError("WebSocket is not connected")
        mask_key = os.urandom(4)
        n = len(payload)
        header = bytearray([0x80 | (opcode & 0x0F)])
        if n < 126:
            header.append(0x80 | n)
        elif n < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", n))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", n))
        header.extend(mask_key)
        masked = bytes(b ^ mask_key[i & 3] for i, b in enumerate(payload))
        self._writer.write(bytes(header) + masked)
        await self._writer.drain()

    async def send_text(self, text: str) -> None:
        await self._send_frame(0x1, text.encode("utf-8"))

    async def send_pong(self, payload: bytes = b"") -> None:
        await self._send_frame(0xA, payload[:125])

    async def _read_exact(self, n: int, timeout: float) -> bytes:
        assert self._reader is not None
        try:
            return await asyncio.wait_for(self._reader.readexactly(n), timeout=timeout)
        except (asyncio.IncompleteReadError, EOFError) as exc:
            raise WebSocketError(f"WebSocket stream closed unexpectedly (EOF): {exc}") from exc

    async def recv_text(self, timeout: float = 20.0) -> str:
        if self._reader is None or self._closed:
            raise WebSocketError("WebSocket is not connected")
        chunks: list[bytes] = []
        msg_opcode: Optional[int] = None

        while True:
            hdr = await self._read_exact(2, timeout)
            b1, b2 = hdr[0], hdr[1]
            fin = bool(b1 & 0x80)
            opcode = b1 & 0x0F
            masked = bool(b2 & 0x80)
            length = b2 & 0x7F
            if length == 126:
                length = struct.unpack("!H", await self._read_exact(2, timeout))[0]
            elif length == 127:
                length = struct.unpack("!Q", await self._read_exact(8, timeout))[0]
            if length > _MAX_FRAME_BYTES:
                raise WebSocketError(f"WebSocket frame too large: {length} bytes")
            mask_key = await self._read_exact(4, timeout) if masked else b""
            data = await self._read_exact(length, timeout) if length else b""
            if masked:
                data = bytes(b ^ mask_key[i & 3] for i, b in enumerate(data))

            if opcode == 0x9:  # Ping
                await self.send_pong(data)
                continue
            if opcode == 0xA:  # Pong
                continue
            if opcode == 0x8:  # Close
                await self.close()
                raise WebSocketError("WebSocket closed by peer")

            if opcode in (0x1, 0x2):
                msg_opcode = opcode
                chunks = [data]
            elif opcode == 0x0:
                if msg_opcode is None:
                    raise WebSocketError("unexpected WebSocket continuation frame")
                chunks.append(data)
            else:
                raise WebSocketError(f"unsupported WebSocket opcode: {opcode}")

            if fin:
                full = b"".join(chunks)
                return full.decode("utf-8", errors="replace")

    async def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        writer = self._writer
        self._writer = None
        self._reader = None
        if writer is not None:
            try:
                writer.close()
                await asyncio.wait_for(writer.wait_closed(), timeout=2.0)
            except Exception:
                pass
