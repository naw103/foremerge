import gzip
import json


def test_task_example_round_trip():
    from boltons.packutils import pack, unpack

    assert unpack(pack({"a": [1, 2]})) == {"a": [1, 2]}


def test_pack_produces_gzip_compressed_utf8_json():
    from boltons.packutils import pack

    obj = {
        "items": [1, -7, 2.5, True, False, None],
        "nested": {"empty_list": [], "empty_object": {}},
    }
    data = pack(obj)

    assert isinstance(data, bytes)
    assert json.loads(gzip.decompress(data).decode("utf-8")) == obj


def test_unicode_and_escaped_text():
    from boltons.packutils import pack, unpack

    obj = {
        "café": "日本語 😀",
        "special": 'quote: "; backslash: \\; newline:\n; tab:\t; null:\x00',
    }
    data = pack(obj)

    assert isinstance(data, bytes)
    # Either literal Unicode or JSON Unicode escapes are valid.
    assert json.loads(gzip.decompress(data).decode("utf-8")) == obj
    assert unpack(data) == obj


def test_unpack_independently_compressed_utf8_json():
    from boltons.packutils import unpack

    text = (
        ' {\n "café": ["雪", "😀"],'
        ' "flags": [true, false, null],'
        ' "numbers": [-12, 0, 1.25, 2e3]\n} '
    )
    expected = {
        "café": ["雪", "😀"],
        "flags": [True, False, None],
        "numbers": [-12, 0, 1.25, 2000.0],
    }

    assert unpack(gzip.compress(text.encode("utf-8"))) == expected


def test_pack_and_round_trip_top_level_values():
    from boltons.packutils import pack, unpack

    for obj in (None, True, False, 0, -42, 3.125, "", "hello", [], {}):
        data = pack(obj)
        assert isinstance(data, bytes)
        decoded = json.loads(gzip.decompress(data).decode("utf-8"))
        restored = unpack(data)
        assert decoded == obj
        assert restored == obj
        if obj is None or isinstance(obj, bool):
            assert decoded is obj
            assert restored is obj


def test_unpack_top_level_json_values_without_pack():
    from boltons.packutils import unpack

    cases = [
        (b"null", None),
        (b"true", True),
        (b"false", False),
        (b"-42", -42),
        (b"3.125", 3.125),
        (b'""', ""),
        (b'"line\\n\\u00e9"', "line\né"),
        (b"[]", []),
        (b"{}", {}),
        (b'[{"a": 1}, [], null]', [{"a": 1}, [], None]),
    ]
    for payload, expected in cases:
        result = unpack(gzip.compress(payload))
        assert result == expected
        if expected is None or isinstance(expected, bool):
            assert result is expected
