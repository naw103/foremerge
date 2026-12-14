import json
import os
import sys

import pytest

from boltons import ecoutils


def test_default_json_remains_unscrubbed():
    text = ecoutils.get_profile_json()
    profile = json.loads(text)

    assert profile == ecoutils.get_profile()
    assert profile["cwd"] == os.getcwd()
    assert profile["python"]["bin"] == sys.executable
    assert text == json.dumps(profile, sort_keys=True)


def test_explicit_scrub_false_matches_default():
    assert ecoutils.get_profile_json(scrub=False) == ecoutils.get_profile_json()


def test_scrub_true_masks_identifying_fields_without_removing_keys():
    profile = json.loads(ecoutils.get_profile_json(scrub=True))

    for key in ("username", "hostname", "hostfqdn", "cwd"):
        assert profile[key] == "-"
    assert profile["python"]["bin"] == "-"
    assert profile["python"]["argv"] == "-"
    assert profile["uname"]["node"] == "-"


def test_scrubbed_json_matches_scrubbed_profile_including_other_fields():
    profile = json.loads(ecoutils.get_profile_json(scrub=True))
    assert profile == ecoutils.get_profile(scrub=True)


@pytest.mark.parametrize(
    ("indent", "expected_indent"),
    [(False, None), (True, 2), (4, 2)],
)
def test_scrubbing_preserves_positional_indent_and_formatting(indent, expected_indent):
    # Historically, any truthy indent selects two-space indentation.
    text = ecoutils.get_profile_json(indent, scrub=True)
    profile = json.loads(text)

    assert profile["cwd"] == "-"
    assert profile["python"]["argv"] == "-"
    assert text == json.dumps(profile, sort_keys=True, indent=expected_indent)
