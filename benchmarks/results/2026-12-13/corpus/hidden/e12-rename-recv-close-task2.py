import socket
import threading
import time
from contextlib import contextmanager

import pytest

from boltons.socketutils import MessageTooLong


@pytest.fixture
def ask():
    from boltons.askutils import ask
    return ask


@contextmanager
def exchange(request, response_chunks, delay=0, small_send_buffer=False):
    """Serve a single request and close after sending the response."""
    client, server = socket.socketpair()
    client.settimeout(5)
    server.settimeout(5)
    if small_send_buffer:
        client.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
    errors = []

    def serve():
        try:
            with server:
                received = bytearray()
                while len(received) < len(request):
                    chunk = server.recv(min(8192, len(request) - len(received)))
                    if not chunk:
                        break
                    received.extend(chunk)
                assert bytes(received) == request

                try:
                    for index, chunk in enumerate(response_chunks):
                        if index and delay:
                            time.sleep(delay)
                        server.sendall(chunk)
                except (BrokenPipeError, ConnectionResetError):
                    # An oversized response may be rejected before all of it
                    # has been sent. The calling test checks the result.
                    pass
        except BaseException as exc:
            errors.append(exc)

    worker = threading.Thread(target=serve, daemon=True)
    worker.start()
    try:
        yield client
    finally:
        client.close()
        worker.join(7)
        if worker.is_alive():
            server.close()
            pytest.fail("test server did not finish")
        if errors:
            raise errors[0]


def test_binary_request_and_response_in_multiple_writes(ask):
    request = b"\x00QUERY\r\n\xff\x80"
    chunks = [b"\x00\xfffirst\r\n", b"second\x80", b"\nlast\x00"]
    with exchange(request, chunks, delay=0.02) as sock:
        result = ask(sock, request)
    assert isinstance(result, bytes)
    assert result == b"\x00\xfffirst\r\nsecond\x80\nlast\x00"


def test_close_without_response_returns_empty_bytes(ask):
    request = b"nothing to return"
    with exchange(request, []) as sock:
        result = ask(sock, request)
    assert isinstance(result, bytes)
    assert result == b""


def test_empty_request_still_receives_response(ask):
    with exchange(b"", [b"welcome\x00"]) as sock:
        result = ask(sock, b"")
    assert isinstance(result, bytes)
    assert result == b"welcome\x00"


def test_explicit_limit_allows_exactly_that_many_bytes(ask):
    with exchange(b"get", [b"abc", b"defg"], delay=0.02) as sock:
        result = ask(sock, b"get", 7)
    assert result == b"abcdefg"


def test_explicit_limit_rejects_one_extra_byte_across_writes(ask):
    with exchange(b"get", [b"abc", b"defg", b"h"], delay=0.02) as sock:
        with pytest.raises(MessageTooLong):
            ask(sock, b"get", maxsize=7)


def test_default_limit_allows_32768_bytes(ask):
    response = b"abcd" * 8192
    with exchange(b"get", [response]) as sock:
        result = ask(sock, b"get")
    assert isinstance(result, bytes)
    assert result == response


def test_default_limit_rejects_32769_bytes(ask):
    response = b"abcd" * 8192 + b"!"
    with exchange(b"get", [response]) as sock:
        with pytest.raises(MessageTooLong):
            ask(sock, b"get")


def test_larger_explicit_limit_overrides_default(ask):
    response = bytes(range(256)) * 256  # 65536 bytes
    with exchange(b"get", [response]) as sock:
        result = ask(sock, b"get", maxsize=65536)
    assert isinstance(result, bytes)
    assert result == response


def test_entire_large_request_is_sent_despite_small_response_limit(ask):
    request = bytes(range(256)) * 4096  # 1048576 bytes
    with exchange(request, [b"OK"], small_send_buffer=True) as sock:
        result = ask(sock, request, maxsize=2)
    assert result == b"OK"
