from io import BytesIO, StringIO

import pytest

from boltons.ioutils import MultiFileReader


@pytest.mark.parametrize(
    "factory, contents",
    [
        (BytesIO, (b"ab", b"", b"cde")),
        (StringIO, ("ab", "", "cde")),
    ],
)
def test_close_closes_all_unread_files(factory, contents):
    files = [factory(content) for content in contents]
    try:
        reader = MultiFileReader(*files)
        reader.close()
        assert all(f.closed for f in files)
    finally:
        for f in files:
            f.close()


def test_close_closes_consumed_current_and_unvisited_files():
    files = [BytesIO(data) for data in (b"ab", b"", b"cde", b"f")]
    try:
        reader = MultiFileReader(*files)
        assert reader.read(3) == b"abc"
        reader.close()
        assert all(f.closed for f in files)
    finally:
        for f in files:
            f.close()


def test_close_closes_all_files_after_exhaustion():
    files = [BytesIO(b"ab"), BytesIO(b"cd"), BytesIO(b"e")]
    try:
        reader = MultiFileReader(*files)
        assert reader.read(10) == b"abcde"
        assert reader.read(1) == b""
        reader.close()
        assert all(f.closed for f in files)
    finally:
        for f in files:
            f.close()


def test_context_returns_reader_and_preserves_text_reading():
    files = [StringIO("ab"), StringIO(""), StringIO("cde")]
    try:
        reader = MultiFileReader(*files)
        with reader as entered:
            assert entered is reader
            assert entered.read(3) == "abc"
            assert entered.read(3) == "de"
            assert entered.read(1) == ""
        assert all(f.closed for f in files)
    finally:
        for f in files:
            f.close()


def test_context_closes_all_files_and_propagates_body_exception():
    files = [BytesIO(b"ab"), BytesIO(b"cde"), BytesIO(b"f")]
    error = RuntimeError("failure inside the context")
    try:
        reader = MultiFileReader(*files)
        with pytest.raises(RuntimeError) as caught:
            with reader as entered:
                assert entered is reader
                assert entered.read(3) == b"abc"
                raise error
        assert caught.value is error
        assert all(f.closed for f in files)
    finally:
        for f in files:
            f.close()


def test_empty_reader_supports_close_and_context_management():
    MultiFileReader().close()

    reader = MultiFileReader()
    with reader as entered:
        assert entered is reader
