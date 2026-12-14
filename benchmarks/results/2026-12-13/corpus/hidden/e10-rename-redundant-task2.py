import pytest


@pytest.fixture
def repeated_words():
    from boltons.proofutils import repeated_words
    return repeated_words


def test_task_example_returns_list(repeated_words):
    result = repeated_words("The cat saw the dog and the Cat")
    assert isinstance(result, list)
    assert result == ["the", "cat"]


def test_order_is_order_of_second_occurrence(repeated_words):
    text = "alpha zulu mike zulu mike alpha mike zulu"
    assert repeated_words(text) == ["zulu", "mike", "alpha"]


def test_each_repeated_word_is_listed_only_once(repeated_words):
    text = "Echo ECHO echo echo Other OTHER other"
    assert repeated_words(text) == ["echo", "other"]


def test_splits_on_whitespace_and_ignores_empty_fields(repeated_words):
    text = " \tRed\nBLUE\r\nred\vGreen\fblue\u00a0GREEN\u2003 "
    assert repeated_words(text) == ["red", "blue", "green"]


def test_empty_and_whitespace_only_text(repeated_words):
    for text in ("", " ", "\t\n\r\v\f", "  \u00a0\u2003  "):
        assert repeated_words(text) == []


def test_words_occurring_only_once_are_omitted(repeated_words):
    assert repeated_words("solitary") == []
    assert repeated_words("One two THREE four") == []


def test_punctuation_is_part_of_whitespace_delimited_words(repeated_words):
    text = "Cat cat, CAT, cat! CAT dog-dog DOG-DOG"
    assert repeated_words(text) == ["cat,", "cat", "dog-dog"]


def test_unicode_words_are_lowercased_not_casefolded(repeated_words):
    text = "Straße STRASSE ÉCOLE école straße"
    assert repeated_words(text) == ["école", "straße"]
