import pytest

from boltons.statsutils import Stats


def test_default_and_explicit_false_remain_non_cumulative():
    stats = Stats([3, 0, 1, 1, 7, 4])
    bins = [0, 2, 4, 6]
    ordinary = [(0.0, 3), (2.0, 1), (4.0, 1), (6.0, 1)]

    assert stats.get_histogram_counts(bins=bins) == ordinary
    assert stats.get_histogram_counts(bins=bins, cumulative=False) == ordinary
    assert stats.get_histogram_counts(bins=bins, cumulative=True) == [
        (0.0, 3), (2.0, 4), (4.0, 5), (6.0, 6)
    ]
    # A cumulative call must not change subsequent ordinary counts.
    assert stats.get_histogram_counts(bins=bins) == ordinary


def test_cumulative_preserves_empty_bins_and_includes_boundary_values():
    stats = Stats([0, 0, 2, 5, 5, 9])
    bins = [-5, 0, 2, 3, 5, 9, 10]

    assert stats.get_histogram_counts(bins=bins, cumulative=True) == [
        (-5.0, 0),
        (0.0, 2),
        (2.0, 3),
        (3.0, 3),
        (5.0, 5),
        (9.0, 6),
        (10.0, 6),
    ]


def test_cumulative_includes_implicitly_added_minimum_bin():
    stats = Stats([-3, -2, -2, 0, 4, 8])

    assert stats.get_histogram_counts(bins=[0, 4, 10], cumulative=True) == [
        (-3.0, 3),
        (0.0, 4),
        (4.0, 6),
        (10.0, 6),
    ]


def test_cumulative_uses_rounded_and_deduplicated_bins():
    stats = Stats([-1.5, -1.1, -0.5, 0, 0.9, 1.0, 2.5])
    bins = [-1.4, -1.2, 0.2, 0.8, 1.2, 3.1]

    # With zero digits, the added minimum and negative boundaries all
    # floor to -2; the two fractional positive boundaries floor to 0.
    assert stats.get_histogram_counts(
        bins=bins, bin_digits=0, cumulative=False
    ) == [(-2.0, 3), (0.0, 2), (1.0, 2), (3.0, 0)]
    assert stats.get_histogram_counts(
        bins=bins, bin_digits=0, cumulative=True
    ) == [(-2.0, 3), (0.0, 5), (1.0, 7), (3.0, 7)]


def test_cumulative_with_integer_bin_count():
    stats = Stats(range(9))

    assert stats.get_histogram_counts(bins=4, cumulative=False) == [
        (0.0, 2), (2.0, 2), (4.0, 2), (6.0, 3)
    ]
    assert stats.get_histogram_counts(bins=4, cumulative=True) == [
        (0.0, 2), (2.0, 4), (4.0, 6), (6.0, 9)
    ]


def test_cumulative_with_automatically_selected_bins():
    stats = Stats(range(8))

    # Q1=1.75, Q3=5.25, and cube_root(8)=2, giving bin width 3.5.
    assert stats.get_histogram_counts() == [(0.0, 4), (3.5, 4)]
    assert stats.get_histogram_counts(cumulative=True) == [
        (0.0, 4), (3.5, 8)
    ]


@pytest.mark.parametrize(
    "data, expected",
    [
        ([], [(0.0, 0)]),
        ([7], [(7.0, 1)]),
        ([2, 2, 2, 2, 2], [(2.0, 5)]),
    ],
)
def test_cumulative_for_empty_singleton_and_constant_data(data, expected):
    stats = Stats(data)

    assert stats.get_histogram_counts() == expected
    assert stats.get_histogram_counts(cumulative=True) == expected
