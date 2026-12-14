import pytest

from boltons.cacheutils import LRI, LRU
from boltons.cachereportutils import hit_rate


@pytest.fixture(params=[LRI, LRU], ids=["LRI", "LRU"])
def cache_type(request):
    return request.param


def assert_rate(cache, expected):
    result = hit_rate(cache)
    assert isinstance(result, float)
    assert result == pytest.approx(expected)


@pytest.mark.parametrize("populated", [False, True])
def test_no_lookups_has_zero_rate(cache_type, populated):
    cache = cache_type(max_size=4)
    if populated:
        cache["a"] = 10
        cache["b"] = 20

    assert_rate(cache, 0.0)


def test_all_successful_lookups_has_unit_rate(cache_type):
    cache = cache_type(max_size=4)
    cache["a"] = 10
    cache["b"] = 20

    assert cache["a"] == 10
    assert cache["b"] == 20
    assert cache["a"] == 10

    assert_rate(cache, 1.0)


def test_all_failed_lookups_has_zero_rate(cache_type):
    cache = cache_type(max_size=4)
    cache["present"] = 10

    for key in ["missing", "another", "missing"]:
        with pytest.raises(KeyError):
            cache[key]

    assert_rate(cache, 0.0)


def test_three_hits_and_one_miss(cache_type):
    cache = cache_type(max_size=4)
    cache["a"] = 10
    cache["b"] = 20

    assert cache["a"] == 10
    with pytest.raises(KeyError):
        cache["missing"]
    assert cache["b"] == 20
    assert cache["a"] == 10

    assert_rate(cache, 0.75)


def test_rate_reflects_subsequent_lookups(cache_type):
    cache = cache_type(max_size=4)
    cache["key"] = 42

    assert_rate(cache, 0.0)
    with pytest.raises(KeyError):
        cache["absent"]
    assert_rate(cache, 0.0)

    assert cache["key"] == 42
    assert_rate(cache, 0.5)

    assert cache["key"] == 42
    assert_rate(cache, 2.0 / 3.0)

    with pytest.raises(KeyError):
        cache["absent"]
    assert_rate(cache, 0.5)


@pytest.mark.parametrize(
    "cache_type, evicted_key, retained_key",
    [(LRI, "a", "b"), (LRU, "b", "a")],
    ids=["LRI", "LRU"],
)
def test_reporting_preserves_statistics_contents_and_eviction(
    cache_type, evicted_key, retained_key
):
    cache = cache_type(max_size=2)
    cache["a"] = 10
    cache["b"] = 20
    assert cache["a"] == 10
    with pytest.raises(KeyError):
        cache["absent"]

    contents_before = list(cache.items())

    for _ in range(3):
        assert_rate(cache, 0.5)
        assert list(cache.items()) == contents_before

    cache["c"] = 30
    assert evicted_key not in cache
    assert retained_key in cache
    assert "c" in cache
    assert len(cache) == 2

    # One additional hit must build on the original one hit and one miss.
    assert cache["c"] == 30
    assert_rate(cache, 2.0 / 3.0)

    with pytest.raises(KeyError):
        cache["absent"]
    assert_rate(cache, 0.5)
