#!/usr/bin/env python3
"""Deterministic offline HTTP edge-case server for RyOS guest probes."""

from __future__ import annotations

import socket
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit

SMALL = b"RYOS_HTTP_EDGE_OK\n"
LARGE = (b"RYOS0123456789abcdef" * 120000)[: 2 * 1024 * 1024]


class EdgeHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "RyOSHttpEdge/1.0"

    def log_message(self, fmt: str, *args: object) -> None:
        sys.stderr.write("[http-edge] %s %s\n" % (self.address_string(), fmt % args))

    def _fixed(self, body: bytes, status: int = 200, extra: dict[str, str] | None = None) -> None:
        self.send_response(status)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        for key, value in (extra or {}).items():
            self.send_header(key, value)
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:  # noqa: N802
        path = urlsplit(self.path).path
        if path == "/plain":
            self._fixed(SMALL)
            return
        if path.startswith("/redirect/"):
            try:
                status = int(path.rsplit("/", 1)[1])
            except ValueError:
                status = 302
            if status not in (301, 302, 307, 308):
                self.send_error(400)
                return
            self.send_response(status)
            self.send_header("Location", "/plain")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if path == "/redirect-loop":
            self.send_response(302)
            self.send_header("Location", "/redirect-loop")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if path == "/chunked":
            self.send_response(200)
            self.send_header("Transfer-Encoding", "chunked")
            self.send_header("Connection", "close")
            self.end_headers()
            for chunk in (b"RYOS_", b"HTTP_", b"CHUNKED_", b"OK\n"):
                self.wfile.write(f"{len(chunk):x}\r\n".encode("ascii"))
                self.wfile.write(chunk + b"\r\n")
                self.wfile.flush()
            self.wfile.write(b"0\r\n\r\n")
            return
        if path in ("/large", "/range", "/drop"):
            body = LARGE
            range_header = self.headers.get("Range")
            start = 0
            if range_header and range_header.startswith("bytes="):
                try:
                    start = int(range_header[6:].split("-", 1)[0])
                except ValueError:
                    self.send_error(400)
                    return
                if start >= len(body):
                    self.send_response(416)
                    self.send_header("Content-Range", f"bytes */{len(body)}")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                self._fixed(
                    body[start:],
                    206,
                    {"Content-Range": f"bytes {start}-{len(body) - 1}/{len(body)}"},
                )
                return
            if path == "/drop":
                # Deliberately advertise the full body but close after one quarter.
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Accept-Ranges", "bytes")
                self.end_headers()
                self.wfile.write(body[: len(body) // 4])
                self.wfile.flush()
                self.connection.shutdown(socket.SHUT_RDWR)
                self.connection.close()
                return
            if path == "/large":
                self._fixed(body, extra={"Accept-Ranges": "bytes"})
                return
            self._fixed(body)
            return
        if path == "/slow":
            self.send_response(200)
            self.send_header("Content-Length", str(len(SMALL)))
            self.end_headers()
            for byte in SMALL:
                self.wfile.write(bytes((byte,)))
                self.wfile.flush()
                time.sleep(0.01)
            return
        self.send_error(404)


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit("usage: netlab-http-edge.py BIND PORT")
    server = ThreadingHTTPServer((sys.argv[1], int(sys.argv[2])), EdgeHandler)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
