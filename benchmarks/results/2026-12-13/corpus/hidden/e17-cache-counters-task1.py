import pytest

from boltons.cacheutils import LRI, LRU


@pytest.fixture(params=[LRI, LRU], ids=["LRI", "LRU"])
def cache_type(request):
    return request.param


def assert_stats(cache, hits, misses, soft_misses):
    assert (cache.hits, cache.misses, cache.soft_misses) == (
        hits, misses, soft_misses
    )
    for old_name in ("hit_count", "miss_count", "soft_miss_count"):
        with pytest.raises(AttributeError):
            getattr(cache, old_name)


def test_initialization_and_direct_lookups(cache_type):
    cache = cache_type(max_size=4, values={"a": 10})
    other = cache_type(max_size=4)
    assert_stats(cache, 0, 0, 0)
    assert_stats(other, 0, 0, 0)

    assert cache["a"] == 10
    assert cache["a"] == 10
    assert_stats(cache, 2, 0, 0)

    for expected_misses in (1, 2):
        with pytest.raises(KeyError):
            cache["absent"]
        assert_stats(cache, 2, expected_misses, 0)

    assert_stats(other, 0, 0, 0)


def test_get_and_setdefault_count_soft_misses(cache_type):
    cache = cache_type(max_size=8, values={"a": None})
    fallback = object()

    assert cache.get("a", fallback) is None
    assert_stats(cache, 1, 0, 0)

    assert cache.get("absent") is None
    assert cache.get("absent", fallback) is fallback
    assert "absent" not in cache
    assert_stats(cache, 1, 2, 2)

    assert cache.setdefault("b", fallback) is fallback
    assert_stats(cache, 1, 3, 3)
    assert cache.setdefault("b", "replacement") is fallback
    assert_stats(cache, 2, 3, 3)

    assert cache.setdefault("c") is None
    assert_stats(cache, 2, 4, 4)
    assert cache.get("c", fallback) is None
    assert_stats(cache, 3, 4, 4)


def test_on_miss_success_is_a_miss_but_not_a_soft_miss(cache_type):
    calls = []

    def load(key):
        calls.append(key)
        return key.upper()

    cache = cache_type(max_size=4, on_miss=load)

    assert cache["a"] == "A"
    assert_stats(cache, 0, 1, 0)
    assert cache.get("b", "fallback") == "B"
    assert_stats(cache, 0, 2, 0)
    assert cache.setdefault("c", "fallback") == "C"
    assert_stats(cache, 0, 3, 0)

    assert cache["a"] == "A"
    assert cache.get("b") == "B"
    assert cache.setdefault("c", "replacement") == "C"
    assert calls == ["a", "b", "c"]
    assert_stats(cache, 3, 3, 0)


def test_on_miss_exceptions_preserve_lookup_accounting(cache_type):
    def load(key):
        if key == "runtime":
            raise RuntimeError("cannot load")
        raise KeyError(key)

    cache = cache_type(max_size=4, on_miss=load)

    with pytest.raises(KeyError):
        cache["direct"]
    assert_stats(cache, 0, 1, 0)

    assert cache.get("get", "fallback") == "fallback"
    assert "get" not in cache
    assert_stats(cache, 0, 2, 1)

    assert cache.setdefault("default", 42) == 42
    assert_stats(cache, 0, 3, 2)
    assert cache["default"] == 42
    assert_stats(cache, 1, 3, 2)

    with pytest.raises(RuntimeError):
        cache.get("runtime", "fallback")
    assert_stats(cache, 1, 4, 2)


def test_non_lookup_operations_and_clear_do_not_change_counts(cache_type):
    cache = cache_type(max_size=4, values={"a": 1})
    assert cache["a"] == 1
    assert cache.get("absent") is None
    assert_stats(cache, 1, 1, 1)

    cache["a"] = 2
    cache.update({"b": 3}, c=4)
    assert "a" in cache
    assert "absent" not in cache
    assert len(cache) == 3
    assert_stats(cache, 1, 1, 1)

    assert cache.pop("a") == 2
    assert cache.pop("absent", 99) == 99
    with pytest.raises(KeyError):
        cache.pop("absent")
    del cache["b"]
    assert cache.popitem() == ("c", 4)
    assert_stats(cache, 1, 1, 1)

    cache["new"] = 5
    cache.clear()
    assert len(cache) == 0
    assert_stats(cache, 1, 1, 1)

    assert cache.get("new") is None
    assert_stats(cache, 1, 2, 2)
