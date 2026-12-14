import pytest

from boltons.funcutils import format_invocation


def test_task_example():
    assert (
        format_invocation("f", ("abcdefghij",), {"n": 1}, max_repr=8)
        == "f('abcd..., n=1)"
    )


def test_default_and_explicit_none_leave_representations_unlimited():
    args = ("abcdefghijklmnopqrstuvwxyz", [1, 2, 3])
    kwargs = {"z": "abcdefghij", "a": 123456789}
    expected = (
        "f('abcdefghijklmnopqrstuvwxyz', [1, 2, 3], "
        "a=123456789, z='abcdefghij')"
    )
    assert format_invocation("f", args, kwargs) == expected
    assert format_invocation("f", args, kwargs, max_repr=None) == expected


def test_limit_is_applied_only_when_representation_is_longer():
    assert (
        format_invocation(
            "f", ("abcde", "abcdef", "abcdefg"), max_repr=8
        )
        == "f('abcde', 'abcdef', 'abcd...)"
    )
    assert (
        format_invocation(
            "f",
            kwargs={"a": "abcde", "b": "abcdef", "c": "abcdefg"},
            max_repr=8,
        )
        == "f(a='abcde', b='abcdef', c='abcd...)"
    )


def test_minimum_valid_limit_and_empty_invocation():
    assert (
        format_invocation("f", ("ab", "abc", 12345, True, False), max_repr=4)
        == "f('ab', '..., 1..., True, F...)"
    )
    assert format_invocation("long_function_name", max_repr=4) == (
        "long_function_name()"
    )
    assert format_invocation(max_repr=4) == "()"


def test_keyword_names_are_not_cut_and_pair_order_is_preserved():
    assert (
        format_invocation(
            "long_function_name",
            kwargs=[
                ("z_very_long_keyword_name", "abcdefghij"),
                ("a_very_long_keyword_name", 1),
            ],
            max_repr=6,
        )
        == (
            "long_function_name("
            "z_very_long_keyword_name='ab..., a_very_long_keyword_name=1)"
        )
    )


def test_each_value_representation_has_its_own_limit():
    assert (
        format_invocation(
            "f",
            ([1, 2, 3], 123456789, None),
            {"z": (1, 2, 3), "a": 12},
            max_repr=8,
        )
        == "f([1, 2..., 12345..., None, a=12, z=(1, 2...)"
    )


def test_existing_custom_repr_is_used_before_truncation():
    def render(value):
        return "<" + value + ">"

    assert (
        format_invocation(
            "f",
            ("abcdefghij", "x"),
            {"long_keyword_name": "klmnopqrst"},
            repr=render,
            max_repr=8,
        )
        == "f(<abcd..., <x>, long_keyword_name=<klmn...)"
    )
    assert (
        format_invocation("f", ("abcdefghij",), repr=render, max_repr=None)
        == "f(<abcdefghij>)"
    )


def test_limits_below_four_raise_value_error_even_without_arguments():
    for limit in (-10, 0, 1, 2, 3):
        with pytest.raises(ValueError):
            format_invocation("f", max_repr=limit)
        with pytest.raises(ValueError):
            format_invocation("f", ("abcdefghij",), {"n": 1}, max_repr=limit)
