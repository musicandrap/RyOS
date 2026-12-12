#!/usr/bin/env python3
"""Minimal deterministic DNS server for the offline RyOS network probe."""

import socket
import struct
import sys


def question_end(packet: bytes) -> int:
    offset = 12
    while offset < len(packet):
        length = packet[offset]
        offset += 1
        if length == 0:
            break
        offset += length
    if offset + 4 > len(packet):
        raise ValueError("truncated DNS question")
    return offset + 4


def response(packet: bytes, answer_ip: str) -> bytes:
    end = question_end(packet)
    qtype = struct.unpack("!H", packet[end - 4 : end - 2])[0]
    answer_count = 1 if qtype == 1 else 0
    header = packet[:2] + struct.pack("!HHHHH", 0x8180, 1, answer_count, 0, 0)
    body = packet[12:end]
    if answer_count:
        body += b"\xc0\x0c" + struct.pack(
            "!HHIH4s", 1, 1, 60, 4, socket.inet_aton(answer_ip)
        )
    return header + body


def main() -> None:
    if len(sys.argv) != 4:
        raise SystemExit("usage: netlab-dns.py LISTEN_IP PORT ANSWER_IP")
    listen_ip, port_text, answer_ip = sys.argv[1:]
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind((listen_ip, int(port_text)))
    while True:
        packet, peer = sock.recvfrom(4096)
        try:
            sock.sendto(response(packet, answer_ip), peer)
        except (ValueError, OSError):
            continue


if __name__ == "__main__":
    main()
