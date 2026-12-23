"""Run after cargo build --bin rusql on a host with a POSIX pseudo-terminal."""
import os
import pathlib
import pty
import select
import subprocess
import tempfile
import time


def prompt(stream, expected):
    deadline = time.monotonic() + 10
    data = bytearray()
    while not data.endswith(expected):
        timeout = max(0.0, deadline - time.monotonic())
        if not select.select([stream], [], [], timeout)[0]:
            raise AssertionError(f"missing prompt {expected!r}, received {data!r}")
        chunk = os.read(stream.fileno(), 4096)
        if not chunk:
            raise AssertionError(f"early EOF waiting for {expected!r}, received {data!r}")
        data.extend(chunk)
    return data


def main():
    binary = pathlib.Path("target/debug/rusql").resolve()
    with tempfile.TemporaryDirectory() as temp:
        master, slave = pty.openpty()
        try:
            with subprocess.Popen([binary, "test.db", "-noheader", "-cmd", ".footer off"],
                                  cwd=temp, stdin=slave, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE) as child:
                try:
                    # Do not preload lines. Each prompt must arrive before the next read.
                    prompt(child.stderr, b"rusql> ")
                    os.write(master, b"SELECT\n")
                    prompt(child.stderr, b"...> ")
                    os.write(master, b"  20 + 22;\n")
                    prompt(child.stderr, b"rusql> ")
                    os.write(master, b"SELECT missing;\n")
                    assert b"error:" in prompt(child.stderr, b"rusql> ")
                    os.write(master, b"SELECT 'ready';\n")
                    prompt(child.stderr, b"rusql> ")
                    os.write(master, b".quit\n")
                    out, err = child.communicate(timeout=10)
                    assert child.returncode == 0, err
                    assert out == b"42\nready\n", out
                finally:
                    if child.poll() is None:
                        child.kill()
        finally:
            os.close(master)
            os.close(slave)
    print("Terminal detection, continuation, error recovery and prompt flushing passed")


if __name__ == "__main__":
    main()
