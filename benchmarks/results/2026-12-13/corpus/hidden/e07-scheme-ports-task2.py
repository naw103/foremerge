import pytest

from boltons.urlutils import SCHEME_PORT_MAP, URL


def test_coap_schemes_are_builtin_and_map_is_alphabetical():
    assert SCHEME_PORT_MAP["coap"] == 5683
    assert SCHEME_PORT_MAP["coaps"] == 5684
    keys = list(SCHEME_PORT_MAP)
    assert keys == sorted(keys)


@pytest.mark.parametrize(
    "scheme, port",
    [("coap", 5683), ("coaps", 5684)],
)
def test_explicit_default_port_is_omitted_when_rendering(scheme, port):
    url = URL(f"{scheme}://sensor:{port}/temp")

    assert url.default_port == port
    assert url.port == port
    assert url.uses_netloc is True
    assert url.get_authority() == "sensor"
    assert url.to_text() == f"{scheme}://sensor/temp"
    assert url.to_text(full_quote=True) == f"{scheme}://sensor/temp"
    # Rendering must not erase the explicitly parsed port.
    assert url.port == port


@pytest.mark.parametrize(
    "scheme, other_scheme_port",
    [("coap", 5684), ("coaps", 5683)],
)
def test_nondefault_ports_are_preserved(scheme, other_scheme_port):
    for port in (other_scheme_port, 7777):
        text = f"{scheme}://sensor:{port}/temp"
        url = URL(text)

        assert url.port == port
        assert url.get_authority() == f"sensor:{port}"
        assert url.to_text() == text
        assert url.to_text(full_quote=True) == text


@pytest.mark.parametrize(
    "scheme, default_port",
    [("coap", 5683), ("coaps", 5684)],
)
def test_implicit_default_does_not_add_a_port(scheme, default_port):
    text = f"{scheme}://sensor/temp"
    url = URL(text)

    assert url.default_port == default_port
    assert url.port is None
    assert url.uses_netloc is True
    assert url.to_text() == text


@pytest.mark.parametrize(
    "text, expected",
    [
        (
            "coap://[::1]:5683/temp?unit=c#reading",
            "coap://[::1]/temp?unit=c#reading",
        ),
        (
            "coaps://reader:secret@sensor:5684/temp?unit=c#reading",
            "coaps://reader:secret@sensor/temp?unit=c#reading",
        ),
    ],
)
def test_default_port_removal_preserves_other_url_components(text, expected):
    url = URL(text)

    assert url.to_text() == expected
    assert url.to_text(full_quote=True) == expected
