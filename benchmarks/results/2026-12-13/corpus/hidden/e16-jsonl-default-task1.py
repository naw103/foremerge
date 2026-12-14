import io
import subprocess
import sys

import pytest

from boltons.jsonutils import JSONLIterator


def test_default_skips_invalid_lines_and_preserves_valid_values():
    stream = io.StringIO(
        'not json\n'
        '{"id": 1}\n'
        '{"bad": }\n'
        '\n'
        '  null\n'
        'false\n'
        '0\n'
        '""\n'
        '[]\n'
        '{}\n'
        '[1, 2]\n'
        '{"unfinished":'
    )

    assert list(JSONLIterator(stream)) == [
        {"id": 1},
        None,
        False,
        0,
        "",
        [],
        {},
        [1, 2],
    ]


def test_default_skips_invalid_lines_in_reverse():
    stream = io.BytesIO(
        b'{"id": 1}\n'
        b'not json\n'
        b'{"id": 2}\n'
        b'\n'
        b'{"unfinished":'
    )

    assert list(JSONLIterator(stream, reverse=True)) == [
        {"id": 2},
        {"id": 1},
    ]


@pytest.mark.parametrize("reverse", [False, True])
def test_explicit_ignore_errors_true_still_skips_errors(reverse):
    stream = io.BytesIO(b'1\ninvalid\n2\n{"unfinished":')
    expected = [2, 1] if reverse else [1, 2]

    assert list(
        JSONLIterator(stream, ignore_errors=True, reverse=reverse)
    ) == expected


@pytest.mark.parametrize("reverse", [False, True])
def test_explicit_ignore_errors_false_raises_at_invalid_line(reverse):
    stream = io.BytesIO(b'{"id": 1}\nnot json\n{"id": 2}\n')
    iterator = JSONLIterator(stream, ignore_errors=False, reverse=reverse)

    assert next(iterator) == {"id": 2 if reverse else 1}
    with pytest.raises(ValueError):
        next(iterator)


@pytest.mark.parametrize("ignore_errors", [False, True])
def test_valid_lines_and_blank_lines_keep_existing_behavior(ignore_errors):
    stream = io.StringIO('\n \t\n  {"ok": true}\n\r\n[3, 4]\n"last"')
    iterator = JSONLIterator(stream, ignore_errors=ignore_errors)

    assert list(iterator) == [{"ok": True}, [3, 4], "last"]
    with pytest.raises(StopIteration):
        next(iterator)


@pytest.mark.parametrize(
    "contents",
    ["", "\n \t\n", 'invalid\n{"unfinished":'],
)
def test_default_exhausts_streams_without_valid_records(contents):
    iterator = JSONLIterator(io.StringIO(contents))

    assert list(iterator) == []
    with pytest.raises(StopIteration):
        next(iterator)


@pytest.mark.parametrize(
    "contents",
    [
        b'{"ok": 1}\nnot json\n{"ok": 2}\n',
        b'{"ok": 1}\n{"unfinished":',
    ],
)
def test_command_line_validation_still_reports_invalid_records(tmp_path, contents):
    path = tmp_path / "invalid.jsonl"
    path.write_bytes(contents)

    result = subprocess.run(
        [sys.executable, "-m", "boltons.jsonutils", "--verbose", str(path)],
        capture_output=True,
        text=True,
        timeout=20,
    )

    assert "error reading object #2 around byte " in result.stdout
    assert str(path) in result.stdout
    assert "files checked:" not in result.stdout
    assert "objects loaded:" not in result.stdout


def test_command_line_validation_still_counts_valid_records(tmp_path):
    first = tmp_path / "first.jsonl"
    second = tmp_path / "second.jsonl"
    first.write_bytes(b'{"id": 1}\n\n{"id": 2}\n')
    second.write_bytes(b'null\nfalse\n[1, 2]')

    result = subprocess.run(
        [
            sys.executable,
            "-m",
            "boltons.jsonutils",
            "--verbose",
            str(first),
            str(second),
        ],
        capture_output=True,
        text=True,
        timeout=20,
    )

    assert result.returncode == 0
    assert "error reading object" not in result.stdout
    assert "files checked: 2" in result.stdout
    assert "objects loaded: 5" in result.stdout
