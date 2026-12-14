import pytest


@pytest.fixture
def text_windows():
    from boltons.sliceutils import text_windows
    return text_windows


def test_task_example_returns_list(text_windows):
    result = text_windows("abcdefgh", 4, overlap=1)
    assert isinstance(result, list)
    assert result == ["abcd", "defg", "gh"]


def test_default_and_explicit_zero_overlap(text_windows):
    assert text_windows("abcdefgh", 3) == ["abc", "def", "gh"]
    assert text_windows("abcdefgh", 3, overlap=0) == ["abc", "def", "gh"]
    assert text_windows("abcdef", 3) == ["abc", "def"]


def test_empty_text(text_windows):
    assert text_windows("", 1) == []
    assert text_windows("", 4, overlap=1) == []


def test_text_fits_in_one_window(text_windows):
    assert text_windows("abc", 5) == ["abc"]
    assert text_windows("abc", 5, overlap=4) == ["abc"]
    assert text_windows("abcd", 4, overlap=1) == ["abcd"]


def test_multi_character_overlap_with_short_final_window(text_windows):
    assert text_windows("abcdefghijkl", 5, overlap=2) == [
        "abcde",
        "defgh",
        "ghijk",
        "jkl",
    ]


def test_stops_when_full_window_reaches_end(text_windows):
    assert text_windows("abcdefgh", 5, overlap=2) == ["abcde", "defgh"]


def test_one_character_stride(text_windows):
    assert text_windows("abcdef", 4, overlap=3) == ["abcd", "bcde", "cdef"]
    assert text_windows("abc", 1) == ["a", "b", "c"]


def test_unicode_characters(text_windows):
    assert text_windows("Aé中🙂Ωz", 3, overlap=1) == [
        "Aé中",
        "中🙂Ω",
        "Ωz",
    ]


def test_whitespace_is_preserved(text_windows):
    assert text_windows(" a\nb\t c ", 3, overlap=1) == [
        " a\n",
        "\nb\t",
        "\t c",
        "c ",
    ]
