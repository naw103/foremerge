import pytest

from boltons.queueutils import (
    HeapPriorityQueue,
    PriorityQueue,
    SortedPriorityQueue,
)


@pytest.fixture(
    params=[HeapPriorityQueue, SortedPriorityQueue, PriorityQueue],
    ids=["heap", "sorted", "default"],
)
def queue_cls(request):
    return request.param


def test_drain_empty_queue(queue_cls):
    queue = queue_cls()

    assert queue.drain() == []
    assert queue.drain() == []
    assert len(queue) == 0

    marker = object()
    assert queue.peek(marker) is marker
    assert queue.pop(marker) is marker
    with pytest.raises(IndexError):
        queue.peek()
    with pytest.raises(IndexError):
        queue.pop()


def test_drain_priority_order_and_fifo_ties(queue_cls):
    queue = queue_cls()
    queue.add("low", -3)
    queue.add("medium-first", 2)
    queue.add("high-first", 8)
    queue.add("default")
    queue.add("high-second", 8)
    queue.add("medium-second", 2)

    assert queue.peek() == "high-first"
    result = queue.drain()

    assert isinstance(result, list)
    assert result == [
        "high-first",
        "high-second",
        "medium-first",
        "medium-second",
        "default",
        "low",
    ]
    assert len(queue) == 0
    assert queue.drain() == []


def test_drain_respects_removals_and_priority_updates(queue_cls):
    queue = queue_cls()
    queue.add("removed-high", 100)
    queue.add("lowered", 90)
    queue.add("raised", -10)
    queue.add("tie-first", 5)
    queue.add("tie-updated", 5)
    queue.add("tie-last", 5)
    queue.add("removed-low", -100)

    queue.remove("removed-high")
    queue.remove("removed-low")
    queue.add("lowered", -5)
    queue.add("raised", 10)
    queue.add("tie-updated", 5)

    assert len(queue) == 5
    assert queue.drain() == [
        "raised",
        "tie-first",
        "tie-last",
        "tie-updated",
        "lowered",
    ]
    assert len(queue) == 0
    assert queue.drain() == []


def test_drain_queue_with_only_removed_entries(queue_cls):
    queue = queue_cls()
    queue.add("first", 10)
    queue.add("second", -10)
    queue.remove("first")
    queue.remove("second")

    assert len(queue) == 0
    assert queue.drain() == []

    queue.add("first", 1)
    queue.add("second", 2)
    assert queue.drain() == ["second", "first"]


def test_queue_can_be_reused_after_drain(queue_cls):
    queue = queue_cls()
    queue.add("a", 3)
    queue.add("b", 1)
    first_result = queue.drain()
    assert first_result == ["a", "b"]

    queue.add("b", 4)
    queue.add("a", 4)
    queue.add("c", 9)

    assert len(queue) == 3
    assert queue.peek() == "c"
    assert queue.pop() == "c"
    queue.remove("b")
    queue.add("b", 4)

    assert queue.drain() == ["a", "b"]
    assert first_result == ["a", "b"]
    assert len(queue) == 0
    with pytest.raises(KeyError):
        queue.remove("a")


def test_drain_uses_custom_priority_key_and_preserves_it(queue_cls):
    queue = queue_cls(priority_key=lambda priority: priority)
    queue.add("large", 20)
    queue.add("small-first", -4)
    queue.add("middle", 2)
    queue.add("small-second", -4)

    assert queue.drain() == [
        "small-first",
        "small-second",
        "middle",
        "large",
    ]

    queue.add("large", 20)
    queue.add("small", -4)
    assert queue.peek() == "small"
    assert queue.drain() == ["small", "large"]


def test_drain_accepts_falsey_and_non_orderable_tasks(queue_cls):
    queue = queue_cls()
    token = object()
    tasks = [None, False, "", (), token]

    for task in tasks:
        queue.add(task)

    result = queue.drain()
    assert isinstance(result, list)
    assert result == [None, False, "", (), token]
    assert result[-1] is token
    assert len(queue) == 0


def test_drain_after_partial_consumption(queue_cls):
    queue = queue_cls()
    queue.add("last", -1)
    queue.add("first", 10)
    queue.add("second", 5)
    queue.add("third", 5)

    assert queue.pop() == "first"
    assert queue.pop() == "second"
    assert queue.peek() == "third"
    assert queue.drain() == ["third", "last"]
    assert len(queue) == 0
    assert queue.pop("empty") == "empty"
