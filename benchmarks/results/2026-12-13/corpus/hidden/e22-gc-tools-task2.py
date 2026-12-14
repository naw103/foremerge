import gc

import pytest

from boltons import gcutils


@pytest.fixture
def collections():
    """Observe real collections while preventing automatic ones."""
    was_enabled = gc.isenabled()
    thresholds = gc.get_threshold()
    events = []

    def observe(phase, info):
        if phase == "start":
            events.append(info["generation"])

    gc.set_threshold(0, *thresholds[1:])
    gc.callbacks.append(observe)
    try:
        yield events
    finally:
        gc.callbacks.remove(observe)
        gc.disable()
        gc.set_threshold(*thresholds)
        if was_enabled:
            gc.enable()


def set_gc_enabled(enabled):
    if enabled:
        gc.enable()
    else:
        gc.disable()


@pytest.mark.parametrize("initially_enabled", [False, True])
@pytest.mark.parametrize("shared", [False, True])
def test_single_block_restores_entry_state(initially_enabled, shared, collections):
    toggler = gcutils.toggle_gc if shared else gcutils.GCToggler()
    set_gc_enabled(initially_enabled)

    with toggler:
        assert not gc.isenabled()

    assert gc.isenabled() == initially_enabled
    assert collections == []


@pytest.mark.parametrize("initially_enabled", [False, True])
@pytest.mark.parametrize("shared", [False, True])
def test_same_toggler_supports_three_nested_blocks(
    initially_enabled, shared, collections
):
    toggler = gcutils.toggle_gc if shared else gcutils.GCToggler()
    set_gc_enabled(initially_enabled)

    with toggler:
        assert not gc.isenabled()
        with toggler:
            assert not gc.isenabled()
            with toggler:
                assert not gc.isenabled()
            assert not gc.isenabled()
        assert not gc.isenabled()

    assert gc.isenabled() == initially_enabled
    assert collections == []


@pytest.mark.parametrize("initially_enabled", [False, True])
def test_distinct_togglers_preserve_outer_disabled_state(
    initially_enabled, collections
):
    outer = gcutils.GCToggler()
    inner = gcutils.GCToggler()
    set_gc_enabled(initially_enabled)

    with outer:
        assert not gc.isenabled()
        with inner:
            assert not gc.isenabled()
        assert not gc.isenabled()

    assert gc.isenabled() == initially_enabled


@pytest.mark.parametrize("shared", [False, True])
def test_reuse_takes_a_fresh_entry_state(shared, collections):
    toggler = gcutils.toggle_gc if shared else gcutils.GCToggler()

    for initially_enabled in (True, False, True, False):
        set_gc_enabled(initially_enabled)
        with toggler:
            assert not gc.isenabled()
        assert gc.isenabled() == initially_enabled


@pytest.mark.parametrize("initially_enabled", [False, True])
@pytest.mark.parametrize("postcollect", [False, True])
def test_caught_inner_exception_preserves_outer_block(
    initially_enabled, postcollect, collections
):
    toggler = gcutils.GCToggler(postcollect=postcollect)
    error = RuntimeError("inner failure")
    set_gc_enabled(initially_enabled)

    with toggler:
        with pytest.raises(RuntimeError) as caught:
            with toggler:
                assert not gc.isenabled()
                raise error
        assert caught.value is error
        assert not gc.isenabled()
        assert len(collections) == (1 if postcollect else 0)

        # The same instance must remain usable after the failed inner block.
        with toggler:
            assert not gc.isenabled()
        assert not gc.isenabled()
        assert len(collections) == (2 if postcollect else 0)

    assert gc.isenabled() == initially_enabled
    assert len(collections) == (3 if postcollect else 0)


@pytest.mark.parametrize("initially_enabled", [False, True])
@pytest.mark.parametrize("postcollect", [False, True])
def test_exception_unwinds_all_nested_blocks(
    initially_enabled, postcollect, collections
):
    toggler = gcutils.GCToggler(postcollect=postcollect)
    error = ValueError("unwind both blocks")
    set_gc_enabled(initially_enabled)

    with pytest.raises(ValueError) as caught:
        with toggler:
            with toggler:
                assert not gc.isenabled()
                raise error

    assert caught.value is error
    assert gc.isenabled() == initially_enabled
    assert len(collections) == (2 if postcollect else 0)


@pytest.mark.parametrize("initially_enabled", [False, True])
@pytest.mark.parametrize("shared", [False, True])
def test_postcollect_collects_at_every_nested_exit(
    initially_enabled, shared, collections
):
    toggler = (
        gcutils.toggle_gc_postcollect
        if shared
        else gcutils.GCToggler(postcollect=True)
    )
    set_gc_enabled(initially_enabled)

    with toggler:
        assert not gc.isenabled()
        assert len(collections) == 0
        with toggler:
            assert not gc.isenabled()
            assert len(collections) == 0
            with toggler:
                assert not gc.isenabled()
                assert len(collections) == 0
            assert not gc.isenabled()
            assert len(collections) == 1
        assert not gc.isenabled()
        assert len(collections) == 2

    assert gc.isenabled() == initially_enabled
    assert len(collections) == 3
