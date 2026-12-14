import pytest

from boltons import strutils


def test_default_and_explicit_keep_one_preserve_existing_behavior():
    cases = [
        ("", ""),
        ("a", "a"),
        ("ab", "ab"),
        ("abc", "a1c"),
        ("abbreviation", "a10n"),
        ("internationalization", "i18n"),
    ]
    for text, expected in cases:
        assert strutils.a10n(text) == expected
        assert strutils.a10n(text, keep=1) == expected


def test_keep_preserves_requested_characters_at_both_ends():
    assert strutils.a10n("internationalization", keep=2) == "in16on"
    assert strutils.a10n("abcdefghijkl", keep=3) == "abc6jkl"
    assert strutils.a10n("abcdefghijkl", keep=4) == "abcd4ijkl"


def test_text_at_or_below_twice_keep_is_unchanged():
    for text in ("", "a", "ab", "abc", "abcd"):
        assert strutils.a10n(text, keep=2) == text
    for text in ("abcde", "abcdef"):
        assert strutils.a10n(text, keep=3) == text
    assert strutils.a10n("internationalization", keep=10) == "internationalization"
    assert strutils.a10n("abc", keep=100) == "abc"


def test_one_character_beyond_threshold_is_abbreviated():
    assert strutils.a10n("abcde", keep=2) == "ab1de"
    assert strutils.a10n("abcdefg", keep=3) == "abc1efg"
    assert strutils.a10n("abcdefghi", keep=4) == "abcd1fghi"


def test_unicode_characters_are_preserved_and_counted():
    assert strutils.a10n("é猫αβγδ🙂終", keep=2) == "é猫4🙂終"
    assert strutils.a10n("é猫🙂終", keep=2) == "é猫🙂終"


def test_whitespace_punctuation_and_digits_are_text_characters():
    assert strutils.a10n(" A-b c! ", keep=2) == " A4! "
    assert strutils.a10n("0123456789", keep=3) == "0124789"
    assert strutils.a10n("A!bc?Z", keep=2) == "A!2?Z"


def test_keep_below_one_raises_value_error_even_for_empty_text():
    for keep in (0, -1, -10):
        for text in ("", "a", "internationalization"):
            with pytest.raises(ValueError):
                strutils.a10n(text, keep=keep)
