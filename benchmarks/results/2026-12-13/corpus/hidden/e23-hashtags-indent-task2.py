from boltons import strutils


def test_first_false_skips_only_first_line():
    assert strutils.indent("a\nb\nc", ">", first=False) == "a\n>b\n>c"


def test_default_and_explicit_true_preserve_existing_behavior():
    text = "a\n\n \nb\n"
    expected = ">a\n\n> \n>b\n"
    assert strutils.indent(text, ">") == expected
    assert strutils.indent(text, ">", first=True) == expected


def test_first_false_with_empty_and_single_line_text():
    assert strutils.indent("", ">", first=False) == ""
    assert strutils.indent("only line", ">", first=False) == "only line"
    assert strutils.indent("  only line  ", ">", first=False) == "  only line  "
    assert strutils.indent("a\n", ">", first=False) == "a\n"


def test_empty_first_line_does_not_skip_first_nonempty_line():
    assert strutils.indent("\na\n\nb\n", ">", first=False) == "\n>a\n\n>b\n"


def test_first_false_overrides_key_but_other_empty_lines_are_indented():
    def always_indent(line):
        return True

    assert (
        strutils.indent("\na\n\n", ">", key=always_indent, first=False)
        == "\n>a\n>\n>"
    )
    assert (
        strutils.indent("a\nb", ">", key=always_indent, first=False)
        == "a\n>b"
    )


def test_custom_key_still_selects_later_lines():
    def selected(line):
        return line.startswith("yes")

    text = "yes first\nno second\nyes third\n\nno fifth\nyes last"
    assert (
        strutils.indent(text, ">> ", key=selected, first=False)
        == "yes first\nno second\n>> yes third\n\nno fifth\n>> yes last"
    )
    assert (
        strutils.indent(text, ">> ", key=selected, first=True)
        == ">> yes first\nno second\n>> yes third\n\nno fifth\n>> yes last"
    )


def test_mixed_line_endings_and_custom_output_separator():
    text = "a\r\nb\rc\n\n d\u2028e\u2029"
    assert (
        strutils.indent(text, ">", newline="|", first=False)
        == "a|>b|>c||> d|>e|"
    )
    # Existing positional newline and key arguments remain usable.
    assert strutils.indent("a\r\nb", ">", "|", bool, first=False) == "a|>b"


def test_unicode_margin_and_existing_whitespace_are_preserved():
    text = "  café\n\tβ\n \n終"
    assert (
        strutils.indent(text, "→ ", first=False)
        == "  café\n→ \tβ\n→  \n→ 終"
    )
    assert strutils.indent(text, "", first=False) == text
