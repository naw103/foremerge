from boltons.strutils import find_hashtags


def test_default_preserves_duplicates_and_spelling():
    assert find_hashtags("#Cat #dog #cat #Cat #DOG") == [
        "Cat", "dog", "cat", "Cat", "DOG"
    ]


def test_explicit_unique_false_preserves_duplicates():
    assert find_hashtags("#Cat #dog #cat #Cat #DOG", unique=False) == [
        "Cat", "dog", "cat", "Cat", "DOG"
    ]


def test_unique_task_example():
    assert find_hashtags("#Cat #dog #cat", unique=True) == ["Cat", "dog"]


def test_unique_preserves_first_order_and_compares_entire_tags():
    text = "#Zoo #a #ZOO #a_1 #A #a_10 #A_1 #Zoo"
    assert find_hashtags(text, unique=True) == ["Zoo", "a", "a_1", "a_10"]


def test_unicode_tags_and_fullwidth_hashmarks():
    text = "＃École #école #肯德基 ＃肯德基 #CAFÉ ＃café"
    assert find_hashtags(text) == [
        "École", "école", "肯德基", "肯德基", "CAFÉ", "café"
    ]
    assert find_hashtags(text, unique=False) == [
        "École", "école", "肯德基", "肯德基", "CAFÉ", "café"
    ]
    assert find_hashtags(text, unique=True) == ["École", "肯德基", "CAFÉ"]


def test_unique_keeps_existing_hashtag_extraction_rules():
    text = (
        "#First! http://example/#Ghost word#Hidden (#Wrapped) ##Double "
        "#first-more\t#SECOND\n＃second #Third.part"
    )
    assert find_hashtags(text) == ["First", "first", "SECOND", "second", "Third"]
    assert find_hashtags(text, unique=False) == [
        "First", "first", "SECOND", "second", "Third"
    ]
    assert find_hashtags(text, unique=True) == ["First", "SECOND", "Third"]


def test_no_hashtags_returns_empty_list_in_each_mode():
    for text in ("", "plain text", "# ＃", "http://example/#anchor"):
        assert find_hashtags(text) == []
        assert find_hashtags(text, unique=False) == []
        assert find_hashtags(text, unique=True) == []


def test_unique_is_scoped_to_each_call():
    assert find_hashtags("#Repeat #REPEAT", unique=True) == ["Repeat"]
    assert find_hashtags("#repeat #Repeat #Other", unique=True) == [
        "repeat", "Other"
    ]
    assert find_hashtags("#Repeat #REPEAT") == ["Repeat", "REPEAT"]
    assert find_hashtags("#Repeat #REPEAT", unique=True) == ["Repeat"]
