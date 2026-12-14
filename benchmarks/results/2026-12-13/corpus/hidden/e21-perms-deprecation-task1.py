import os

import pytest

from boltons.fileutils import FilePerms


def assert_equal_permissions(left, right):
    assert left == right
    assert right == left
    assert not (left != right)
    assert not (right != left)


def assert_unequal_permissions(left, right):
    assert not (left == right)
    assert not (right == left)
    assert left != right
    assert right != left


def test_distinct_instances_with_identical_permissions_are_equal():
    for parts in [
        ("", "", ""),
        ("rw", "r", "r"),
        ("rwx", "", "x"),
        ("", "wx", "r"),
    ]:
        left = FilePerms(*parts)
        right = FilePerms(*parts)
        assert left is not right
        assert_equal_permissions(left, right)
        assert_equal_permissions(left, left)


def test_integer_and_string_construction_compare_equal():
    for parts, mode in [
        (("", "", ""), 0o000),
        (("rw", "r", "r"), 0o644),
        (("rwx", "rx", ""), 0o750),
        (("rwx", "", "rwx"), 0o707),
        (("rwx", "rwx", "rwx"), 0o777),
    ]:
        assert_equal_permissions(FilePerms(*parts), FilePerms.from_int(mode))


def test_permission_order_and_duplicates_do_not_affect_equality():
    canonical = FilePerms("rwx", "rw", "rx")
    reordered = FilePerms("xwr", "wr", "xr")
    repeated = FilePerms("rrxxww", "wwrrw", "xxrrx")
    assert_equal_permissions(canonical, reordered)
    assert_equal_permissions(canonical, repeated)
    assert_equal_permissions(reordered, repeated)


def test_each_permission_class_participates_in_equality():
    baseline = FilePerms("rw", "r", "x")
    for parts in [
        ("r", "r", "x"),
        ("rw", "rw", "x"),
        ("rw", "r", ""),
        ("r", "rw", "x"),
    ]:
        assert_unequal_permissions(baseline, FilePerms(*parts))


def test_equality_tracks_permissions_added_after_construction():
    changed = FilePerms()
    target = FilePerms("rw", "r", "x")

    assert_unequal_permissions(changed, target)
    changed.user = "rw"
    assert_unequal_permissions(changed, target)
    changed.group = "r"
    assert_unequal_permissions(changed, target)
    changed.other = "x"
    assert_equal_permissions(changed, target)

    target.other = "rx"
    assert_unequal_permissions(changed, target)
    changed.other = "xr"
    assert_equal_permissions(changed, target)


def test_equality_uses_current_permissions_after_removal_or_replacement():
    for index, attribute in enumerate(("user", "group", "other")):
        for replacement in ("", "r", "wx"):
            changed = FilePerms("rwx", "rwx", "rwx")
            original = FilePerms("rwx", "rwx", "rwx")
            setattr(changed, attribute, replacement)

            expected_parts = ["rwx", "rwx", "rwx"]
            expected_parts[index] = replacement
            expected = FilePerms(*expected_parts)

            assert_equal_permissions(changed, expected)
            assert_unequal_permissions(changed, original)


def test_other_types_are_not_equal_even_with_matching_permission_data():
    class PermissionLike:
        user = "rw"
        group = "r"
        other = "r"

        def __int__(self):
            return 0o644

    permissions = FilePerms("rw", "r", "r")
    for other in [
        None,
        object(),
        0o644,
        "644",
        ("rw", "r", "r"),
        ["rw", "r", "r"],
        {"user": "rw", "group": "r", "other": "r"},
        PermissionLike(),
    ]:
        assert_unequal_permissions(permissions, other)


@pytest.mark.skipif(os.name != "posix", reason="Requires POSIX chmod semantics")
def test_path_construction_compares_equal_to_other_construction_methods(tmp_path):
    path = tmp_path / "permissions.txt"
    path.write_text("test")
    path.chmod(0o640)

    from_path = FilePerms.from_path(path)
    assert_equal_permissions(from_path, FilePerms("rw", "r", ""))
    assert_equal_permissions(from_path, FilePerms.from_int(0o640))
    assert_unequal_permissions(from_path, FilePerms("rw", "r", "x"))
