import pytest

from boltons.urlutils import URL, find_all_links


@pytest.mark.parametrize("with_text", [False, True])
def test_default_and_none_are_unlimited(with_text):
    text = "Start https://a.example/a then http://b.example/b end."
    expected = [URL("https://a.example/a"), URL("http://b.example/b")]
    if with_text:
        expected = ["Start ", expected[0], " then ", expected[1], " end."]

    assert find_all_links(text, with_text=with_text) == expected
    assert find_all_links(text, with_text=with_text, max_links=None) == expected


@pytest.mark.parametrize("limit", [1, 2, 3, 10])
def test_limit_counts_url_occurrences_in_order(limit):
    text = (
        "https://a.example/a https://a.example/a "
        "http://b.example/b"
    )
    expected = [
        URL("https://a.example/a"),
        URL("https://a.example/a"),
        URL("http://b.example/b"),
    ]
    result = find_all_links(text, max_links=limit)

    assert result == expected[:limit]
    assert all(isinstance(item, URL) for item in result)


def test_with_text_keeps_entire_remainder_as_one_string():
    text = (
        "Begin https://a.example/a, then http://b.example/b!\n"
        "  Next www.c.example/c and https://d.example/d.\nDone"
    )
    result = find_all_links(text, with_text=True, max_links=2)

    assert result == [
        "Begin ",
        URL("https://a.example/a"),
        ", then ",
        URL("http://b.example/b"),
        "!\n  Next www.c.example/c and https://d.example/d.\nDone",
    ]
    assert isinstance(result[-1], str)


def test_scheme_rejections_do_not_consume_limit():
    text = (
        "ftp://skip.example/a https://a.example/a "
        "http://skip.example/b https://b.example/b "
        "https://c.example/c"
    )
    result = find_all_links(
        text, with_text=True, schemes=["https"], max_links=2
    )

    assert [item for item in result if isinstance(item, URL)] == [
        URL("https://a.example/a"),
        URL("https://b.example/b"),
    ]
    assert "".join(str(item) for item in result) == text
    assert result[-1] == " https://c.example/c"
    assert isinstance(result[-1], str)


@pytest.mark.parametrize("with_text", [False, True])
def test_malformed_matches_do_not_consume_limit(with_text):
    text = (
        "http://bad.example:notaport/x https://a.example/a "
        "https://b.example/b"
    )
    result = find_all_links(text, with_text=with_text, max_links=1)

    assert [item for item in result if isinstance(item, URL)] == [
        URL("https://a.example/a")
    ]
    if with_text:
        assert "".join(str(item) for item in result) == text
        assert result[-1] == " https://b.example/b"
    else:
        assert result == [URL("https://a.example/a")]


def test_schemeless_links_use_default_scheme_and_consume_limit():
    result = find_all_links(
        "Visit www.a.example/a then https://b.example/b",
        with_text=True,
        default_scheme="http",
        max_links=1,
    )

    assert result == [
        "Visit ",
        URL("http://www.a.example/a"),
        " then https://b.example/b",
    ]


def test_disabled_schemeless_links_do_not_consume_limit():
    text = "www.skip.example/a https://a.example/a https://b.example/b"
    result = find_all_links(
        text, with_text=True, default_scheme=False, max_links=1
    )

    assert [item for item in result if isinstance(item, URL)] == [
        URL("https://a.example/a")
    ]
    assert "".join(str(item) for item in result) == text
    assert result[-1] == " https://b.example/b"


def test_limit_with_no_matches_or_no_trailing_text():
    assert find_all_links("", max_links=1) == []
    assert find_all_links("", with_text=True, max_links=1) == []
    assert find_all_links("Plain text only.", max_links=1) == []
    assert find_all_links(
        "Plain text only.", with_text=True, max_links=1
    ) == ["Plain text only."]

    for limit in (1, 5):
        assert find_all_links(
            "https://a.example/a", with_text=True, max_links=limit
        ) == [URL("https://a.example/a")]


@pytest.mark.parametrize("limit", [0, -1, -100])
@pytest.mark.parametrize("text", ["", "Plain text.", "https://a.example/a"])
@pytest.mark.parametrize("with_text", [False, True])
def test_limits_below_one_raise_value_error(limit, text, with_text):
    with pytest.raises(ValueError):
        find_all_links(text, with_text=with_text, max_links=limit)
