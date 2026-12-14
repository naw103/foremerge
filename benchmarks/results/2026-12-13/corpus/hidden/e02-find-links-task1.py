import pytest

from boltons.urlutils import URL, find_all_links


def url_texts(result):
    assert isinstance(result, list)
    assert all(isinstance(item, URL) for item in result)
    return [item.to_text() for item in result]


def test_duplicates_are_preserved_by_default_and_with_unique_false():
    text = "https://example.com/b https://example.com/a https://example.com/b"
    expected = [
        "https://example.com/b",
        "https://example.com/a",
        "https://example.com/b",
    ]
    assert url_texts(find_all_links(text)) == expected
    assert url_texts(find_all_links(text, unique=False)) == expected


def test_unique_preserves_first_occurrence_order():
    text = (
        "Start https://example.com/z, then https://example.com/a. "
        "Again https://example.com/z and https://example.com/m; "
        "again https://example.com/a and https://example.com/m."
    )
    assert url_texts(find_all_links(text, unique=True)) == [
        "https://example.com/z",
        "https://example.com/a",
        "https://example.com/m",
    ]


def test_uniqueness_uses_rendered_text_not_raw_spelling_or_url_equality():
    text = (
        "https://example.com:443/%61 "
        "https://example.com/other "
        "https://example.com/a "
        "https://example.com:443/a "
        "https://example.com/%61"
    )
    # The default HTTPS port is omitted and %61 is decoded by to_text().
    assert url_texts(find_all_links(text, unique=True)) == [
        "https://example.com/a",
        "https://example.com/other",
    ]


def test_distinct_rendered_urls_are_not_merged():
    distinct = [
        "https://example.com/a",
        "http://example.com/a",
        "https://example.com/a/",
        "https://example.com/A",
        "https://example.com/a?q=1",
        "https://example.com/a?q=2",
        "https://example.com/a#one",
        "https://example.com/a#two",
        "https://example.com:8443/a",
        "https://example.com/x/../a",
    ]
    text = " ".join(distinct + distinct[::-1])
    assert url_texts(find_all_links(text, unique=True)) == distinct


def test_schemeless_links_are_deduplicated_after_default_scheme_is_applied():
    text = (
        "www.example.com/a "
        "https://www.example.com/a "
        "http://www.example.com/a "
        "www.example.com/a"
    )
    assert url_texts(find_all_links(text, unique=True)) == [
        "https://www.example.com/a",
        "http://www.example.com/a",
    ]
    assert url_texts(
        find_all_links(text, unique=True, default_scheme="http")
    ) == [
        "http://www.example.com/a",
        "https://www.example.com/a",
    ]


def test_with_text_still_preserves_duplicates_when_unique_is_false():
    text = "Before https://example.com/a, again https://example.com/a!"
    for options in ({}, {"unique": False}):
        result = find_all_links(text, with_text=True, **options)
        assert isinstance(result, list)
        assert len(result) == 5
        assert result[0] == "Before "
        assert isinstance(result[1], URL)
        assert result[1].to_text() == "https://example.com/a"
        assert result[2] == ", again "
        assert isinstance(result[3], URL)
        assert result[3].to_text() == "https://example.com/a"
        assert result[4] == "!"


def test_unique_and_with_text_are_incompatible_even_without_links():
    for text in (
        "",
        "No links here.",
        "https://example.com/a",
        "https://example.com/a https://example.com/a",
    ):
        with pytest.raises(ValueError):
            find_all_links(text, unique=True, with_text=True)


def test_unique_handles_empty_results_and_has_no_cross_call_memory():
    assert find_all_links("", unique=True) == []
    assert find_all_links("Ordinary text without links.", unique=True) == []

    text = "https://example.com/a https://example.com/a"
    assert url_texts(find_all_links(text, unique=True)) == [
        "https://example.com/a"
    ]
    assert url_texts(find_all_links(text, unique=True)) == [
        "https://example.com/a"
    ]
