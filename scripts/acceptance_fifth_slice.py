#!/usr/bin/env python3
"""End-to-end acceptance for the fifth run: zero-config start, instructions,
self-description and the omne-harness-lite plugin.

Three segments. The first needs nothing outside this repository and proves
C18 through C23 and C27 against real daemons: started with no configuration
at all, with broken and explicit configurations, over the real MCP face.
The second, given --with-host and a built omne-harness-lite checkout, starts
an isolated host server and command line under a temporary state directory,
installs plugin/harness-lite, pipes the token from `engramd token` into the
host's settings and checks the host's view of the endpoint (C24). The third,
C26, needs a model session inside the host and is never run here.

Every criterion prints one PASS, FAIL or NOT RUN line with the evidence that
decided it. A secret never reaches the output: the token is compared, not
printed, and the recording proxy in front of the daemon records only whether
the host's bearer equals it.

Usage:
    python3 scripts/acceptance_fifth_slice.py
    python3 scripts/acceptance_fifth_slice.py --with-host <omne-harness-lite checkout>
    python3 scripts/acceptance_fifth_slice.py --with-host <checkout> --with-model

Exit code 0 when every criterion ran and passed, 1 when one failed, 3 when
none failed but some were not run.
"""

from __future__ import annotations

import argparse
import http.client
import http.server
import json
import os
import pathlib
import re
import secrets
import shutil
import socket
import socketserver
import stat
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable
from typing import IO

REPO = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "tests" / "e2e"))

from support import BINARY, TOOLS, Daemon, Mcp, build_binary  # noqa: E402  # pyright: ignore[reportMissingImports]

FAILURES: list[str] = []
NOT_RUN: list[str] = []
ACCESS_PATHS = [
    "by_path",
    "by_version",
    "history",
    "by_prefix",
    "literal_search",
    "keyword_search",
    "semantic_search",
    "lineage",
    "media_range",
    "by_key",
    "by_type",
    "adjacency",
    "types",
    "changes",
    "range_location",
    "grants",
    "domains",
    "model",
]
COMMAND_SECONDS = 120
# `engramd token` and a refused start answer at once; a process still running
# after this has started serving instead.
ENGRAMD_SECONDS = 20


def check(name: str, condition: bool, detail: str) -> None:
    print(f"{name:<4} {'PASS' if condition else 'FAIL'}  {detail}")
    if not condition:
        FAILURES.append(name)


def not_run(name: str, reason: str) -> None:
    print(f"{name:<4} NOT RUN  {reason}")
    NOT_RUN.append(name)


def criterion(name: str, body: Callable[[], tuple[bool, str]]) -> None:
    """Run one criterion; an unexpected refusal or error is its evidence."""
    try:
        condition, detail = body()
    except (
        AssertionError,
        KeyError,
        IndexError,
        TypeError,
        ValueError,
        OSError,
        subprocess.TimeoutExpired,
    ) as error:
        condition, detail = False, f"{type(error).__name__}: {error}"
    check(name, condition, detail)


def names(text: str, name: str) -> bool:
    return re.search(rf"(?<![A-Za-z0-9_]){re.escape(name)}(?![A-Za-z0-9_])", text) is not None


# --- daemons started the way a user starts them -------------------------------


def zero_config(home: pathlib.Path, **extra: str) -> dict[str, str]:
    """The environment of a start with no configuration: a home and a bind only."""
    return {
        "PATH": os.environ["PATH"],
        "ENGRAM_HOME": str(home),
        "ENGRAM_BIND": "127.0.0.1:0",
        **extra,
    }


def engramd(arguments: list[str], env: dict[str, str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(BINARY), *arguments],
        capture_output=True,
        text=True,
        env=env,
        timeout=ENGRAMD_SECONDS,
        check=False,
    )


def startup_lines(stream: IO[str], count: int, seconds: float) -> list[str]:
    """Up to `count` lines a process prints at startup, waiting at most `seconds`."""
    lines: list[str] = []

    def take() -> None:
        for _ in range(count):
            line = stream.readline()
            if not line:
                return
            lines.append(line.strip())

    reader = threading.Thread(target=take, daemon=True)
    reader.start()
    reader.join(seconds)
    return list(lines)


class Started:
    """One engramd process; its two startup lines and, after stop, the rest of both streams."""

    def __init__(self, env: dict[str, str]):
        self.process = subprocess.Popen(
            [str(BINARY)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )
        stdout = self.process.stdout
        assert stdout is not None, "stdout is piped"
        lines = startup_lines(stdout, 2, 30)
        self.first = lines[0] if lines else ""
        self.second = lines[1] if len(lines) > 1 else ""
        if not self.first.startswith("LISTENING "):
            self.process.kill()
            _, err = self.process.communicate()
            raise AssertionError(f"did not start: {self.first!r} {err.strip()[-200:]!r}")
        self.address = self.first.split(" ", 1)[1]

    def stop(self) -> str:
        """Stop the process and return everything it wrote."""
        self.process.terminate()
        try:
            out, err = self.process.communicate(timeout=10)
        except subprocess.TimeoutExpired:
            self.process.kill()
            out, err = self.process.communicate()
        return "\n".join([self.first, self.second, out, err])


# --- C18, C19: starting ---------------------------------------------------------


def start_criteria(root: pathlib.Path) -> None:
    def c18() -> tuple[bool, str]:
        home = root / "c18-home"
        home.mkdir()
        daemon = Started(zero_config(home))
        try:
            got = engramd(["token"], zero_config(home))
            token = got.stdout.strip()
            tokens_file = home / "tokens.json"
            mode = stat.S_IMODE(tokens_file.stat().st_mode)
            client = Mcp(daemon.address, token=token)
            client.call("text_write", {"path": "notes/first.md", "body": "zero config"})
            body = client.call("text_read", {"path": "notes/first.md"})["item"]["body"]
        finally:
            output = daemon.stop()
        loopback = daemon.address.startswith("127.0.0.1:")
        held = (
            loopback
            and (home / "data").is_dir()
            and mode == 0o600
            and got.returncode == 0
            and len(got.stdout.splitlines()) == 1
            and body == "zero config"
            and token not in output
            and token not in got.stderr
        )
        return held, (
            f"{daemon.first}; {daemon.second.split(' ', 1)[0]} <the home>; data/ and tokens.json "
            f"(mode {oct(mode)}); `engramd token` exit {got.returncode}, one line; written and "
            f"read back with it; token in the daemon's two streams: {token in output}"
        )

    criterion("C18", c18)

    def c19() -> tuple[bool, str]:
        broken_home = root / "c19-broken"
        broken_home.mkdir()
        broken = b'{"tokens": not json'
        (broken_home / "tokens.json").write_bytes(broken)
        refused = engramd([], zero_config(broken_home))
        unchanged = (broken_home / "tokens.json").read_bytes() == broken

        untouched = root / "c19-untouched-home"
        table = json.dumps(
            {"tokens": {"given-secret": {"tenant": "t", "subject": "ops", "verbs": ["read"]}}}
        )
        explicit = zero_config(
            untouched, ENGRAM_DATA_ROOT=str(root / "c19-data"), ENGRAM_TOKENS=table
        )
        daemon = Started(explicit)
        output = daemon.stop()
        inline = engramd(["token"], explicit)

        two_home = root / "c19-two"
        two_home.mkdir()
        two = {
            "s-one": {"tenant": "t", "subject": "a", "verbs": ["read"]},
            "s-two": {"tenant": "t", "subject": "b", "verbs": ["read"]},
        }
        (two_home / "tokens.json").write_text(json.dumps({"tokens": two}), encoding="utf-8")
        several = engramd(["token"], zero_config(two_home))

        unit = subprocess.run(
            [
                "cargo",
                "test",
                "--quiet",
                "--manifest-path",
                str(REPO / "rust/Cargo.toml"),
                "-p",
                "engramd",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        held = (
            refused.returncode != 0
            and unchanged
            and daemon.second == "CONFIGURED BY ENVIRONMENT"
            and not untouched.exists()
            and "given-secret" not in output
            and inline.returncode != 0
            and inline.stdout == ""
            and several.returncode != 0
            and several.stdout == ""
            and "s-one" not in several.stderr
            and unit.returncode == 0
        )
        return held, (
            f"broken tokens.json refused (exit {refused.returncode}), bytes unchanged {unchanged}; "
            f"both variables: started, home created {untouched.exists()}; `token` with "
            f"ENGRAM_TOKENS exit {inline.returncode}, with two tokens exit {several.returncode}; "
            f"`cargo test -p engramd` exit {unit.returncode}"
        )

    criterion("C19", c19)


# --- C20, C21, C22: what a session is told and can ask --------------------------


def described(client: Mcp, **arguments: object) -> dict:
    result = client.call("describe", arguments)
    assert result["outcome"] == "served", result
    return result


def face_criteria(root: pathlib.Path) -> None:
    daemon = Daemon(root / "faces")
    try:

        def c20() -> tuple[bool, str]:
            before = Mcp(daemon.address).server.get("instructions", "")
            writer = Mcp(daemon.address)
            for n in range(3):
                writer.call("text_write", {"path": f"notes/{n}.md", "body": f"stored fact {n}"})
            after = Mcp(daemon.address).server["instructions"]
            other = Mcp(daemon.address, token="token-b").server["instructions"]
            listed = [tool["name"] for tool in writer.tools()]
            missing = [tool for tool in listed if not names(after, tool)]
            size = len(after.encode())
            held = bool(before) and before == after == other and size <= 2048 and not missing
            return held, (
                f"{size} bytes; tools not named: {missing}; identical before and after three "
                f"writes and for a second tenant: {before == after == other}"
            )

        criterion("C20", c20)

        def c21() -> tuple[bool, str]:
            a = Mcp(daemon.address, token="token-a")
            b = Mcp(daemon.address, token="token-b")
            reader = Mcp(daemon.address, token="token-a-read")
            receipt = a.call("text_write", {"path": "notes/k.md", "body": "kingfisher"})["receipt"]
            of_a = described(a, at_least=receipt["position"])
            of_b = described(b)
            paths = {path["name"]: path for path in of_a["access_paths"]}
            found = a.call("search", {"query": "kingfisher"})
            read_only = described(reader)["caller"]["verbs"]
            held = (
                {key: of_a["caller"][key] for key in ("tenant", "subject", "verbs")}
                == {"tenant": "tenant-a", "subject": "agent-a", "verbs": ["read", "write"]}
                and [tool["name"] for tool in of_a["tools"]] == [tool["name"] for tool in a.tools()]
                and [path["name"] for path in of_a["access_paths"]] == ACCESS_PATHS
                and paths["keyword_search"]["status"] == "ready"
                and found["outcome"] == "served"
                and found["total"] == 1
                and paths["semantic_search"]["status"] == "unsupported"
                and read_only == ["read"]
                and "tenant-a" not in json.dumps(of_b)
                and "tenant-b" not in json.dumps(of_a)
                and of_b["position"] != of_a["position"]
            )
            return held, (
                f"caller {of_a['caller']['tenant']}/{of_a['caller']['subject']}; "
                f"{len(of_a['tools'])} tools equal to tools/list; nine access paths; keyword "
                f"{paths['keyword_search']['status']} and a search served {found['total']} hit; "
                f"semantic {paths['semantic_search']['status']}; "
                f"read-only token verbs {read_only}; "
                f"tenant-b at position {of_b['position']} names no tenant-a"
            )

        criterion("C21", c21)

        def c22() -> tuple[bool, str]:
            client = Mcp(daemon.address)
            listed = [tool["name"] for tool in client.tools()]
            generated = subprocess.run(
                [
                    "cargo",
                    "run",
                    "--quiet",
                    "--manifest-path",
                    str(REPO / "rust/Cargo.toml"),
                    "-p",
                    "contract-gen",
                    "--",
                    "--check",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            appended = client.call("text_append", {"path": "notes/none.md", "addition": "x"})
            violation = appended["violations"][0]
            held = (
                listed == TOOLS
                and len(listed) == 28
                and listed[21] == "describe"
                and generated.returncode == 0
                and violation["code"] == "not_found"
                and "text_write" in violation["message"]
            )
            return held, (
                f"{len(listed)} tools, the new one {listed[21]}; contract-gen --check exit "
                f"{generated.returncode}; append at a missing path: {violation['code']}, "
                f"message {violation['message']!r}"
            )

        criterion("C22", c22)
    finally:
        daemon.stop()

    def c21_limits_and_keyword_off() -> tuple[bool, str]:
        server = Daemon(
            root / "faces-off",
            extra_env={"ENGRAM_KEYWORD_INDEX": "off", "ENGRAM_SOURCES_PER_ITEM": "4"},
        )
        try:
            client = Mcp(server.address)
            receipts = [
                client.call("text_write", {"path": f"src/{n}.md", "body": "alpha"})["receipt"]
                for n in range(5)
            ]
            description = described(client)
            keyword = {path["name"]: path for path in description["access_paths"]}["keyword_search"]
            is_error, refusal = client.call_raw("search", {"query": "alpha"})
            cites = [{"item_id": r["item_id"], "version": r["version"]} for r in receipts]
            claim = {"kind": "summary", "processor": "agent-a", "sources": cites}
            over = client.call("text_write", {"path": "out.md", "body": "y", "derived_from": claim})
        finally:
            server.stop()
        held = (
            description["limits"]["sources_per_item"] == 4
            and over["outcome"] == "rejected"
            and over["violations"][0]["code"] == "too_many_sources"
            and keyword["status"] == "unsupported"
            and is_error
            and refusal["code"] == "unsupported"
        )
        return held, (
            f"reported sources_per_item {description['limits']['sources_per_item']}, five "
            f"citations {over['violations'][0]['code']}; index off: describe says "
            f"{keyword['status']}, a keyword search is refused {refusal.get('code')}"
        )

    criterion("C21", c21_limits_and_keyword_off)


# --- C23: the plugin's static check ---------------------------------------------


def plugin_criterion(root: pathlib.Path) -> None:
    def c23() -> tuple[bool, str]:
        clean = subprocess.run(
            [sys.executable, str(REPO / "scripts/check_plugin.py")],
            capture_output=True,
            text=True,
            check=False,
        )
        copy = root / "plugin-copy"
        for part in ("scripts/check_plugin.py", "contracts/engram/v1/instructions.md"):
            (copy / part).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(REPO / part, copy / part)
        shutil.copytree(REPO / "plugin", copy / "plugin")
        skill = copy / "plugin/harness-lite/skills/engram/SKILL.md"
        skill.write_text(skill.read_text(encoding="utf-8") + "an edit by hand\n", encoding="utf-8")
        edited = subprocess.run(
            [sys.executable, str(copy / "scripts/check_plugin.py")],
            capture_output=True,
            text=True,
            check=False,
        )
        held = (
            clean.returncode == 0
            and "PASS  plugin-members" in clean.stdout
            and "PASS  plugin-text" in clean.stdout
            and edited.returncode != 0
            and "FAIL  plugin-text" in edited.stdout
        )
        return held, (
            f"check_plugin.py exit {clean.returncode} on the repository; exit "
            f"{edited.returncode} on a copy whose skill body was edited"
        )

    criterion("C23", c23)


# --- C24: the plugin in an isolated host ----------------------------------------


class Recording:
    """A loopback reverse proxy that records, per request, whether the bearer equals the token."""

    def __init__(self, upstream: str, token: str):
        self.records: list[dict] = []
        expected = f"Bearer {token}"
        host, port = upstream.rsplit(":", 1)
        records = self.records

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.0"

            def log_message(self, format: str, *args: object) -> None:
                pass

            def forward(self) -> None:
                length = int(self.headers.get("Content-Length") or 0)
                body = self.rfile.read(length) if length else None
                authorization = self.headers.get("Authorization")
                records.append(
                    {
                        "method": self.command,
                        "path": self.path,
                        "bearer": (authorization or "").startswith("Bearer "),
                        "matches": authorization == expected,
                    }
                )
                connection = http.client.HTTPConnection(host, int(port), timeout=60)
                skip = {"host", "connection", "content-length", "transfer-encoding"}
                headers = {k: v for k, v in self.headers.items() if k.lower() not in skip}
                connection.request(self.command, self.path, body=body, headers=headers)
                response = connection.getresponse()
                self.send_response(response.status)
                for key, value in response.getheaders():
                    if key.lower() not in skip:
                        self.send_header(key, value)
                self.send_header("Connection", "close")
                self.end_headers()
                while chunk := response.read1(65536):
                    self.wfile.write(chunk)
                    self.wfile.flush()
                connection.close()

            do_GET = do_POST = do_DELETE = forward

        class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
            daemon_threads = True

        self.server = Server(("127.0.0.1", 0), Handler)
        self.address = f"127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def wait_for_port(port: int, seconds: float) -> bool:
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        with socket.socket() as probe:
            if probe.connect_ex(("127.0.0.1", port)) == 0:
                return True
        time.sleep(0.5)
    return False


def host_environment() -> dict[str, str]:
    """This process's environment without any model credential of the session running it."""
    return {
        key: value
        for key, value in os.environ.items()
        if not key.startswith(("ANTHROPIC_", "CLAUDE", "OPENAI_"))
    }


def connection_of(listing: str) -> str:
    for line in listing.splitlines():
        cells = line.split()
        if cells and cells[0] == "engram":
            return cells[1]
    return "absent"


def host_criterion(checkout: pathlib.Path) -> None:
    server_bin = checkout / "apps/harness-server/dist/bin.js"
    cli_bin = checkout / "apps/cli/dist/bin.js"
    if not (server_bin.exists() and cli_bin.exists()):
        check("C24", False, f"no built host at {checkout} (apps/*/dist/bin.js)")
        return
    # The host keeps its vault below the user directory, so the state goes under tmp/.
    (REPO / "tmp").mkdir(exist_ok=True)
    state = pathlib.Path(tempfile.mkdtemp(prefix="host-acceptance-", dir=REPO / "tmp"))
    daemon: Started | None = None
    proxy: Recording | None = None
    serve: subprocess.Popen[str] | None = None
    try:
        daemon = Started(zero_config(state / "engram"))
        token = engramd(["token"], zero_config(state / "engram")).stdout.strip()
        proxy = Recording(daemon.address, token)
        port = free_port()
        server_env = {**host_environment(), "OMNE_SERVER_HOME": str(state / "server")}
        (state / "workspace").mkdir()
        node = ["node", str(server_bin)]
        setup = subprocess.run(
            [*node, "setup", "--port", str(port), "--workspace", str(state / "workspace")],
            input="placeholder, not a model credential\n",
            capture_output=True,
            text=True,
            env=server_env,
            timeout=COMMAND_SECONDS,
            check=False,
        )
        assert setup.returncode == 0, f"host setup exit {setup.returncode}: {setup.stderr[-300:]}"
        serve = subprocess.Popen(
            [*node, "serve", "--stop-on-stdin-close"],
            stdin=subprocess.PIPE,
            stdout=(state / "serve.log").open("w"),
            stderr=subprocess.STDOUT,
            text=True,
            env=server_env,
        )
        assert wait_for_port(port, 90), "the host server did not start listening"
        cli_env = {
            **host_environment(),
            "OMNE_HOME": str(state / "cli"),
            "OMNE_SERVER": f"http://127.0.0.1:{port}",
        }

        def omne(*arguments: str, stdin: str | None = None) -> subprocess.CompletedProcess[str]:
            return subprocess.run(
                ["node", str(cli_bin), *arguments],
                input=stdin,
                capture_output=True,
                text=True,
                env=cli_env,
                timeout=COMMAND_SECONDS,
                check=False,
            )

        account = secrets.token_hex(16) + "\n"
        for verb in ("register", "login"):
            done = omne(verb, "--login-identifier", "acceptance", stdin=account)
            assert done.returncode == 0, f"{verb} exit {done.returncode}: {done.stderr[-300:]}"
        created = omne(
            "asset", "create", "plugin:engram", "--dir", str(REPO / "plugin/harness-lite")
        )
        assert '"outcome":"succeeded"' in created.stdout, f"asset create: {created.stdout[-300:]}"
        target = json.dumps(f"http://{proxy.address}/mcp")
        located = omne(
            "setting",
            "set",
            "--independent",
            "plugin:engram/mcp:engram",
            "target",
            "--value",
            target,
        )
        assert located.returncode == 0, f"target: {located.stderr[-300:]}"
        keyed = omne("setting", "set", "plugin:engram", "mcp-engram-credential", stdin=token + "\n")
        assert keyed.returncode == 0, f"credential: {keyed.stderr[-300:]}"
        before = connection_of(omne("mcp", "list").stdout)
        omne("mcp", "refresh", "engram")
        after = before
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline and after != "ready":
            time.sleep(1)
            after = connection_of(omne("mcp", "list").stdout)
        shown = omne("mcp", "show", "engram").stdout
        actions = shown.split("Actions:", 1)[1] if "Actions:" in shown else ""
        host_names = sorted(line.split()[0] for line in actions.splitlines() if line.strip())
        face_names = sorted(tool["name"] for tool in Mcp(daemon.address, token=token).tools())
        carried = [record for record in proxy.records if record["path"].startswith("/mcp")]
        authorized = bool(carried) and all(record["matches"] for record in carried)
        leaked = token in created.stdout + located.stdout + keyed.stdout + shown
        held = (
            before == "none"
            and after == "ready"
            and host_names == face_names
            and len(host_names) == 28
            and authorized
            and not leaked
        )
        check(
            "C24",
            held,
            f"asset plugin:engram created; target set; credential piped from `engramd token`; "
            f"connection {before} -> {after}; the host lists {len(host_names)} actions, the same "
            f"names as tools/list: {host_names == face_names}; {len(carried)} requests reached the "
            f"daemon, every one with the token as its bearer: {authorized}; token in the host's "
            f"output: {leaked}",
        )
    except (
        AssertionError,
        KeyError,
        IndexError,
        OSError,
        ValueError,
        subprocess.TimeoutExpired,
    ) as error:
        check("C24", False, f"{type(error).__name__}: {error}")
    finally:
        if serve is not None:
            if serve.stdin is not None:
                serve.stdin.close()
            try:
                serve.wait(timeout=30)
            except subprocess.TimeoutExpired:
                serve.kill()
                serve.wait()
        if proxy is not None:
            proxy.close()
        if daemon is not None:
            daemon.stop()
        shutil.rmtree(state, ignore_errors=True)
    not_run(
        "C24",
        "a write initiated through the host: the host calls an endpoint's action only inside an "
        "agent run, which needs a model credential this host does not have",
    )


# --- C27: the earlier runs ------------------------------------------------------


def earlier_criterion() -> None:
    results = []
    for script in (
        "acceptance_first_slice.py",
        "acceptance_second_slice.py",
        "acceptance_third_slice.py",
        "acceptance_fourth_slice.py",
    ):
        run = subprocess.run(
            [sys.executable, str(REPO / "scripts" / script)],
            capture_output=True,
            text=True,
            check=False,
        )
        results.append((script, run.returncode))
    check("C27", all(code == 0 for _, code in results), f"earlier acceptance scripts: {results}")


def main() -> int:
    parser = argparse.ArgumentParser(description="Fifth-run acceptance.")
    parser.add_argument("--with-host", type=pathlib.Path, help="a built omne-harness-lite checkout")
    parser.add_argument(
        "--with-model", action="store_true", help="also run C26 (needs --with-host)"
    )
    arguments = parser.parse_args()

    build_binary()
    with tempfile.TemporaryDirectory() as directory:
        root = pathlib.Path(directory)
        start_criteria(root)
        face_criteria(root)
        plugin_criterion(root)
    if arguments.with_host is not None:
        host_criterion(arguments.with_host.resolve())
    else:
        not_run("C24", "give --with-host <omne-harness-lite checkout>")
    not_run(
        "C26",
        "a model session inside the host needs a model credential for the host; none is "
        "configured, and the one of the session running this script is not lent to it",
    )
    earlier_criterion()

    print()
    if FAILURES:
        print(f"{len(FAILURES)} criterion(s) failed: {', '.join(sorted(set(FAILURES)))}")
        return 1
    if NOT_RUN:
        print(f"every criterion that ran holds; not run: {', '.join(sorted(set(NOT_RUN)))}")
        return 3
    print("all fifth-run criteria hold")
    return 0


if __name__ == "__main__":
    sys.exit(main())
