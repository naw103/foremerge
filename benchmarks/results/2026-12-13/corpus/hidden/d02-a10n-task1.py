import pytest

from boltons.strutils import a10n


def test_default_behavior_is_preserved():
    cases = [
        ("", ""),
        ("a", "a"),
        ("ab", "ab"),
        ("abc", "a1c"),
        ("word", "w2d"),
        ("abbreviation", "a10n"),
        ("internationalization", "i18n"),
    ]
    for text, expected in cases:
        assert a10n(text) == expected


def test_explicit_minimum_length_three():
    cases = [
        ("", ""),
        ("x", "x"),
        ("xy", "xy"),
        ("xyz", "x1z"),
        ("Word", "W2d"),
    ]
    for text, expected in cases:
        assert a10n(text, min_length=3) == expected


def test_custom_threshold_is_inclusive():
    assert a10n("", min_length=5) == ""
    assert a10n("abc", min_length=5) == "abc"
    assert a10n("word", min_length=5) == "word"
    assert a10n("words", min_length=5) == "w3s"
    assert a10n("abcdef", min_length=5) == "a4f"


def test_larger_threshold_preserves_numeronym_count():
    assert a10n("abbreviation", min_length=13) == "abbreviation"
    assert a10n("abbreviation", min_length=12) == "a10n"
    assert a10n("internationalization", min_length=12) == "i18n"
    assert a10n("internationalization", min_length=100) == "internationalization"


def test_unicode_threshold_counts_characters():
    assert a10n("é猫🙂Z", min_length=5) == "é猫🙂Z"
    assert a10n("é猫🙂Z", min_length=4) == "é2Z"
    assert a10n("é猫🙂Z", min_length=3) == "é2Z"


def test_whitespace_and_punctuation_remain_part_of_text():
    assert a10n(" A b! ", min_length=7) == " A b! "
    assert a10n(" A b! ", min_length=6) == " 4 "
    assert a10n("ab cd!", min_length=5) == "a4!"


def test_minimum_length_below_three_is_invalid_even_for_short_text():
    for min_length in (-10, -1, 0, 1, 2):
        for text in ("", "a", "ab", "word", "internationalization"):
            with pytest.raises(ValueError):
                a10n(text, min_length=min_length)
