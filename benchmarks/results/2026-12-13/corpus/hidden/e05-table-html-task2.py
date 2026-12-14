import re
from html import unescape
from html.parser import HTMLParser

import pytest

from boltons.tableutils import Table


class TableTags(HTMLParser):
    def __init__(self, markup):
        super().__init__()
        self.tables = []
        self.feed(markup)

    def handle_starttag(self, tag, attrs):
        if tag == "table":
            self.tables.append(attrs)


def test_default_and_explicit_none_keep_plain_table_tag():
    table = Table([["A&B", 7]], headers=["name", "count"])
    expected = (
        "<table>\n"
        "<tr><th>name</th><td>A&amp;B</td></tr>\n"
        "<tr><th>count</th><td>7</td></tr>\n"
        "</table>"
    )

    assert table.to_html() == expected
    assert table.to_html(css_class=None) == expected


def test_css_class_on_horizontal_table_does_not_persist():
    table = Table([[1], [2]], headers=["number"])
    body = (
        "<thead><tr><th>number</th></tr></thead>"
        "<tbody><tr><td>1</td></tr><tr><td>2</td></tr></tbody>"
    )

    assert table.to_html(css_class="wide", with_newlines=False) == (
        '<table class="wide">' + body + "</table>"
    )
    assert table.to_html(with_newlines=False) == "<table>" + body + "</table>"
    assert table.to_html(css_class="compact striped", with_newlines=False) == (
        '<table class="compact striped">' + body + "</table>"
    )


def test_css_class_is_html_escaped_without_changing_its_value():
    css_class = """wide & < > " ' café"""
    table = Table([["value"]], headers=None)
    markup = table.to_html(css_class=css_class, with_newlines=False)

    match = re.fullmatch(
        r'<table class="([^"]*)"><tr><td>value</td></tr></table>',
        markup,
    )
    assert match is not None
    encoded = match.group(1)
    assert unescape(encoded) == css_class
    for character in '<>"\'':
        assert character not in encoded

    # Accept named or numeric HTML entities, rather than requiring one
    # particular spelling of the escaped characters.
    without_entities = re.sub(
        r"&(?:amp|lt|gt|quot|apos|#[0-9]+|#[xX][0-9a-fA-F]+);",
        "",
        encoded,
    )
    assert "&" not in without_entities
    assert TableTags(markup).tables == [[("class", css_class)]]


@pytest.mark.parametrize(
    "orientation, expected",
    [
        ("horizontal", "<tbody><tr><td>1</td><td>2</td></tr></tbody>"),
        ("vertical", "<tr><td>1</td></tr><tr><td>2</td></tr>"),
    ],
)
def test_unwrapped_output_ignores_css_class(orientation, expected):
    table = Table([[1, 2]], headers=["left", "right"])
    options = dict(
        orientation=orientation,
        wrapped=False,
        with_headers=False,
        with_newlines=False,
    )

    assert table.to_html(css_class='wide & "quoted"', **options) == expected
    assert table.to_html(**options) == expected


@pytest.mark.parametrize("orientation", ["horizontal", "vertical"])
def test_nested_cell_table_does_not_inherit_css_class(orientation):
    inner = Table([["leaf"]], headers=["inner"])
    outer = Table([[inner]], headers=["outer"])
    markup = outer.to_html(
        orientation=orientation,
        css_class="outer-only",
        max_depth=2,
        with_newlines=False,
    )

    inner_html = "<table><tr><th>inner</th><td>leaf</td></tr></table>"
    if orientation == "horizontal":
        body = (
            "<thead><tr><th>outer</th></tr></thead>"
            "<tbody><tr><td>" + inner_html + "</td></tr></tbody>"
        )
    else:
        body = "<tr><th>outer</th><td>" + inner_html + "</td></tr>"

    # Nested rendering retains its own newline default.
    assert markup.replace("\n", "") == (
        '<table class="outer-only">' + body + "</table>"
    )
    assert TableTags(markup).tables == [[("class", "outer-only")], []]


@pytest.mark.parametrize("placement", [True, "bottom"])
def test_metadata_table_does_not_receive_css_class(placement):
    table = Table(
        [["item"]],
        headers=["name"],
        metadata={"source": "local"},
    )
    options = dict(with_metadata=placement, with_newlines=False)
    plain = table.to_html(**options)
    styled = table.to_html(css_class="main-only", **options)

    expected_tags = (
        [[], [("class", "main-only")]]
        if placement is True
        else [[("class", "main-only")], []]
    )
    assert TableTags(styled).tables == expected_tags
    assert "<tr><th>source</th><td>local</td></tr>" in styled
    assert "<tr><th>name</th><td>item</td></tr>" in styled
    assert styled.replace('<table class="main-only">', "<table>") == plain
