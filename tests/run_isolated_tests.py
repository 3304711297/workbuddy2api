"""Run repository pytest with disposable user data and no external network.

Usage: ./.venv/Scripts/python.exe tests/run_isolated_tests.py [pytest arguments]
Blocks all live DNS lookups and all non-loopback sockets; permits numeric
loopback (`127.0.0.1` / `::1`, excluding port 8787) for local test-harness
mock upstream + sidecar IPC, plus Windows stdlib socketpair.
"""
import inspect
import os
from pathlib import Path
import socket
import sys
import tempfile


def _is_safe_loopback_host_port(host, port) -> bool:
    if host not in ("127.0.0.1", "::1"):
        return False
    try:
        return int(port) != 8787
    except (TypeError, ValueError):
        return False


def _is_safe_test_loopback(args) -> bool:
    if len(args) < 2 or not isinstance(args[1], tuple) or len(args[1]) < 2:
        return False
    return _is_safe_loopback_host_port(args[1][0], args[1][1])


def main():
    with tempfile.TemporaryDirectory(prefix="workbuddy-tests-") as directory:
        for key in list(os.environ):
            if key.startswith(("WORKBUDDY2API_", "CODEBUDDY2OPENAI_", "WORKBUDDY_")):
                del os.environ[key]
        for key in ("LOCALAPPDATA", "APPDATA", "USERPROFILE", "HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME"):
            os.environ[key] = directory

        orig_getaddrinfo = socket.getaddrinfo

        def deny_dns(host, port, *args, **kwargs):
            if _is_safe_loopback_host_port(host, port):
                return orig_getaddrinfo(host, port, *args, **kwargs)
            raise AssertionError("Live DNS is disabled in isolated tests")

        socket.getaddrinfo = deny_dns  # type: ignore[assignment]

        def audit(event, args):
            if event in ("socket.connect", "socket.sendto", "socket.getaddrinfo"):
                if event == "socket.getaddrinfo" and len(args) >= 2 and _is_safe_loopback_host_port(args[0], args[1]):
                    return
                # Windows implements asyncio's private wakeup socketpair using TCP.
                if event == "socket.connect" and (
                    _is_safe_test_loopback(args)
                    or any(
                        f.function == "_fallback_socketpair" and f.filename == socket.__file__
                        for f in inspect.stack()
                    )
                ):
                    return
                raise AssertionError(f"Live network is disabled: {event}")

        sys.addaudithook(audit)
        sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
        import pytest

        return pytest.main(sys.argv[1:] or ["tests/", "-q"])


if __name__ == "__main__":
    raise SystemExit(main())
