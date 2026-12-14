from collections import namedtuple

import pytest

from boltons import iterutils


def test_new_name_is_importable_and_old_name_is_removed():
    from boltons.iterutils import duplicates

    assert callable(duplicates)
    assert not hasattr(iterutils, "redundant")
    with pytest.raises(ImportError):
        from boltons.iterutils import redundant  # noqa: F401


def test_empty_and_unique_inputs_return_empty_lists():
    assert iterutils.duplicates([]) == []
    assert iterutils.duplicates(iter(()), groups=True) == []
    assert iterutils.duplicates(src=[3, 1, 2]) == []
    assert iterutils.duplicates([3, 1, 2], groups=True) == []


def test_default_result_follows_second_occurrence_order():
    src = [9, 4, 2, 4, 9, 4, 2, 7]
    assert iterutils.duplicates(src) == [4, 9, 2]
    assert src == [9, 4, 2, 4, 9, 4, 2, 7]
    assert iterutils.duplicates("banana") == ["a", "n"]


def test_callable_key_returns_first_duplicate_not_first_original():
    src = ["A", "B", "b", "a", "B", "c", "C", "a"]
    assert iterutils.duplicates(src, key=str.lower) == ["b", "a", "C"]


def test_groups_include_original_and_all_later_matches_in_order():
    src = ["A", "B", "b", "a", "B", "c", "C", "a", "unique"]
    # Positional key and groups arguments remain supported.
    assert iterutils.duplicates(iter(src), str.lower, True) == [
        ["B", "b", "B"],
        ["A", "a", "a"],
        ["c", "C"],
    ]
    assert iterutils.duplicates([2, 1, 1, 2, 1], None, True) == [
        [1, 1, 1],
        [2, 2],
    ]


def test_attribute_key_falls_back_to_item_when_attribute_is_missing():
    Record = namedtuple("Record", "kind label")
    red = Record("red", "first")
    blue_first = Record("blue", "first")
    blue_second = Record("blue", "second")
    blue_third = Record("blue", "third")
    src = [red, blue_first, blue_second, "red", blue_third, "solo"]

    assert iterutils.duplicates(src, key="kind") == [blue_second, "red"]
    assert iterutils.duplicates(src, key="kind", groups=True) == [
        [blue_first, blue_second, blue_third],
        [red, "red"],
    ]


def test_key_supports_unhashable_items_and_preserves_original_objects():
    first = {"id": 5, "value": "first"}
    second = {"id": 5, "value": "second"}
    third = {"id": 5, "value": "third"}
    singleton = {"id": 8, "value": "only"}
    src = [first, singleton, second, third]

    result = iterutils.duplicates(src, key=lambda item: item["id"])
    assert result == [second]
    assert result[0] is second

    groups = iterutils.duplicates(
        src, key=lambda item: item["id"], groups=True
    )
    assert groups == [[first, second, third]]
    assert groups[0][0] is first
    assert groups[0][1] is second
    assert groups[0][2] is third


def test_invalid_arguments_still_raise_type_error():
    with pytest.raises(TypeError):
        iterutils.duplicates([1, 1], key=42)
    with pytest.raises(TypeError):
        iterutils.duplicates(None)
    with pytest.raises(TypeError):
        iterutils.duplicates([[1], [1]])
