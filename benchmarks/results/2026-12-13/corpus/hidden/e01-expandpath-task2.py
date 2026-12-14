import pytest

from boltons.pathutils import expandpath


@pytest.mark.parametrize(
    "reference",
    ["$BOLTONS_EXPANDPATH_MISSING", "${BOLTONS_EXPANDPATH_MISSING}"],
)
def test_strict_rejects_unset_variable(monkeypatch, reference):
    name = "BOLTONS_EXPANDPATH_MISSING"
    monkeypatch.delenv(name, raising=False)

    with pytest.raises(ValueError) as exc_info:
        expandpath("before/" + reference + "/after", strict=True)

    assert name in str(exc_info.value)


def test_non_strict_preserves_unset_references(monkeypatch):
    monkeypatch.delenv("BOLTONS_EXPANDPATH_MISSING", raising=False)
    monkeypatch.setenv("BOLTONS_EXPANDPATH_SET", "expanded")
    path = (
        "$BOLTONS_EXPANDPATH_SET/$BOLTONS_EXPANDPATH_MISSING/"
        "${BOLTONS_EXPANDPATH_MISSING}/end"
    )
    expected = (
        "expanded/$BOLTONS_EXPANDPATH_MISSING/"
        "${BOLTONS_EXPANDPATH_MISSING}/end"
    )

    assert expandpath(path) == expected
    assert expandpath(path, strict=False) == expected


def test_strict_expands_set_variables_in_both_forms(monkeypatch):
    monkeypatch.setenv("BOLTONS_EXPANDPATH_FIRST", "some directory")
    monkeypatch.setenv("BOLTONS_EXPANDPATH_SECOND", "leaf")
    path = (
        "root/$BOLTONS_EXPANDPATH_FIRST/"
        "${BOLTONS_EXPANDPATH_SECOND}/$BOLTONS_EXPANDPATH_SECOND.txt"
    )

    assert expandpath(path, strict=True) == "root/some directory/leaf/leaf.txt"


def test_empty_environment_value_counts_as_set(monkeypatch):
    monkeypatch.setenv("BOLTONS_EXPANDPATH_EMPTY", "")
    path = "start/$BOLTONS_EXPANDPATH_EMPTY/${BOLTONS_EXPANDPATH_EMPTY}/end"

    assert expandpath(path, strict=True) == "start///end"


def test_bare_reference_uses_entire_variable_name(monkeypatch):
    monkeypatch.setenv("BOLTONS_EXPANDPATH_PREFIX", "present")
    name = "BOLTONS_EXPANDPATH_PREFIX_EXTRA9"
    monkeypatch.delenv(name, raising=False)

    with pytest.raises(ValueError) as exc_info:
        expandpath("root/$BOLTONS_EXPANDPATH_PREFIX_EXTRA9/file", strict=True)

    assert name in str(exc_info.value)


def test_braces_delimit_name_from_following_text(monkeypatch):
    monkeypatch.setenv("BOLTONS_EXPANDPATH_ITEM", "item")
    monkeypatch.delenv("BOLTONS_EXPANDPATH_ITEM_suffix", raising=False)
    path = "${BOLTONS_EXPANDPATH_ITEM}_suffix/${BOLTONS_EXPANDPATH_ITEM}.txt"

    assert expandpath(path, strict=True) == "item_suffix/item.txt"


def test_strict_preserves_home_directory_expansion(monkeypatch, tmp_path):
    home = str(tmp_path)
    monkeypatch.setenv("HOME", home)
    monkeypatch.setenv("USERPROFILE", home)
    monkeypatch.setenv("BOLTONS_EXPANDPATH_CHILD", "documents")

    assert expandpath("~/$BOLTONS_EXPANDPATH_CHILD/file", strict=True) == (
        home + "/documents/file"
    )


def test_strict_leaves_paths_without_references_unchanged():
    for path in ("", "plain.txt", "../directory//child/../file/"):
        assert expandpath(path, strict=True) == path
