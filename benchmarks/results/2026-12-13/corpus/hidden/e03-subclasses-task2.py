import pytest

from boltons.typeutils import get_all_subclasses


@pytest.fixture
def tree():
    class Root:
        pass

    class A(Root):
        pass

    class A1(A):
        pass

    class A11(A1):
        pass

    class B(Root):
        pass

    class B1(B):
        pass

    class A2(A):
        pass

    return Root, A, B, A1, A2, B1, A11


def test_default_and_explicit_none_preserve_breadth_first_order(tree):
    Root, A, B, A1, A2, B1, A11 = tree
    expected = [A, B, A1, A2, B1, A11]

    assert get_all_subclasses(Root) == expected
    assert get_all_subclasses(Root, max_depth=None) == expected


def test_depth_limits_preserve_sibling_and_breadth_first_order(tree):
    Root, A, B, A1, A2, B1, A11 = tree

    assert get_all_subclasses(Root, max_depth=1) == [A, B]
    assert get_all_subclasses(Root, max_depth=2) == [A, B, A1, A2, B1]
    assert get_all_subclasses(Root, max_depth=3) == [A, B, A1, A2, B1, A11]
    assert get_all_subclasses(Root, max_depth=100) == [A, B, A1, A2, B1, A11]


def test_diamond_returns_shared_subclasses_only_once():
    class Root:
        pass

    class Left(Root):
        pass

    class Right(Root):
        pass

    class Shared(Left, Right):
        pass

    class Tail(Shared):
        pass

    assert get_all_subclasses(Root, max_depth=1) == [Left, Right]
    assert get_all_subclasses(Root, max_depth=2) == [Left, Right, Shared]
    assert get_all_subclasses(Root, max_depth=3) == [Left, Right, Shared, Tail]
    assert get_all_subclasses(Root) == [Left, Right, Shared, Tail]


def test_unequal_routes_use_smallest_depth_for_class_and_descendants():
    class Root:
        pass

    class A(Root):
        pass

    class B(Root):
        pass

    class Long(A):
        pass

    class Longer(Long):
        pass

    class Shared(Longer, B):
        pass

    class Tail(Shared):
        pass

    class End(Tail):
        pass

    # Shared is at depth 2 through B, but depth 4 through A.
    # Consequently Tail and End have minimum depths 3 and 4.
    assert get_all_subclasses(Root, max_depth=1) == [A, B]
    assert get_all_subclasses(Root, max_depth=2) == [A, B, Long, Shared]
    assert get_all_subclasses(Root, max_depth=3) == [
        A, B, Long, Shared, Longer, Tail
    ]
    expected = [A, B, Long, Shared, Longer, Tail, End]
    assert get_all_subclasses(Root, max_depth=4) == expected
    assert get_all_subclasses(Root, max_depth=None) == expected
    assert get_all_subclasses(Root) == expected


def test_depth_below_one_raises_even_for_a_leaf(tree):
    Root, A, B, A1, A2, B1, A11 = tree

    for cls in (Root, A11):
        for depth in (0, -1, -20):
            with pytest.raises(ValueError):
                get_all_subclasses(cls, max_depth=depth)


def test_leaf_has_no_subclasses_with_or_without_limit(tree):
    Root, A, B, A1, A2, B1, A11 = tree

    assert get_all_subclasses(A11) == []
    assert get_all_subclasses(A11, max_depth=None) == []
    assert get_all_subclasses(A11, max_depth=1) == []
    assert get_all_subclasses(A11, max_depth=10) == []


def test_depth_is_relative_to_requested_class(tree):
    Root, A, B, A1, A2, B1, A11 = tree

    assert get_all_subclasses(A, max_depth=1) == [A1, A2]
    assert get_all_subclasses(A, max_depth=2) == [A1, A2, A11]
    assert get_all_subclasses(A1, max_depth=1) == [A11]
