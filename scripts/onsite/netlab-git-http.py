#!/usr/bin/env python3
"""Serve bare Git repositories through git-http-backend, optionally over TLS."""

from __future__ import annotations

import os
import ssl
import subprocess
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit


class GitHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "RyOSGitNetlab/1.0"

    def do_GET(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        self._dispatch()

    def do_POST(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
        self._dispatch()

    def log_message(self, fmt: str, *args: object) -> None:
        sys.stderr.write("[git-http] %s %s\n" % (self.address_string(), fmt % args))

    def _dispatch(self) -> None:
        parsed = urlsplit(self.path)
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            self.send_error(400, "invalid Content-Length")
            return
        body = self.rfile.read(length) if length else b""

        env = os.environ.copy()
        env.update(
            {
                "GIT_PROJECT_ROOT": str(self.server.project_root),
                "GIT_HTTP_EXPORT_ALL": "1",
                "REQUEST_METHOD": self.command,
                "PATH_INFO": parsed.path,
                "QUERY_STRING": parsed.query,
                "CONTENT_TYPE": self.headers.get("Content-Type", ""),
                "CONTENT_LENGTH": str(length),
                "REMOTE_ADDR": self.client_address[0],
                "SERVER_PROTOCOL": self.request_version,
                "SERVER_NAME": self.server.server_address[0],
                "SERVER_PORT": str(self.server.server_address[1]),
            }
        )
        result = subprocess.run(
            ["git", "http-backend"],
            input=body,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            check=False,
        )
        if result.stderr:
            sys.stderr.buffer.write(result.stderr)
            sys.stderr.flush()

        header_blob, separator, response_body = result.stdout.partition(b"\r\n\r\n")
        if not separator:
            header_blob, separator, response_body = result.stdout.partition(b"\n\n")
        if not separator:
            self.send_error(502, "git-http-backend returned malformed CGI output")
            return

        status = 200
        headers: list[tuple[str, str]] = []
        for raw_line in header_blob.replace(b"\r", b"").split(b"\n"):
            if not raw_line:
                continue
            name, colon, value = raw_line.partition(b":")
            if not colon:
                continue
            decoded_name = name.decode("latin-1")
            decoded_value = value.lstrip().decode("latin-1")
            if decoded_name.lower() == "status":
                status = int(decoded_value.split(None, 1)[0])
            else:
                headers.append((decoded_name, decoded_value))

        self.send_response(status)
        has_length = False
        for name, value in headers:
            if name.lower() == "content-length":
                has_length = True
            self.send_header(name, value)
        if not has_length:
            self.send_header("Content-Length", str(len(response_body)))
        self.end_headers()
        self.wfile.write(response_body)


class GitServer(ThreadingHTTPServer):
    project_root: Path


def main() -> None:
    if len(sys.argv) not in (4, 6):
        raise SystemExit(
            "usage: netlab-git-http.py BIND PORT PROJECT_ROOT [CERTIFICATE PRIVATE_KEY]"
        )
    bind, port_text, root_text, *tls = sys.argv[1:]
    root = Path(root_text).resolve()
    if not root.is_dir():
        raise SystemExit(f"project root does not exist: {root}")

    server = GitServer((bind, int(port_text)), GitHandler)
    server.project_root = root
    if tls:
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(tls[0], tls[1])
        server.socket = context.wrap_socket(server.socket, server_side=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
