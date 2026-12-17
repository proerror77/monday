"""Minimal zero-dependency RFC-6455 asyncio WebSocket client (pure Python stdlib)."""

from __future__ import annotations

import asyncio
import base64
import os
import ssl
import struct
import time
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
        self._rx_buf = bytearray()
        self._frag_opcode: Optional[int] = None
        self._frag_chunks: list[bytes] = []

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
        self._rx_buf.clear()
        self._frag_opcode = None
        self._frag_chunks.clear()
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

    def _try_pop_frame(self) -> Optional[tuple[bool, int, bytes]]:
        """Parse one complete RFC-6455 frame from _rx_buf without consuming partial bytes."""
        buf = self._rx_buf
        if len(buf) < 2:
            return None
        b1, b2 = buf[0], buf[1]
        fin = bool(b1 & 0x80)
        opcode = b1 & 0x0F
        masked = bool(b2 & 0x80)
        length = b2 & 0x7F
        pos = 2
        if length == 126:
            if len(buf) < pos + 2:
                return None
            length = struct.unpack("!H", buf[pos : pos + 2])[0]
            pos += 2
        elif length == 127:
            if len(buf) < pos + 8:
                return None
            length = struct.unpack("!Q", buf[pos : pos + 8])[0]
            pos += 8
        if length > _MAX_FRAME_BYTES:
            raise WebSocketError(f"WebSocket frame too large: {length} bytes")
        mask_len = 4 if masked else 0
        total_len = pos + mask_len + length
        if len(buf) < total_len:
            return None
        mask_key = bytes(buf[pos : pos + mask_len]) if masked else b""
        pos += mask_len
        data = bytes(buf[pos : pos + length])
        del buf[:total_len]
        if masked:
            data = bytes(b ^ mask_key[i & 3] for i, b in enumerate(data))
        return fin, opcode, data

    async def recv_text(self, timeout: float = 20.0) -> str:
        """Receive one complete WebSocket text message, preserving partial frame & fragment state across timeouts."""
        if self._reader is None or self._closed:
            raise WebSocketError("WebSocket is not connected")
        deadline = time.monotonic() + timeout

        while True:
            frame = self._try_pop_frame()
            if frame is None:
                rem = deadline - time.monotonic()
                if rem <= 0.0:
                    raise asyncio.TimeoutError()
                chunk = await asyncio.wait_for(self._reader.read(65536), timeout=rem)
                if not chunk:
                    raise WebSocketError("WebSocket stream closed unexpectedly (EOF)")
                self._rx_buf.extend(chunk)
                continue

            fin, opcode, data = frame
            if opcode == 0x9:  # Ping
                await self.send_pong(data)
                continue
            if opcode == 0xA:  # Pong
                continue
            if opcode == 0x8:  # Close
                await self.close()
                raise WebSocketError("WebSocket closed by peer")

            if opcode in (0x1, 0x2):
                if self._frag_opcode is not None:
                    raise WebSocketError("unexpected new data frame before previous fragmented message finished")
                self._frag_opcode = opcode
                self._frag_chunks = [data]
            elif opcode == 0x0:
                if self._frag_opcode is None:
                    raise WebSocketError("unexpected WebSocket continuation frame")
                if sum(len(c) for c in self._frag_chunks) + len(data) > _MAX_FRAME_BYTES:
                    raise WebSocketError("fragmented WebSocket message exceeds max frame size")
                self._frag_chunks.append(data)
            else:
                raise WebSocketError(f"unsupported WebSocket opcode: {opcode}")

            if fin:
                full = b"".join(self._frag_chunks)
                self._frag_opcode = None
                self._frag_chunks = []
                return full.decode("utf-8", errors="replace")

    async def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        self._rx_buf.clear()
        self._frag_opcode = None
        self._frag_chunks.clear()
        writer = self._writer
        self._writer = None
        self._reader = None
        if writer is not None:
            try:
                writer.close()
                await asyncio.wait_for(writer.wait_closed(), timeout=2.0)
            except Exception:
                pass
