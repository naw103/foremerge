import pytest


@pytest.fixture
def exception_names():
    from boltons.crashutils import exception_names
    return exception_names


ZERO_DIVISION = (
    "Traceback (most recent call last):\n"
    '  File "calculate.py", line 12, in divide\n'
    "    return numerator / denominator\n"
    "ZeroDivisionError: division by zero\n"
)

KEY_ERROR = (
    "Traceback (most recent call last):\n"
    '  File "lookup.py", line 7, in lookup\n'
    "    return values[key]\n"
    "KeyError: 'missing'\n"
)


def test_empty_iterables_return_a_list(exception_names):
    assert exception_names([]) == []
    assert exception_names(iter(())) == []


def test_non_traceback_entries_are_skipped(exception_names):
    blocks = [
        "",
        "\n",
        " \t\n",
        "INFO: service started",
        "ValueError: this is only an exception message",
        '  File "worker.py", line 4, in run',
        "The word Traceback appears in this ordinary log entry.",
    ]
    assert exception_names(blocks) == []


def test_standard_traceback_returns_exception_type_only(exception_names):
    result = exception_names([ZERO_DIVISION])
    assert isinstance(result, list)
    assert result == ["ZeroDivisionError"]


def test_generator_preserves_order_and_duplicates_among_noise(exception_names):
    blocks = (
        block
        for block in [
            "INFO: beginning",
            KEY_ERROR,
            "",
            ZERO_DIVISION,
            "INFO: retrying",
            KEY_ERROR,
            "\n",
        ]
    )
    assert exception_names(blocks) == [
        "KeyError",
        "ZeroDivisionError",
        "KeyError",
    ]


def test_qualified_custom_exception_name_is_preserved(exception_names):
    block = (
        "Traceback (most recent call last):\n"
        '  File "client.py", line 23, in fetch\n'
        "    raise RequestFailed('upstream unavailable')\n"
        "example.errors.RequestFailed: upstream unavailable\n"
    )
    assert exception_names([block]) == ["example.errors.RequestFailed"]


def test_exception_without_message(exception_names):
    block = (
        "Traceback (most recent call last):\n"
        '  File "checks.py", line 9, in check\n'
        "    assert ready\n"
        "AssertionError\n"
    )
    assert exception_names([block]) == ["AssertionError"]


def test_multiline_message_does_not_change_exception_name(exception_names):
    block = (
        "Traceback (most recent call last):\n"
        '  File "validate.py", line 18, in validate\n'
        "    raise ValueError(details)\n"
        "ValueError: invalid field: address\n"
        "Expected: a nonempty string\n"
        "Received: None\n"
    )
    assert exception_names([block]) == ["ValueError"]


def test_multiple_frames_without_source_lines(exception_names):
    block = (
        "Traceback (most recent call last):\n"
        '  File "<stdin>", line 1, in <module>\n'
        '  File "<string>", line 3, in execute\n'
        "NameError: name 'missing' is not defined\n"
    )
    assert exception_names([block]) == ["NameError"]


def test_traceback_with_python311_source_anchor(exception_names):
    block = (
        "Traceback (most recent call last):\n"
        '  File "calculate.py", line 5, in <module>\n'
        "    divide(1, 0)\n"
        "    ~~~~~~^^^^^^\n"
        '  File "calculate.py", line 2, in divide\n'
        "    return a / b\n"
        "           ~~^~~\n"
        "ZeroDivisionError: division by zero\n"
    )
    assert exception_names([block]) == ["ZeroDivisionError"]
