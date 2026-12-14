import pytest

from boltons.urlutils import SCHEME_PORT_MAP, URL


def test_amqp_schemes_are_built_in_and_map_is_alphabetical():
    assert SCHEME_PORT_MAP["amqp"] == 5672
    assert SCHEME_PORT_MAP["amqps"] == 5671
    assert list(SCHEME_PORT_MAP) == sorted(SCHEME_PORT_MAP)


@pytest.mark.parametrize(
    "source, port, expected",
    [
        ("amqp://broker:5672/jobs", 5672, "amqp://broker/jobs"),
        ("amqps://broker:5671/jobs", 5671, "amqps://broker/jobs"),
    ],
)
def test_default_port_is_omitted_without_registration(source, port, expected):
    url = URL(source)
    assert url.default_port == port
    assert url.port == port
    assert url.uses_netloc is True
    assert url.get_authority() == "broker"
    assert url.to_text() == expected
    assert url.to_text(full_quote=True) == expected
    assert url.port == port


@pytest.mark.parametrize(
    "source, authority",
    [
        ("amqp://broker:5671/jobs", "broker:5671"),
        ("amqps://broker:5672/jobs", "broker:5672"),
    ],
)
def test_other_amqp_schemes_port_is_not_suppressed(source, authority):
    url = URL(source)
    assert url.get_authority() == authority
    assert url.to_text() == source
    assert url.to_text(full_quote=True) == source


def test_missing_port_is_not_inserted():
    for source, default_port in [
        ("amqp://broker/jobs", 5672),
        ("amqps://broker/jobs", 5671),
    ]:
        url = URL(source)
        assert url.port is None
        assert url.default_port == default_port
        assert url.to_text() == source


def test_default_port_removal_preserves_other_url_components():
    for source, expected in [
        (
            "amqp://alice:secret@broker:5672/jobs/pending?limit=10#next",
            "amqp://alice:secret@broker/jobs/pending?limit=10#next",
        ),
        (
            "amqps://alice:secret@broker:5671/jobs/pending?limit=10#next",
            "amqps://alice:secret@broker/jobs/pending?limit=10#next",
        ),
    ]:
        url = URL(source)
        assert url.get_authority(with_userinfo=True) == "alice:secret@broker"
        assert url.to_text() == expected
        assert url.to_text(full_quote=True) == expected


def test_existing_default_and_nondefault_port_rendering_is_unchanged():
    for source, expected in [
        ("http://broker:80/jobs", "http://broker/jobs"),
        ("https://broker:443/jobs", "https://broker/jobs"),
        ("http://broker:5672/jobs", "http://broker:5672/jobs"),
        ("https://broker:5671/jobs", "https://broker:5671/jobs"),
    ]:
        assert URL(source).to_text() == expected
