import pytest


@pytest.fixture
def read_records():
    from boltons.recordutils import read_records

    return read_records


def test_returns_list_in_file_order_with_duplicates(tmp_path, read_records):
    path = tmp_path / "records.jsonl"
    path.write_bytes(
        b'{"id":3,"data":{"tags":["a","b"],"active":true}}\n'
        b'{"id":1,"data":null}\n'
        b'{"id":3,"data":{"tags":["a","b"],"active":true}}\n'
    )

    result = read_records(str(path))

    assert isinstance(result, list)
    assert result == [
        {"id": 3, "data": {"tags": ["a", "b"], "active": True}},
        {"id": 1, "data": None},
        {"id": 3, "data": {"tags": ["a", "b"], "active": True}},
    ]


def test_decodes_utf8_and_json_escapes(tmp_path, read_records):
    path = tmp_path / "unicode.jsonl"
    path.write_bytes(
        '{"café":"雪 😀","escaped":"\\u00e9","text":"a\\nb"}\n'.encode("utf-8")
    )

    assert read_records(str(path)) == [
        {"café": "雪 😀", "escaped": "é", "text": "a\nb"}
    ]


def test_skips_blank_lines_without_stopping(tmp_path, read_records):
    path = tmp_path / "blanks.jsonl"
    path.write_bytes(
        b'\n \t\n  {"n":1}  \n\n\t\r\n'
        b'\t{"n":2}\r\n\n{"n":3}\n \t'
    )

    assert read_records(str(path)) == [{"n": 1}, {"n": 2}, {"n": 3}]


@pytest.mark.parametrize("contents", [b"", b"\n \t\n\r\n\t "])
def test_empty_or_blank_only_file_returns_empty_list(
    tmp_path, read_records, contents
):
    path = tmp_path / "empty.jsonl"
    path.write_bytes(contents)

    result = read_records(str(path))

    assert isinstance(result, list)
    assert result == []


def test_preserves_json_values_including_falsey_values(tmp_path, read_records):
    path = tmp_path / "values.jsonl"
    path.write_bytes(
        b'null\nfalse\ntrue\n0\n-7\n2.5\n""\n"hello"\n'
        b'[]\n{}\n[1,{"x":null},false]\n'
    )

    assert read_records(str(path)) == [
        None,
        False,
        True,
        0,
        -7,
        2.5,
        "",
        "hello",
        [],
        {},
        [1, {"x": None}, False],
    ]


def test_reads_final_record_without_trailing_newline(tmp_path, read_records):
    path = tmp_path / "no_final_newline.jsonl"
    path.write_bytes(b'{"first":1}\n{"last":2}')

    assert read_records(str(path)) == [{"first": 1}, {"last": 2}]


@pytest.mark.parametrize(
    "contents",
    [
        b'not JSON\n{"ok":1}\n',
        b'{"ok":1}\n{"a":1} {"b":2}\n{"ok":2}\n',
        b'{"ok":1}\n\n{"broken":',
    ],
)
def test_invalid_line_raises_value_error(tmp_path, read_records, contents):
    path = tmp_path / "damaged.jsonl"
    path.write_bytes(contents)

    with pytest.raises(ValueError):
        read_records(str(path))
