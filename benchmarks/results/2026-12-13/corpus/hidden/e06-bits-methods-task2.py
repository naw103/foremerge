from boltons.mathutils import Bits


def test_reversed_task_example_returns_new_bits():
    original = Bits('1000')

    result = original.reversed()

    assert isinstance(result, Bits)
    assert result is not original
    assert result == Bits('0001')
    assert len(result) == 4
    assert original == Bits('1000')


def test_reversed_empty_bits():
    original = Bits('')

    result = original.reversed()

    assert isinstance(result, Bits)
    assert result is not original
    assert result == Bits('')
    assert len(result) == 0
    assert result.as_bin() == ''
    assert original == Bits('')


def test_reversed_single_bits():
    for text in ('0', '1'):
        original = Bits(text)

        result = original.reversed()

        assert result is not original
        assert result == Bits(text)
        assert len(result) == 1
        assert original == Bits(text)


def test_reversed_symmetric_patterns_still_returns_new_bits():
    for text in ('00000', '11111', '010010'):
        original = Bits(text)

        result = original.reversed()

        assert result is not original
        assert result == Bits(text)
        assert len(result) == len(text)
        assert original == Bits(text)


def test_reversed_respects_explicit_integer_width():
    original = Bits.from_int(6, 9)  # 000000110

    result = original.reversed()

    assert result == Bits('011000000')
    assert result.as_int() == 192
    assert len(result) == 9
    assert original.as_bin() == '000000110'
    assert original.as_int() == 6


def test_reversed_odd_length_and_double_reversal():
    original = Bits('1011001')

    result = original.reversed()
    restored = result.reversed()

    assert result == Bits('1001101')
    assert result.as_int() == 77
    assert len(result) == 7
    assert restored == original
    assert restored is not result
    assert restored is not original
    assert original == Bits('1011001')


def test_reversed_reverses_bits_across_byte_boundaries():
    original = Bits.from_bytes(b'\x12\x80')  # 00010010 10000000

    result = original.reversed()

    assert result == Bits('0000000101001000')
    assert result.as_bytes() == b'\x01\x48'
    assert len(result) == 16
    assert original.as_bytes() == b'\x12\x80'


def test_reversed_width_larger_than_machine_word():
    # In an 83-bit value, positions 80 and 1 map to positions 2 and 81.
    original = Bits((1 << 80) | 2, 83)

    result = original.reversed()

    assert result == Bits((1 << 81) | 4, 83)
    assert len(result) == 83
    assert result.reversed() == original
    assert original.as_int() == (1 << 80) | 2
    assert len(original) == 83
