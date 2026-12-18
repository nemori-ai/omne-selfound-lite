"""Shared helpers for the end-to-end suites.

These drive the real daemon over streamable HTTP with a standard-library MCP
client: no in-process shortcuts, no fakes.
"""

from __future__ import annotations

import atexit
import hashlib
import http.client
import json
import os
import pathlib
import re
import subprocess

REPO = pathlib.Path(__file__).resolve().parents[2]
BINARY = pathlib.Path(
    os.environ.get("ENGRAM_BINARY", REPO / "rust" / "target" / "debug" / "engramd")
)

# The tools the MCP face lists, in the contract's order. Every suite and
# acceptance script that pins the face compares against this one list.
TOOLS = [
    "text_write",
    "text_append",
    "text_read",
    "item_list",
    "media_write",
    "media_stat",
    "media_read",
    "search",
    "item_move",
    "item_delete",
    "item_erase",
    "item_history",
    "item_lineage",
    "type_define",
    "type_list",
    "graph_write",
    "node_read",
    "node_list",
    "graph_walk",
    "text_edit",
    "changes",
    "item_locate",
    "describe",
    "access_grant",
    "access_list",
    "domain_create",
    "model_read",
    "model_change",
]

# The storage compositions the suites can run on. `file` is the minimal one:
# no composition file is given. The others are written to a file beside the
# data root and named to the daemon.
COMPOSITIONS: dict[str, dict | None] = {
    "file": None,
    "sqlite": {
        "backends": [
            {"name": "main", "kind": "sqlite"},
            {"name": "files", "kind": "file"},
            {"name": "keywords", "kind": "tantivy"},
        ],
        "roles": {
            "log": ["main"],
            "state": ["main"],
            "content": ["files"],
            "sideband": ["keywords"],
            "keys": ["main"],
        },
    },
}
# The composition every daemon of this run starts on, unless a test names one.
COMPOSITION = os.environ.get("ENGRAM_E2E_COMPOSITION", "file")
assert COMPOSITION in COMPOSITIONS, f"ENGRAM_E2E_COMPOSITION is {COMPOSITION!r}"


def composition_env(
    data_root: pathlib.Path, name: str, *, keyword_index: bool = True
) -> dict[str, str]:
    """The environment that starts a daemon at `data_root` on composition `name`.

    The minimal composition needs none. For the others the composition is
    written beside the data root, not inside it. `ENGRAM_KEYWORD_INDEX` is an
    input of the minimal composition only, so with the index off the file
    leaves the side-band out, which is what the switch means.
    """
    composition = COMPOSITIONS[name]
    if composition is None:
        return {}
    if not keyword_index:
        composition = {
            "backends": [entry for entry in composition["backends"] if entry["kind"] != "tantivy"],
            "roles": {**composition["roles"], "sideband": []},
        }
    file = data_root.parent / f"{data_root.name}.composition.json"
    file.write_text(json.dumps(composition), encoding="utf-8")
    return {"ENGRAM_COMPOSITION": str(file)}


TOKENS = {
    "token-a": {"tenant": "tenant-a", "subject": "agent-a", "verbs": ["read", "write"]},
    "token-a-read": {"tenant": "tenant-a", "subject": "agent-a", "verbs": ["read"]},
    "token-b": {"tenant": "tenant-b", "subject": "agent-b", "verbs": ["read", "write"]},
}


_BUILT: list[bool] = []


def build_binary() -> None:
    """Build the daemon from the sources as they are, once per process: a
    binary left from an earlier build is not what the sources say. A binary
    named by ENGRAM_BINARY is used as it is."""
    if "ENGRAM_BINARY" in os.environ:
        assert BINARY.exists(), f"ENGRAM_BINARY points at a missing binary: {BINARY}"
        return
    if _BUILT:
        return
    subprocess.run(
        ["cargo", "build", "--quiet", "-p", "engramd"],
        cwd=REPO / "rust",
        check=True,
    )
    _BUILT.append(True)


class Daemon:
    def __init__(self, data_root: pathlib.Path, extra_env: dict[str, str] | None = None):
        env = os.environ.copy()
        env.update(
            {
                "ENGRAM_DATA_ROOT": str(data_root),
                "ENGRAM_BIND": "127.0.0.1:0",
                "ENGRAM_TOKENS": json.dumps({"tokens": TOKENS}),
            }
        )
        env.update(extra_env or {})
        if "ENGRAM_COMPOSITION" not in env:
            env.update(
                composition_env(
                    data_root,
                    COMPOSITION,
                    keyword_index=env.get("ENGRAM_KEYWORD_INDEX") != "off",
                )
            )
        self.data_root = data_root
        self.process = subprocess.Popen(
            [str(BINARY)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )
        stdout = self.process.stdout
        assert stdout is not None, "stdout is piped"
        line = stdout.readline().strip()
        if not line.startswith("LISTENING "):
            stderr = self.process.stderr
            assert stderr is not None, "stderr is piped"
            stderr = stderr.read()
            self.process.kill()
            raise RuntimeError(f"the daemon did not start: {line!r} {stderr!r}")
        self.address = line.split(" ", 1)[1]
        # A test that fails before it stops its daemon must not leave it
        # running: a daemon that is left renews its leases for good.
        atexit.register(self.stop)

    def stop(self) -> None:
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()


class Mcp:
    """The smallest MCP client that can hold a session over HTTP."""

    def __init__(self, address: str, token: str | None = "token-a"):
        host, port = address.rsplit(":", 1)
        self.host = host
        self.port = int(port)
        self.token = token
        self.session: str | None = None
        self.next_id = 1
        # How long one request may take; a test that holds a request up on
        # purpose raises it.
        self.timeout = 10.0
        self.initialize()

    def _post(self, payload: dict, *, auth: bool = True) -> tuple[int, dict, str]:
        headers = {
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
            "Connection": "close",
        }
        if auth and self.token is not None:
            headers["Authorization"] = f"Bearer {self.token}"
        if self.session:
            headers["Mcp-Session-Id"] = self.session
            headers["MCP-Protocol-Version"] = "2025-06-18"
        connection = http.client.HTTPConnection(self.host, self.port, timeout=self.timeout)
        connection.request("POST", "/mcp", body=json.dumps(payload), headers=headers)
        response = connection.getresponse()
        body = response.read().decode()
        response_headers = {key.lower(): value for key, value in response.getheaders()}
        connection.close()
        return response.status, response_headers, body

    @staticmethod
    def _message(body: str) -> dict:
        if body.lstrip().startswith("{"):
            return json.loads(body)
        messages = [
            json.loads(line[5:].strip()) for line in body.splitlines() if line.startswith("data: {")
        ]
        assert messages, f"no message in {body!r}"
        return messages[-1]

    def initialize(self) -> None:
        status, headers, body = self._post(
            {
                "jsonrpc": "2.0",
                "id": self.next_id,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "e2e", "version": "0"},
                },
            }
        )
        self.next_id += 1
        assert status == 200, body
        # What the server said about itself: its info, capabilities and instructions.
        self.server = self._message(body)["result"]
        self.session = headers.get("mcp-session-id")
        self._post({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def _ask(self, method: str, params: dict | None = None) -> tuple[int, str]:
        """One request with an id of its own, as the status and the body it
        was answered with.

        A server may end a session at any time, and it says so by answering
        404 to the next request that carries the session's id. The protocol
        then asks the client to open a new session and to send the request
        again, which is what happens here, once. A 404 that the new session
        does not lift is handed back as it was.
        """
        request_id = self.next_id
        self.next_id += 1
        payload: dict = {"jsonrpc": "2.0", "id": request_id, "method": method}
        if params is not None:
            payload["params"] = params
        status, _, body = self._post(payload)
        if status == 404 and self.session is not None:
            self.session = None
            self.initialize()
            status, _, body = self._post(payload)
        return status, body

    def tools(self) -> list[dict]:
        status, body = self._ask("tools/list")
        assert status == 200, body
        return self._message(body)["result"]["tools"]

    def call_raw(self, name: str, arguments: dict) -> tuple[bool, dict]:
        """Return (is_error, payload)."""
        status, body = self._ask("tools/call", {"name": name, "arguments": arguments})
        assert status == 200, body
        result = self._message(body)["result"]
        payload = json.loads(result["content"][0]["text"])
        return bool(result.get("isError")), payload

    def call(self, name: str, arguments: dict) -> dict:
        is_error, payload = self.call_raw(name, arguments)
        assert not is_error, f"{name} refused: {payload}"
        return payload


# --- data directories earlier programs wrote ----------------------------------

FIXTURES = REPO / "tests" / "e2e" / "fixtures"
# Each holds `data/` as its program left it, `reads.json` (every read that
# program's successor answered on it) and `digests.json` (its logs' digests).
OLD_DIRECTORIES = ["third-slice-data", "fifth-slice-data", "eighth-slice-data"]

_DAEMON_ADDRESS = re.compile(r"http://127\.0\.0\.1:\d+")


def split_log_line(line: str) -> tuple[dict, str]:
    """A log line with a header, as its header and the record's own text.

    The header's checksum covers the record's text exactly as it stands in
    the line, so a test that wants to check or to damage it works on the
    text, not on a re-serialization of it.
    """
    marker = ',"record":'
    at = line.index(marker)
    return json.loads(line[:at] + "}"), line[at + len(marker) : -1]


def log_line(header: dict, record_text: str, *, resum: bool) -> str:
    """The line that keeps `record_text` under `header`. With `resum` the
    header's checksum is taken again over the text; without it the checksum
    is left as it was, which is what damage looks like."""
    if resum:
        digest = hashlib.sha256(record_text.encode()).hexdigest()
        header = dict(header, checksum=f"sha256:{digest}")
    opening = json.dumps(header, ensure_ascii=False, separators=(",", ":"))[:-1]
    return f'{opening},"record":{record_text}}}'


def opened_records(
    data: pathlib.Path, tenant: str = "tenant-a", extra_env: dict[str, str] | None = None
) -> list[dict]:
    """Every record of a tenant's log as `engramd records` prints it: one
    entry per record, shaped as its line, with the record opened. The
    content of a record is sealed in the log; this is where a test reads it.
    """
    env = os.environ.copy()
    env.update({"ENGRAM_DATA_ROOT": str(data), "ENGRAM_TOKENS": json.dumps({"tokens": TOKENS})})
    if "ENGRAM_COMPOSITION" not in (extra_env or {}):
        env.update(composition_env(data, COMPOSITION))
    env.update(extra_env or {})
    ran = subprocess.run(
        [str(BINARY), "records", "--tenant", tenant],
        capture_output=True,
        text=True,
        env=env,
        check=False,
        timeout=60,
    )
    assert ran.returncode == 0, ran.stderr
    return [json.loads(line) for line in ran.stdout.splitlines()]


def last_log_record(data: pathlib.Path, tenant: str = "tenant-a") -> dict:
    """The last record of a tenant's log, opened."""
    return opened_records(data, tenant)[-1]["record"]


def without_address(reply: dict) -> dict:
    """A reply with the daemon's own address taken out: the port is new on every start."""
    return json.loads(_DAEMON_ADDRESS.sub("http://daemon", json.dumps(reply)))


def log_digests(data: pathlib.Path) -> dict[str, str]:
    """SHA-256 of each tenant's log file under a data directory."""
    return {
        tenant.name: hashlib.sha256((tenant / "log.jsonl").read_bytes()).hexdigest()
        for tenant in sorted(data.iterdir())
        if (tenant / "log.jsonl").exists()
    }


ANSWERS_SINCE = "answers-since.json"


def answers_since() -> list[dict]:
    """The recorded answers a later rule changed, from every old directory.

    A recording is what an earlier program answered and is never edited. When
    a rule that decides part of an answer is changed on purpose, the file
    beside the recording names each read it touches and the members of the
    reply that changed, as they were and as they are now.
    """
    listed: list[dict] = []
    for path in sorted((REPO / "tests" / "e2e" / "fixtures").glob(f"*/{ANSWERS_SINCE}")):
        listed.extend(json.loads(path.read_text(encoding="utf-8"))["answers"])
    return listed


def _member(reply: dict, pointer: str) -> tuple[dict, str] | None:
    """The object that holds the member a pointer names, and the member's
    name; nothing when the reply has no such place."""
    *way, last = pointer.strip("/").split("/")
    holder = reply
    for step in way:
        try:
            holder = holder[int(step)] if isinstance(holder, list) else holder[step]
        except (KeyError, IndexError, ValueError):
            return None
    return (holder, last) if isinstance(holder, dict) else None


def expected_now(read: dict, since: list[dict]) -> dict:
    """The reply a recorded read is expected to get now: the recording, with
    the members a later rule changed set to what the rule gives.

    Two old directories can hold the same read with different answers, so a
    change is this recording's only when the recording says, at every member
    the change names, what the change says it said. Otherwise the recording
    stands as it is.
    """
    reply = json.loads(json.dumps(read["reply"]))
    asked = (read["token"], read["tool"], read["arguments"])
    for change in since:
        if (change["token"], change["tool"], change["arguments"]) != asked:
            continue
        places = {pointer: _member(reply, pointer) for pointer in change["members"]}
        said = all(
            place is not None and place[0].get(place[1]) == change["members"][pointer].get("was")
            for pointer, place in places.items()
        )
        if not said:
            continue
        for pointer, place in places.items():
            assert place is not None
            holder, name = place
            if "now" in change["members"][pointer]:
                holder[name] = change["members"][pointer]["now"]
            else:
                holder.pop(name, None)
    return reply


def replay_recorded_reads(address: str, reads: list[dict]) -> list[str]:
    """Issue every recorded read again; one line per answer that differs
    from the recording, or from what `answers_since` says it is now."""
    clients: dict[str, Mcp] = {}
    since = answers_since()
    differences = []
    for read in reads:
        token = read["token"]
        if token not in clients:
            clients[token] = Mcp(address, token)
        is_error, reply = clients[token].call_raw(read["tool"], read["arguments"])
        expected = without_address(expected_now(read, since))
        if is_error != read["is_error"] or without_address(reply) != expected:
            differences.append(f"{read['tool']} {json.dumps(read['arguments'], sort_keys=True)}")
    return differences
