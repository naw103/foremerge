from boltons.funcutils import format_invocation


def test_multiline_mixed_arguments():
    assert format_invocation("f", (1,), {"b": 2}, multiline=True) == (
        "f(\n"
        "    1,\n"
        "    b=2,\n"
        ")"
    )


def test_empty_invocation_stays_on_one_line():
    assert format_invocation("f", multiline=True) == "f()"
    assert format_invocation("f", (), {}, multiline=True) == "f()"
    assert format_invocation("f", (), [], multiline=True) == "f()"
    assert format_invocation("f") == "f()"
    assert format_invocation("f", multiline=False) == "f()"


def test_multiline_positional_arguments():
    assert format_invocation("f", (0,), multiline=True) == "f(\n    0,\n)"
    assert format_invocation("pkg.f", (1, "two", None), multiline=True) == (
        "pkg.f(\n"
        "    1,\n"
        "    'two',\n"
        "    None,\n"
        ")"
    )


def test_multiline_keyword_only_arguments_keep_dictionary_sorting():
    assert format_invocation(
        "f", kwargs={"z": 3, "a": 1, "m": 2}, multiline=True
    ) == (
        "f(\n"
        "    a=1,\n"
        "    m=2,\n"
        "    z=3,\n"
        ")"
    )
    assert format_invocation("f", kwargs={"b": False}, multiline=True) == (
        "f(\n"
        "    b=False,\n"
        ")"
    )


def test_multiline_keyword_pairs_preserve_supplied_order():
    assert format_invocation(
        "f", (10,), [("z", 3), ("a", 1)], multiline=True
    ) == (
        "f(\n"
        "    10,\n"
        "    z=3,\n"
        "    a=1,\n"
        ")"
    )


def test_custom_repr_is_used_in_both_layouts():
    def render(value):
        return f"<{value}>"

    assert format_invocation("f", (1,), {"b": 2}, repr=render) == (
        "f(<1>, b=<2>)"
    )
    assert format_invocation(
        "f", (1,), {"b": 2}, repr=render, multiline=False
    ) == "f(<1>, b=<2>)"
    assert format_invocation(
        "f", (1,), {"b": 2}, repr=render, multiline=True
    ) == (
        "f(\n"
        "    <1>,\n"
        "    b=<2>,\n"
        ")"
    )


def test_default_and_explicit_false_keep_compact_format():
    expected = "f(1, 'two', a=None, z=False)"
    assert format_invocation("f", (1, "two"), {"z": False, "a": None}) == expected
    assert format_invocation(
        "f", (1, "two"), {"z": False, "a": None}, multiline=False
    ) == expected
    assert format_invocation("f", kwargs=[("z", 3), ("a", 1)]) == (
        "f(z=3, a=1)"
    )


def test_multiline_does_not_split_commas_inside_argument_representations():
    assert format_invocation(
        "f",
        ([1, 2], (3, 4), "a, b"),
        {"data": {"x": 5, "y": 6}},
        multiline=True,
    ) == (
        "f(\n"
        "    [1, 2],\n"
        "    (3, 4),\n"
        "    'a, b',\n"
        "    data={'x': 5, 'y': 6},\n"
        ")"
    )
