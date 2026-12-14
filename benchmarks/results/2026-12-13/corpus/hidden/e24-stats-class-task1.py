import math

import pytest

from boltons.statsutils import Stats


def test_add_values_accepts_one_shot_iterable_and_retains_all_data():
    stats = Stats([2.5, -1])
    stats.add_values(value for value in (0.5, -1, 4))

    assert len(stats) == 5
    assert sorted(stats) == [-1, -1, 0.5, 2.5, 4]
    assert stats.count == 5
    assert stats.mean == pytest.approx(1)
    assert stats.median == pytest.approx(0.5)
    assert stats.mode == -1
    assert stats.min == -1
    assert stats.max == 4


def test_add_values_refreshes_cached_statistics_and_derived_results():
    stats = Stats([1, 2, 3])
    expected = {
        "count": 6,
        "mean": 3,
        "min": 1,
        "max": 6,
        "median": 3,
        "mode": 3,
        "iqr": 0.75,
        "trimean": 2.8125,
        "variance": 7 / 3,
        "std_dev": math.sqrt(7 / 3),
        "median_abs_dev": 0.5,
        "mad": 0.5,
        "rel_std_dev": math.sqrt(7 / 3) / 3,
        # Deviations from 3 are -2, -1, 0, 0, 0, 3.
        "skewness": 18 / (5 * (7 / 3) ** 1.5),
        "kurtosis": 18 / 5,
        "pearson_type": 1,
    }
    for name in expected:
        getattr(stats, name)
    stats.describe()
    stats.get_zscore(6)
    stats.get_histogram_counts(bins=[0, 3, 6])

    stats.add_values([3, 3, 6])

    for name, value in expected.items():
        assert getattr(stats, name) == pytest.approx(value), name
    assert stats.get_zscore(6) == pytest.approx(3 / math.sqrt(7 / 3))
    assert stats.describe() == pytest.approx({
        "count": 6,
        "mean": 3,
        "std_dev": math.sqrt(7 / 3),
        "mad": 0.5,
        "min": 1,
        "0.25": 2.25,
        "0.5": 3,
        "0.75": 3,
        "max": 6,
    })
    assert stats.get_histogram_counts(bins=[0, 3, 6]) == [
        (0.0, 2), (3.0, 3), (6.0, 1)
    ]


@pytest.mark.parametrize("read_before_add", [False, True])
def test_add_values_handles_previously_sorted_data(read_before_add):
    stats = Stats([10, 20, 30], is_sorted=True)
    if read_before_add:
        assert stats.min == 10
        assert stats.max == 30
        assert stats.median == 20
        assert stats.iqr == 10

    stats.add_values((40, -10, 5))

    # Check extrema before any quantile calculation could sort the data.
    assert stats.min == -10
    assert stats.max == 40
    assert stats.count == 6
    assert stats.mean == pytest.approx(95 / 6)
    assert stats.median == 15
    assert stats.get_quantile(0) == -10
    assert stats.get_quantile(0.25) == 6.25
    assert stats.get_quantile(0.75) == 27.5
    assert stats.get_quantile(1) == 40
    assert stats.iqr == 21.25
    assert sorted(stats) == [-10, 5, 10, 20, 30, 40]


def test_add_values_to_initially_empty_stats():
    stats = Stats([], default=-99, is_sorted=True)
    assert stats.mean == -99
    assert stats.median == -99
    assert stats.variance == -99
    assert stats.get_quantile(0.25) == -99

    stats.add_values(iter([6, 2]))

    assert len(stats) == 2
    assert stats.count == 2
    assert stats.mean == 4
    assert stats.min == 2
    assert stats.max == 6
    assert stats.median == 4
    assert stats.variance == 4
    assert stats.std_dev == 2
    assert stats.mad == 2
    assert stats.get_quantile(0.25) == 3
    assert stats.default == -99


def test_adding_empty_iterables_preserves_statistics():
    stats = Stats([1, 3, 5], is_sorted=True)
    assert stats.count == 3
    assert stats.mean == 3
    assert stats.median == 3
    assert stats.variance == pytest.approx(8 / 3)

    stats.add_values(iter(()))

    assert sorted(stats) == [1, 3, 5]
    assert len(stats) == stats.count == 3
    assert stats.mean == 3
    assert stats.median == 3
    assert stats.variance == pytest.approx(8 / 3)
    assert stats.min == 1
    assert stats.max == 5

    empty = Stats([], default=-7)
    empty.add_values([])
    assert len(empty) == 0
    assert list(empty) == []
    assert empty.mean == -7
    assert empty.get_quantile(0.5) == -7


@pytest.mark.parametrize("use_copy", [False, True])
def test_repeated_additions_refresh_each_batch(use_copy):
    stats = Stats([2], use_copy=use_copy)
    assert stats.count == 1
    assert stats.mean == 2
    assert stats.median == 2
    assert stats.variance == 0

    stats.add_values((4,))
    assert stats.count == 2
    assert stats.mean == 3
    assert stats.median == 3
    assert stats.variance == 1

    stats.add_values(iter([10]))
    assert len(stats) == stats.count == 3
    assert sorted(stats) == [2, 4, 10]
    assert stats.mean == pytest.approx(16 / 3)
    assert stats.median == 4
    assert stats.variance == pytest.approx(104 / 9)
    assert stats.min == 2
    assert stats.max == 10
