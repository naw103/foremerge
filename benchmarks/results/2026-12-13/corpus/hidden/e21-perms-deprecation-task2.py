import sys
import types
import uuid
import warnings

import pytest

from boltons.deprutils import deprecate_module_member


@pytest.fixture
def make_module(monkeypatch):
    def make_module(**members):
        name = "_deprutils_acceptance_" + uuid.uuid4().hex
        module = types.ModuleType(name)
        module.__dict__.update(members)
        monkeypatch.setitem(sys.modules, name, module)
        return name

    return make_module


def assert_warnings(recorded, messages):
    assert [item.category for item in recorded] == [
        DeprecationWarning for _ in messages
    ]
    assert [str(item.message) for item in recorded] == messages


@pytest.mark.parametrize("options", [{}, {"once": False}], ids=["default", "false"])
def test_without_once_warns_on_every_access(make_module, options):
    value = object()
    name = make_module(old=value)

    with warnings.catch_warnings(record=True) as recorded:
        warnings.simplefilter("always", DeprecationWarning)
        deprecate_module_member(name, "old", "old is deprecated", **options)
        module = sys.modules[name]
        assert recorded == []

        for _ in range(3):
            assert module.old is value

    assert_warnings(recorded, ["old is deprecated"] * 3)


def test_once_warns_only_on_first_access_even_with_always_filter(make_module):
    value = object()
    ordinary = object()
    name = make_module(old=value, ordinary=ordinary)

    with warnings.catch_warnings(record=True) as recorded:
        warnings.simplefilter("always", DeprecationWarning)
        deprecate_module_member(name, "old", "use the replacement", once=True)
        module = sys.modules[name]

        assert module.ordinary is ordinary
        assert recorded == []

        assert module.old is value
        assert_warnings(recorded, ["use the replacement"])

        for _ in range(4):
            assert getattr(module, "old") is value
        assert module.ordinary is ordinary

    assert_warnings(recorded, ["use the replacement"])


def test_ignored_first_access_still_consumes_once(make_module):
    value = object()
    name = make_module(old=value)
    deprecate_module_member(name, "old", "deprecated old", once=True)
    module = sys.modules[name]

    with warnings.catch_warnings(record=True) as recorded:
        warnings.simplefilter("ignore", DeprecationWarning)
        assert module.old is value
        assert recorded == []

    with warnings.catch_warnings(record=True) as recorded:
        warnings.simplefilter("always", DeprecationWarning)
        assert module.old is value
        assert module.old is value

    assert recorded == []


def test_later_access_does_not_raise_when_filter_changes_to_error(make_module):
    value = object()
    name = make_module(old=value)
    deprecate_module_member(name, "old", "deprecated old", once=True)
    module = sys.modules[name]

    with warnings.catch_warnings(record=True) as recorded:
        warnings.simplefilter("always", DeprecationWarning)
        assert module.old is value
    assert_warnings(recorded, ["deprecated old"])

    with warnings.catch_warnings():
        warnings.simplefilter("error", DeprecationWarning)
        assert module.old is value
        assert getattr(module, "old") is value


def test_once_is_per_member_and_can_mix_with_repeated_warnings(make_module):
    first, second, repeated = object(), object(), object()
    name = make_module(first=first, second=second, repeated=repeated)
    deprecate_module_member(name, "first", "shared message", once=True)
    deprecate_module_member(name, "second", "shared message", once=True)
    deprecate_module_member(name, "repeated", "repeat message")
    module = sys.modules[name]

    with warnings.catch_warnings(record=True) as recorded:
        warnings.simplefilter("always", DeprecationWarning)

        assert module.first is first
        assert module.first is first
        assert_warnings(recorded, ["shared message"])

        assert module.repeated is repeated
        assert module.second is second
        assert module.second is second
        assert module.first is first
        assert module.repeated is repeated

    assert_warnings(
        recorded,
        ["shared message", "repeat message", "shared message", "repeat message"],
    )


def test_once_is_independent_for_same_member_name_in_different_modules(make_module):
    first_value, second_value = object(), object()
    first_name = make_module(old=first_value)
    second_name = make_module(old=second_value)
    for name in (first_name, second_name):
        deprecate_module_member(name, "old", "same warning", once=True)

    first_module = sys.modules[first_name]
    second_module = sys.modules[second_name]

    with warnings.catch_warnings(record=True) as recorded:
        warnings.simplefilter("always", DeprecationWarning)
        assert first_module.old is first_value
        assert first_module.old is first_value
        assert_warnings(recorded, ["same warning"])

        assert second_module.old is second_value
        assert second_module.old is second_value
        assert first_module.old is first_value

    assert_warnings(recorded, ["same warning", "same warning"])
