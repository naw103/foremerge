import pytest

from boltons import setutils


def assert_similarity(a, b, expected):
    result = setutils.jaccard(a, b)
    assert isinstance(result, float)
    assert result == pytest.approx(expected)


def test_public_export_is_appended():
    assert "jaccard" in setutils.__all__
    assert setutils.__all__.index("jaccard") > setutils.__all__.index("IndexedSet")
    assert setutils.__all__.index("jaccard") > setutils.__all__.index("complement")
    namespace = {}
    exec("from boltons.setutils import *", namespace)
    assert namespace["jaccard"] is setutils.jaccard
    assert "IndexedSet" in namespace
    assert "complement" in namespace


def test_documented_string_example():
    assert_similarity("abc", "bcd", 0.5)
    assert_similarity("bcd", "abc", 0.5)


def test_duplicates_do_not_affect_cardinalities():
    # Intersection {2, 3}; union {1, 2, 3, 4, 5}.
    a = [1, 1, 1, 2, 2, 3]
    b = (2, 3, 3, 4, 5, 5, 5)
    assert_similarity(a, b, 0.4)
    assert_similarity(b, a, 0.4)


def test_two_empty_iterables():
    assert_similarity([], (), 1.0)
    assert_similarity(set(), "", 1.0)
    assert_similarity(iter(()), (x for x in []), 1.0)


def test_empty_against_nonempty_and_disjoint_inputs():
    assert_similarity([], [1, 1], 0.0)
    assert_similarity([1, 1], [], 0.0)
    assert_similarity(iter(()), iter([1]), 0.0)
    assert_similarity(iter([1]), iter(()), 0.0)
    assert_similarity({1, 2}, frozenset({3, 4}), 0.0)


def test_identical_distinct_values():
    assert_similarity([3, 1, 3, 2], (2, 1, 2, 3, 3), 1.0)
    assert_similarity(["only"] * 4, ["only"], 1.0)


def test_proper_subset_uses_union_as_denominator():
    # Intersection has one value; union has three.
    assert_similarity({2}, {1, 2, 3}, 1.0 / 3.0)
    assert_similarity({1, 2, 3}, {2}, 1.0 / 3.0)


def test_single_pass_iterables():
    # Intersection {2, 4}; union {0, 1, 2, 3, 4, 6}.
    a = (x for x in [0, 2, 2, 4, 6])
    b = iter([1, 2, 3, 4, 4])
    assert_similarity(a, b, 1.0 / 3.0)


def test_mixed_hashable_values_and_iterable_containers():
    # Intersection {None, (1, 2)}; union also includes the frozenset and "x".
    a = setutils.IndexedSet([None, (1, 2), frozenset({3})])
    b = {None: "ignored", (1, 2): "also ignored", "x": "ignored"}
    assert_similarity(a, b, 0.5)
    assert_similarity(b, a, 0.5)
