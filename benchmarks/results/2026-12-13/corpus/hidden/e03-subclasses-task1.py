from boltons.typeutils import get_all_subclasses


def test_leaf_class_can_include_itself():
    class Leaf:
        pass

    assert get_all_subclasses(Leaf) == []
    assert get_all_subclasses(Leaf, include_self=False) == []
    assert get_all_subclasses(Leaf, include_self=True) == [Leaf]


def test_include_self_preserves_breadth_first_subclass_order():
    class Root:
        pass

    class First(Root):
        pass

    class FirstChild(First):
        pass

    class GreatGrandchild(FirstChild):
        pass

    class Second(Root):
        pass

    class FirstOtherChild(First):
        pass

    class SecondChild(Second):
        pass

    expected = [
        First,
        Second,
        FirstChild,
        FirstOtherChild,
        SecondChild,
        GreatGrandchild,
    ]
    assert get_all_subclasses(Root) == expected
    assert get_all_subclasses(Root, include_self=False) == expected
    assert get_all_subclasses(Root, include_self=True) == [Root] + expected


def test_diamond_subclasses_remain_unique_and_in_order():
    class Root:
        pass

    class Left(Root):
        pass

    class Right(Root):
        pass

    class Join(Left, Right):
        pass

    class Bottom(Join):
        pass

    class Side(Right):
        pass

    expected = [Left, Right, Join, Side, Bottom]
    assert get_all_subclasses(Root) == expected
    assert get_all_subclasses(Root, include_self=False) == expected
    assert get_all_subclasses(Root, include_self=True) == [Root] + expected


def test_include_self_is_relative_to_the_requested_class():
    class Ancestor:
        pass

    class Target(Ancestor):
        pass

    class Sibling(Ancestor):
        pass

    class Child(Target):
        pass

    class Grandchild(Child):
        pass

    class SiblingChild(Sibling):
        pass

    assert get_all_subclasses(Target, include_self=True) == [
        Target,
        Child,
        Grandchild,
    ]
    assert get_all_subclasses(Target) == [Child, Grandchild]
    assert get_all_subclasses(Target, include_self=False) == [Child, Grandchild]
    assert get_all_subclasses(Child, include_self=True) == [Child, Grandchild]
