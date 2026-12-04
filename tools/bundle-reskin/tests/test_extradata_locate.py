#!/usr/bin/env python3
"""Finding a bundle's size/CRC record in `<version>_ExtraData`.

This byte edit drives every player's download: the client hands the CRC to
Unity's cached download, which refuses content that does not match. The old
locator searched the file for the bundle's current size and accepted the hit if
it was unique — which finds nothing once the served bytes drift from the record
(`common` on the mirror is 429 bytes larger than its record says), and finds the
WRONG thing whenever four bytes of some Hash128 happen to spell that size.

So the properties under test are all about refusing: right record, or nothing.

Run:  python3 tests/test_extradata_locate.py  (or python3 -m pytest tests/)
"""

import os
import struct
import sys

_HERE = os.path.dirname(os.path.abspath(__file__))
# Runs from tools/bundle-reskin/tests/ or from <repo>/scripts/tests/.
for _d in (os.path.dirname(_HERE),
           os.path.join(os.path.dirname(os.path.dirname(_HERE)), "tools", "bundle-reskin")):
    if os.path.isfile(os.path.join(_d, "extradata.py")):
        sys.path.insert(0, _d)
        break

import extradata  # noqa: E402

FAILURES = []


def check(label, ok):
    print(f"  {'ok  ' if ok else 'FAIL'} {label}")
    if not ok:
        FAILURES.append(label)


def _refused(fn):
    try:
        fn()
    except SystemExit:
        return True
    return False


def refuses(label, fn):
    try:
        fn()
    except SystemExit:
        check(label, True)
        return
    check(label, False)


NAMES = ["b%03d" % i for i in range(40)]


def build(sizes, paths_for=(), gap_before=None, filler=b"\x00" * 64):
    """A miniature _ExtraData: header, Hash128 table, then records in runs.

    `gap_before` splits the records into two runs with filler between them, the
    way real asset-path strings and reference lists break up the real file.
    """
    blob = bytearray(struct.pack("<IH", 1, len(NAMES)))
    for i in range(len(NAMES)):
        blob += bytes([i + 1]) * 16
    for i, name in enumerate(NAMES):
        if gap_before is not None and i == gap_before:
            blob += filler
        paths = paths_for.get(name, []) if isinstance(paths_for, dict) else []
        blob += struct.pack("<IIH", sizes.get(name, 1000 + i), 0xAABBCCDD, len(paths))
        for p in paths:
            blob += bytes([len(p)]) + p.encode()
    return bytes(blob)


def main():
    print("extradata.locate")

    # Distinct, unlikely sizes so each anchor is unambiguous.
    sizes = {n: 700000 + i * 7919 for i, n in enumerate(NAMES)}
    target = NAMES[20]

    blob = build(sizes)
    off, anchors = extradata.locate(blob, NAMES, target, sizes)
    check("finds the record whose size is the target's",
          extradata.read(blob, off)[0] == sizes[target])
    check("names the anchors it used", len(anchors) >= 2)

    # The whole point: a target whose served bytes have drifted is still found,
    # because the record is located by index and not by its own size.
    drifted = dict(sizes)
    drifted[target] = sizes[target] + 429
    off2, _ = extradata.locate(blob, NAMES, target, drifted)
    check("still found when the served size has drifted", off2 == off)

    # ...but not when the drift is too big to be drift. That guard is what
    # catches a base derived from the wrong run.
    wild = dict(sizes)
    wild[target] = sizes[target] * 5
    refuses("refuses when the record disagrees wildly with the served size",
            lambda: extradata.locate(blob, NAMES, target, wild))

    # A run break between the anchors and the target must not be papered over:
    # the far side of a gap votes for a base that is off by the gap's length.
    split = build(sizes, gap_before=18)
    off3, _ = extradata.locate(split, NAMES, target, sizes)
    check("picks the run the target is actually in",
          extradata.read(split, off3)[0] == sizes[target])

    # Anchors only on the wrong side of the break, and nothing to check the
    # answer against: the base is off by the gap, and the bytes it lands on look
    # like a record because almost anything does.
    only_far = {n: v for n, v in sizes.items() if NAMES.index(n) < 18}
    refuses("refuses when every anchor is in another run",
            lambda: extradata.locate(split, NAMES, target, only_far))
    check("...and the served size rejects that base rather than trusting it",
          _refused(lambda: extradata.locate(
              split, NAMES, target, dict(only_far, **{target: sizes[target]}))))

    # The real `common` shape: its neighbours on one side are absent from the
    # mirror, so every usable anchor is below it. One-sided is fine as long as
    # the target's own served size agrees with what the record says.
    one_sided = {n: v for n, v in sizes.items()
                 if NAMES.index(n) < 20 or n == target}
    check("one-sided anchors are enough when the served size agrees",
          extradata.locate(blob, NAMES, target, one_sided)[0] == off)

    refuses("refuses with a single anchor",
            lambda: extradata.locate(blob, NAMES, target, {NAMES[19]: sizes[NAMES[19]]}))
    refuses("refuses with no anchors at all",
            lambda: extradata.locate(blob, NAMES, target, {}))

    # An anchor whose size is ambiguous is no anchor: two bundles sharing a size
    # cannot pin an offset, and the old locator's "exactly once" rule is the one
    # piece of it worth keeping.
    dupes = dict(sizes)
    dupes[NAMES[19]] = dupes[NAMES[21]]
    ambiguous = build(dupes)
    refuses("an ambiguous size is not used as an anchor",
            lambda: extradata.locate(
                ambiguous, NAMES, target,
                {NAMES[19]: dupes[NAMES[19]], NAMES[21]: dupes[NAMES[21]]}))

    # Path lists are how a real record is recognised; garbage where one should be
    # means the base is wrong.
    # A record with a path list is what a real one looks like, and its own
    # record is where the check happens. Its presence lengthens that record, so
    # the anchors that still pin it are the ones BEFORE it.
    with_paths = build(sizes, paths_for={target: ["Assets/BGS/Scenes/common.unity"]})
    below = {n: v for n, v in sizes.items() if NAMES.index(n) <= 20}
    off4, _ = extradata.locate(with_paths, NAMES, target, below)
    check("accepts a record followed by a real path list",
          extradata.read(with_paths, off4)[2] == 1)

    corrupt = bytearray(with_paths)
    struct.pack_into("<H", corrupt, off4 + 8, 9999)  # implausible path count
    refuses("refuses a record whose path list does not parse",
            lambda: extradata.locate(bytes(corrupt), NAMES, target,
                                     {n: v for n, v in below.items() if n != target}))

    check("unknown bundle raises rather than returning something",
          _raises_keyerror(blob, sizes))

    # The write is eight bytes and nothing else, in place.
    patched = extradata.write(blob, off, 123456)
    check("write keeps the file length", len(patched) == len(blob))
    check("write sets size and zeroes the CRC",
          extradata.read(patched, off) == (123456, 0, 0))
    check("write touches nothing outside the record",
          patched[:off] == blob[:off] and patched[off + 8:] == blob[off + 8:])

    # Identity locator: the scene bundles have too few anchors, so a record is
    # accepted only if its own path list names the scene.
    scene = NAMES[3]
    level = "Assets/Export/Resources/Scene_X/Scene_X_Level.prefab"
    blob = build({scene: 424242}, paths_for={scene: [level]})
    off = extradata.locate_by_identity(blob, scene, 424242, "Scene_X_Level")
    check("identity finds the record that names the scene",
          extradata.read(blob, off)[0] == 424242)
    refuses("identity refuses a size whose record names something else",
            lambda: extradata.locate_by_identity(blob, scene, 424242, "Other_Level"))
    twin = build({scene: 424242, NAMES[5]: 424242},
                 paths_for={scene: [level], NAMES[5]: [level]})
    refuses("identity refuses two records that both qualify",
            lambda: extradata.locate_by_identity(twin, scene, 424242, "Scene_X_Level"))

    print()
    if FAILURES:
        print(f"FAILED — {len(FAILURES)} check(s): {', '.join(FAILURES)}")
        return 1
    print("passed — 0 failure(s)")
    return 0


def _raises_keyerror(blob, sizes):
    try:
        extradata.locate(blob, NAMES, "not_a_bundle", sizes)
    except KeyError:
        return True
    except SystemExit:
        return False
    return False


def test_locate_checks():
    """pytest entry point: every check above must pass."""
    del FAILURES[:]
    assert main() == 0, FAILURES


if __name__ == "__main__":
    sys.exit(main())
