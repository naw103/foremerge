from boltons.mathutils import Bits


def test_count_ones_task_example():
    assert Bits('10110').count_ones() == 3


def test_count_ones_empty_and_zero():
    for bits in (Bits(''), Bits(0, 0), Bits(), Bits('0'), Bits('00000000')):
        assert bits.count_ones() == 0


def test_count_ones_single_set_bit():
    for binary in ('1', '10', '01', '10000000', '00010000', '00000001'):
        assert Bits(binary).count_ones() == 1


def test_count_ones_leading_zero_padding():
    assert Bits('10110').count_ones() == 3
    assert Bits('0000010110').count_ones() == 3
    assert Bits.from_int(22, len_=128).count_ones() == 3


def test_count_ones_dense_and_large_values():
    assert Bits('11111111').count_ones() == 8
    assert Bits('1' * 129).count_ones() == 129
    # Each five-bit group has three set bits.
    assert Bits('10110' * 257).count_ones() == 771
    # Four distinct bit positions, including ones beyond machine-word sizes.
    assert Bits((1 << 1024) | (1 << 255) | (1 << 64) | 1).count_ones() == 4


def test_count_ones_supported_representations():
    # 0x00, 0x81, 0xA5, 0xFF contain 0, 2, 4, and 8 set bits.
    for bits in (
        Bits.from_bytes(b'\x00\x81\xa5\xff'),
        Bits.from_hex('0081A5FF'),
        Bits.from_bin('00000000100000011010010111111111'),
    ):
        assert bits.count_ones() == 14

    assert Bits.from_list([True, False, True, True, False]).count_ones() == 3
    assert Bits(b'10110').count_ones() == 3


def test_count_ones_on_bit_operation_results():
    left = Bits('10110')
    right = Bits('01101')

    assert (left & right).count_ones() == 1  # 00100
    assert (left | right).count_ones() == 5  # 11111
    assert (left << 4).count_ones() == 3  # 101100000
    assert (left >> 2).count_ones() == 2  # 101
    assert left[1:4].count_ones() == 2  # 011


def test_count_ones_does_not_change_bits():
    bits = Bits('0010110')

    assert bits.count_ones() == 3
    assert bits.count_ones() == 3
    assert len(bits) == 7
    assert bits.as_bin() == '0010110'
    assert bits.as_int() == 22
    assert bits.as_bytes() == b'\x16'
    assert bits.as_list() == [False, False, True, False, True, True, False]
    assert bits == Bits('0010110')
