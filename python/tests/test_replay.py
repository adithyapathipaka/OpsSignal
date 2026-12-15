"""replay(): delivering what a crashed process left unfinished."""

import os
import re
import subprocess  # runs this interpreter only
import sys

import pytest
from opssignal import DeliveryResult, replay, send


def _db_path() -> str:
    with open(os.environ["SIGNAL_CONFIG"]) as f:
        return re.search(r'path: "(.+)"', f.read()).group(1)


def _mark_pending(signal_id: str) -> None:
    # As a process killed mid-delivery leaves it. Written from another
    # process: Python's sqlite3 and the extension's bundled SQLite would
    # otherwise share POSIX locks on the same file.
    code = (
        "import sqlite3, sys\n"
        "with sqlite3.connect(sys.argv[1]) as db:\n"
        "    db.execute(\"UPDATE signals SET delivery_status = 'pending' WHERE id = ?\",\n"
        "               (sys.argv[2],))\n"
    )
    subprocess.run(  # noqa: S603 - fixed argv, no shell
        [sys.executable, "-c", code, _db_path(), signal_id],
        check=True,
        timeout=30,
    )


def test_replay_finishes_a_signal_left_pending():
    sent = send(source="pytest", event_type="check", title="left pending")
    _mark_pending(sent.signal_id)

    results = replay(older_than=0.0)

    [mine] = [r for r in results if r.signal_id == sent.signal_id]
    assert isinstance(mine, DeliveryResult)
    # Console already had it, so it is not sent twice.
    assert mine.status == "delivered"
    assert mine.provider == "console"
    assert mine.deliveries == []
    assert all(r.signal_id != sent.signal_id for r in replay(older_than=0.0))


def test_replay_with_nothing_old_enough_returns_nothing():
    assert replay(older_than=3600.0) == []


def test_replay_rejects_a_negative_duration():
    with pytest.raises(ValueError, match="invalid older_than"):
        replay(older_than=-1.0)
