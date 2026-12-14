import pytest

from boltons.tableutils import Table


def test_caption_is_escaped_and_on_its_own_line_before_horizontal_headers():
    table = Table([["A&B", 2], ["C", 3]], headers=["Name", "Count"])

    assert table.to_html(caption="<Totals> & details") == (
        "<table>\n"
        "<caption>&lt;Totals&gt; &amp; details</caption>\n"
        "<thead>\n"
        "<tr><th>Name</th><th>Count</th></tr>\n"
        "</thead>\n"
        "<tbody>\n"
        "<tr><td>A&amp;B</td><td>2</td></tr>\n"
        "<tr><td>C</td><td>3</td></tr>\n"
        "</tbody>\n"
        "</table>"
    )


def test_caption_in_compact_vertical_output():
    table = Table([["Ada", 7]], headers=["Name", "Score"])

    assert table.to_html(
        orientation="vertical", with_newlines=False, caption="Résumé & scores"
    ) == (
        "<table>"
        "<caption>Résumé &amp; scores</caption>"
        "<tr><th>Name</th><td>Ada</td></tr>"
        "<tr><th>Score</th><td>7</td></tr>"
        "</table>"
    )


def test_omitted_and_none_caption_preserve_existing_output():
    table = Table([[1], [2]], headers=["Value"])
    expected = (
        "<table>\n"
        "<thead>\n"
        "<tr><th>Value</th></tr>\n"
        "</thead>\n"
        "<tbody>\n"
        "<tr><td>1</td></tr>\n"
        "<tr><td>2</td></tr>\n"
        "</tbody>\n"
        "</table>"
    )

    assert table.to_html() == expected
    assert table.to_html(caption=None) == expected


@pytest.mark.parametrize("with_newlines", [True, False])
def test_unwrapped_output_ignores_caption(with_newlines):
    table = Table([["Ada", 7]], headers=["Name", "Score"])
    separator = "\n" if with_newlines else ""
    expected = separator.join([
        "<tr><th>Name</th><td>Ada</td></tr>",
        "<tr><th>Score</th><td>7</td></tr>",
    ])

    assert table.to_html(
        wrapped=False,
        with_newlines=with_newlines,
        caption="<Ignored> & not rendered",
    ) == expected


def test_empty_string_caption_is_still_present():
    table = Table([["value"]], headers=["Key"])

    assert table.to_html(caption="") == (
        "<table>\n"
        "<caption></caption>\n"
        "<tr><th>Key</th><td>value</td></tr>\n"
        "</table>"
    )


@pytest.mark.parametrize("headers", [None, ["Hidden"]])
def test_caption_does_not_depend_on_headers(headers):
    table = Table([[1], [2]], headers=headers)

    assert table.to_html(
        with_headers=False, with_newlines=False, caption="Numbers"
    ) == (
        "<table>"
        "<caption>Numbers</caption>"
        "<tbody>"
        "<tr><td>1</td></tr>"
        "<tr><td>2</td></tr>"
        "</tbody>"
        "</table>"
    )


def test_empty_table_can_have_caption():
    table = Table()

    assert table.to_html(caption="No entries") == (
        "<table>\n"
        "<caption>No entries</caption>\n"
        "</table>"
    )
