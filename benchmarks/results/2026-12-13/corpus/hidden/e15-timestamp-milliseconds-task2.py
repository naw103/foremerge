import os
import time
from datetime import datetime, timedelta, timezone

import pytest


# 2000-01-01 00:00:00 UTC, exactly 10,957 days after the Unix epoch.
MTIME = 946684800


@pytest.fixture
def modified_before():
    from boltons.freshutils import modified_before
    return modified_before


def make_file(tmp_path, mtime=MTIME):
    path = tmp_path / "sample.txt"
    path.write_text("contents", encoding="utf-8")
    # Give access time a different value to distinguish it from modification time.
    os.utime(path, (MTIME + 86400, mtime))
    return str(path)


def test_modified_before_later_utc_moment(tmp_path, modified_before):
    path = make_file(tmp_path)
    moment = datetime(2000, 1, 1, 0, 0, 1, tzinfo=timezone.utc)
    assert modified_before(path, moment) is True


def test_not_modified_before_earlier_utc_moment(tmp_path, modified_before):
    path = make_file(tmp_path)
    moment = datetime(1999, 12, 31, 23, 59, 59, tzinfo=timezone.utc)
    assert modified_before(path, moment) is False


def test_equal_modification_time_is_not_before(tmp_path, modified_before):
    path = make_file(tmp_path)
    moment = datetime(2000, 1, 1, tzinfo=timezone.utc)
    assert modified_before(path, moment) is False


def test_positive_timezone_offset(tmp_path, modified_before):
    path = make_file(tmp_path)
    zone = timezone(timedelta(hours=5, minutes=30))
    # These correspond to one second before, exactly at, and one second
    # after midnight UTC.
    assert modified_before(
        path, datetime(2000, 1, 1, 5, 29, 59, tzinfo=zone)
    ) is False
    assert modified_before(
        path, datetime(2000, 1, 1, 5, 30, 0, tzinfo=zone)
    ) is False
    assert modified_before(
        path, datetime(2000, 1, 1, 5, 30, 1, tzinfo=zone)
    ) is True


def test_negative_timezone_offset_crosses_date_boundary(tmp_path, modified_before):
    path = make_file(tmp_path)
    zone = timezone(timedelta(hours=-4))
    assert modified_before(
        path, datetime(1999, 12, 31, 19, 59, 59, tzinfo=zone)
    ) is False
    assert modified_before(
        path, datetime(1999, 12, 31, 20, 0, 0, tzinfo=zone)
    ) is False
    assert modified_before(
        path, datetime(1999, 12, 31, 20, 0, 1, tzinfo=zone)
    ) is True


def test_fractional_seconds_are_preserved(tmp_path, modified_before):
    path = make_file(tmp_path, MTIME + 0.5)
    if os.path.getmtime(path) != MTIME + 0.5:
        pytest.skip("Filesystem does not preserve the required subsecond mtime")

    assert modified_before(
        path, datetime(2000, 1, 1, 0, 0, 0, 250000, tzinfo=timezone.utc)
    ) is False
    assert modified_before(
        path, datetime(2000, 1, 1, 0, 0, 0, 500000, tzinfo=timezone.utc)
    ) is False
    assert modified_before(
        path, datetime(2000, 1, 1, 0, 0, 0, 750000, tzinfo=timezone.utc)
    ) is True


def test_naive_moment_is_utc_even_in_non_utc_local_timezone(
    tmp_path, modified_before
):
    if not hasattr(time, "tzset"):
        pytest.skip("Changing the process timezone requires time.tzset")

    path = make_file(tmp_path)
    old_tz = os.environ.get("TZ")
    try:
        # POSIX TZ syntax: local time is five hours behind UTC.
        os.environ["TZ"] = "EST5"
        time.tzset()

        assert modified_before(path, datetime(1999, 12, 31, 23, 59, 59)) is False
        assert modified_before(path, datetime(2000, 1, 1)) is False
        assert modified_before(path, datetime(2000, 1, 1, 0, 0, 1)) is True
    finally:
        if old_tz is None:
            os.environ.pop("TZ", None)
        else:
            os.environ["TZ"] = old_tz
        time.tzset()
