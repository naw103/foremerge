import os
from pathlib import Path

import pytest

from boltons.pathutils import expandpath


def test_default_and_false_preserve_relative_segments():
    path = os.path.join(".", "alpha", "..", "beta", "")
    assert expandpath(path) == path
    assert expandpath(path, absolute=False) == path


def test_default_and_false_still_expand_home_and_environment(tmp_path, monkeypatch):
    home = str(tmp_path / "home")
    monkeypatch.setenv("HOME", home)
    monkeypatch.setenv("USERPROFILE", home)
    monkeypatch.setenv("BOLTONS_EXPANDPATH_PART", "alpha")

    path = os.path.join("~", "${BOLTONS_EXPANDPATH_PART}", "..", "beta")
    expected = os.path.join(home, "alpha", "..", "beta")

    assert expandpath(path) == expected
    assert expandpath(path, absolute=False) == expected


def test_absolute_resolves_relative_segments(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    cwd = os.getcwd()
    path = os.path.join(".", "missing", "..", "result", ".", "file.txt")

    assert expandpath(path, absolute=True) == os.path.join(cwd, "result", "file.txt")


@pytest.mark.parametrize("path", ["", "."])
def test_absolute_empty_or_dot_is_working_directory(tmp_path, monkeypatch, path):
    monkeypatch.chdir(tmp_path)

    assert expandpath(path, absolute=True) == os.getcwd()


def test_absolute_expands_home_before_normalizing(tmp_path, monkeypatch):
    home = str(tmp_path / "home")
    monkeypatch.setenv("HOME", home)
    monkeypatch.setenv("USERPROFILE", home)
    monkeypatch.chdir(tmp_path)

    path = os.path.join("~", "a", "..", "b")
    assert expandpath(path, absolute=True) == os.path.join(home, "b")


@pytest.mark.parametrize("absolute_value", [False, True])
def test_absolute_expands_environment_before_normalizing(
    tmp_path, monkeypatch, absolute_value
):
    monkeypatch.chdir(tmp_path)
    cwd = os.getcwd()

    if absolute_value:
        base = os.path.join(cwd, "elsewhere")
        value = os.path.join(base, "discard", "..")
    else:
        base = cwd
        value = os.path.join("discard", "..")

    monkeypatch.setenv("BOLTONS_EXPANDPATH_BASE", value)
    path = os.path.join("${BOLTONS_EXPANDPATH_BASE}", ".", "file.txt")

    assert expandpath(path, absolute=True) == os.path.join(base, "file.txt")


def test_absolute_normalizes_an_already_absolute_path(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    cwd = os.getcwd()
    path = os.path.join(cwd, "missing", "..", "kept", ".", "")

    assert expandpath(path, absolute=True) == os.path.join(cwd, "kept")


def test_absolute_accepts_pathlike_input(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    cwd = os.getcwd()
    path = Path("unused") / ".." / "leaf"

    assert expandpath(path, absolute=True) == os.path.join(cwd, "leaf")
