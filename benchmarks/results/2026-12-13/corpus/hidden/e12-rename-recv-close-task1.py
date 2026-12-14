import socket

import pytest

from boltons.socketutils import BufferedSocket, MessageTooLong, Timeout


@pytest.fixture
def sockets():
    receiver, sender = socket.socketpair()
    receiver.settimeout(1.0)
    sender.settimeout(1.0)
    try:
        yield receiver, sender
    finally:
        receiver.close()
        sender.close()


def test_new_name_exists_and_old_name_is_removed(sockets):
    receiver, _ = sockets
    buffered = BufferedSocket(receiver)

    assert callable(getattr(BufferedSocket, "recv_until_closed", None))
    assert callable(getattr(buffered, "recv_until_closed", None))
    assert not hasattr(BufferedSocket, "recv_close")
    assert not hasattr(buffered, "recv_close")


def test_receives_to_eof_without_closing_local_socket(sockets):
    receiver, sender = sockets
    buffered = BufferedSocket(receiver, recvsize=2)
    sender.sendall(b"ab\x00cd\xff")
    sender.shutdown(socket.SHUT_WR)

    assert buffered.recv_until_closed() == b"ab\x00cd\xff"
    assert buffered.getrecvbuffer() == b""
    assert buffered.fileno() >= 0

    # EOF on the receiving direction must not close the sending direction.
    buffered.sendall(b"!")
    assert sender.recv(1) == b"!"


def test_empty_stream_and_zero_maxsize(sockets):
    receiver, sender = sockets
    buffered = BufferedSocket(receiver)
    sender.shutdown(socket.SHUT_WR)

    assert buffered.recv_until_closed(maxsize=0) == b""
    assert buffered.getrecvbuffer() == b""
    assert buffered.recv_until_closed() == b""


def test_exact_limit_and_positional_arguments(sockets):
    receiver, sender = sockets
    buffered = BufferedSocket(receiver, maxsize=2, recvsize=2)
    sender.sendall(b"abcde")
    sender.shutdown(socket.SHUT_WR)

    # Argument order remains timeout, maxsize; the per-call limit overrides 2.
    assert buffered.recv_until_closed(None, 5) == b"abcde"
    assert buffered.getrecvbuffer() == b""


def test_includes_previously_buffered_bytes(sockets):
    receiver, sender = sockets
    buffered = BufferedSocket(receiver, recvsize=2)
    sender.sendall(b"abcdef")
    sender.shutdown(socket.SHUT_WR)

    assert buffered.peek(3) == b"abc"
    assert buffered.recv_until_closed() == b"abcdef"
    assert buffered.getrecvbuffer() == b""


def test_default_limit_preserves_data_and_none_removes_limit(sockets):
    receiver, sender = sockets
    buffered = BufferedSocket(receiver, maxsize=3, recvsize=2)
    sender.sendall(b"abcdef")
    sender.shutdown(socket.SHUT_WR)

    # Prebuffer the whole message so preservation is independent of recv chunks.
    assert buffered.peek(6) == b"abcdef"
    with pytest.raises(MessageTooLong):
        buffered.recv_until_closed()
    assert buffered.getrecvbuffer() == b"abcdef"

    assert buffered.recv_until_closed(maxsize=None) == b"abcdef"
    assert buffered.getrecvbuffer() == b""


def test_explicit_smaller_limit_preserves_data_for_retry(sockets):
    receiver, sender = sockets
    buffered = BufferedSocket(receiver, maxsize=20, recvsize=2)
    sender.sendall(b"wxyz")
    sender.shutdown(socket.SHUT_WR)
    assert buffered.peek(4) == b"wxyz"

    with pytest.raises(MessageTooLong):
        buffered.recv_until_closed(timeout=1.0, maxsize=3)
    assert buffered.getrecvbuffer() == b"wxyz"

    assert buffered.recv_until_closed(timeout=1.0, maxsize=4) == b"wxyz"
    assert buffered.getrecvbuffer() == b""


@pytest.mark.parametrize("explicit_timeout", [False, True])
def test_timeout_preserves_partial_data_for_retry(sockets, explicit_timeout):
    receiver, sender = sockets
    buffered = BufferedSocket(
        receiver, timeout=1.0 if explicit_timeout else 0.05, recvsize=2
    )
    sender.sendall(b"abc")
    assert buffered.peek(3, timeout=1.0) == b"abc"

    kwargs = {"timeout": 0.05} if explicit_timeout else {}
    with pytest.raises(Timeout):
        buffered.recv_until_closed(**kwargs)
    assert buffered.getrecvbuffer() == b"abc"

    sender.sendall(b"de")
    sender.shutdown(socket.SHUT_WR)
    assert buffered.recv_until_closed(timeout=1.0) == b"abcde"
    assert buffered.getrecvbuffer() == b""
