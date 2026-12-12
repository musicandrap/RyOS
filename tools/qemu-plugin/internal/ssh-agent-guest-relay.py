#!/usr/bin/env python3
"""Expose a mounted SSH agent to a QEMU user-network guest.

The preferred mode is one stdio bridge per QEMU ``guestfwd`` connection.  The
TCP listener remains useful for protocol diagnostics.  Neither mode interprets
nor logs SSH-agent protocol payloads.
"""

from __future__ import annotations

import argparse
import os
import selectors
import socket
import sys
import threading


def audit(path: str | None, message: str) -> None:
    if path:
        with open(path, "a", encoding="utf-8") as stream:
            stream.write(message + "\n")


def copy_bidirectional(left: socket.socket, right: socket.socket) -> None:
    selector = selectors.DefaultSelector()
    selector.register(left, selectors.EVENT_READ, right)
    selector.register(right, selectors.EVENT_READ, left)
    try:
        while selector.get_map():
            for key, _ in selector.select():
                source = key.fileobj
                destination = key.data
                data = source.recv(65536)
                if data:
                    destination.sendall(data)
                    continue
                selector.unregister(source)
                try:
                    destination.shutdown(socket.SHUT_WR)
                except OSError:
                    pass
    finally:
        selector.close()


def copy_stdio_to_agent(agent_socket: str, audit_log: str | None) -> int:
    """Bridge one QEMU guestfwd connection on stdin/stdout to ssh-agent."""
    audit(audit_log, "SSH_AGENT_GUESTFWD_START")
    agent = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    agent.connect(agent_socket)
    audit(audit_log, "SSH_AGENT_GUESTFWD_AGENT_CONNECTED")

    def stdin_to_agent() -> None:
        try:
            while True:
                data = os.read(0, 65536)
                if not data:
                    break
                agent.sendall(data)
        finally:
            try:
                agent.shutdown(socket.SHUT_WR)
            except OSError:
                pass

    sender = threading.Thread(target=stdin_to_agent, daemon=True)
    sender.start()
    try:
        while True:
            data = agent.recv(65536)
            if not data:
                break
            view = memoryview(data)
            while view:
                written = os.write(1, view)
                view = view[written:]
    finally:
        agent.close()
        audit(audit_log, "SSH_AGENT_GUESTFWD_END")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--agent-socket", required=True)
    parser.add_argument("--listen-host", default="127.0.0.1")
    parser.add_argument("--listen-port", type=int, default=32422)
    parser.add_argument("--stdio-agent", action="store_true")
    parser.add_argument("--audit-log")
    args = parser.parse_args()

    if args.stdio_agent:
        return copy_stdio_to_agent(args.agent_socket, args.audit_log)

    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind((args.listen_host, args.listen_port))
    listener.listen(16)
    print(
        f"SSH_AGENT_RELAY_READY host={args.listen_host} port={args.listen_port}",
        flush=True,
    )
    connection_id = 0
    while True:
        client, _ = listener.accept()
        connection_id += 1
        print(f"SSH_AGENT_RELAY_ACCEPT id={connection_id}", flush=True)
        agent = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            agent.connect(args.agent_socket)
            copy_bidirectional(client, agent)
        except (BrokenPipeError, ConnectionError, OSError) as error:
            print(
                f"SSH_AGENT_RELAY_CLOSE id={connection_id} status=error "
                f"type={type(error).__name__}",
                file=sys.stderr,
                flush=True,
            )
        else:
            print(f"SSH_AGENT_RELAY_CLOSE id={connection_id} status=ok", flush=True)
        finally:
            client.close()
            agent.close()


if __name__ == "__main__":
    raise SystemExit(main())
