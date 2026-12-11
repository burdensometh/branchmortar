"""End-to-end demonstration of two editors, a held reader and a reopened merge."""
import argparse
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor


def hx(value):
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
        self.socket = room / "s"
        self.fault = fault
        self.process = None

    def start(self):
        command = [str(self.binary), "serve", "--data", str(self.data), "--socket", str(self.socket)]
        if self.fault:
            command += ["--fault", self.fault]
        self.process = subprocess.Popen(command)
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise AssertionError(f"service exited early with {self.process.returncode}")
            try:
                with Client(self.socket) as connection:
                    pong = connection.ask("PING")[0]
                    if int(pong[2]) == self.process.pid:
                        return
            except (FileNotFoundError, ConnectionRefusedError):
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


def write_client(path, barrier, name, edits):
    with Client(path) as client:
        pid = int(client.ask("PING")[0][2])
        client.ask(f"BEGIN {name}")
        for key, value in edits:
            client.ask(f"UNSET {hx(key)}" if value is None else f"SET {hx(key)} {hx(value)}")
        barrier.wait(timeout=10)
        sequence = int(client.ask("COMMIT")[0][2])
        return pid, sequence


def run(binary, room):
    server = Server(binary, room)
    try:
        server.start()
        original_pid = server.process.pid
        with Client(server.socket) as reader:
            revision = reader.ask(f"PUT main {hx('common')} {hx('base')}")[0][2]
            reader.ask("SEAL main base")
            draft = reader.ask("FORK base draft")[0]
            hold = reader.ask("HOLD snapshot:base")[0][2]
            reader.ask("FLUSH")
            barrier = threading.Barrier(2)
            with ThreadPoolExecutor(max_workers=2) as workers:
                a = workers.submit(write_client, server.socket, barrier, "main",
                                   [("common", "main"), ("main-only", "yes"), ("equal", "")])
                b = workers.submit(write_client, server.socket, barrier, "draft",
                                   [("common", None), ("new", "edit"), ("equal", "")])
                main_pid, main_seq = a.result(timeout=12)
                edit_pid, edit_seq = b.result(timeout=12)
            assert main_pid == edit_pid == original_pid and main_seq != edit_seq
            reader.ask("SEAL draft sealed-edit")
            reader.ask("FREEZE draft")
            reader.ask(f"PUT draft {hx('new')} {hx('late')}", failure="readonly")
            reader.ask(f"PUT main {hx('tail')} {hx('still writing')}")
            reader.ask("FLUSH")
            assert len([row for row in reader.ask("ARTIFACTS")[1:] if row[2] == "0" and row[-1] == "active"]) == 2
            assert get(reader, f"pin:{hold}", "common") == ["value", "0", revision, hx("base")]

            reader.ask("PREPARE blocked draft main reject")
            page = reader.ask("PLAN blocked - 12")
            dispositions = {row[1]: row[2] for row in page[1:]}
            assert dispositions == {hx("common"): "conflict", hx("equal"): "equivalent", hx("new"): "apply"}
            reader.ask("PUBLISH blocked", failure="conflict")
            assert get(reader, "branch:main", "new")[0] == "missing"
            reader.ask("PREPARE publish draft main source")
            receipt = reader.ask("PUBLISH publish")[0]
            assert receipt[3:] == ["0", "2"], receipt
            assert get(reader, "branch:main", "common") == ["deleted", "0", receipt[2], "-"]
            assert get(reader, "snapshot:base", "common")[-1] == hx("base")
            assert get(reader, "snapshot:sealed-edit", "common")[1] == draft[3]
            reader.ask("COMPACT")
            assert reader.ask(f"AUDIT pin:{hold} - -")[0][-1] == "0"
            reader.ask("CLEAN")
            artifacts = reader.ask("ARTIFACTS")
            assert len(artifacts) == 2 and artifacts[1][2] == "1" and artifacts[1][-1] == "active"
            assert (server.data / "tables" / artifacts[1][1]).stat().st_size == int(artifacts[1][4])
            assert get(reader, f"pin:{hold}", "common")[-1] == hx("base")
            reader.ask(f"RELEASE {hold}")
            print(f"pid={original_pid} writers={main_seq},{edit_seq} merge={receipt[2]} retained={artifacts[1][1]}")

        server.stop(unclean=True)
        server.start()
        with Client(server.socket) as reader:
            assert reader.ask("PUBLISH publish")[0] == receipt
            assert get(reader, "branch:main", "new")[-1] == hx("edit")
            assert get(reader, "branch:main", "tail")[-1] == hx("still writing")
            assert get(reader, "snapshot:base", "common")[-1] == hx("base")
            assert get(reader, "branch:main", "equal")[-1] == "~"
            assert [row[1] for row in reader.ask("WAL 0 64")[1:] if row[2] == "publish"] == [receipt[2]]
            assert reader.ask("AUDIT branch:main - -")[0][-1] == "0"
            archive_roundtrip(binary, server, room)
            print(f"reopened pid={server.process.pid} single publish frame={receipt[2]}")
        close_roundtrip(binary, room)
    finally:
        server.stop()


def close_roundtrip(binary, room):
    space = room / "close"
    space.mkdir()
    server = Server(binary, space, fault="close-synced:exit")
    try:
        server.start()
        with Client(server.socket) as client:
            client.ask(f"PUT main {hx('doc')} {hx('base')}")
            client.ask("SEAL main origin")
            client.ask("FORK origin draft")
            client.ask(f"PUT draft {hx('doc')} {hx('field')}")
            client.ask("PREPARE land draft main source")
            crashed = False
            try:
                client.ask("CLOSE land")
            except (AssertionError, OSError):
                crashed = True
        assert crashed, "close-synced fault did not cut the connection"
        status = server.process.wait(timeout=10)
        assert status == 86, status
        server.process = None
        server.fault = None
        server.start()
        with Client(server.socket) as client:
            receipt = int(get(client, "branch:main", "doc")[2])
            closed = client.ask("CLOSE land")[0]
            assert closed[3:] == ["0", "1"], closed
            assert int(closed[2]) == receipt, (closed, receipt)
            assert get(client, "branch:main", "doc") == ["value", "0", closed[2], hx("field")]
            assert get(client, "snapshot:origin", "doc")[-1] == hx("base")
            client.ask("GET branch:draft 646f63", failure="missing")
            assert [row[1] for row in client.ask("WAL 0 64")[1:] if row[2] == "close"] == [closed[2]]
            print(f"closed merge={closed[2]} source retired")
    finally:
        server.stop()


def archive_roundtrip(binary, server, room):
    destination = room / "sealed.bma"
    exported = subprocess.check_output(
        [str(binary), "export", str(server.socket), "sealed-edit", str(destination)],
        timeout=10, text=True,
    )
    inspected = subprocess.check_output(
        [str(binary), "archive-check", str(destination)], timeout=10, text=True,
    )
    assert exported == inspected
    fields = inspected.strip().split("\t")
    assert fields[1] == "sealed-edit" and fields[4:6] == ["3", "1"], fields
    damaged = room / "damaged.bma"
    data = destination.read_bytes()
    damaged.write_bytes(data[:-1] + bytes([data[-1] ^ 1]))
    refused = subprocess.run(
        [str(binary), "archive-check", str(damaged)], timeout=10, capture_output=True,
    )
    assert refused.returncode == 1 and b"checksum mismatch" in refused.stderr


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="bm-") as room:
        run(args.binary.resolve(strict=True), Path(room))


if __name__ == "__main__":
    main()
