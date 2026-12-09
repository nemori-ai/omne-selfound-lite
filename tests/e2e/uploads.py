"""A client for uploads in parts, over the real content endpoint.

The end-to-end tests and the acceptance script send bytes the way a caller
would: begin, send each part that has not been received, complete. Nothing
here decides a verdict.
"""

from __future__ import annotations

import hashlib
import http.client
import json
import socket
from typing import Any


def digest_of(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def call(
    address: str,
    method: str,
    path: str,
    *,
    body: bytes | None = None,
    token: str | None = "token-a",
    headers: dict[str, str] | None = None,
    timeout: float = 60.0,
) -> tuple[int, bytes]:
    """One request to the content endpoint: the status and the body."""
    host, port = address.rsplit(":", 1)
    connection = http.client.HTTPConnection(host, int(port), timeout=timeout)
    sent = dict(headers or {})
    if token is not None:
        sent["Authorization"] = f"Bearer {token}"
    try:
        connection.request(method, path, body=body, headers=sent)
        response = connection.getresponse()
        return response.status, response.read()
    finally:
        connection.close()


def offer(
    address: str, method: str, path: str, length: int, *, token: str = "token-a"
) -> tuple[int, bytes]:
    """Announce a body of `length` bytes and wait to be told to go on.

    This is how a careful sender of a large body asks first
    (`Expect: 100-continue`): it sends the headers alone. The answer is the
    server's final status and body when it refuses, or `(100, b"")` when it
    says to go on; the body is never sent either way.
    """
    host, port = address.rsplit(":", 1)
    with socket.create_connection((host, int(port)), timeout=30) as connection:
        connection.sendall(
            (
                f"{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\n"
                f"Authorization: Bearer {token}\r\nContent-Length: {length}\r\n"
                "Expect: 100-continue\r\nConnection: close\r\n\r\n"
            ).encode()
        )
        received = b""
        while b"\r\n\r\n" not in received:
            chunk = connection.recv(65536)
            if not chunk:
                break
            received += chunk
        head, _, rest = received.partition(b"\r\n\r\n")
        status = int(head.split(b" ", 2)[1])
        if status == 100:
            return 100, b""
        wanted = 0
        for line in head.split(b"\r\n")[1:]:
            name, _, value = line.partition(b":")
            if name.strip().lower() == b"content-length":
                wanted = int(value.strip())
        while len(rest) < wanted:
            chunk = connection.recv(65536)
            if not chunk:
                break
            rest += chunk
        return status, rest


def error_of(body: bytes) -> dict[str, Any]:
    """The named error a refusal carries."""
    return json.loads(body)["error"]


def begin(address: str, digest: str, size: int, **more: Any) -> tuple[int, dict[str, Any]]:
    status, body = call(
        address,
        "POST",
        "/content/uploads",
        body=json.dumps({"digest": digest, "size": size}).encode(),
        headers={"Content-Type": "application/json"},
        **more,
    )
    return status, json.loads(body)


def part_of(data: bytes, part_bytes: int, part: int) -> bytes:
    return data[part * part_bytes : (part + 1) * part_bytes]


def put_part(
    address: str, upload_id: str, part: int, data: bytes, **more: Any
) -> tuple[int, bytes]:
    return call(address, "PUT", f"/content/uploads/{upload_id}/parts/{part}", body=data, **more)


def complete(address: str, upload_id: str, **more: Any) -> tuple[int, bytes]:
    return call(address, "POST", f"/content/uploads/{upload_id}/complete", **more)


def abort(address: str, upload_id: str, **more: Any) -> tuple[int, bytes]:
    return call(address, "DELETE", f"/content/uploads/{upload_id}", **more)


def read_range(address: str, digest: str, start: int, end: int, **more: Any) -> tuple[int, bytes]:
    return call(
        address, "GET", f"/content/{digest}", headers={"Range": f"bytes={start}-{end}"}, **more
    )


def send(address: str, data: bytes, *, stop_after: int | None = None) -> dict[str, Any]:
    """Send `data` in parts and complete it, as a caller would.

    Begins (or goes on with) the upload, sends every part the answer does
    not list as received, and completes. With `stop_after`, stops after that
    many parts were sent in this call and does not complete: the sender
    whose connection dropped.
    """
    digest = digest_of(data)
    status, begun = begin(address, digest, len(data))
    assert status == 200, (status, begun)
    if begun["outcome"] == "exists":
        return {"digest": digest, "outcome": "exists", "sent": [], "found": []}
    found = list(begun["received"])
    sent = []
    for part in range(begun["parts"]):
        if part in found:
            continue
        if stop_after is not None and len(sent) == stop_after:
            return {**begun, "digest": digest, "sent": sent, "found": found, "completed": False}
        status, body = put_part(
            address, begun["upload_id"], part, part_of(data, begun["part_bytes"], part)
        )
        assert status == 204, (part, status, body)
        sent.append(part)
    status, body = complete(address, begun["upload_id"])
    assert status == 204, (status, body)
    return {**begun, "digest": digest, "sent": sent, "found": found, "completed": True}
