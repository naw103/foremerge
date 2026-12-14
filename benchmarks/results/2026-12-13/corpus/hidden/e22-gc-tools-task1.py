import pytest

from boltons import gcutils


def assert_same_instances(result, expected):
    assert isinstance(result, list)
    assert len(result) == len(expected)
    assert {id(obj) for obj in result} == {id(obj) for obj in expected}


@pytest.mark.parametrize("include_subtypes", [True, False])
def test_omitted_where_and_explicit_none_preserve_results(include_subtypes):
    class Task:
        pass

    tasks = [Task(), Task(), Task()]

    assert_same_instances(gcutils.get_all(Task, include_subtypes), tasks)
    assert_same_instances(
        gcutils.get_all(Task, include_subtypes, where=None), tasks
    )


def test_where_filters_instances_and_is_called_on_each_instance():
    class Task:
        def __init__(self, done):
            self.done = done

    tasks = [Task(False), Task(True), Task(False), Task(True)]
    seen = []

    def where(task):
        # Referrers of Task include things other than its instances.
        assert isinstance(task, Task)
        seen.append(task)
        return task.done

    result = gcutils.get_all(Task, where=where)

    assert_same_instances(result, [tasks[1], tasks[3]])
    assert_same_instances(seen, tasks)


def test_predicate_results_are_tested_for_truthiness():
    class Task:
        def __init__(self, verdict):
            self.verdict = verdict

    tasks = [
        Task([]),
        Task([0]),
        Task(0),
        Task(-2),
        Task(""),
        Task("done"),
        Task(None),
    ]

    result = gcutils.get_all(Task, where=lambda task: task.verdict)

    assert_same_instances(result, [tasks[1], tasks[3], tasks[5]])


def test_falsey_callable_is_still_used_as_a_predicate():
    class Task:
        def __init__(self, done):
            self.done = done

    class Predicate:
        def __bool__(self):
            return False

        def __call__(self, task):
            return task.done

    tasks = [Task(False), Task(True)]

    assert_same_instances(
        gcutils.get_all(Task, where=Predicate()), [tasks[1]]
    )


@pytest.mark.parametrize("where", [False, 0, 1, "", "done", [], {}, object()])
def test_noncallable_where_raises_even_when_no_instances_exist(where):
    class Task:
        pass

    with pytest.raises(TypeError):
        gcutils.get_all(Task, where=where)


@pytest.mark.parametrize("include_subtypes", [True, False])
def test_where_combines_with_builtin_type_and_subtype_selection(include_subtypes):
    class TaskList(list):
        pass

    plain = []
    subtype = TaskList()
    # Keep both objects GC-tracked and alive throughout the search.
    plain.append(plain)
    subtype.append(subtype)

    target_ids = {id(plain), id(subtype)}
    seen_target_ids = []

    def where(value):
        if include_subtypes:
            assert isinstance(value, list)
        else:
            assert type(value) is list
        if id(value) in target_ids:
            seen_target_ids.append(id(value))
            return True
        return False

    result = gcutils.get_all(
        list, include_subtypes=include_subtypes, where=where
    )

    expected = [plain, subtype] if include_subtypes else [plain]
    assert_same_instances(result, expected)
    assert len(seen_target_ids) == len(expected)
    assert set(seen_target_ids) == {id(obj) for obj in expected}


def test_predicate_can_reject_all_instances():
    class Task:
        pass

    tasks = [Task(), Task()]
    seen = []

    def reject(task):
        seen.append(task)
        return False

    assert gcutils.get_all(Task, where=reject) == []
    assert_same_instances(seen, tasks)


def test_predicate_is_not_called_when_no_instances_are_found():
    class Task:
        pass

    def unexpected_call(value):
        pytest.fail("where was called despite there being no Task instances")

    assert gcutils.get_all(Task, where=unexpected_call) == []
