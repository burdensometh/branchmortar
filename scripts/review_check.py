#!/usr/bin/env python3
"""End-to-end verification for BranchMortar per-key merge adjudication.

Drives one daemon over the Unix socket with the same wire conventions as
scripts/smoke.py. Exercises:

* several conflicting keys in one plan, resolved with target / source /
  custom verdicts (plus command and choice aliases);
* the publish gate while conflicts are unresolved and zero target updates;
* durable decisions across an unclean daemon restart (resume review);
* stale target rejection with the original verdicts still visible;
* source writes after preparation staying out of the prepared merge;
* a deliberate exit right after a DECIDE frame is synced, then recovery.
"""

import argparse
import os
import socket
import subprocess
import tempfile
import time
from pathlib import Path


def hx(value):
    if isinstance(value, bytes):
        return value.hex() or "~"
    return value.encode().hex() or "~"


class Client:
    def __init__(self, path):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(10)
        try:
            self.sock.connect(str(path))
            self.stream = self.sock.makefile("rwb")
        except BaseException:
            self.sock.close()
            raise

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.stream.close()
        self.sock.close()

    def ask(self, command, failure=None):
        self.stream.write(command.encode() + b"\n")
        self.stream.flush()
        rows = []
        while True:
            raw = self.stream.readline()
            if not raw:
                raise AssertionError(f"disconnected during {command!r}")
            fields = raw.decode().rstrip("\n").split("\t")
            if fields == ["END"]:
                break
            rows.append(fields)
        if failure is None:
            assert rows[0][0] == "OK", (command, rows[0])
        else:
            assert rows[0][:2] == ["ERR", failure], (command, rows[0])
        return rows


class Server:
    def __init__(self, binary, room, fault=None):
        self.binary = binary
        self.data = room / "db"
        self.socket = room / "sock"
        self.fault = fault
        self.process = None

    def start(self):
        cmd = [
            str(self.binary), "serve",
            "--data", str(self.data),
            "--socket", str(self.socket),
        ]
        if self.fault:
            cmd += ["--fault", self.fault]
        self.process = subprocess.Popen(cmd)
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise AssertionError(
                    f"service exited early with {self.process.returncode}"
                )
            try:
                with Client(self.socket) as connection:
                    pong = connection.ask("PING")[0]
                    if int(pong[2]) == self.process.pid:
                        return
            except (FileNotFoundError, ConnectionRefusedError, OSError):
                time.sleep(0.02)
        raise AssertionError("service socket did not become ready")

    def stop(self, unclean=False):
        if self.process and self.process.poll() is None:
            if unclean:
                self.process.kill()
            else:
                self.process.terminate()
            status = self.process.wait(timeout=10)
            assert status == (-9 if unclean else -15), status


def get(connection, root, key):
    return connection.ask(f"GET {root} {hx(key)}")[0][2:]


def edit_rows(page):
    return {row[1]: row for row in page[1:] if row[0] == "edit"}


def verdict_rows(page):
    return {row[1]: row for row in page[1:] if row[0] == "verdict"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    os.umask(0o077)

    with tempfile.TemporaryDirectory(prefix="bm-review-") as room_name:
        room = Path(room_name)
        server = Server(binary, room)
        server.start()
        receipt = None
        try:
            with Client(server.socket) as c:
                # ---- Build a merge with six source edits, four conflicts. ----
                for key, value in [
                    ("keep", "base-keep"),
                    ("take", "base-take"),
                    ("custom", "base-custom"),
                    ("del", "base-del"),
                ]:
                    c.ask(f"PUT main {hx(key)} {hx(value)}")
                c.ask("SEAL main base")
                c.ask("FORK base draft")

                c.ask(f"PUT draft {hx('apply')} {hx('src-apply')}")
                c.ask(f"PUT draft {hx('equal')} {hx('same')}")
                c.ask(f"PUT draft {hx('keep')} {hx('src-keep')}")
                c.ask(f"PUT draft {hx('take')} {hx('src-take')}")
                c.ask(f"PUT draft {hx('custom')} {hx('src-custom')}")
                c.ask(f"DELETE draft {hx('del')}")

                for key, value in [
                    ("keep", "main-keep"),
                    ("take", "main-take"),
                    ("custom", "main-custom"),
                    ("del", "main-del"),
                    ("equal", "same"),
                ]:
                    c.ask(f"PUT main {hx(key)} {hx(value)}")

                # ---- Prepare in review mode: four conflicts await verdicts. ----
                prepared = c.ask("PREPARE review draft main review")[0]
                assert prepared[1] == "prepared", prepared
                assert prepared[11] == "review", prepared
                assert prepared[12] == "4", prepared
                assert prepared[13] == "0" and prepared[14] == "4", prepared

                page = c.ask("PLAN review - 64")
                header = page[0]
                assert header[13] == "0" and header[14] == "4", header
                rows = edit_rows(page)
                assert set(rows) == {
                    hx(k)
                    for k in ("apply", "equal", "keep", "take", "custom", "del")
                }, sorted(rows)
                assert rows[hx("keep")][2] == "conflict"
                assert rows[hx("take")][2] == "conflict"
                assert rows[hx("custom")][2] == "conflict"
                assert rows[hx("del")][2] == "conflict"
                assert rows[hx("apply")][2] == "apply"
                assert rows[hx("equal")][2] == "equivalent"
                assert rows[hx("keep")][15] == "-"
                assert verdict_rows(page) == {}

                # ---- Incomplete adjudication blocks publish with no writes. ----
                c.ask("PUBLISH review", failure="conflict")
                assert get(c, "branch:main", "apply")[0] == "missing"
                keep_cell = get(c, "branch:main", "keep")
                assert keep_cell[0] == "value" and keep_cell[3] == hx("main-keep")

                # ---- Item-by-item verdicts, mixing command/choice aliases. ----
                decided = c.ask(f"DECIDE review {hx('keep')} target")[0]
                assert decided[1] == "decided", decided
                assert decided[3] == hx("keep") and decided[4] == "target"
                assert decided[6] == "1" and decided[7] == "3" and decided[8] == "4", decided

                c.ask(f"RESOLVE review {hx('take')} source")
                c.ask(f"ADJUDICATE review {hx('custom')} custom {hx('final-custom')}")
                c.ask(f"DECIDE review {hx('del')} source")
                # Re-adjudicate custom with the bare-hex shorthand (new value).
                c.ask(f"DECIDE review {hx('custom')} {hx('final-custom-2')}")

                page = c.ask("PLAN review - 64")
                header = page[0]
                assert header[13] == "4" and header[14] == "0", header
                rows = edit_rows(page)
                vrows = verdict_rows(page)
                assert rows[hx("keep")][15] == "target"
                assert rows[hx("take")][15] == "source"
                assert rows[hx("del")][15] == "source"
                assert rows[hx("custom")][15] == "custom"
                assert vrows[hx("keep")][2] == "target" and vrows[hx("keep")][3] == "-"
                assert vrows[hx("take")][2] == "source" and vrows[hx("take")][3] == "-"
                assert vrows[hx("del")][2] == "source" and vrows[hx("del")][3] == "-"
                assert vrows[hx("custom")][2] == "custom"
                assert vrows[hx("custom")][3] == hx("final-custom-2")

                # Invalid verdicts are rejected without touching the plan.
                c.ask(f"DECIDE review {hx('apply')} target", failure="invalid")
                c.ask(f"DECIDE review {hx('nope')} target", failure="invalid")
                c.ask(f"DECIDE review {hx('keep')} bogus", failure="invalid")

            # ---- Kill the daemon uncleanly; decisions must be durable. ----
            server.stop(unclean=True)
            server.start()
            with Client(server.socket) as c:
                page = c.ask("PLAN review - 64")
                header = page[0]
                assert header[4] == "prepared", header
                assert header[13] == "4" and header[14] == "0", header
                rows = edit_rows(page)
                vrows = verdict_rows(page)
                assert rows[hx("keep")][15] == "target"
                assert rows[hx("take")][15] == "source"
                assert rows[hx("del")][15] == "source"
                assert rows[hx("custom")][15] == "custom"
                assert vrows[hx("custom")][3] == hx("final-custom-2")
                print("resume-after-restart: all four verdicts recovered")

                receipt = c.ask("PUBLISH review")[0]
                assert receipt[1] == "published", receipt
                assert receipt[3] == "0" and receipt[4] == "4", receipt
                rev = receipt[2]

                keep_cell = get(c, "branch:main", "keep")
                assert keep_cell[0] == "value" and keep_cell[3] == hx("main-keep")
                assert keep_cell[2] != rev, keep_cell  # target cell not rewritten
                take_cell = get(c, "branch:main", "take")
                assert take_cell == ["value", "0", rev, hx("src-take")], take_cell
                custom_cell = get(c, "branch:main", "custom")
                assert custom_cell == ["value", "0", rev, hx("final-custom-2")], custom_cell
                del_cell = get(c, "branch:main", "del")
                assert del_cell == ["deleted", "0", rev, "-"], del_cell
                apply_cell = get(c, "branch:main", "apply")
                assert apply_cell == ["value", "0", rev, hx("src-apply")], apply_cell
                equal_cell = get(c, "branch:main", "equal")
                assert equal_cell[0] == "value" and equal_cell[3] == hx("same")
                base_keep = get(c, "snapshot:base", "keep")
                assert base_keep[3] == hx("base-keep"), base_keep
                print(f"publish: receipt revision={rev} writes=4 verdicts applied")

                # Retrying after another restart returns the same receipt.
            server.stop(unclean=True)
            server.start()
            with Client(server.socket) as c:
                retry = c.ask("PUBLISH review")[0]
                assert retry == receipt, (retry, receipt)
                assert get(c, "branch:main", "custom")[3] == hx("final-custom-2")
                print("durable-retry: same receipt after restart")

                # ---- Stale target: publish rejected, verdicts still viewable. ----
                c.ask("SEAL main base-late")
                c.ask("FORK base-late late-draft")
                c.ask(f"PUT late-draft {hx('late-key')} {hx('branch-v')}")
                c.ask(f"PUT main {hx('late-key')} {hx('main-v')}")
                c.ask("PREPARE late late-draft main review")
                c.ask(f"DECIDE late {hx('late-key')} target")
                c.ask(f"PUT main {hx('main-new')} {hx('late-write')}")
                c.ask("PUBLISH late", failure="stale")
                page = c.ask("PLAN late - 64")
                assert page[0][4] == "prepared", page[0]
                row = edit_rows(page)[hx("late-key")]
                assert row[15] == "target"
                assert verdict_rows(page)[hx("late-key")][3] == "-"
                plans = c.ask("PLANS - 64")
                merges = {r[1]: r for r in plans[1:] if r[0] == "merge"}
                assert set(["review", "late"]).issubset(merges), sorted(merges)
                # merge row: tag, request, made_at, status, terminal, ...,
                # policy(10), conflicts(11), decided(12), pending(13)
                assert merges["late"][3] == "prepared"
                assert merges["late"][10] == "review"
                assert merges["late"][11] == "1"
                assert merges["late"][12] == "1" and merges["late"][13] == "0"
                c.ask("ABORT late")
                print("stale: publish rejected, decisions retained and listable")

                # ---- Source keeps writing; prepared content stays frozen. ----
                c.ask("SEAL main base2")
                c.ask("FORK base2 draft2")
                c.ask(f"PUT draft2 {hx('move-key')} {hx('first')}")
                c.ask("PREPARE move2 draft2 main review")
                c.ask(f"PUT draft2 {hx('move-key')} {hx('second')}")
                c.ask(f"PUT draft2 {hx('after')} {hx('not-prepared')}")
                move_receipt = c.ask("PUBLISH move2")[0]
                assert move_receipt[4] == "1", move_receipt
                assert get(c, "branch:main", "move-key")[3] == hx("first")
                assert get(c, "branch:main", "after")[0] == "missing"
                print("source-move: prepared revision content published")
        finally:
            server.stop()

    # ---- Crash exactly after a DECIDE frame is synced. ----
    with tempfile.TemporaryDirectory(prefix="bm-review-crash-") as crash_name:
        crash_room = Path(crash_name)
        crash = Server(binary, crash_room, fault="decide-synced:exit")
        crash.start()
        try:
            with Client(crash.socket) as c:
                c.ask(f"PUT main {hx('k')} {hx('b')}")
                c.ask("SEAL main base")
                c.ask("FORK base d")
                c.ask(f"PUT d {hx('k')} {hx('s')}")
                c.ask(f"PUT main {hx('k')} {hx('m')}")
                c.ask("PREPARE p d main review")
                try:
                    c.ask(f"DECIDE p {hx('k')} target")
                    raise AssertionError("fault exit should disconnect the client")
                except AssertionError as exc:
                    assert "disconnected" in str(exc), exc
            crash.process.wait(timeout=10)
            assert crash.process.returncode == 86, crash.process.returncode
            print("fault: process exited after synced DECIDE frame (code 86)")
        finally:
            crash.stop()

        crash.fault = None
        crash.start()
        try:
            with Client(crash.socket) as c:
                page = c.ask("PLAN p - 64")
                row = edit_rows(page)[hx("k")]
                assert row[15] == "target", row
                r = c.ask("PUBLISH p")[0]
                assert r[1] == "published" and r[4] == "0", r
                cell = get(c, "branch:main", "k")
                assert cell[0] == "value" and cell[1] == "0" and cell[3] == hx("m"), cell
                print("crash-recovery: verdict replayed and target-side publish wrote nothing")
        finally:
            crash.stop()

    # ---- A maximum-size custom verdict round-trips through the protocol. ----
    with tempfile.TemporaryDirectory(prefix="bm-review-large-") as large_name:
        large_room = Path(large_name)
        large = Server(binary, large_room)
        large.start()
        try:
            with Client(large.socket) as c:
                big = b"z" * 16384
                c.ask(f"PUT main {hx('k')} {hx('base')}")
                c.ask("SEAL main s")
                c.ask("FORK s d")
                c.ask(f"PUT d {hx('k')} {hx('branch')}")
                c.ask(f"PUT main {hx('k')} {hx('main')}")
                c.ask("PREPARE big d main review")
                c.ask(f"DECIDE big {hx('k')} custom {hx(big)}")
                page = c.ask("PLAN big - 16")
                verdict = verdict_rows(page)[hx("k")]
                assert verdict[2] == "custom", verdict
                assert len(bytes.fromhex(verdict[3])) == 16384
                receipt = c.ask("PUBLISH big")[0]
                assert receipt[1] == "published" and receipt[4] == "1", receipt
                cell = get(c, "branch:main", "k")
                assert cell[0] == "value"
                assert len(bytes.fromhex(cell[3])) == 16384
                print("large-custom: 16 KiB verdict round-trips DECIDE/PLAN/PUBLISH")
        finally:
            large.stop()

    print("REVIEW_CHECK_OK")


if __name__ == "__main__":
    main()
