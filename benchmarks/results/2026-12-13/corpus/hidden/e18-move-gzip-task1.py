import gzip
import zlib

import pytest

from boltons import ioutils, strutils


def test_functions_are_importable_from_ioutils():
    from boltons.ioutils import gzip_bytes, gunzip_bytes

    assert callable(gzip_bytes)
    assert callable(gunzip_bytes)


def test_strutils_no_longer_exposes_functions():
    for name in ("gzip_bytes", "gunzip_bytes"):
        assert not hasattr(strutils, name)

    # Also catch stale __all__ entries that would break wildcard imports.
    namespace = {}
    exec("from boltons.strutils import *", namespace)
    assert "gzip_bytes" not in namespace
    assert "gunzip_bytes" not in namespace


def test_round_trip_empty_and_binary_bytes():
    for payload in (b"", b"\x00\xff\x80abc\r\n\x00", bytes(range(256))):
        compressed = ioutils.gzip_bytes(payload)
        assert isinstance(compressed, bytes)
        assert compressed.startswith(b"\x1f\x8b\x08")
        assert gzip.decompress(compressed) == payload

        restored = ioutils.gunzip_bytes(compressed)
        assert isinstance(restored, bytes)
        assert restored == payload


def test_gunzip_existing_gzip_members_with_filenames():
    empty = (
        b"\x1f\x8b\x08\x089\xf3\xb9U\x00\x03empty\x00"
        b"\x03\x00\x00\x00\x00\x00\x00\x00\x00\x00"
    )
    nonempty = (
        b"\x1f\x8b\x08\x08\xbc\xf7\xb9U\x00\x03not_empty\x00"
        b"K\xaa,I-N\xcc\xc8\xafT\xe4\x02\x00"
        b"\xf3nb\xbf\x0b\x00\x00\x00"
    )
    assert ioutils.gunzip_bytes(bytestring=empty) == b""
    assert ioutils.gunzip_bytes(bytestring=nonempty) == b"bytesahoy!\n"


def test_compression_level_accepts_positional_and_keyword_arguments():
    payload = b"a" * 10000
    fast = ioutils.gzip_bytes(payload, 1)
    slow = ioutils.gzip_bytes(bytestring=payload, level=9)

    assert gzip.decompress(fast) == payload
    assert gzip.decompress(slow) == payload
    assert len(slow) < len(fast)


def test_default_compression_preserves_existing_result_size():
    compressed = ioutils.gzip_bytes(b"a" * 10000)
    assert len(compressed) == 46
    assert gzip.decompress(compressed) == b"a" * 10000


def test_gunzip_rejects_invalid_or_non_gzip_input():
    for invalid in (b"", b"not gzip data", zlib.compress(b"hello")):
        with pytest.raises(zlib.error):
            ioutils.gunzip_bytes(invalid)


def test_functions_do_not_implicitly_encode_text():
    with pytest.raises(TypeError):
        ioutils.gzip_bytes("hello")

    with pytest.raises(TypeError):
        ioutils.gunzip_bytes("hello")
