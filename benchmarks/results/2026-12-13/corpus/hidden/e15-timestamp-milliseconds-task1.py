from datetime import datetime, timedelta, timezone

import pytest

from boltons.timeutils import UTC, ConstantTZInfo, dt_to_timestamp


def test_epoch_is_float_zero_for_naive_and_aware_datetimes():
    for tz in (None, timezone.utc, UTC):
        result = dt_to_timestamp(datetime(1970, 1, 1, tzinfo=tz))
        assert isinstance(result, float)
        assert result == 0.0


def test_two_seconds_are_two_thousand_milliseconds():
    result = dt_to_timestamp(datetime(1970, 1, 1, 0, 0, 2))
    assert isinstance(result, float)
    assert result == 2000.0


def test_microseconds_are_preserved_as_fractional_milliseconds():
    cases = [
        (datetime(1970, 1, 1, 0, 0, 0, 1), 0.001),
        (datetime(1970, 1, 1, 0, 0, 0, 123456), 123.456),
        (datetime(1970, 1, 1, 0, 0, 2, 123456), 2123.456),
    ]
    for dt, expected in cases:
        result = dt_to_timestamp(dt)
        assert isinstance(result, float)
        assert result == pytest.approx(expected, rel=1e-14, abs=1e-9)


def test_pre_epoch_datetimes_produce_negative_milliseconds():
    cases = [
        (datetime(1969, 12, 31, 23, 59, 59, 999999), -0.001),
        (datetime(1969, 12, 31, 23, 59, 59, 250000), -750.0),
        # One day plus 1.25 seconds before the epoch.
        (datetime(1969, 12, 30, 23, 59, 58, 750000), -86401250.0),
    ]
    for dt, expected in cases:
        result = dt_to_timestamp(dt)
        assert isinstance(result, float)
        assert result == pytest.approx(expected, rel=1e-14, abs=1e-9)


def test_positive_timezone_offset_is_subtracted():
    tz = timezone(timedelta(hours=5, minutes=30))
    dt = datetime(1970, 1, 1, 5, 30, 2, 125000, tzinfo=tz)
    result = dt_to_timestamp(dt)
    assert isinstance(result, float)
    assert result == 2125.0


def test_negative_boltons_timezone_offset_crosses_date_boundary():
    tz = ConstantTZInfo("minus_three_thirty",
                        timedelta(hours=-3, minutes=-30))
    dt = datetime(1969, 12, 31, 20, 30, 2, 125000, tzinfo=tz)
    result = dt_to_timestamp(dt)
    assert isinstance(result, float)
    assert result == 2125.0


def test_elapsed_days_and_subsecond_components_are_all_scaled():
    # Two days + one hour + two minutes + 3.004005 seconds.
    dt = datetime(1970, 1, 3, 1, 2, 3, 4005)
    result = dt_to_timestamp(dt)
    assert isinstance(result, float)
    assert result == pytest.approx(176523004.005, rel=1e-14, abs=1e-8)


def test_millennium_timestamp_in_milliseconds():
    # 1970 through 1999 contain 30 * 365 + 7 = 10957 days.
    for tz in (None, timezone.utc, UTC):
        result = dt_to_timestamp(datetime(2000, 1, 1, tzinfo=tz))
        assert isinstance(result, float)
        assert result == 946684800000.0
