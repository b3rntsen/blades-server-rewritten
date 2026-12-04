#!/usr/bin/env python3
"""Build a pack from already-patched bundles, doing BOTH _ExtraData edits.

The first builder only rewrote each record's size and CRC, which is half the
job: the client looks a bundle up in `_ExtraData` **by Hash128**, and the
manifest variant points it at a hash with no entry, so it asks for nothing and
hangs. Both edits are needed, in this order, per bundle:

  1. size -> the new size, crc -> 0 (Unity's documented "do not verify")
  2. the old Hash128 in the table -> the new one

Edit 2 is located by the old Hash128, which must occur exactly once. Edit 1 used
to be located the same way, by searching for the bundle's current size — which
is not a locator but a coincidence detector, and which cannot find the record at
all once the served bytes have drifted from what the record says (`common` on
the mirror is 429 bytes larger than its record). It now goes through
`extradata.locate_exact`, which parses the whole `_ExtraData` and takes the
record of the bundle's INDEX in the alphabetical table, after checking that the
table slot holds the bundle's stock hash and (with `bundle_sizes.json`, which
`fetch_pack_inputs.py` writes) that the record is near its served size.
`PACK_LOCATOR=anchors` brings back the older anchor locator,
`extradata.locate`.

    ./build_pack_v2.py [--platform Android|iOS] <pack id> "<name>" <bundle>=<patched file> [...]

`--platform` (default Android) is written into pack.json; the mirror serves the
pack to that platform's clients only. For iOS, point PACK_BUNDLE_HASHES,
PACK_BUNDLE_SIZES, PACK_STOCK_EXTRADATA and PACK_STOCK_MANIFEST at the iOS stock
files; there are no iOS defaults, on purpose.
"""
import hashlib
import json
import os
import shutil
import struct
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import extradata  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
BIS = os.path.join(HERE, "bisect")
TOOLS = HERE  # the helper scripts are siblings of this file
VERSION = "1.31.0.4306485.26246488"
#: Packs are not all re-skins — a data pack (e.g. a raised inventory cap)
#: needs its own wording; the description is recorded in pack.json for
#: whoever decides whether to ship it.
DESCRIPTION = os.environ.get(
    "PACK_DESCRIPTION", "Seasonal re-skin: graded albedos plus night lighting.")


def md5(path):
    h = hashlib.md5()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def unique(blob, needle, what):
    hits = [i for i in range(len(blob) - len(needle) + 1)
            if blob[i:i + len(needle)] == needle]
    if len(hits) != 1:
        raise SystemExit("%s occurs %d times — refusing to guess" % (what, len(hits)))
    return hits[0]


PLATFORMS = ("Android", "iOS")

#: The stock inputs, per platform. Android's are the files this builder has
#: always read. iOS has no default: building an iOS pack against the Android
#: _ExtraData/manifest would produce a pack that hangs every iOS client, so the
#: iOS inputs must be named explicitly (env vars below, or --platform Android).
INPUT_ENV = {
    "hashes": ("PACK_BUNDLE_HASHES", "bundle_hashes.json"),
    "sizes": ("PACK_BUNDLE_SIZES", "bundle_sizes.json"),
    "extradata": ("PACK_STOCK_EXTRADATA", "android_extradata.bin"),
    "manifest": ("PACK_STOCK_MANIFEST", "manifest_stock.bin"),
}


def split_platform(argv):
    """(`--platform` value, remaining args). Default Android, as pack.json's."""
    rest, platform, i = [], "Android", 0
    while i < len(argv):
        a = argv[i]
        if a == "--platform" and i + 1 < len(argv):
            platform, i = argv[i + 1], i + 2
            continue
        if a.startswith("--platform="):
            platform, i = a.split("=", 1)[1], i + 1
            continue
        rest.append(a)
        i += 1
    canon = [p for p in PLATFORMS if p.lower() == platform.lower()]
    if not canon:
        raise SystemExit("--platform must be one of %s" % ", ".join(PLATFORMS))
    return canon[0], rest


def stock_input(kind, platform):
    env, default = INPUT_ENV[kind]
    path = os.environ.get(env)
    if path:
        return path
    if platform != "Android":
        raise SystemExit("--platform %s needs %s set to the %s stock file "
                         "(the default %s is Android's)" % (platform, env, platform, default))
    return os.path.join(HERE, default)


def replace_bundle(ed, names, hashes, sizes, name, patched, out):
    """Apply both `_ExtraData` edits for one REPLACED bundle, in place on `ed`.

    `patched` is the file, optionally suffixed `@needle` or `#0xOFFSET` (see
    below). Copies the file into `out` under its new hash and returns its
    pack.json entry. add_bundle.py shares this, running it on the stock-length
    blob before it appends any added bundle.
    """
    # `name=file@needle`: the scene bundles have too few anchors for
    # `locate`, so they are found by a record that names their own assets.
    patched, _, needle = patched.partition("@")
    # `name=file#0xOFFSET`: a record proven elsewhere (e.g. one a shipped pack
    # already edited). Accepted only if the stock record there holds exactly
    # the bundle's served size.
    patched, _, pinned = patched.partition("#")
    new_size = os.path.getsize(patched)
    old_hash, new_hash = hashes[name], md5(patched)

    if pinned:
        off = int(pinned, 16)
        if extradata.read(bytes(ed), off)[0] != sizes[name]:
            raise SystemExit("%s: record at %s does not hold the served size %d"
                             % (name, pinned, sizes[name]))
        anchors = ["pinned:" + pinned]
    elif needle:
        off = extradata.locate_by_identity(bytes(ed), name, sizes[name], needle)
        anchors = ["identity:" + needle]
    elif os.environ.get("PACK_LOCATOR") == "anchors":
        off, anchors = extradata.locate(bytes(ed), names, name, sizes)
    else:
        # The format is fully decoded now: record i is table slot i's.
        off, anchors = extradata.locate_exact(bytes(ed), names, name, sizes,
                                          stock_hash=old_hash), ["parsed"]
    was = extradata.read(bytes(ed), off)
    struct.pack_into("<I", ed, off, new_size)
    struct.pack_into("<I", ed, off + 4, 0)          # crc 0 = do not verify
    print("  %-34s record @0x%x  size %d -> %d, crc -> 0  (anchors: %s)"
          % (name, off, was[0], new_size, ", ".join(anchors[:2])))

    hoff = unique(ed, bytes.fromhex(old_hash), "%s hash entry" % name)
    ed[hoff:hoff + 16] = bytes.fromhex(new_hash)

    shutil.copy(patched, os.path.join(out, new_hash))
    print("  %-34s %s -> %s  (%d bytes)"
          % (name, old_hash[:12], new_hash[:12], new_size))
    return {"bundleName": name, "bundleHash": new_hash, "sizeBytes": new_size}


def main():
    platform, args = split_platform(sys.argv[1:])
    pack_id, display = args[0], args[1]
    specs = [a.split("=", 1) for a in args[2:]]
    hashes = json.load(open(stock_input("hashes", platform)))
    sizes = json.load(open(stock_input("sizes", platform)))
    ed = bytearray(open(stock_input("extradata", platform), "rb").read())
    stock_manifest = stock_input("manifest", platform)
    out = os.path.join(HERE, "pack-" + pack_id)
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)

    names = sorted(hashes)
    entries = []

    for name, patched in specs:
        entries.append(replace_bundle(ed, names, hashes, sizes, name, patched, out))

    cur = os.path.join(out, "_m.work")
    shutil.copy(stock_manifest, cur)
    for e in entries:
        nxt = cur + ".n"
        subprocess.run([sys.executable, os.path.join(TOOLS, "repoint_manifest.py"),
                        cur, nxt, e["bundleName"], e["bundleHash"]],
                       check=True, capture_output=True)
        os.replace(nxt, cur)
    manifest_hash = md5(cur)
    os.replace(cur, os.path.join(out, manifest_hash))

    ed_path = os.path.join(out, "_ed.work")
    open(ed_path, "wb").write(bytes(ed))
    ed_hash = md5(ed_path)
    os.replace(ed_path, os.path.join(out, ed_hash))

    json.dump({"id": pack_id, "name": display,
               "description": DESCRIPTION,
               "manifestHash": manifest_hash, "extraDataHash": ed_hash,
               "gameVersion": VERSION, "platform": platform,
               "bundles": entries},
              open(os.path.join(out, "pack.json"), "w"), indent=1)
    print("  manifest %s   extradata %s" % (manifest_hash, ed_hash))
    print("  wrote %s/pack.json" % out)


if __name__ == "__main__":
    main()
