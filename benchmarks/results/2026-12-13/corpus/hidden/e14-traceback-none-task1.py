from boltons.tbutils import ParsedException


def test_empty_and_whitespace_text_returns_none():
    for text in ("", " ", "\n\t \r\n", b"", b" \n"):
        assert ParsedException.from_string(text) is None


def test_unrecognized_text_returns_none():
    for text in (
        "Everything completed successfully.",
        "ValueError: not a traceback",
        "Traceback",
        "INFO: starting\nTraceback (most recent call last):\nValueError: bad",
        "Exception cleanup ignored",
        "普通のテキスト",
        b"not a traceback",
    ):
        assert ParsedException.from_string(text) is None


def test_standard_traceback_preserves_frames_and_message():
    text = (
        "Traceback (most recent call last):\n"
        '  File "/app/main.py", line 12, in main\n'
        "    run()\n"
        '  File "/app/worker.py", line 34, in run\n'
        "    raise ValueError('bad: input')\n"
        "ValueError: bad: input"
    )

    parsed = ParsedException.from_string(text)

    assert isinstance(parsed, ParsedException)
    assert parsed.to_dict() == {
        "exc_type": "ValueError",
        "exc_msg": "bad: input",
        "frames": [
            {
                "filepath": "/app/main.py",
                "lineno": "12",
                "funcname": "main",
                "source_line": "run()",
            },
            {
                "filepath": "/app/worker.py",
                "lineno": "34",
                "funcname": "run",
                "source_line": "raise ValueError('bad: input')",
            },
        ],
    }
    assert parsed.source_file == "/app/worker.py"
    assert parsed.to_string() == text


def test_traceback_without_source_lines_or_exception_message():
    text = (
        "Traceback (most recent call last):\n"
        '  File "<stdin>", line 2, in <module>\n'
        '  File "<string>", line 1, in stop\n'
        "KeyboardInterrupt"
    )

    parsed = ParsedException.from_string(text)

    assert parsed.to_dict() == {
        "exc_type": "KeyboardInterrupt",
        "exc_msg": "",
        "frames": [
            {
                "filepath": "<stdin>",
                "lineno": "2",
                "funcname": "<module>",
                "source_line": "",
            },
            {
                "filepath": "<string>",
                "lineno": "1",
                "funcname": "stop",
                "source_line": "",
            },
        ],
    }
    assert parsed.to_string() == text


def test_source_line_anchor_is_preserved():
    text = (
        "Traceback (most recent call last):\n"
        '  File "calc.py", line 7, in divide\n'
        "    answer = 1 / 0\n"
        "             ~~^~~\n"
        "ZeroDivisionError: division by zero"
    )

    parsed = ParsedException.from_string(text)

    assert parsed.to_dict() == {
        "exc_type": "ZeroDivisionError",
        "exc_msg": "division by zero",
        "frames": [
            {
                "filepath": "calc.py",
                "lineno": "7",
                "funcname": "divide",
                "source_line": "answer = 1 / 0",
                "source_line_anchor": "         ~~^~~",
            }
        ],
    }
    assert parsed.to_string() == text


def test_syntax_error_without_traceback_header():
    text = (
        '  File "broken.py", line 3\n'
        "    x =\n"
        "       ^\n"
        "SyntaxError: invalid syntax\n"
    )

    parsed = ParsedException.from_string(text)

    assert parsed.to_dict() == {
        "exc_type": "SyntaxError",
        "exc_msg": "invalid syntax",
        "frames": [
            {
                "filepath": "broken.py",
                "lineno": "3",
                "source_line": "x =",
                "source_line_anchor": "   ^",
            }
        ],
    }
    assert parsed.source_file == "broken.py"


def test_utf8_traceback_with_leading_whitespace_and_ignored_suffix():
    text = (
        "\n \tTraceback (most recent call last):\n"
        '  File "café.py", line 8, in load\n'
        "    load_name()\n"
        "LookupError: entrée inconnue\n"
        "Exception cleanup ignored\n"
    )

    parsed = ParsedException.from_string(text.encode("utf-8"))

    assert parsed.to_dict() == {
        "exc_type": "LookupError",
        "exc_msg": "entrée inconnue",
        "frames": [
            {
                "filepath": "café.py",
                "lineno": "8",
                "funcname": "load",
                "source_line": "load_name()",
            }
        ],
    }
    assert parsed.source_file == "café.py"
