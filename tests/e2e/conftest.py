"""Which end-to-end tests run on which storage composition.

`ENGRAM_E2E_COMPOSITION` picks the composition every daemon of a run starts
on (see `support.COMPOSITIONS`). A test marked `data_files` looks at, or
writes, the files the file-directory backend keeps (`log.jsonl`,
`state.json`): it says something about that backend's disk form, so on any
other composition it is skipped, and the run says how many were.
"""

from __future__ import annotations

import pytest
from support import COMPOSITION

SKIPPED: list[str] = []


def pytest_collection_modifyitems(config: pytest.Config, items: list[pytest.Item]) -> None:
    del config
    if COMPOSITION == "file":
        return
    reason = f"reads or writes the file backend's data files; this run is on {COMPOSITION}"
    for item in items:
        if "data_files" in item.keywords:
            item.add_marker(pytest.mark.skip(reason=reason))
            SKIPPED.append(item.nodeid)


def pytest_report_header(config: pytest.Config) -> str:
    del config
    return f"storage composition: {COMPOSITION}"


def pytest_terminal_summary(terminalreporter: pytest.TerminalReporter) -> None:
    if COMPOSITION != "file":
        terminalreporter.write_line(
            f"composition {COMPOSITION}: {len(SKIPPED)} data_files test(s) skipped"
        )
