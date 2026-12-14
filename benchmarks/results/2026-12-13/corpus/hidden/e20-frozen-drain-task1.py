import pytest

from boltons.dictutils import FrozenDict


def test_without_example_leaves_original_unchanged():
    original = FrozenDict({"a": 1, "b": 2})

    result = original.without("a", "z")

    assert isinstance(result, FrozenDict)
    assert result is not original
    assert result == FrozenDict({"b": 2})
    assert original == FrozenDict({"a": 1, "b": 2})


def test_without_multiple_keys_and_duplicates():
    original = FrozenDict({"a": 1, "b": 2, "c": 3, "d": 4})

    result = original.without("c", "missing", "a", "c", "missing")

    assert isinstance(result, FrozenDict)
    assert result == {"b": 2, "d": 4}
    assert original == {"a": 1, "b": 2, "c": 3, "d": 4}


@pytest.mark.parametrize(
    "contents, keys",
    [
        ({"a": 1, "b": 2}, ()),
        ({"a": 1, "b": 2}, ("missing", "other")),
        ({}, ()),
        ({}, ("missing",)),
    ],
)
def test_without_no_removals_returns_new_frozendict(contents, keys):
    original = FrozenDict(contents)

    result = original.without(*keys)

    assert isinstance(result, FrozenDict)
    assert result is not original
    assert result == contents
    assert original == contents


def test_without_all_keys_returns_empty_frozendict():
    original = FrozenDict({"a": 1, "b": 2})

    result = original.without("b", "a", "b")

    assert isinstance(result, FrozenDict)
    assert result == {}
    assert original == {"a": 1, "b": 2}


def test_without_treats_string_and_tuple_arguments_as_whole_keys():
    original = FrozenDict(
        {"ab": 10, "a": 20, "b": 30, ("x", "y"): 40, "x": 50, "y": 60}
    )

    result = original.without("ab", ("x", "y"))

    assert result == {"a": 20, "b": 30, "x": 50, "y": 60}
    assert original == {
        "ab": 10,
        "a": 20,
        "b": 30,
        ("x", "y"): 40,
        "x": 50,
        "y": 60,
    }


def test_without_uses_dictionary_key_equality_and_handles_falsey_keys():
    original = FrozenDict(
        {1: "one", 0: "zero", None: "none", "": "empty", "keep": "value"}
    )

    result = original.without(True, False, None, "")

    assert result == {"keep": "value"}
    assert original == {
        1: "one",
        0: "zero",
        None: "none",
        "": "empty",
        "keep": "value",
    }


def test_without_supports_unhashable_values():
    original = FrozenDict(
        {"drop": [1, 2], "keep_list": [3, 4], "keep_dict": {"nested": 5}}
    )

    result = original.without("drop")

    assert isinstance(result, FrozenDict)
    assert result == {"keep_list": [3, 4], "keep_dict": {"nested": 5}}
    assert original == {
        "drop": [1, 2],
        "keep_list": [3, 4],
        "keep_dict": {"nested": 5},
    }


def test_without_result_is_immutable_and_hashable_after_original_is_hashed():
    original = FrozenDict({"a": 1, "b": 2})
    original_hash = hash(original)

    result = original.without("a")
    expected = FrozenDict({"b": 2})

    assert isinstance(result, FrozenDict)
    assert result == expected
    assert hash(result) == hash(expected)
    assert {result: "found"}[expected] == "found"

    with pytest.raises(TypeError):
        result["b"] = 99

    with pytest.raises(TypeError):
        del result["b"]

    assert result == {"b": 2}
    assert original == {"a": 1, "b": 2}
    assert hash(original) == original_hash
