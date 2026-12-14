import pytest

from boltons import setutils


def test_powerset_is_exported_at_end_of_all():
    assert setutils.__all__[-1] == "powerset"
    namespace = {}
    exec("from boltons.setutils import *", namespace)
    assert namespace["powerset"] is setutils.powerset
    assert namespace["IndexedSet"] is setutils.IndexedSet
    assert namespace["complement"] is setutils.complement


def test_powerset_task_example():
    assert list(setutils.powerset([2, 1, 2])) == [
        (),
        (2,),
        (1,),
        (2, 1),
    ]


def test_powerset_empty_and_single_distinct_value():
    assert list(setutils.powerset([])) == [()]
    assert list(setutils.powerset([7])) == [(), (7,)]
    assert list(setutils.powerset([7, 7, 7])) == [(), (7,)]


def test_powerset_size_and_combination_order():
    assert list(setutils.powerset([4, 2, 3, 1, 2, 4])) == [
        (),
        (4,),
        (2,),
        (3,),
        (1,),
        (4, 2),
        (4, 3),
        (4, 1),
        (2, 3),
        (2, 1),
        (3, 1),
        (4, 2, 3),
        (4, 2, 1),
        (4, 3, 1),
        (2, 3, 1),
        (4, 2, 3, 1),
    ]


def test_powerset_accepts_one_shot_input():
    source = (value for value in [9, 5, 9, 7, 5])
    assert list(setutils.powerset(source)) == [
        (),
        (9,),
        (5,),
        (7,),
        (9, 5),
        (9, 7),
        (5, 7),
        (9, 5, 7),
    ]


def test_powerset_keeps_heterogeneous_values_atomic():
    assert list(setutils.powerset([None, ("x", 1), "z", ("x", 1), None])) == [
        (),
        (None,),
        (("x", 1),),
        ("z",),
        (None, ("x", 1)),
        (None, "z"),
        (("x", 1), "z"),
        (None, ("x", 1), "z"),
    ]


def test_powerset_result_can_be_advanced_and_exhausted():
    subsets = setutils.powerset([3, 1])
    assert iter(subsets) is subsets
    assert next(subsets) == ()
    assert next(subsets) == (3,)
    assert list(subsets) == [(1,), (3, 1)]
    with pytest.raises(StopIteration):
        next(subsets)
    assert list(subsets) == []


def test_powerset_string_uses_first_occurrence_order():
    assert list(setutils.powerset("baba")) == [
        (),
        ("b",),
        ("a",),
        ("b", "a"),
    ]
