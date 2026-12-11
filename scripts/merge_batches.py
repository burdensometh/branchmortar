"""End-to-end check for repeated, cursor-backed merge installments.

The scenario delivers a first batch from ``field`` into ``main``, lets main
edit an already-delivered key, then proves the second preparation only carries
source edits made after the last successful merge, reports a real two-sided
conflict inside the window, ignores failed/aborted plans for progress, and
reconstructs the cursor after a daemon restart.

Usage:
    python3 -B scripts/merge_batches.py --binary target/release/branchmortar
"""
import argparse
import socket
import subprocess
import tempfile
import time
from pathlib import Path


def hx(value):
    return value.encode().hex() or "~"


class Client:
    def __init__(self, path):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(10)
        self.sock.connect(str(path))
        self.stream = self.sock.makefile("rwb")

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

    def close(self):
        self.stream.close()
        self.sock.close()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()


class Server:
    def __init__(self, binary, room):
        self.binary = binary
        self.data = room / "db"
        self.socket = room / "s"
        self.process = None

    def start(self):
        self.process = subprocess.Popen([
            str(self.binary), "serve",
            "--data", str(self.data), "--socket", str(self.socket),
        ])
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise AssertionError(f"service exited early: {self.process.returncode}")
            try:
                with Client(self.socket) as client:
                    client.ask("PING")
                return
            except (FileNotFoundError, ConnectionRefusedError):
                time.sleep(0.02)
        raise AssertionError("service socket did not become ready")

    def stop(self):
        if self.process and self.process.poll() is None:
            self.process.terminate()
            self.process.wait(timeout=10)


def get(client, root, key):
    return client.ask(f"GET {root} {hx(key)}")[0]


def cursor_row(client, source, target):
    page = client.ask(f"MERGE-PROGRESS {source} {target}")
    assert page[0] == ["OK", "merge-progress", "1"], page[0]
    return page[1]


def run(binary, room):
    server = Server(binary, room)
    try:
        server.start()
        with Client(server.socket) as c:
            # Fork the field branch from the sealed main base.
            c.ask(f"PUT main {hx('k')} {hx('base')}")
            c.ask("SEAL main fb")
            c.ask("FORK fb field")

            # First successful installment delivers k=v1.
            c.ask(f"PUT field {hx('k')} {hx('v1')}")
            prepared = c.ask("PREPARE m1 field main source")[0]
            assert prepared[13] == "full" and prepared[14] == "-", prepared
            receipt1 = c.ask("PUBLISH m1")[0]
            assert receipt1[3:] == ["0", "1"], receipt1
            cursor = cursor_row(c, "field", "main")
            assert cursor == ["cursor", "field", "main", "m1",
                              receipt1[2], "4", receipt1[2], "source"], cursor

            # Main edits the delivered key; the field branch stays quiet on k
            # and makes one genuinely new edit on another key.
            c.ask(f"PUT main {hx('k')} {hx('main-tweak')}")
            c.ask(f"PUT field {hx('other')} {hx('new')}")

            second = c.ask("PREPARE m2 field main source")[0]
            assert second[13] == "incremental" and second[14] == "m1", second
            assert second[12] == "0", second  # no conflicts
            page = c.ask("PLAN m2 - 128")
            assert [row[1] for row in page[1:]] == [hx("other")], page
            assert page[1][2] == "apply"
            receipt2 = c.ask("PUBLISH m2")[0]
            assert receipt2[3:] == ["0", "1"], receipt2
            assert get(c, "branch:main", "k")[-1] == hx("main-tweak")
            assert get(c, "branch:main", "other")[-1] == hx("new")
            assert cursor_row(c, "field", "main")[3] == "m2"

        # Restart without a flush: the cursor and prepared history replay from
        # the WAL and the idempotent receipt is returned.
        server.stop()
        server.start()
        with Client(server.socket) as c:
            assert cursor_row(c, "field", "main")[3] == "m2"
            assert c.ask("PUBLISH m2")[0] == receipt2

            # A real two-sided edit inside the next window conflicts.
            c.ask(f"PUT main {hx('k')} {hx('main2')}")
            c.ask(f"PUT field {hx('k')} {hx('v2')}")
            c.ask("PREPARE m3 field main reject")
            page = c.ask("PLAN m3 - 128")
            assert len(page[1:]) == 1 and page[1][2] == "conflict", page
            c.ask("PUBLISH m3", failure="conflict")
            assert cursor_row(c, "field", "main")[3] == "m2"
            c.ask("ABORT m3")
            assert cursor_row(c, "field", "main")[3] == "m2"

            # A new resolving request still anchors at the last success (m2).
            c.ask("PREPARE m4 field main source")
            page = c.ask("PLAN m4 - 128")
            assert page[1][2] == "conflict", page
            c.ask("PUBLISH m4")
            assert get(c, "branch:main", "k")[-1] == hx("v2")
            assert cursor_row(c, "field", "main")[3] == "m4"

            # The MERGE-CURSOR alias and the pair-less listing both work.
            alias = c.ask("MERGE-CURSOR field main")[1]
            assert alias[3] == "m4"
            listed = c.ask("MERGE-PROGRESS")
            assert [row[3] for row in listed[1:]] == ["m4"]

            # Forced full mode still reproduces the original fork-base view.
            c.ask("PREPARE m5 field main source full")
            full = c.ask("PLAN m5 - 128")
            assert full[0][13] == "full" and full[0][14] == "-", full[0]

        print(f"merge-batches ok: m1={receipt1[2]} m2={receipt2[2]} restart=yes")
    finally:
        server.stop()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="bm-batches-") as room:
        run(args.binary.resolve(strict=True), Path(room))


if __name__ == "__main__":
    main()
