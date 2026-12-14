import pytest

from boltons.iterutils import chunk_ranges


def test_overlap_keyword_controls_stride():
    assert list(chunk_ranges(
        input_size=10, chunk_size=5, input_offset=10, overlap=1
    )) == [(10, 15), (14, 19), (18, 20)]

    assert list(chunk_ranges(
        input_size=10, chunk_size=5, input_offset=10, overlap=2
    )) == [(10, 15), (13, 18), (16, 20)]


def test_default_overlap_remains_zero():
    expected = [(3, 8), (8, 13), (13, 15)]
    assert list(chunk_ranges(12, 5, input_offset=3)) == expected
    assert list(chunk_ranges(12, 5, input_offset=3, overlap=0)) == expected
    assert list(chunk_ranges(12, 5)) == [(0, 5), (5, 10), (10, 12)]


def test_overlap_and_align_keep_their_positional_slots():
    assert list(chunk_ranges(15, 5, 2, 1, False)) == [
        (2, 7), (6, 11), (10, 15), (14, 17)
    ]
    assert list(chunk_ranges(15, 5, 2, 1, True)) == [
        (2, 5), (4, 9), (8, 13), (12, 17)
    ]


def test_alignment_uses_renamed_overlap():
    assert list(chunk_ranges(
        15, 5, input_offset=3, overlap=1, align=True
    )) == [(3, 5), (4, 9), (8, 13), (12, 17), (16, 18)]


def test_old_keyword_is_no_longer_accepted():
    with pytest.raises(TypeError):
        list(chunk_ranges(10, 5, overlap_size=1))

    with pytest.raises(TypeError):
        list(chunk_ranges(10, 5, overlap=1, overlap_size=1))


def test_negative_overlap_still_rejected():
    with pytest.raises(ValueError):
        list(chunk_ranges(10, 5, overlap=-1))

    with pytest.raises(ValueError):
        list(chunk_ranges(10, 5, 0, -1))


def test_overlap_stops_when_a_chunk_reaches_input_end():
    assert list(chunk_ranges(3, 5, input_offset=10, overlap=2)) == [
        (10, 13)
    ]
    assert list(chunk_ranges(8, 5, input_offset=10, overlap=2)) == [
        (10, 15), (13, 18)
    ]


def test_iterator_and_empty_input_behavior():
    ranges = chunk_ranges(10, 5, overlap=2)
    assert iter(ranges) is ranges
    assert next(ranges) == (0, 5)
    assert list(ranges) == [(3, 8), (6, 10)]
    assert list(ranges) == []

    assert list(chunk_ranges(0, 5, input_offset=10, overlap=2)) == []
