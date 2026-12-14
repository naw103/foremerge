import pytest

from boltons.templateutils import missing_names


def test_task_example():
    assert missing_names(
        "{greeting}, {person}! {greeting}", {"person": "Ada"}
    ) == ["greeting"]


def test_missing_names_are_unique_in_first_appearance_order():
    template = "{zebra} {known} {apple} {zebra} {middle} {apple} {known}"
    assert missing_names(template, {"known": "yes", "unused": 1}) == [
        "zebra",
        "apple",
        "middle",
    ]


def test_presence_is_based_on_keys_not_truthiness_or_values():
    values = {
        "none": None,
        "false": False,
        "zero": 0,
        "empty": "",
        "items": [],
        "unrelated": "missing",
    }
    template = "{none} {false} {zero} {empty} {items} {missing}"
    assert missing_names(template, values) == ["missing"]


@pytest.mark.parametrize(
    "template",
    [
        "",
        "Just literal text.",
        "{{not_a_field}} {{0}}",
    ],
)
def test_templates_without_fields_return_empty_list(template):
    assert missing_names(template, {}) == []


def test_all_named_fields_provided():
    assert missing_names(
        "{second} {first} {second}",
        {"first": "one", "second": "two", "extra": "three"},
    ) == []


def test_numbered_fields_are_ignored_including_in_format_specs():
    template = "{2} {last} {0:04d} {first} {2!r} {last} {item:{1}}"
    assert missing_names(template, {}) == ["last", "first", "item"]
    assert missing_names("{0} {12:04d} {0!r}", {}) == []


def test_conversions_specs_and_escaped_braces():
    template = (
        "{{literal}} {{{name!r}}} {count:04d} "
        "{ratio:.2f} {text!s:>10} {name!s}"
    )
    assert missing_names(template, {"ratio": 0.5}) == [
        "name",
        "count",
        "text",
    ]


def test_named_fields_inside_format_specs_are_included_in_order():
    template = (
        "{amount:{width}.{precision}f} {width} "
        "{tail} {other:{width}}"
    )
    assert missing_names(template, {"amount": 12.5, "precision": 2}) == [
        "width",
        "tail",
        "other",
    ]
