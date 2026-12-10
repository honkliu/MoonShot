import json
import os
import socket
import subprocess
import threading
from collections.abc import Sequence
from typing import Any


class MemoryClient:
    def __init__(
        self,
        *,
        directory: str | os.PathLike[str] | None = None,
        command: Sequence[str] | None = None,
        address: tuple[str, int] | None = None,
        timeout: float = 30,
    ):
        if sum(option is not None for option in (directory, command, address)) != 1:
            raise ValueError("provide exactly one of directory, command or address")
        if command is not None and (isinstance(command, str) or not command):
            raise ValueError("command must be a nonempty argument sequence")
        self._lock = threading.RLock()
        self._address = address
        self._timeout = timeout
        self._closed = False
        self._process = None
        self._native = None
        if directory is not None:
            from ._native import NativeMemory

            self._native = NativeMemory(os.fspath(directory))
        elif command is not None:
            self._process = subprocess.Popen(
                list(command), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                text=True, encoding="utf-8", bufsize=1,
            )
        try:
            self.request({"op": "info"})
        except BaseException:
            self.close()
            raise

    def request(self, request: dict[str, Any]) -> Any:
        encoded = json.dumps(request, ensure_ascii=False, allow_nan=False) + "\n"
        with self._lock:
            if self._closed:
                raise RuntimeError("memory client is closed")
            if self._native is not None:
                line = self._native.request(encoded)
            elif self._address is not None:
                with socket.create_connection(self._address, self._timeout) as connection:
                    connection.sendall(encoded.encode("utf-8"))
                    with connection.makefile("r", encoding="utf-8") as reader:
                        line = reader.readline()
            else:
                assert self._process is not None
                assert self._process.stdin is not None
                assert self._process.stdout is not None
                self._process.stdin.write(encoded)
                self._process.stdin.flush()
                line = self._process.stdout.readline()
            if not line:
                raise RuntimeError("memory backend closed the connection")
            response = json.loads(line)
            if not response.get("ok"):
                raise RuntimeError(response.get("error", "memory request failed"))
            return response["result"]

    def read_document(self, locator: str) -> dict[str, Any]:
        return self.request({"op": "read_source", "locator": locator})

    def close(self) -> None:
        with self._lock:
            if self._closed:
                return
            self._closed = True
            if self._native is not None:
                self._native.close()
            if self._process is not None:
                if self._process.stdin is not None:
                    self._process.stdin.close()
                try:
                    self._process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    self._process.kill()
                    self._process.wait()
                if self._process.stdout is not None:
                    self._process.stdout.close()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()
