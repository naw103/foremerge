import pytest

from boltons.listutils import BarrelList


@pytest.mark.parametrize(
    ("item", "expected"),
    [
        ("first", ["middle", "last"]),
        ("middle", ["first", "last"]),
        ("last", ["first", "middle"]),
    ],
)
def test_remove_unique_item(item, expected):
    values = BarrelList(["first", "middle", "last"])

    assert values.remove(item) is None

    assert list(values) == expected
    assert len(values) == 2
    assert item not in values


def test_remove_only_first_occurrence():
    values = BarrelList([4, 9, 4, 7, 4])

    assert values.remove(4) is None

    assert list(values) == [9, 4, 7, 4]
    assert len(values) == 4
    assert values.count(4) == 2
    assert values.index(4) == 1


def test_remove_uses_equality_and_accepts_unhashable_items():
    first = [1, 2]
    second = [1, 2]
    other = [3]
    values = BarrelList([first, other, second])

    assert values.remove([1, 2]) is None

    assert list(values) == [[3], [1, 2]]
    assert len(values) == 2
    assert values[0] is other
    assert values[1] is second


def test_remove_singleton_then_raise_when_empty():
    values = BarrelList([None])

    assert values.remove(None) is None
    assert list(values) == []
    assert len(values) == 0

    with pytest.raises(ValueError):
        values.remove(None)

    assert list(values) == []
    assert len(values) == 0


@pytest.mark.parametrize("initial", [[], [2, 4, 2]])
def test_remove_missing_item_leaves_list_unchanged(initial):
    values = BarrelList(initial)

    with pytest.raises(ValueError):
        values.remove(99)

    assert list(values) == initial
    assert len(values) == len(initial)


@pytest.mark.parametrize("item", [0, 50000, 99999])
def test_remove_from_long_split_list(item):
    values = BarrelList(range(100000))
    # Inserting into the long list triggers its normal sublist balancing.
    values.insert(0, -1)

    assert values.remove(item) is None

    expected = [-1] + list(range(item)) + list(range(item + 1, 100000))
    assert list(values) == expected
    assert len(values) == 100000
    assert item not in values


def test_remove_duplicates_across_long_split_list():
    marker = "duplicate"
    values = BarrelList([marker] + list(range(100000)) + [marker])
    # This inserts a third occurrence immediately before integer 50000
    # and triggers balancing into multiple sublists.
    values.insert(50001, marker)

    assert values.remove(marker) is None
    assert list(values) == (
        list(range(50000))
        + [marker]
        + list(range(50000, 100000))
        + [marker]
    )
    assert len(values) == 100002

    assert values.remove(marker) is None
    assert list(values) == list(range(100000)) + [marker]
    assert len(values) == 100001

    assert values.remove(marker) is None
    assert list(values) == list(range(100000))
    assert len(values) == 100000

    with pytest.raises(ValueError):
        values.remove(marker)

    assert list(values) == list(range(100000))
    assert len(values) == 100000
