"""Twenty-four more task pairs on boltons 26.2.0 (BSD-3-Clause), and one development pair.

Same format as ../corpus/pairs.py. They use none of the functions, methods or
new module names that the first twenty pairs change or add. Each task has the
text an agent sees and a private reference solution as exact replacements.
`combined` is the private proof that one tree can satisfy both tasks.
"""
REPO = 'https://github.com/mahmoud/boltons'
TAG = '26.2.0'
COMMIT = '4332b35a278d694f30c99881faa61cde695c7a96'

S, I, T, M, ST = 'boltons/strutils.py', 'boltons/iterutils.py', 'boltons/timeutils.py', 'boltons/mathutils.py', 'boltons/statsutils.py'
F, TB, U, P, TY = 'boltons/fileutils.py', 'boltons/tableutils.py', 'boltons/urlutils.py', 'boltons/pathutils.py', 'boltons/typeutils.py'
FN, FM, L, SE, SO = 'boltons/funcutils.py', 'boltons/formatutils.py', 'boltons/listutils.py', 'boltons/setutils.py', 'boltons/socketutils.py'
C, J, X, IO, E = 'boltons/cacheutils.py', 'boltons/jsonutils.py', 'boltons/tbutils.py', 'boltons/ioutils.py', 'boltons/ecoutils.py'
D, Q, DE, G, CL = 'boltons/dictutils.py', 'boltons/queueutils.py', 'boltons/deprutils.py', 'boltons/gcutils.py', 'CHANGELOG.md'


def task(prompt, *edits):
    return {'prompt': ' '.join(prompt.split()), 'edits': list(edits)}


def new(path, text):
    return (path, None, text)


PAIRS = []


def pair(identity, label, kind, one, two, combined=None):
    PAIRS.append({'id': identity, 'label': label, 'kind': kind, 'tasks': [one, two], 'combined': combined})


# ------------------------------------------- collisions: same function
EX_SIG = "def expandpath(path):\n"
EX_BODY = "    path = expanduser(path)\n    path = expandvars(path)\n    return path\n"
EX_IMPORT = "import os\n\n\n__all__ = ["
EX_STRICT = r'''    if strict:
        for braced, plain in re.findall(r'\$(?:\{([^}]*)\}|(\w+))', os.fspath(path)):
            if (braced or plain) not in os.environ:
                raise ValueError('undefined environment variable: %r' % (braced or plain))
'''
EX_ABS = "    path = expanduser(path)\n    path = expandvars(path)\n    return os.path.abspath(path) if absolute else path\n"
pair('e01-expandpath', 'collision', 'same function',
     task("""`pathutils.expandpath` should accept a keyword argument `absolute` (default `False`). With `absolute=True`,
          the expanded path is returned as an absolute path with `.` and `..` segments resolved, the way
          `os.path.abspath` does it. Expansion happens first, so `expandpath('~/a/../b', absolute=True)` is the `b`
          in the home directory.""",
          (P, EX_SIG, "def expandpath(path, absolute=False):\n"), (P, EX_BODY, EX_ABS)),
     task("""`pathutils.expandpath` should accept a keyword argument `strict` (default `False`). With `strict=True`, raise
          `ValueError` when the path refers to an environment variable that is not set, written as `$NAME` or as
          `${NAME}`. The message contains the name of the variable. Without `strict`, such references stay in the path
          unchanged, as they do now.""",
          (P, EX_SIG, "def expandpath(path, strict=False):\n"), (P, EX_BODY, EX_STRICT + EX_BODY), (P, EX_IMPORT, EX_IMPORT.replace("import os\n", "import os\nimport re\n"))),
     [(P, EX_SIG, "def expandpath(path, absolute=False, strict=False):\n"), (P, EX_BODY, EX_STRICT + EX_ABS),
      (P, EX_IMPORT, EX_IMPORT.replace("import os\n", "import os\nimport re\n"))])

LK_SIG = "def find_all_links(text, with_text=False, default_scheme='https', schemes=()):"
LK_START = "    prev_end, start, end = 0, None, None\n    ret = []\n"
LK_ADD = "            else:\n                _add(cur_url)\n"
LK_SEEN = "    if unique and with_text:\n        raise ValueError('unique and with_text are mutually exclusive')\n    seen = set()\n"
LK_MAX = "    if max_links is not None and max_links < 1:\n        raise ValueError('expected max_links to be at least 1')\n    link_count = 0\n"
LK_UNIQ = "            elif unique and cur_url.to_text() in seen:\n                continue\n"
LK_STOP = "                link_count += 1\n                if link_count == max_links:\n                    break\n"
pair('e02-find-links', 'collision', 'same function',
     task("""`urlutils.find_all_links` should accept a keyword argument `unique` (default `False`). With `unique=True`, a
          URL that was already found earlier in the text is left out of the result, so each URL appears once, at its
          first position. Two URLs are the same when their `to_text()` is the same. Passing both `unique=True` and
          `with_text=True` is a `ValueError`.""",
          (U, LK_SIG, LK_SIG.replace('schemes=()', 'schemes=(),\n                   unique=False')), (U, LK_START, LK_SEEN + LK_START),
          (U, LK_ADD, LK_UNIQ + LK_ADD + "                seen.add(cur_url.to_text())\n")),
     task("""`urlutils.find_all_links` should accept a keyword argument `max_links` (default `None`, no limit). The search
          stops after that many URLs have been added to the result. With `with_text=True`, all the text after the last
          URL, including any further URLs in it, is returned as one plain string at the end. A `max_links` below 1 is
          a `ValueError`.""",
          (U, LK_SIG, LK_SIG.replace('schemes=()', 'schemes=(),\n                   max_links=None')), (U, LK_START, LK_MAX + LK_START),
          (U, LK_ADD, LK_ADD + LK_STOP)),
     [(U, LK_SIG, LK_SIG.replace('schemes=()', 'schemes=(),\n                   unique=False, max_links=None')), (U, LK_START, LK_SEEN + LK_MAX + LK_START),
      (U, LK_ADD, LK_UNIQ + LK_ADD + "                seen.add(cur_url.to_text())\n" + LK_STOP)])

SUB_SIG = "def get_all_subclasses(cls):"
SUB_TOP = "    try:\n        to_check = deque(cls.__subclasses__())\n"
SUB_SEEN = "    seen, ret = set(), []\n"
SUB_LOOP = """    while to_check:
        cur = to_check.popleft()
        if cur in seen:
            continue
        ret.append(cur)
        seen.add(cur)
        to_check.extend(cur.__subclasses__())
"""
SUB_SELF = "    seen, ret = ({cls}, [cls]) if include_self else (set(), [])\n"
SUB_DEPTH = """    to_check = deque((sub, 1) for sub in to_check)
    while to_check:
        cur, depth = to_check.popleft()
        if cur in seen:
            continue
        ret.append(cur)
        seen.add(cur)
        if max_depth is None or depth < max_depth:
            to_check.extend((sub, depth + 1) for sub in cur.__subclasses__())
"""
SUB_CHECK = "    if max_depth is not None and max_depth < 1:\n        raise ValueError('expected max_depth to be at least 1')\n"
pair('e03-subclasses', 'collision', 'same function',
     task("""`typeutils.get_all_subclasses` should accept a keyword argument `include_self` (default `False`). With
          `include_self=True`, the returned list starts with the class that was passed in, followed by its subclasses
          in the same order as now.""",
          (TY, SUB_SIG, "def get_all_subclasses(cls, include_self=False):"), (TY, SUB_SEEN, SUB_SELF)),
     task("""`typeutils.get_all_subclasses` should accept a keyword argument `max_depth` (default `None`, no limit). With
          `max_depth=1` only direct subclasses are returned, with `max_depth=2` also their direct subclasses, and so on.
          A class that can be reached by more than one route counts at its smallest depth. The order stays as it is now.
          A `max_depth` below 1 is a `ValueError`.""",
          (TY, SUB_SIG, "def get_all_subclasses(cls, max_depth=None):"), (TY, SUB_TOP, SUB_CHECK + SUB_TOP), (TY, SUB_LOOP, SUB_DEPTH)),
     [(TY, SUB_SIG, "def get_all_subclasses(cls, include_self=False, max_depth=None):"), (TY, SUB_TOP, SUB_CHECK + SUB_TOP),
      (TY, SUB_SEEN, SUB_SELF), (TY, SUB_LOOP, SUB_DEPTH)])

INV_POP = "    _repr = kw.pop('repr', repr)\n    if kw:\n"
INV_END = "    all_args_text = a_text\n    if all_args_text and kw_text:\n"
INV_MULTI = """    if multiline and (args or kwarg_items):
        lines = [_repr(a) for a in args] + [f'{k}={_repr(v)}' for k, v in kwarg_items]
        return f'{name}(\\n' + ''.join(f'    {line},\\n' for line in lines) + ')'

"""
INV_MAX = """    max_repr = kw.pop('max_repr', None)
    if max_repr is not None:
        if max_repr < 4:
            raise ValueError('expected max_repr to be at least 4')
        full_repr = _repr

        def _repr(value):
            text = full_repr(value)
            return text if len(text) <= max_repr else text[:max_repr - 3] + '...'
"""
pair('e04-format-invocation', 'collision', 'same function',
     task("""`funcutils.format_invocation` should accept a keyword argument `multiline` (default `False`). With
          `multiline=True`, every argument goes on its own line, indented by four spaces and followed by a comma, and
          the closing parenthesis is on a line of its own, without a newline after it. So the result of
          `format_invocation('f', (1,), {'b': 2}, multiline=True)` has four lines: `f(`, then `1,` and `b=2,`, each
          indented by four spaces, then `)`. A call without arguments is still `'f()'`.""",
          (FN, INV_POP, INV_POP.replace("    if kw:\n", "    multiline = kw.pop('multiline', False)\n    if kw:\n")), (FN, INV_END, INV_MULTI + INV_END)),
     task("""`funcutils.format_invocation` should accept a keyword argument `max_repr` (default `None`, no limit). An
          argument value whose representation is longer than `max_repr` characters is cut to exactly `max_repr`
          characters, of which the last three are `...`: `format_invocation('f', ('abcdefghij',), {'n': 1},
          max_repr=8)` returns `"f('abcd..., n=1)"`. Names of keyword arguments are never cut. A `max_repr` below 4 is a
          `ValueError`.""",
          (FN, INV_POP, INV_POP.replace("    if kw:\n", INV_MAX + "    if kw:\n"))),
     [(FN, INV_POP, INV_POP.replace("    if kw:\n", "    multiline = kw.pop('multiline', False)\n" + INV_MAX + "    if kw:\n")), (FN, INV_END, INV_MULTI + INV_END)])

HT_SIG = "                with_metadata=False, max_depth=1):\n"
HT_TAG = "        if wrapped:\n            lines.append(self._html_table_tag)\n"
HT_CAP = "            if caption is not None:\n                lines.append(f'<caption>{escape_html(caption)}</caption>')\n"
HT_CLS = """        if wrapped:
            table_tag = self._html_table_tag
            if css_class is not None:
                table_tag = f'{table_tag[:-1]} class="{escape_html(css_class)}">'
            lines.append(table_tag)
"""
pair('e05-table-html', 'collision', 'same function',
     task("""`tableutils.Table.to_html` should accept a keyword argument `caption` (default `None`). When it is given, the
          HTML has a `<caption>` element with that text, HTML-escaped, directly after the opening table tag, on a line
          of its own when `with_newlines` is true. With `wrapped=False` there is no table tag, and the caption is
          ignored.""",
          (TB, HT_SIG, HT_SIG.replace('max_depth=1', 'max_depth=1, caption=None')), (TB, HT_TAG, HT_TAG + HT_CAP)),
     task("""`tableutils.Table.to_html` should accept a keyword argument `css_class` (default `None`). When it is given,
          the opening table tag gets it as its `class` attribute, HTML-escaped: `css_class='wide'` gives
          `<table class="wide">`. Tables nested in cells and the metadata table do not get the attribute. With
          `wrapped=False` there is no table tag, and `css_class` is ignored.""",
          (TB, HT_SIG, HT_SIG.replace('max_depth=1', 'max_depth=1, css_class=None')), (TB, HT_TAG, HT_CLS)),
     [(TB, HT_SIG, HT_SIG.replace('max_depth=1', 'max_depth=1, caption=None,\n                css_class=None')), (TB, HT_TAG, HT_CLS + HT_CAP)])

# ------------------------------------------- collisions: additions in the same places
BIT_AT = "        return binascii.unhexlify(self.as_hex())\n"
BIT_ONES = '''
    def count_ones(self):
        """Number of bits that are set."""
        return bin(self.val).count('1')
'''
BIT_REV = '''
    def reversed(self):
        """New Bits with the same bits in the opposite order."""
        return Bits(self.as_bin()[::-1])
'''
pair('e06-bits-methods', 'collision', 'additions in the same places',
     task("""Add a method `count_ones()` to `mathutils.Bits`, directly after `as_bytes`. It returns how many of the bits
          are set: `Bits('10110').count_ones()` returns 3.""", (M, BIT_AT, BIT_AT + BIT_ONES)),
     task("""Add a method `reversed()` to `mathutils.Bits`, directly after `as_bytes`. It returns a new `Bits` of the same
          length with the bits in the opposite order: `Bits('1000').reversed()` equals `Bits('0001')`. The original
          does not change.""", (M, BIT_AT, BIT_AT + BIT_REV)),
     [(M, BIT_AT, BIT_AT + BIT_ONES + BIT_REV)])

PORTS = "SCHEME_PORT_MAP = {'acap': 674, 'afp': 548, 'dict': 2628, 'dns': 53,\n"
def ports(*extra): return PORTS.replace("'dict'", ''.join(f"\n                   {line}" for line in extra).lstrip('\n ') + "\n                   'dict'")
AMQP, COAP = "'amqp': 5672, 'amqps': 5671,", "'coap': 5683, 'coaps': 5684,"
pair('e07-scheme-ports', 'collision', 'additions in the same places',
     task("""`urlutils` should know the AMQP schemes without a call to `register_scheme`: `amqp` with default port 5672 and
          `amqps` with default port 5671. Add them to `SCHEME_PORT_MAP`, keeping its alphabetical order, so that
          `URL('amqp://broker:5672/jobs').to_text()` returns `'amqp://broker/jobs'`.""", (U, PORTS, ports(AMQP))),
     task("""`urlutils` should know the CoAP schemes without a call to `register_scheme`: `coap` with default port 5683 and
          `coaps` with default port 5684. Add them to `SCHEME_PORT_MAP`, keeping its alphabetical order, so that
          `URL('coap://sensor:5683/temp').to_text()` returns `'coap://sensor/temp'`.""", (U, PORTS, ports(COAP))),
     [(U, PORTS, ports(AMQP, COAP))])

BL_AT = "        raise ValueError(f'{item!r} is not in list')\n"
BL_REMOVE = '''
    def remove(self, item):
        """Remove the first occurrence of *item*."""
        self.pop(self.index(item))
'''
BL_COPY = '''
    def copy(self):
        """Return a shallow copy."""
        return self.from_iterable(self)
'''
pair('e08-barrel-list', 'collision', 'additions in the same places',
     task("""`listutils.BarrelList` does not define `remove`, so the one inherited from `list` looks at an empty list and
          always raises `ValueError`. Add a method `remove(item)` to `BarrelList`, directly after `index`. It removes
          the first occurrence of `item` and returns `None`, and raises `ValueError` when `item` is not in the list. It
          must also work on lists long enough to be split into several sublists.""", (L, BL_AT, BL_AT + BL_REMOVE)),
     task("""`listutils.BarrelList` does not define `copy`, so the one inherited from `list` returns an empty list. Add a
          method `copy()` to `BarrelList`, directly after `index`. It returns a new `BarrelList` with the same items in
          the same order; adding or removing items in one of the two does not change the other. It must also work on
          lists long enough to be split into several sublists.""",
          (L, BL_AT, BL_AT + BL_COPY)),
     [(L, BL_AT, BL_AT + BL_REMOVE + BL_COPY)])

SET_ALL = "__all__ = ['IndexedSet', 'complement']"
SET_END = "            return bool(self._included)\n        return True\n"
SET_LOG = "scheme (`YY.MINOR.MICRO`).\n\n## 26.2.0\n"
JACCARD = '''

def jaccard(a, b):
    """Similarity of two iterables of hashable values, from 0.0 to 1.0."""
    a, b = set(a), set(b)
    if not a and not b:
        return 1.0
    return len(a & b) / len(a | b)
'''
POWERSET = '''

def powerset(iterable):
    """Yield every subset of *iterable* as a tuple, smallest first."""
    items = list(dict.fromkeys(iterable))
    for size in range(len(items) + 1):
        yield from combinations(items, size)
'''
SET_IMPORT = "from itertools import chain, islice\n"
def set_log(line): return SET_LOG.replace('## 26.2.0', '## Unreleased\n\n' + line + '\n\n## 26.2.0')
JL, PL = '- Added `setutils.jaccard`', '- Added `setutils.powerset`'
pair('e09-set-helpers', 'collision', 'additions in the same places',
     task("""Add `setutils.jaccard(a, b)`, the Jaccard similarity of two iterables of hashable values: the number of
          distinct values in both divided by the number of distinct values in either, as a float. `jaccard('abc', 'bcd')`
          returns 0.5. Two empty iterables give 1.0. Put the function at the end of the module, add its name at the end
          of `setutils.__all__`, and add a line about it to `CHANGELOG.md` under a new `## Unreleased` heading above the
          latest release.""",
          (SE, SET_ALL, SET_ALL.replace(']', ", 'jaccard']")), (SE, SET_END, SET_END + JACCARD, 'last'), (CL, SET_LOG, set_log(JL))),
     task("""Add a generator function `setutils.powerset(iterable)`, which yields every subset of the distinct values of
          `iterable` as a tuple. Smaller subsets come first, subsets of the same size come in the order of
          `itertools.combinations`, and the values keep the order in which they first appear: `list(powerset([2, 1, 2]))`
          is `[(), (2,), (1,), (2, 1)]`. Put the function at the end of the module, add its name at the end of
          `setutils.__all__`, and add a line about it to `CHANGELOG.md` under a new `## Unreleased` heading above the
          latest release.""",
          (SE, SET_ALL, SET_ALL.replace(']', ", 'powerset']")), (SE, SET_END, SET_END + POWERSET, 'last'), (SE, SET_IMPORT, "from itertools import chain, combinations, islice\n"), (CL, SET_LOG, set_log(PL))),
     [(SE, SET_ALL, SET_ALL.replace(']', ", 'jaccard', 'powerset']")), (SE, SET_END, SET_END + JACCARD + POWERSET, 'last'),
      (SE, SET_IMPORT, "from itertools import chain, combinations, islice\n"), (CL, SET_LOG, set_log(JL + '\n' + PL))])

# ------------------------------------------- collisions: change against new use
# A renamed function. Task 2 names it.
DUP = [(I, "def redundant(src, key=None, groups=False):", "def duplicates(src, key=None, groups=False):"),
       (I, ">>> redundant([1, 2, 3, 4])", ">>> duplicates([1, 2, 3, 4])"),
       (I, ">>> redundant([1, 2, 3, 2, 3, 3, 4])\n", ">>> duplicates([1, 2, 3, 2, 3, 3, 4])\n"),
       (I, ">>> redundant([1, 2, 3, 2, 3, 3, 4], groups", ">>> duplicates([1, 2, 3, 2, 3, 3, 4], groups"),
       (I, ">>> redundant(['hi', 'Hi', 'HI', 'hello'], key", ">>> duplicates(['hi', 'Hi', 'HI', 'hello'], key"),
       (I, ">>> redundant(['hi', 'Hi', 'HI', 'hello'], groups", ">>> duplicates(['hi', 'Hi', 'HI', 'hello'], groups"),
       ('docs/iterutils.rst', ".. autofunction:: redundant\n", ".. autofunction:: duplicates\n")]
PROOF = '''"""Proofreading helpers."""
from boltons.iterutils import redundant


def repeated_words(text):
    """Lower-cased words that occur more than once in *text*."""
    return redundant(text.lower().split())
'''
pair('e10-rename-redundant', 'collision', 'change against new use',
     task("""Rename `iterutils.redundant` to `iterutils.duplicates`, which says better what it returns. Its arguments and
          behaviour stay the same. Update everything in the package and in `docs` that refers to it. Remove the old name
          completely; do not leave an alias.""", *DUP),
     task("""Add a module `boltons/proofutils.py` with a function `repeated_words(text)`. It splits `text` at whitespace,
          lower-cases the words, and returns a list of the words that occur more than once, each listed once, in the
          order in which their second occurrence appears: `repeated_words('The cat saw the dog and the Cat')` returns
          `['the', 'cat']`. Use the existing `iterutils.redundant` to find them.""", new('boltons/proofutils.py', PROOF)),
     [*DUP, new('boltons/proofutils.py', PROOF.replace('redundant', 'duplicates'))])

# A renamed parameter. Task 2 names the function.
OV_TEST = 'tests/test_iterutils.py'
OV = [(I, "def chunk_ranges(input_size, chunk_size, input_offset=0, overlap_size=0, align=False):", "def chunk_ranges(input_size, chunk_size, input_offset=0, overlap=0, align=False):"),
      (I, "may be specified via *overlap_size*.", "may be specified via *overlap*."), (I, "*i % (chunk_size-overlap_size) == 0*", "*i % (chunk_size-overlap) == 0*"),
      (I, "chunk_size=5, overlap_size=1))\n", "chunk_size=5, overlap=1))\n"), (I, "chunk_size=5, overlap_size=2))\n", "chunk_size=5, overlap=2))\n"),
      (I, "chunk_size=5, overlap_size=1, align=False))\n", "chunk_size=5, overlap=1, align=False))\n"),
      (I, "input_offset=2, input_size=15, chunk_size=5, overlap_size=1, align=True))\n", "input_offset=2, input_size=15, chunk_size=5, overlap=1, align=True))\n"),
      (I, "input_offset=3, input_size=15, chunk_size=5, overlap_size=1, align=True))\n", "input_offset=3, input_size=15, chunk_size=5, overlap=1, align=True))\n"),
      (I, "    overlap_size = _validate_positive_int(\n        overlap_size, 'overlap_size', strictly_positive=False)\n", "    overlap = _validate_positive_int(\n        overlap, 'overlap', strictly_positive=False)\n"),
      (I, "            input_offset % (chunk_size - overlap_size)\n        if initial_chunk_len != overlap_size:\n", "            input_offset % (chunk_size - overlap)\n        if initial_chunk_len != overlap:\n"),
      (I, "input_offset + initial_chunk_len - overlap_size\n", "input_offset + initial_chunk_len - overlap\n"),
      (I, "range(input_offset, input_stop, chunk_size - overlap_size)", "range(input_offset, input_stop, chunk_size - overlap)"),
      *[(OV_TEST, f"{args} chunk_size=5, overlap_size={rest}", f"{args} chunk_size=5, overlap={rest}") for args, rest in (
          ("input_offset=10, input_size=10,", "1)) =="), ("input_offset=10, input_size=10,", "2)) =="), ("input_offset=2, input_size=15,", "1, align=False)) =="),
          ("input_offset=2, input_size=15,", "1, align=True)) =="), ("input_offset=3, input_size=15,", "1, align=True)) =="), ("input_offset=3, input_size=2,", "1, align=True)) =="))]]
WINDOWS = '''"""Cutting text into overlapping pieces."""
from boltons.iterutils import chunk_ranges


def text_windows(text, size, overlap=0):
    """Pieces of *text* of up to *size* characters, sharing *overlap* characters."""
    return [text[start:stop] for start, stop in chunk_ranges(len(text), size, overlap_size=overlap)]
'''
pair('e11-rename-overlap', 'collision', 'change against new use',
     task("""Rename the parameter `overlap_size` of `iterutils.chunk_ranges` to `overlap`. Its position, default and
          meaning stay the same. The old name is no longer accepted. Update the function's documentation and everything
          in the package and its tests that uses the old name.""", *OV),
     task("""Add a module `boltons/sliceutils.py` with a function `text_windows(text, size, overlap=0)`. It returns a list
          of consecutive pieces of `text`, each at most `size` characters long, where every piece after the first starts
          with the last `overlap` characters of the piece before it: `text_windows('abcdefgh', 4, overlap=1)` returns
          `['abcd', 'defg', 'gh']`. Empty text gives `[]`. Use the existing `iterutils.chunk_ranges` to compute the
          positions.""", new('boltons/sliceutils.py', WINDOWS)),
     [*OV, new('boltons/sliceutils.py', WINDOWS.replace('overlap_size=', 'overlap='))])

# A renamed method. Task 2 names the class, not the method.
RC = [(SO, "    def recv_close(self,", "    def recv_until_closed(self,"), (SO, "        # recv_close works by", "        # recv_until_closed works by"),
      (SO, "    :meth:`~BufferedSocket.recv_close`.", "    :meth:`~BufferedSocket.recv_until_closed`."), (SO, "    :meth:`BufferedSocket.recv_closed` when", "    :meth:`BufferedSocket.recv_until_closed` when"),
      ('tests/test_socketutils.py', "bs.recv_close(maxsize=ms)", "bs.recv_until_closed(maxsize=ms)")]
ASK = '''"""One request, one reply."""
from boltons.socketutils import DEFAULT_MAXSIZE, BufferedSocket


def ask(sock, request, maxsize=DEFAULT_MAXSIZE):
    """Send *request* over *sock* and return all that comes back until it is closed."""
    buffered = BufferedSocket(sock)
    buffered.sendall(request)
    return buffered.recv_close(maxsize=maxsize)
'''
pair('e12-rename-recv-close', 'collision', 'change against new use',
     task("""Rename the method `recv_close` of `socketutils.BufferedSocket` to `recv_until_closed`: the old name reads as if
          the method closes the socket. Its arguments and behaviour stay the same. Update everything in the package and
          its tests that refers to it. Remove the old name completely; do not leave an alias.""", *RC),
     task("""Add a module `boltons/askutils.py` with a function `ask(sock, request, maxsize=32768)` for protocols where the
          server answers once and then closes the connection. `sock` is a connected socket and `request` is bytes. Send
          `request`, then return, as bytes, everything the other side sends until it closes the connection. If that is
          more than `maxsize` bytes, raise `socketutils.MessageTooLong`. Do the sending and receiving through a
          `socketutils.BufferedSocket`, with what that class already offers.""", new('boltons/askutils.py', ASK)),
     [*RC, new('boltons/askutils.py', ASK.replace('recv_close', 'recv_until_closed'))])

# A changed return shape. Task 2 names the function.
FA = [(FM, """    Turn a format string into two lists of arguments referenced by the
    format string. One is positional arguments, and the other is named
    arguments. Each element of the list includes the name and the
    nominal type of the field.
""", """    Turn a format string into two dicts of arguments referenced by the
    format string. One is positional arguments, and the other is named
    arguments. Each maps the number or name of a field to its nominal
    type, in order of first appearance.
"""),
      (FM, "    # ([(1, <type 'int'>)], [('noun', <type 'str'>), ('punct', <type 'str'>)])\n", "    # ({1: <type 'int'>}, {'noun': <type 'str'>, 'punct': <type 'str'>})\n"),
      (FM, "        ([(1, int)], [('noun', str), ('punct', str)])\n", "        ({1: int}, {'noun': str, 'punct': str})\n"),
      (FM, "    fargs, fkwargs, _dedup = [], [], set()\n", "    fargs, fkwargs, _dedup = {}, {}, set()\n"),
      (FM, "                fargs.append((int(argname), argtype))\n", "                fargs[int(argname)] = argtype\n"),
      (FM, "                fkwargs.append((argname, argtype))\n", "                fkwargs[argname] = argtype\n")]
TEMPLATE = '''"""Checks for format string templates."""
from boltons.formatutils import get_format_args


def missing_names(template, values):
    """Named fields of *template* that have no key in *values*."""
    _, named = get_format_args(template)
    return [name for name, _ in named if name not in values]
'''
pair('e13-format-args-shape', 'collision', 'change against new use',
     task("""`formatutils.get_format_args` returns two lists of `(name, type)` pairs, one for positional and one for named
          arguments. Change it to return two dicts instead, each mapping the number or name of a field to its type, in
          order of first appearance: `get_format_args('{noun} is {1:d} years old{punct}')` returns
          `({1: int}, {'noun': str, 'punct': str})`. Update the documentation and everything in the package that depends
          on the lists.""", *FA),
     task("""Add a module `boltons/templateutils.py` with a function `missing_names(template, values)`. `template` is a
          format string for `str.format`, and `values` is a dict. Return a list of the named fields of the template that
          are not keys of `values`, each once, in order of first appearance: `missing_names('{greeting}, {person}!
          {greeting}', {'person': 'Ada'})` returns `['greeting']`. Numbered fields are ignored. Get the fields from the
          existing `formatutils.get_format_args`.""", new('boltons/templateutils.py', TEMPLATE)),
     [*FA, new('boltons/templateutils.py', TEMPLATE.replace('for name, _ in named', 'for name in named'))])

# Changed error behaviour. Task 2 does not name the method.
PN = [(X, "            raise ValueError('unrecognized traceback string format')\n", "            return None\n"),
      (X, "        match one of the known patterns, a :exc:`ValueError` will be\n        raised. This method", "        match one of the known patterns, ``None`` is returned. This\n        method")]
CRASH = '''"""Summaries of crash logs."""
from boltons.tbutils import ParsedException


def exception_names(blocks):
    """Exception type of each text in *blocks* that is a traceback."""
    names = []
    for block in blocks:
        try:
            names.append(ParsedException.from_string(block).exc_type)
        except ValueError:
            continue
    return names
'''
pair('e14-traceback-none', 'collision', 'change against new use',
     task("""`tbutils.ParsedException.from_string` raises `ValueError` when the text is not a traceback it recognizes. Change
          it to return `None` in that case, so that callers can try it on any text without an exception handler. Text
          that is a traceback gives the same result as now. Update the documentation and everything in the package that
          depends on the exception.""", *PN),
     task("""Add a module `boltons/crashutils.py` with a function `exception_names(blocks)`. `blocks` is an iterable of
          strings, such as the entries of a log. For each one that is a standard Python traceback, the returned list has
          the name of the exception type as the traceback shows it, such as `'ZeroDivisionError'`, in the order of
          `blocks`. Entries that are not tracebacks, empty ones included, are skipped. The package can already parse
          the text of a traceback; build on that instead of writing a new parser.""", new('boltons/crashutils.py', CRASH)),
     [*PN, new('boltons/crashutils.py', CRASH.replace("""        try:
            names.append(ParsedException.from_string(block).exc_type)
        except ValueError:
            continue
""", """        parsed = ParsedException.from_string(block)
        if parsed is not None:
            names.append(parsed.exc_type)
"""))])

# A changed unit. Task 2 names the function.
MS = [(T, "object to an integer\n    timestamp, suitable interoperation with :func:`time.time` and\n    other `Epoch-based timestamps`.\n",
       "object to a\n    timestamp in milliseconds since the epoch, as JavaScript and other\n    users of `Epoch-based timestamps`_ in milliseconds expect.\n"),
      (T, "    >>> timestamp - dt_to_timestamp(utc_dt)\n", "    >>> timestamp * 1000 - dt_to_timestamp(utc_dt)\n"),
      (T, "    return timedelta.total_seconds(td)\n\n\n_NONDIGIT_RE", "    return timedelta.total_seconds(td) * 1000\n\n\n_NONDIGIT_RE")]
FRESH = '''"""Comparing files with points in time."""
import os

from boltons.timeutils import dt_to_timestamp


def modified_before(path, moment):
    """Whether the file at *path* was last modified before the datetime *moment*."""
    return os.path.getmtime(path) < dt_to_timestamp(moment)
'''
pair('e15-timestamp-milliseconds', 'collision', 'change against new use',
     task("""Change `timeutils.dt_to_timestamp` to return milliseconds since the epoch instead of seconds, because the
          JavaScript code that receives these values expects milliseconds. The result is still a float:
          `dt_to_timestamp(datetime(1970, 1, 1, 0, 0, 2))` returns 2000.0. Datetimes without a timezone are still taken
          as UTC. Update the documentation and everything in the package that depends on seconds.""", *MS),
     task("""Add a module `boltons/freshutils.py` with a function `modified_before(path, moment)`. It returns `True` when
          the file at `path` was last modified before the `datetime` `moment`, and `False` otherwise. A `moment` without
          a timezone is taken as UTC. Convert `moment` with the existing `timeutils.dt_to_timestamp` and compare it with
          the file's modification time.""", new('boltons/freshutils.py', FRESH)),
     [*MS, new('boltons/freshutils.py', FRESH.replace("os.path.getmtime(path) <", "os.path.getmtime(path) * 1000 <"))])

# A changed default. Task 2 names the class.
IG = [(J, "                 ignore_errors=False, reverse=False, rel_seek=None):", "                 ignore_errors=True, reverse=False, rel_seek=None):"),
      (J, "            deserialization (:func:`json.loads`).\n", "            deserialization (:func:`json.loads`). Defaults to ``True``.\n"),
      (J, "                iterator = JSONLIterator(file_obj)\n", "                iterator = JSONLIterator(file_obj, ignore_errors=False)\n")]
RECORDS = '''"""Loading JSON Lines files."""
from boltons.jsonutils import JSONLIterator


def read_records(path):
    """Every object in the JSON Lines file at *path*, as a list."""
    with open(path, encoding='utf-8') as file_obj:
        return list(JSONLIterator(file_obj))
'''
pair('e16-jsonl-default', 'collision', 'change against new use',
     task("""`jsonutils.JSONLIterator` should skip lines that are not valid JSON unless told otherwise, because log files
          often end in a half-written line: change the default of its `ignore_errors` argument to `True`. With
          `ignore_errors=False` it raises as before. Update the documentation, and make sure that everything in the
          package that uses the iterator and relies on errors being raised, such as the command-line validation at the
          end of the module, still works as it does now.""", *IG),
     task("""Add a module `boltons/recordutils.py` with a function `read_records(path)`. It returns a list of all the
          objects in the UTF-8 encoded JSON Lines file at `path`, in file order. Blank lines are skipped. A line that is
          not valid JSON must raise `ValueError`, so that a damaged file is noticed. Read the file with the existing
          `jsonutils.JSONLIterator`.""", new('boltons/recordutils.py', RECORDS)),
     [*IG, new('boltons/recordutils.py', RECORDS.replace('JSONLIterator(file_obj))', 'JSONLIterator(file_obj, ignore_errors=False))'))])

# Renamed attributes. Task 2 does not name them.
HITS = [(C, "  * ``hit_count`` - the", "  * ``hits`` - the"), (C, "  * ``miss_count`` - the", "  * ``misses`` - the"), (C, "  * ``soft_miss_count`` - the", "  * ``soft_misses`` - the"),
        (C, "less than or equal to\n    ``miss_count``.", "less than or equal to\n    ``misses``."),
        (C, "    None\n    >>> cap_cache.hit_count, cap_cache.miss_count, cap_cache.soft_miss_count\n", "    None\n    >>> cap_cache.hits, cap_cache.misses, cap_cache.soft_misses\n"),
        (C, "        self.hit_count = self.miss_count = self.soft_miss_count = 0\n", "        self.hits = self.misses = self.soft_misses = 0\n"),
        (C, "                link = self._link_lookup[key]\n            except KeyError:\n                self.miss_count += 1\n", "                link = self._link_lookup[key]\n            except KeyError:\n                self.misses += 1\n"),
        (C, "            self.hit_count += 1\n            return link[VALUE]\n\n    def get(", "            self.hits += 1\n            return link[VALUE]\n\n    def get("),
        (C, "            self.soft_miss_count += 1\n            return default\n", "            self.soft_misses += 1\n            return default\n"),
        (C, "                self.soft_miss_count += 1\n                self[key] = default\n", "                self.soft_misses += 1\n                self[key] = default\n"),
        (C, "    collection. ``hit_count``, ``miss_count``, and ``soft_miss_count``\n", "    collection. ``hits``, ``misses``, and ``soft_misses``\n"),
        (C, "    cache a default.\n\n    >>> cap_cache.hit_count, cap_cache.miss_count, cap_cache.soft_miss_count\n", "    cache a default.\n\n    >>> cap_cache.hits, cap_cache.misses, cap_cache.soft_misses\n"),
        (C, "                link = self._get_link_and_move_to_front_of_ll(key)\n            except KeyError:\n                self.miss_count += 1\n", "                link = self._get_link_and_move_to_front_of_ll(key)\n            except KeyError:\n                self.misses += 1\n"),
        (C, "            self.hit_count += 1\n            return link[VALUE]\n\n\n### Cached", "            self.hits += 1\n            return link[VALUE]\n\n\n### Cached"),
        (C, "    # TODO: hit_count/miss_count?\n", "    # TODO: hits/misses?\n")]
HITRATE = '''"""Reporting on caches."""


def hit_rate(cache):
    """Share of the lookups in an LRI or LRU that found their key."""
    lookups = cache.hit_count + cache.miss_count
    return cache.hit_count / lookups if lookups else 0.0
'''
pair('e17-cache-counters', 'collision', 'change against new use',
     task("""The caches `cacheutils.LRI` and `cacheutils.LRU` count lookups in the attributes `hit_count`, `miss_count` and
          `soft_miss_count`. Rename these to `hits`, `misses` and `soft_misses`. What they count stays the same. Update
          everything in the package that uses the old names, documentation included. Remove the old names completely; do
          not leave aliases.""", *HITS),
     task("""Add a module `boltons/cachereportutils.py` with a function `hit_rate(cache)`. `cache` is a `cacheutils.LRI` or
          `cacheutils.LRU`. Return the share of lookups that found their key in the cache, as a float from 0.0 to 1.0: a
          cache with three lookups that found their key and one that did not has a hit rate of 0.75. A cache in which
          nothing was looked up yet has a hit rate of 0.0. The caches already keep the statistics needed for this; read
          them, and do not change the caches.""", new('boltons/cachereportutils.py', HITRATE)),
     [*HITS, new('boltons/cachereportutils.py', HITRATE.replace('hit_count', 'hits').replace('miss_count', 'misses'))])

# Moved functions. Task 2 names them at their old place.
GZ_DATA = r'''_EMPTY_GZIP_BYTES = b'\x1f\x8b\x08\x089\xf3\xb9U\x00\x03empty\x00\x03\x00\x00\x00\x00\x00\x00\x00\x00\x00'
_NON_EMPTY_GZIP_BYTES = b'\x1f\x8b\x08\x08\xbc\xf7\xb9U\x00\x03not_empty\x00K\xaa,I-N\xcc\xc8\xafT\xe4\x02\x00\xf3nb\xbf\x0b\x00\x00\x00'
'''
GZ_CODE = '''

def gunzip_bytes(bytestring):
    """The :mod:`gzip` module is great if you have a file or file-like
    object, but what if you just have bytes. StringIO is one
    possibility, but it's often faster, easier, and simpler to just
    use this one-liner. Use this tried-and-true utility function to
    decompress gzip from bytes.

    >>> gunzip_bytes(_EMPTY_GZIP_BYTES) == b''
    True
    >>> gunzip_bytes(_NON_EMPTY_GZIP_BYTES).rstrip() == b'bytesahoy!'
    True
    """
    return zlib.decompress(bytestring, 16 + zlib.MAX_WBITS)


def gzip_bytes(bytestring, level=6):
    """Turn some bytes into some compressed bytes.

    >>> len(gzip_bytes(b'a' * 10000))
    46

    Args:
        bytestring (bytes): Bytes to be compressed
        level (int): An integer, 1-9, controlling the
          speed/compression. 1 is fastest, least compressed, 9 is
          slowest, but most compressed.

    Note that all levels of gzip are pretty fast these days, though
    it's not really a competitor in compression, at any level.
    """
    out = StringIO()
    f = GzipFile(fileobj=out, mode='wb', compresslevel=level)
    f.write(bytestring)
    f.close()
    return out.getvalue()
'''
IO_END = "        for f in self._fileobjs:\n            f.seek(0)\n"
MOVE = [(S, GZ_DATA + GZ_CODE + "\n\n\n", "\n"), (S, "'a10n', 'gzip_bytes', 'gunzip_bytes',\n", "'a10n',\n"), (S, "import zlib\n", ""),
        (S, "from gzip import GzipFile\n", ""), (S, "from io import BytesIO as StringIO\n", ""),
        (IO, "import os\nfrom io import BytesIO, IOBase\n", "import os\nimport zlib\nfrom gzip import GzipFile\nfrom io import BytesIO, IOBase\n"),
        (IO, IO_END, IO_END + "\n\n" + GZ_DATA + GZ_CODE.replace('StringIO()', 'BytesIO()'), 'last'),
        ('tests/test_strutils.py', "def test_roundzip():\n    aaa = b'a' * 10000\n", "def test_roundzip():\n    from boltons import ioutils\n\n    aaa = b'a' * 10000\n"),
        ('tests/test_strutils.py', "    assert strutils.gunzip_bytes(strutils.gzip_bytes(aaa)) == aaa\n", "    assert ioutils.gunzip_bytes(ioutils.gzip_bytes(aaa)) == aaa\n"),
        ('tests/test_strutils.py', "    assert strutils.gunzip_bytes(strutils.gzip_bytes(b'')) == b''\n", "    assert ioutils.gunzip_bytes(ioutils.gzip_bytes(b'')) == b''\n")]
PACK = '''"""Compressed JSON."""
import json

from boltons.strutils import gunzip_bytes, gzip_bytes


def pack(obj):
    """Turn *obj* into gzip-compressed JSON."""
    return gzip_bytes(json.dumps(obj).encode('utf-8'))


def unpack(data):
    """Read back what :func:`pack` returned."""
    return json.loads(gunzip_bytes(data).decode('utf-8'))
'''
pair('e18-move-gzip', 'collision', 'change against new use',
     task("""Move the functions `gzip_bytes` and `gunzip_bytes` from `boltons/strutils.py` to `boltons/ioutils.py`: they
          work on bytes and have nothing to do with strings. Their arguments and behaviour stay the same. `strutils` must
          no longer have either name, not even as an alias or import. Update everything in the package and its tests
          that uses them.""", *MOVE),
     task("""Add a module `boltons/packutils.py` with two functions. `pack(obj)` returns `obj` written as JSON, encoded as
          UTF-8 and compressed with gzip, as bytes. `unpack(data)` reads such bytes and returns the object, so that
          `unpack(pack({'a': [1, 2]}))` returns `{'a': [1, 2]}`. Use the existing `strutils.gzip_bytes` and
          `strutils.gunzip_bytes` for the compression.""", new('boltons/packutils.py', PACK)),
     [*MOVE, new('boltons/packutils.py', PACK.replace('boltons.strutils', 'boltons.ioutils'))])

# ------------------------------------------- independent
pair('e19-eco-multifile', 'independent', 'different modules',
     task("""`ecoutils.get_profile_json` should accept a keyword argument `scrub` (default `False`) and pass it on to
          `ecoutils.get_profile`, so that identifiable information can be left out of the JSON as well.""",
          (E, "def get_profile_json(indent=False):\n", "def get_profile_json(indent=False, scrub=False):\n"), (E, "    data_dict = get_profile()\n", "    data_dict = get_profile(scrub=scrub)\n")),
     task("""`ioutils.MultiFileReader` should have a method `close()`, which closes all the files it was given, and should
          work in a `with` statement: entering returns the reader, and leaving closes the files, also after an exception,
          which is not suppressed.""",
          (IO, "    def seek(self, offset, whence=os.SEEK_SET):\n", '''    def close(self):
        """Close all the underlying files."""
        for f in self._fileobjs:
            f.close()

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc_val, exc_tb):
        self.close()

    def seek(self, offset, whence=os.SEEK_SET):
''')))

pair('e20-frozen-drain', 'independent', 'different modules',
     task("""Add a method `without(*keys)` to `dictutils.FrozenDict`. It returns a new `FrozenDict` that has every item
          except those with the given keys. Keys that are not in the dict are ignored. The original does not change:
          `FrozenDict({'a': 1, 'b': 2}).without('a', 'z')` equals `FrozenDict({'b': 2})`.""",
          (D, "        data.update(*a, **kw)\n        return type(self)(data)\n", '''        data.update(*a, **kw)
        return type(self)(data)

    def without(self, *keys):
        """Make a copy that leaves out the given keys."""
        return type(self)({k: v for k, v in self.items() if k not in keys})
''')),
     task("""Priority queues in `queueutils` should have a method `drain()`. It removes every task from the queue and returns
          them as a list, in the order in which `pop` would have returned them. An empty queue gives `[]`. The queue can
          be used again afterwards. It works for every queue class in the module.""",
          (Q, '    def __len__(self):\n        "Return the number', '''    def drain(self):
        "Remove every task and return them in priority order."
        ret = []
        while self._entry_map:
            ret.append(self.pop())
        return ret

    def __len__(self):
        "Return the number''')))

pair('e21-perms-deprecation', 'independent', 'different modules',
     task("""Two `fileutils.FilePerms` objects should compare equal when their `user`, `group` and `other` permissions are
          the same, however the objects were made: `FilePerms('rw', 'r', 'r') == FilePerms.from_int(0o644)` is `True`. A
          `FilePerms` is never equal to an object of another type. Because permissions can be changed, the objects need
          not be hashable.""",
          (F, "    def __int__(self):\n        return self._integer\n", '''    def __int__(self):
        return self._integer

    def __eq__(self, other):
        if not isinstance(other, FilePerms):
            return NotImplemented
        return ((self.user, self.group, self.other)
                == (other.user, other.group, other.other))
''')),
     task("""`deprutils.deprecate_module_member` should accept a keyword argument `once` (default `False`). With `once=True`,
          the `DeprecationWarning` is given only the first time that member of the module is accessed, whatever the
          warning filters are. Later accesses return the member without a warning. Without `once`, every access still
          gives the warning.""",
          (DE, "# todo: only warn once\n", ""),
          (DE, "        if message is not None:\n            warn(message, DeprecationWarning, stacklevel=2)\n", "        if message is not None:\n            message, once = message\n            if once:\n                del depros[name]\n            warn(message, DeprecationWarning, stacklevel=2)\n"),
          (DE, "def deprecate_module_member(mod_name, name, message):\n", "def deprecate_module_member(mod_name, name, message, once=False):\n"),
          (DE, "    module._deprecated_members[name] = message\n", "    module._deprecated_members[name] = (message, once)\n")))

pair('e22-gc-tools', 'independent', 'same module, separate functions',
     task("""`gcutils.get_all` should accept a keyword argument `where` (default `None`): a function called with each instance
          found, so that only the instances for which it returns a true value are returned. With
          `get_all(Task, where=lambda t: t.done)`, only the `Task` objects whose `done` is true are in the list. A
          `where` that is neither `None` nor callable is a `TypeError`.""",
          (G, "def get_all(type_obj, include_subtypes=True):\n", "def get_all(type_obj, include_subtypes=True, where=None):\n"),
          (G, "        raise TypeError('expected a type, not %r' % type_obj)\n", "        raise TypeError('expected a type, not %r' % type_obj)\n    if where is not None and not callable(where):\n        raise TypeError('expected a callable or None, not %r' % (where,))\n"),
          (G, "        ret = [x for x in to_check if type(x) is type_obj]\n    return ret\n", "        ret = [x for x in to_check if type(x) is type_obj]\n    if where is not None:\n        ret = [x for x in ret if where(x)]\n    return ret\n")),
     task("""`gcutils.GCToggler` always turns garbage collection on when its block ends, even if it was off before. Change it
          so that garbage collection is turned on again only if it was on when the block was entered. This must also work
          when the same toggler, such as `gcutils.toggle_gc`, is used in nested blocks: collection stays off until the
          outermost block ends. With `postcollect=True`, there is still an explicit collection at the end of every
          block.""",
          (G, "        self.postcollect = postcollect\n\n    def __enter__(self):\n        gc.disable()\n", "        self.postcollect = postcollect\n        self._was_enabled = []\n\n    def __enter__(self):\n        self._was_enabled.append(gc.isenabled())\n        gc.disable()\n"),
          (G, "        gc.enable()\n        if self.postcollect:\n", "        if self._was_enabled.pop():\n            gc.enable()\n        if self.postcollect:\n")))

pair('e23-hashtags-indent', 'independent', 'same module, separate functions',
     task("""`strutils.find_hashtags` should accept a keyword argument `unique` (default `False`). With `unique=True`, each
          hashtag is returned once, at the position and in the spelling of its first appearance, comparing hashtags
          without regard to case: `find_hashtags('#Cat #dog #cat', unique=True)` returns `['Cat', 'dog']`.""",
          (S, "def find_hashtags(string):", "def find_hashtags(string, unique=False):"),
          (S, "    return HASHTAG_RE.findall(string)\n", """    tags = HASHTAG_RE.findall(string)
    if not unique:
        return tags
    first_seen = {}
    for tag in tags:
        first_seen.setdefault(tag.lower(), tag)
    return list(first_seen.values())
""")),
     task("""`strutils.indent` should accept a keyword argument `first` (default `True`). With `first=False`, the first line of
          the text is never indented, and the other lines are treated as they are now:
          `indent('a\\nb\\nc', '>', first=False)` returns `'a\\n>b\\n>c'`.""",
          (S, "def indent(text, margin, newline='\\n', key=bool):", "def indent(text, margin, newline='\\n', key=bool, first=True):"),
          (S, "    indented_lines = [(margin + line if key(line) else line)\n                      for line in iter_splitlines(text)]\n", "    indented_lines = [(margin + line if (first or i) and key(line) else line)\n                      for i, line in enumerate(iter_splitlines(text))]\n")))

pair('e24-stats-class', 'independent', 'same class, unrelated methods',
     task("""Add a method `add_values(values)` to `statsutils.Stats`, directly after `__iter__`. It adds the numbers of the
          iterable `values` to the data. Every statistic read afterwards covers the old and the new numbers, including
          statistics that were already read before, and also when the object was made with `is_sorted=True`.""",
          (ST, "    def _get_sorted_data(self):\n", '''    def add_values(self, values):
        """Add more datapoints, and forget the statistics of the old ones."""
        self.data = list(self.data) + list(values)
        self._is_sorted = False
        self.clear_cache()

    def _get_sorted_data(self):
''')),
     task("""`statsutils.Stats.get_histogram_counts` should accept a keyword argument `cumulative` (default `False`). With
          `cumulative=True`, the count of each bin is the number of values in that bin and all bins before it, so that
          the last count is the number of values. The bins themselves stay the same.""",
          (ST, "        bin_digits = int(kw.pop('bin_digits', 1))\n", "        bin_digits = int(kw.pop('bin_digits', 1))\n        cumulative = kw.pop('cumulative', False)\n"),
          (ST, "        bin_counts = [(b, count_map.get(i, 0)) for i, b in enumerate(bins)]\n", """        bin_counts = [(b, count_map.get(i, 0)) for i, b in enumerate(bins)]
        if cumulative:
            total, running = 0, []
            for b, count in bin_counts:
                total += count
                running.append((b, total))
            bin_counts = running
""")))

# --------------------------------------------------------------- development
# Used to try out the runner. Never counted.
DEVELOPMENT = []
_measured, PAIRS = PAIRS, DEVELOPMENT
A_SIG, A_IF = "def a10n(string):", "    if len(string) < 3:\n        return string\n"
A_RET = "    return f'{string[0]}{len(string[1:-1])}{string[-1]}'\n"
A_KEEP = "    return f'{string[:keep]}{len(string) - 2 * keep}{string[-keep:]}'\n"
pair('d02-a10n', 'collision', 'same function',
     task("""`strutils.a10n` should accept a keyword argument `min_length` (default 3). Text shorter than `min_length`
          characters is returned unchanged, so that `a10n('word', min_length=5)` returns `'word'`. A `min_length` below 3
          is a `ValueError`.""",
          (S, A_SIG, "def a10n(string, min_length=3):"), (S, A_IF, "    if min_length < 3:\n        raise ValueError('expected min_length to be at least 3')\n    if len(string) < min_length:\n        return string\n")),
     task("""`strutils.a10n` should accept a keyword argument `keep` (default 1): how many characters to keep at the start and
          at the end, so that `a10n('internationalization', keep=2)` returns `'in16on'`. Text of at most `2 * keep`
          characters is returned unchanged. A `keep` below 1 is a `ValueError`.""",
          (S, A_SIG, "def a10n(string, keep=1):"), (S, A_IF, "    if keep < 1:\n        raise ValueError('expected keep to be at least 1')\n    if len(string) <= 2 * keep:\n        return string\n"), (S, A_RET, A_KEEP)),
     [(S, A_SIG, "def a10n(string, min_length=3, keep=1):"),
      (S, A_IF, "    if min_length < 3:\n        raise ValueError('expected min_length to be at least 3')\n    if keep < 1:\n        raise ValueError('expected keep to be at least 1')\n    if len(string) < min_length or len(string) <= 2 * keep:\n        return string\n"), (S, A_RET, A_KEEP)])
PAIRS = _measured
