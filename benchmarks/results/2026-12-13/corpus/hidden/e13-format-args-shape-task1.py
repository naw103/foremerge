import pytest

from boltons.formatutils import get_format_args


def test_task_example_returns_dicts():
    positional, named = get_format_args("{noun} is {1:d} years old{punct}")

    assert isinstance(positional, dict)
    assert isinstance(named, dict)
    assert positional == {1: int}
    assert named == {"noun": str, "punct": str}
    assert list(named) == ["noun", "punct"]


@pytest.mark.parametrize("template", ["", "plain text", "{{noun}} {{1:d}}"])
def test_no_fields_returns_empty_dicts(template):
    positional, named = get_format_args(template)

    assert isinstance(positional, dict)
    assert isinstance(named, dict)
    assert positional == {}
    assert named == {}


def test_each_dict_preserves_first_appearance_order():
    positional, named = get_format_args(
        "{zebra} {8:d} {alpha:f} {2:s} {middle} {0:g}"
    )

    assert isinstance(positional, dict)
    assert isinstance(named, dict)
    assert list(positional.items()) == [(8, int), (2, str), (0, float)]
    assert list(named.items()) == [
        ("zebra", str),
        ("alpha", float),
        ("middle", str),
    ]


def test_repeated_fields_keep_first_type_and_position():
    positional, named = get_format_args(
        "{4:d} {label:f} {1:s} {other} "
        "{4:f} {label:s} {1:d} {other:d}"
    )

    assert isinstance(positional, dict)
    assert isinstance(named, dict)
    assert list(positional.items()) == [(4, int), (1, str)]
    assert list(named.items()) == [("label", float), ("other", str)]


@pytest.mark.parametrize(
    "spec, expected_type",
    [
        ("b", int),
        ("c", int),
        ("d", int),
        ("o", int),
        ("x", int),
        ("X", int),
        ("e", float),
        ("E", float),
        ("f", float),
        ("F", float),
        ("g", float),
        ("G", float),
        ("%", float),
        ("s", str),
        ("08d", int),
        (">12.3f", float),
        (">10", str),
        ("", str),
    ],
)
def test_format_spec_type_inference_for_both_kinds(spec, expected_type):
    template = "{3:" + spec + "} {value:" + spec + "}"
    positional, named = get_format_args(template)

    assert positional == {3: expected_type}
    assert named == {"value": expected_type}


def test_conversion_flags_do_not_change_type_inference():
    positional, named = get_format_args("{0!r} {text!s} {ascii_text!a:>10}")

    assert positional == {0: str}
    assert named == {"text": str, "ascii_text": str}
    assert list(named) == ["text", "ascii_text"]


def test_nested_format_fields_are_included_in_encounter_order():
    positional, named = get_format_args(
        "{value:{width}.{precision}f} {width:d} "
        "{2:{pad}d} {precision}"
    )

    assert positional == {2: int}
    assert isinstance(named, dict)
    assert list(named.items()) == [
        ("value", float),
        ("width", str),
        ("precision", str),
        ("pad", str),
    ]


@pytest.mark.parametrize("template", ["{}", "{:d}", "{!r}"])
def test_anonymous_fields_still_raise_value_error(template):
    with pytest.raises(ValueError):
        get_format_args(template)


@pytest.mark.parametrize(
    "template",
    ["{user.name}", "{user[key]}", "{0.name}", "{0[1]}"],
)
def test_compound_fields_still_raise_value_error(template):
    with pytest.raises(ValueError):
        get_format_args(template)
