import pytest

from boltons.listutils import BarrelList


def test_copy_empty():
    original = BarrelList()
    copied = original.copy()

    assert isinstance(copied, BarrelList)
    assert copied is not original
    assert len(copied) == 0
    assert list(copied) == []

    copied.append("copy only")
    assert list(original) == []
    original.append("original only")
    assert list(copied) == ["copy only"]
    assert list(original) == ["original only"]


@pytest.mark.parametrize(
    "items",
    [
        [42],
        [3, 1, 3, 0, -2, 1],
        [None, "text", False, 2.5],
    ],
)
def test_copy_preserves_items_and_order(items):
    original = BarrelList(items)
    copied = original.copy()

    assert isinstance(copied, BarrelList)
    assert copied is not original
    assert len(copied) == len(items)
    assert list(copied) == items
    assert list(original) == items


def test_adding_and_removing_from_copy_leaves_original_unchanged():
    original = BarrelList(["a", "b", "c", "d"])
    copied = original.copy()

    copied.append("e")
    copied.insert(1, "x")
    assert copied.pop(3) == "c"
    del copied[0]

    assert list(copied) == ["x", "b", "d", "e"]
    assert list(original) == ["a", "b", "c", "d"]


def test_adding_and_removing_from_original_leaves_copy_unchanged():
    original = BarrelList([10, 20, 30, 40])
    copied = original.copy()

    original.extend([50, 60])
    assert original.pop(1) == 20
    original.insert(0, 5)
    del original[-1]

    assert list(original) == [5, 10, 30, 40, 50]
    assert list(copied) == [10, 20, 30, 40]


def test_copy_retains_item_identity():
    first = []
    second = {"value": 1}
    original = BarrelList([first, second, first])

    copied = original.copy()

    assert isinstance(copied, BarrelList)
    assert len(copied) == 3
    assert copied[0] is first
    assert copied[1] is second
    assert copied[2] is first
    assert list(original) == [first, second, first]


def test_copy_of_large_split_list_is_independent():
    original = BarrelList(range(100000))
    # An indexed pop balances this large BarrelList into several sublists.
    assert original.pop(50000) == 50000
    expected = list(range(50000)) + list(range(50001, 100000))

    copied = original.copy()

    assert isinstance(copied, BarrelList)
    assert copied is not original
    assert len(copied) == 99999
    assert list(copied) == expected
    assert list(original) == expected

    assert copied.pop(25000) == 25000
    copied.append(-1)
    expected_copy = (
        list(range(25000))
        + list(range(25001, 50000))
        + list(range(50001, 100000))
        + [-1]
    )
    assert list(copied) == expected_copy
    assert list(original) == expected

    assert original.pop(75000) == 75001
    original.insert(0, -2)
    expected_original = (
        [-2]
        + list(range(50000))
        + list(range(50001, 75001))
        + list(range(75002, 100000))
    )
    assert list(original) == expected_original
    assert list(copied) == expected_copy
