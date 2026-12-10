#!/usr/bin/env python3
"""Packs that ADD bundles: tools/bundle-reskin/add_bundle.py + the composer.

Two halves.

1. Always (CI): a miniature but structurally real stock pair -- a UnityFS
   manifest holding a real v21 SerializedFile (AssetBundle + AssetBundleManifest
   objects, object table and all), and an `_ExtraData` with the full decoded
   layout (table, path pool, records with asset dependency pairs, export
   groups). Pins that the composer
     * parses both to the last byte,
     * accepts a layer that appends bundles and composes it with an in-place
       layer and with a second adding layer, order-independently,
     * keeps every stock record byte-identical and renumbers nothing,
     * refuses an appended record that lies, a stock record that changed, an
       undeclared manifest edit, and two layers adding the same name.

2. When UnityPy and the real stock Android pair are available (they are not in
   git; see `fetch_pack_inputs.py`): builds a tiny NEW bundle from a copy of the
   stock `wwise_sb_bandit`, renamed, runs add_bundle.py on the real manifest and
   `_ExtraData`, and proves the round trip, the combined replace+add pack, and
   that asset_pack_compose.py composes the result with a build_pack_v2.py pack.
   Inputs are looked up in $ADD_BUNDLE_STOCK_DIR, else next to add_bundle.py:
   manifest_stock.bin, android_extradata.bin, bundle_sizes.json and
   bisect/{wwise_sb_bandit,audio_sab}.orig
   (`./fetch_pack_inputs.py wwise_sb_bandit audio_sab`).

Run:  python3 -m pytest tests/  (or python3 tests/test_add_bundle.py)
"""

import hashlib
import json
import os
import pathlib
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
# Runs from tools/bundle-reskin/tests/, or from <repo>/scripts/tests/ in a
# checkout that keeps the composer in <repo>/scripts/ (where a mirror runs it).
TOOLS = next(d for d in (HERE.parent, HERE.parents[1] / "tools" / "bundle-reskin")
             if (d / "add_bundle.py").is_file())
COMPOSER = next(f for f in (TOOLS / "asset_pack_compose.py",
                            TOOLS.parents[1] / "scripts" / "asset_pack_compose.py")
                if f.is_file())
sys.path.insert(0, str(COMPOSER.parent))

import asset_pack_compose as apc  # noqa: E402


# ---------------------------------------------------------------------------
# Miniature stock pair
# ---------------------------------------------------------------------------

def lit_unityfs(payload, block=100, node_name=b"CAB-mini"):
    """Format-7 UnityFS, LZ4HC-flagged, every block a literal-only LZ4 block."""
    chunks = [payload[k:k + block] for k in range(0, len(payload), block)]
    comp = [apc.lz4_literal_block(c) for c in chunks]
    node = struct.pack(">qqI", 0, len(payload), 4) + node_name + b"\0"
    info = (b"\0" * 16 + struct.pack(">i", len(chunks))
            + b"".join(struct.pack(">IIH", len(c), len(z), 3) for c, z in zip(chunks, comp))
            + struct.pack(">i", 1) + node)
    info_c = apc.lz4_literal_block(info)
    head = bytearray(b"UnityFS\0" + struct.pack(">I", 7) + b"5.x.x\0" + b"2019.4.37f1\0")
    size_at = len(head)
    head += b"\0" * 20
    head += b"\0" * ((16 - len(head) % 16) % 16)
    head += info_c
    body = b"".join(comp)
    struct.pack_into(">qIII", head, size_at, len(head) + len(body), len(info_c),
                     len(info), 0x43)
    return bytes(head) + body


def serialized_file(manifest_obj, data_offset=256):
    """A v21 SerializedFile, no type trees: an AssetBundle, then the manifest."""
    bundle_obj = b"\x07\0\0\0dummy\0\0\0" + b"\0" * 12
    meta = bytearray(b"2019.4.37f1\0" + struct.pack("<iB", 13, 0) + struct.pack("<i", 2))
    for cid in (142, 290):
        meta += struct.pack("<iBh", cid, 0, -1) + b"\x11" * 16
    meta += struct.pack("<i", 2)
    second = (len(bundle_obj) + 7) // 8 * 8
    for path_id, start, size, t in ((1, 0, len(bundle_obj), 0),
                                    (2, second, len(manifest_obj), 1)):
        while (20 + len(meta)) % 4:
            meta += b"\0"
        meta += struct.pack("<qIIi", path_id, start, size, t)
    meta += struct.pack("<iii", 0, 0, 0) + b"\0"
    data = bundle_obj + b"\0" * (second - len(bundle_obj)) + manifest_obj
    head = struct.pack(">IIII", len(meta), data_offset + len(data), 21, data_offset)
    head += b"\0\0\0\0"
    pre = head + bytes(meta)
    return pre + b"\0" * (data_offset - len(pre)) + data


NAMES = ["alpha_sab", "beta", "delta_kit", "epsilon", "gamma_sab", "zeta"]
INDEX = {"alpha_sab": 0, "beta": 1, "delta_kit": 2, "epsilon": 5, "gamma_sab": 6, "zeta": 9}
HASH = {n: hashlib.md5(("stock " + n).encode()).digest() for n in NAMES}
DEPS = {"beta": [0], "delta_kit": [0, 6], "zeta": [1]}
POOL = [b"Assets/A/shared.mat", b"Assets/G/tex.png", b"Assets/G/mesh.fbx"]


def stock_model():
    names = sorted(((INDEX[n], n.encode()) for n in NAMES))
    infos = [(INDEX[n], HASH[n], DEPS.get(n, [])) for n in sorted(NAMES, key=INDEX.get)]
    return apc.ManifestModel(b"AssetBundleManifest", names, [], infos)


def stock_records():
    alpha = sorted(NAMES)
    a, g = alpha.index("alpha_sab"), alpha.index("gamma_sab")
    recs = {}
    for k, n in enumerate(alpha):
        assets = []
        if n == "delta_kit":
            assets = [(b"Assets/D/kit.prefab", [(a, 0), (g, 1), (g, 2)])]
        elif n == "zeta":
            assets = [(b"Assets/Z/one.prefab", []), (b"Assets/Z/two.prefab", [(a, 0)])]
        recs[n] = apc.encode_record(5000 + 111 * k, 0xC0DE0000 + k, assets)
    return recs


#: Two export groups: (Uid, download mask, member table slots).
GROUPS = [(b"\x22" * 16, 2, [0, 3]), (b"\x33" * 16, 1, [2, 5, 1])]


def extradata(hashes, records, extra_hashes=b"", extra_records=b"", joins=None):
    """`joins`: {group position: [slots appended]} (what add_bundle.py writes)."""
    alpha = sorted(NAMES)
    out = bytearray(struct.pack("<IH", 1, len(alpha) + len(extra_hashes) // 16))
    out += b"".join(hashes[n] for n in alpha) + extra_hashes
    out += struct.pack("<H", len(POOL))
    for p in POOL:
        out += apc._leb128_bytes(len(p)) + p
    out += b"".join(records[n] for n in alpha) + extra_records
    out += struct.pack("<H", len(GROUPS))
    for g, (uid, mask, members) in enumerate(GROUPS):
        members = members + list((joins or {}).get(g, []))
        out += uid + struct.pack("<IH", mask, len(members))
        out += struct.pack("<%dH" % len(members), *members)
    return bytes(out)


STOCK_M = lit_unityfs(serialized_file(apc.encode_manifest_object(stock_model())))
STOCK_E = extradata(HASH, stock_records())


def add_layer(pack_id, adds, replace=None, tamper=None, bodies=None, groups=None,
              raw_joins=None):
    """What add_bundle.py writes, built with the composer's own codecs (the real
    tool uses UnityPy for the manifest; its half is covered by the real-data
    test below). `adds`: {name: (needed_by list, depends_on list)}; `groups`:
    {added name: [export group positions it joins]}; `raw_joins` overrides the
    group section's appended slots verbatim ({position: [slots]})."""
    replace = replace or {}
    files, bundles, sizes = {}, {}, {}
    hashes, records = dict(HASH), stock_records()
    alpha = sorted(NAMES)
    for n in replace:
        body = ("%s replaced by %s" % (n, pack_id)).encode() * 9
        h = hashlib.md5(body).hexdigest()
        hashes[n] = bytes.fromhex(h)
        records[n] = struct.pack("<II", len(body), 0) + records[n][8:]
        bundles[n], sizes[h] = h, len(body)
    if tamper == "stock_record":
        records["zeta"] = records["zeta"][:-1] + b"\x01"
    m = stock_model()
    top = max(INDEX.values())
    order = sorted(adds)
    idx = dict(INDEX, **{n: top + 1 + j for j, n in enumerate(order)})
    infos = {i: [h, list(d)] for i, h, d in m.infos}
    for n in replace:
        infos[INDEX[n]][0] = hashes[n]
    new_tab, new_recs = b"", b""
    for n in order:
        body = (bodies or {}).get(n) or ("new bundle %s of %s" % (n, pack_id)).encode() * 7
        h = hashlib.md5(body).hexdigest()
        bundles[n], sizes[h] = h, len(body)
        crc = 7 if tamper == "crc" else 0
        new_tab += bytes.fromhex(h)
        new_recs += apc.encode_record(len(body), crc, [("Assets/NB/%s.prefab" % n, [])])
        needed_by, depends_on = adds[n]
        for p in needed_by:
            infos[idx[p]][1] = sorted(set(infos[idx[p]][1]) | {idx[n]})
        infos[idx[n]] = [bytes.fromhex(h), sorted(idx[d] for d in depends_on)]
        if tamper == "self_dep":
            infos[idx[n]][1] = sorted(infos[idx[n]][1] + [idx[n]])
        if tamper == "unknown_dep":
            infos[idx[n]][1] = sorted(infos[idx[n]][1] + [999])
    if tamper == "undeclared":
        infos[INDEX["beta"]][1] = infos[INDEX["beta"]][1] + [9]
    names = list(m.names) + [(idx[n], n.encode()) for n in order]
    model = apc.ManifestModel(m.name, names, [], [(i, infos[i][0], infos[i][1])
                                                 for i in sorted(infos)])
    manifest = lit_unityfs(serialized_file(apc.encode_manifest_object(model), 512), 77)
    joins = {}
    for j, n in enumerate(order):
        for g in (groups or {}).get(n, []):
            joins.setdefault(g, []).append(len(NAMES) + j)
    extra = extradata(hashes, records, new_tab, new_recs,
                      raw_joins if raw_joins is not None else joins)
    assert alpha == sorted(NAMES)
    return {"id": pack_id, "manifest": manifest, "extra": extra, "bundles": bundles,
            "sizes": sizes}


class MiniatureComposer(unittest.TestCase):

    def test_stock_pair_parses_to_the_last_byte(self):
        lay = apc.parse_extradata(STOCK_E)
        self.assertEqual((lay.count, lay.pool_count), (len(NAMES), len(POOL)))
        mf = apc.ManifestFile(apc.UnityFS(STOCK_M))
        self.assertEqual(mf.model.by_name(), INDEX)
        self.assertEqual(mf.rewritten(mf.model), STOCK_M)  # no change -> verbatim

    def test_extradata_trailing_garbage_is_refused(self):
        with self.assertRaises(apc.ComposeError):
            apc.parse_extradata(STOCK_E + b"\0")

    def test_added_layer_is_proven(self):
        li = add_layer("add1", {"nb_new": (["delta_kit"], ["alpha_sab"])})
        layer = apc.analyse_layer(li["id"], apc.UnityFS(STOCK_M), STOCK_E, li["manifest"],
                                  li["extra"], li["bundles"], li["sizes"])
        self.assertEqual(sorted(layer.added), ["nb_new"])
        self.assertEqual(layer.added["nb_new"][1], ["alpha_sab"])
        self.assertEqual(layer.needed_by, {"delta_kit": {"nb_new"}})

    def compose(self, *layers):
        return apc.compose_layers(STOCK_M, STOCK_E, list(layers))

    def check_composed(self, manifest, extra, added, needed_by, replaced=()):
        model = apc.ManifestFile(apc.UnityFS(manifest)).model
        idx = model.by_name()
        info = model.info()
        for n in NAMES:
            self.assertEqual(idx[n], INDEX[n], "stock index renumbered")
            if n not in replaced:
                self.assertEqual(info[idx[n]][0], HASH[n])
        st, ly = apc.parse_extradata(STOCK_E), apc.parse_extradata(extra)
        self.assertEqual(ly.count, len(NAMES) + len(added))
        shift = 16 * len(added)
        for n, (a0, a1), (b0, b1) in zip(sorted(NAMES), st.records, ly.records):
            if n not in replaced:
                self.assertEqual(extra[b0:b1], STOCK_E[a0:a1], "%s record changed" % n)
        self.assertEqual(extra[ly.records_end:], STOCK_E[st.records_end:])
        for j, n in enumerate(sorted(added)):
            self.assertEqual(idx[n], max(INDEX.values()) + 1 + j)
            slot = extra[6 + 16 * (len(NAMES) + j):6 + 16 * (len(NAMES) + j + 1)]
            self.assertEqual(slot, info[idx[n]][0])
        for stock, news in needed_by.items():
            for n in news:
                self.assertIn(idx[n], info[idx[stock]][1])
        self.assertEqual(ly.table_end, st.table_end + shift)

    def test_added_plus_inplace_layer_compose(self):
        a = add_layer("add1", {"nb_new": (["delta_kit"], [])})
        # What build_pack_v2.py makes: epsilon replaced in place, nothing added.
        body = b"epsilon, patched" * 11
        h = hashlib.md5(body).hexdigest()
        hashes = dict(HASH, epsilon=bytes.fromhex(h))
        recs = stock_records()
        recs["epsilon"] = struct.pack("<II", len(body), 0) + recs["epsilon"][8:]
        m = stock_model()
        m.infos = [(i, hashes["epsilon"] if i == INDEX["epsilon"] else x, d)
                   for i, x, d in m.infos]
        rep_inplace = {"id": "rep1", "bundles": {"epsilon": h}, "sizes": {h: len(body)},
                       "extra": extradata(hashes, recs),
                       "manifest": lit_unityfs(serialized_file(apc.encode_manifest_object(m), 384))}
        m1, e1 = self.compose(a, rep_inplace)
        m2, e2 = self.compose(rep_inplace, a)
        self.assertEqual((m1, e1), (m2, e2), "composition depends on layer order")
        self.check_composed(m1, e1, ["nb_new"], {"delta_kit": ["nb_new"]}, ["epsilon"])
        model = apc.ManifestFile(apc.UnityFS(m1)).model
        self.assertEqual(model.info()[INDEX["epsilon"]][0], hashes["epsilon"])

    def test_two_adding_layers_get_distinct_indices(self):
        a = add_layer("add1", {"nb_one": (["delta_kit"], [])})
        b = add_layer("add2", {"nb_two": (["delta_kit", "zeta"], ["gamma_sab"])},
                      replace={"beta": 1})
        man, extra = self.compose(a, b)
        self.check_composed(man, extra, ["nb_one", "nb_two"],
                            {"delta_kit": ["nb_one", "nb_two"], "zeta": ["nb_two"]}, ["beta"])
        idx = apc.ManifestFile(apc.UnityFS(man)).model.by_name()
        self.assertEqual(sorted([idx["nb_one"], idx["nb_two"]]), [10, 11])
        self.assertEqual(self.compose(b, a), (man, extra))

    def test_refusals(self):
        stock_fs = apc.UnityFS(STOCK_M)
        for tamper in ("crc", "stock_record", "undeclared"):
            li = add_layer("bad", {"nb_new": (["delta_kit"], [])}, tamper=tamper)
            with self.assertRaises(apc.ComposeError, msg=tamper):
                apc.analyse_layer("bad", stock_fs, STOCK_E, li["manifest"], li["extra"],
                                  li["bundles"], li["sizes"])
        # an added bundle the pack does not declare
        li = add_layer("bad", {"nb_new": (["delta_kit"], [])})
        with self.assertRaises(apc.ComposeError):
            apc.analyse_layer("bad", stock_fs, STOCK_E, li["manifest"], li["extra"],
                              {"zeta": hashlib.md5(b"x").hexdigest()}, li["sizes"])
        # an added bundle that depends on itself / on an index naming nothing:
        # ComposeError, never a KeyError escaping the wrapper
        for tamper in ("self_dep", "unknown_dep"):
            li = add_layer("bad", {"nb_new": (["delta_kit"], [])}, tamper=tamper)
            with self.assertRaises(apc.ComposeError, msg=tamper):
                apc.analyse_layer("bad", stock_fs, STOCK_E, li["manifest"], li["extra"],
                                  li["bundles"], li["sizes"])
        # two layers adding the same name
        a = add_layer("add1", {"nb_same": (["delta_kit"], [])})
        b = add_layer("add2", {"nb_same": (["zeta"], [])})
        with self.assertRaises(apc.LayerConflict):
            self.compose(a, b)

    def test_duplicate_hashes_are_refused(self):
        """Every Hash128 is a key in the client's Dictionary: a repeat throws."""
        same = b"identical bundle bytes" * 9
        a = add_layer("add1", {"nb_one": (["delta_kit"], [])}, bodies={"nb_one": same})
        b = add_layer("add2", {"nb_two": (["zeta"], [])}, bodies={"nb_two": same})
        with self.assertRaises(apc.LayerConflict):
            self.compose(a, b)
        # one layer adding two names with the same bytes
        li = add_layer("dup", {"nb_one": (["delta_kit"], []), "nb_two": (["zeta"], [])},
                       bodies={"nb_one": same, "nb_two": same})
        with self.assertRaises(apc.ComposeError):
            apc.analyse_layer("dup", apc.UnityFS(STOCK_M), STOCK_E, li["manifest"],
                              li["extra"], li["bundles"], li["sizes"])
        # an added hash equal to a stock bundle's hash
        li = add_layer("clash", {"nb_one": (["delta_kit"], [])})
        h = li["bundles"]["nb_one"]
        stock_h = HASH["zeta"].hex()
        li["extra"] = li["extra"].replace(bytes.fromhex(h), HASH["zeta"])
        li["manifest"] = lit_unityfs(serialized_file(apc.encode_manifest_object(
            _swap_hash(apc.ManifestFile(apc.UnityFS(li["manifest"])).model,
                       bytes.fromhex(h), HASH["zeta"])), 512), 77)
        li["bundles"]["nb_one"] = stock_h
        li["sizes"] = {stock_h: li["sizes"][h]}
        with self.assertRaises(apc.ComposeError):
            apc.analyse_layer("clash", apc.UnityFS(STOCK_M), STOCK_E, li["manifest"],
                              li["extra"], li["bundles"], li["sizes"])


class ExportGroupJoins(unittest.TestCase):
    """Added bundles may join export groups; nothing else in the section moves."""

    stock_fs = apc.UnityFS(STOCK_M)

    def analyse(self, li):
        return apc.analyse_layer(li["id"], self.stock_fs, STOCK_E, li["manifest"],
                                 li["extra"], li["bundles"], li["sizes"])

    def groups_of(self, extra):
        return apc.parse_export_groups(extra)

    def test_a_join_is_proven(self):
        li = add_layer("add1", {"nb_new": ([], ["alpha_sab"])}, groups={"nb_new": [1]})
        layer = self.analyse(li)
        self.assertEqual(layer.groups, {"nb_new": [1]})
        g = self.groups_of(li["extra"])
        self.assertEqual(g[0], GROUPS[0])
        self.assertEqual(g[1][2], GROUPS[1][2] + [len(NAMES)])

    def test_no_join_is_the_old_shape(self):
        li = add_layer("add1", {"nb_new": (["delta_kit"], [])})
        self.assertEqual(self.analyse(li).groups, {})

    def test_composed_joins_follow_the_global_slots(self):
        a = add_layer("add1", {"nb_zed": ([], [])}, groups={"nb_zed": [0, 1]})
        b = add_layer("add2", {"nb_abe": (["zeta"], [])}, replace={"beta": 1},
                      groups={"nb_abe": [1]})
        man, extra = apc.compose_layers(STOCK_M, STOCK_E, [a, b])
        self.assertEqual(apc.compose_layers(STOCK_M, STOCK_E, [b, a]), (man, extra),
                         "composition depends on layer order")
        n = len(NAMES)
        # global name order: nb_abe -> slot n, nb_zed -> slot n + 1
        g = self.groups_of(extra)
        self.assertEqual(g[0], (GROUPS[0][0], GROUPS[0][1], GROUPS[0][2] + [n + 1]))
        self.assertEqual(g[1], (GROUPS[1][0], GROUPS[1][1], GROUPS[1][2] + [n, n + 1]))
        table = [extra[6 + 16 * i:22 + 16 * i].hex() for i in range(n + 2)]
        self.assertEqual(table[n], b["bundles"]["nb_abe"])
        self.assertEqual(table[n + 1], a["bundles"]["nb_zed"])
        st, ly = apc.parse_extradata(STOCK_E), apc.parse_extradata(extra)
        for (a0, a1), (b0, b1), name in zip(st.records, ly.records, sorted(NAMES)):
            if name != "beta":
                self.assertEqual(extra[b0:b1], STOCK_E[a0:a1], name)

    def test_untouched_groups_stay_byte_identical(self):
        a = add_layer("add1", {"nb_new": ([], [])}, groups={"nb_new": [1]})
        rep = add_layer("add2", {"nb_other": (["zeta"], [])})
        _, extra = apc.compose_layers(STOCK_M, STOCK_E, [a, rep])
        g = self.groups_of(extra)
        self.assertEqual(apc.encode_export_groups([g[0]]),
                         apc.encode_export_groups([GROUPS[0]]))
        st = apc.parse_extradata(STOCK_E)
        stock_section = STOCK_E[st.records_end:]
        ly = apc.parse_extradata(extra)
        # group 0 is the first group: its bytes sit right after the u16 count
        g0 = 2 + 22 + 2 * len(GROUPS[0][2])
        self.assertEqual(extra[ly.records_end:ly.records_end + g0], stock_section[:g0])

    def test_a_single_joining_layer_is_served_verbatim(self):
        li = add_layer("add1", {"nb_new": ([], [])}, groups={"nb_new": [0]})
        self.assertEqual(apc.compose_layers(STOCK_M, STOCK_E, [li]),
                         (li["manifest"], li["extra"]))

    def test_refusals(self):
        n = len(NAMES)
        bad = {
            "a stock bundle joins a group": {0: [5]},
            "a slot past the table": {0: [n + 1]},
            "the same slot twice": {1: [n, n]},
        }
        for why, raw in bad.items():
            li = add_layer("bad", {"nb_new": ([], [])}, raw_joins=raw)
            with self.assertRaises(apc.ComposeError, msg=why):
                self.analyse(li)
        li = add_layer("ok", {"nb_new": ([], [])}, groups={"nb_new": [0]})
        lay = apc.parse_extradata(li["extra"])
        groups = apc.parse_export_groups(li["extra"], lay)
        edits = {
            "Uid changed": [(b"\x44" * 16,) + groups[0][1:]] + groups[1:],
            "mask changed": [(groups[0][0], 4, groups[0][2])] + groups[1:],
            "stock member dropped": [(groups[0][0], groups[0][1], groups[0][2][1:])] + groups[1:],
            "stock members reordered": [groups[0], (groups[1][0], groups[1][1],
                                                    [5, 2, 1])],
            "group added": groups + [(b"\x55" * 16, 2, [n])],
            "group dropped": groups[:1],
        }
        for why, gs in edits.items():
            tampered = dict(li, extra=li["extra"][:lay.records_end]
                            + apc.encode_export_groups(gs))
            with self.assertRaises(apc.ComposeError, msg=why):
                self.analyse(tampered)

    def test_join_helper_refuses_bad_input(self):
        for joins in ({0: [0]}, {0: [99]}, {7: [1]}):
            with self.assertRaises(apc.ComposeError, msg=joins):
                apc.extradata_join_groups(STOCK_E, joins)
        self.assertEqual(apc.extradata_join_groups(STOCK_E, {}), STOCK_E)


def _swap_hash(model, old, new):
    model.infos = [(i, new if h == old else h, d) for i, h, d in model.infos]
    return model


class LocateExact(unittest.TestCase):
    """The size edit and the hash edit must land in the same slot."""

    def setUp(self):
        sys.path.insert(0, str(TOOLS))
        import extradata
        self.x = extradata

    def test_matching_hashes_file(self):
        names = sorted(NAMES)
        off = self.x.locate_exact(STOCK_E, names, "epsilon", stock_hash=HASH["epsilon"].hex())
        self.assertEqual(off, apc.parse_extradata(STOCK_E).records[names.index("epsilon")][0])

    def test_mismatched_hashes_file_is_refused(self):
        names = sorted(NAMES)
        names[1], names[3] = names[3], names[1]  # a hashes file from another table
        with self.assertRaises(SystemExit):
            self.x.locate_exact(STOCK_E, names, names[1], stock_hash=HASH[names[1]].hex())


# ---------------------------------------------------------------------------
# The real stock Android pair (local only)
# ---------------------------------------------------------------------------

def _stock_dir():
    d = pathlib.Path(os.environ.get("ADD_BUNDLE_STOCK_DIR", TOOLS))
    need = ["manifest_stock.bin", "android_extradata.bin", "bundle_sizes.json",
            "bisect/wwise_sb_bandit.orig", "bisect/audio_sab.orig"]
    return d if all((d / n).is_file() for n in need) else None


try:
    import UnityPy  # noqa: F401
    HAVE_UNITYPY = True
except ImportError:
    HAVE_UNITYPY = False

STOCK = _stock_dir()


def make_new_bundle(src, dst, name):
    """A copy of a small stock bundle, renamed throughout: AssetBundle name,
    container path, asset name and the CAB file inside (two bundles sharing a
    CAB name cannot both be loaded)."""
    import UnityPy
    env = UnityPy.load(str(src))
    (cab, sf), = env.file.files.items()
    for obj in env.objects:
        t = obj.read_typetree()
        if obj.type.name == "AssetBundle":
            t["m_Name"] = t["m_AssetBundleName"] = name
            t["m_Container"] = [("assets/mods/%s.bytes" % name, c[1])
                                for c in t["m_Container"]]
            obj.save_typetree(t)
        elif obj.type.name == "TextAsset":
            t["m_Name"] = name
            obj.save_typetree(t)
    new_cab = "CAB-" + hashlib.md5(name.encode()).hexdigest()
    env.file.files = {new_cab: sf}
    sf.name = new_cab
    with open(dst, "wb") as fh:
        fh.write(env.file.save(packer="original"))


def run_tool(*args, cwd=None):
    r = subprocess.run([sys.executable, str(TOOLS / "add_bundle.py")] + list(args),
                       capture_output=True, text=True, cwd=cwd)
    if r.returncode:
        raise AssertionError("add_bundle.py failed:\n%s\n%s" % (r.stdout, r.stderr))
    return r.stdout


def load_pack(path):
    desc = json.loads(pathlib.Path(path, "pack.json").read_text())
    read = lambda h: pathlib.Path(path, h).read_bytes()  # noqa: E731
    return desc, {"id": desc["id"], "manifest": read(desc["manifestHash"]),
                  "extra": read(desc["extraDataHash"]),
                  "bundles": {b["bundleName"]: b["bundleHash"] for b in desc["bundles"]},
                  "sizes": {b["bundleHash"]: os.path.getsize(os.path.join(path, b["bundleHash"]))
                            for b in desc["bundles"]}}


def manifest_tree(data):
    import UnityPy
    env = UnityPy.load(data)
    for obj in env.objects:
        if obj.type.name == "AssetBundleManifest":
            t = obj.read_typetree()
            names = dict(t["AssetBundleNames"])
            infos = {i: ("".join("%02x" % inf["AssetBundleHash"]["bytes[%d]" % k]
                                 for k in range(16)), inf["AssetBundleDependencies"])
                     for i, inf in t["AssetBundleInfos"]}
            return names, infos
    raise AssertionError("no manifest object")


@unittest.skipUnless(HAVE_UNITYPY, "UnityPy not installed")
@unittest.skipUnless(STOCK, "real stock pair not available (see module docstring)")
class RealStockPair(unittest.TestCase):

    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.mkdtemp(prefix="add-bundle-test-")
        cls.manifest = STOCK / "manifest_stock.bin"
        cls.extra = STOCK / "android_extradata.bin"
        cls.stock_m = cls.manifest.read_bytes()
        cls.stock_e = cls.extra.read_bytes()
        cls.new = os.path.join(cls.tmp, "nb_test_addbundle")
        make_new_bundle(STOCK / "bisect/wwise_sb_bandit.orig", cls.new, "nb_test_addbundle")
        cls.pack = os.path.join(cls.tmp, "pack-add")
        cls.out = run_tool("--manifest", str(cls.manifest), "--extradata", str(cls.extra),
                           "--id", "addbundle-test", "--name", "add test", "--out", cls.pack,
                           "--add", "nb_test_addbundle=" + cls.new,
                           "--needed-by", "kit_mainmenu_sab")

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.tmp, ignore_errors=True)

    def test_reference_pairs_name_table_positions(self):
        """The decode behind 'append, never insert': the bundle half of a
        dependency pair is a TABLE position. Under that reading the named
        bundle owns the dependency path (character_bandit_sab ->
        Assets/BGS/Art/Character/Bandit/...) for ~97% of 92,907 pairs."""
        e = self.stock_e
        lay = apc.parse_extradata(e)
        names, infos = manifest_tree(self.stock_m)
        alpha = sorted(names.values())
        pool, i = [], lay.table_end + 2
        for _ in range(lay.pool_count):
            n, i = apc._leb128(e, i)
            pool.append(e[i:i + n].decode().lower())
            i += n
        hit = tot = 0
        for r0, r1 in lay.records:
            for _, pairs in apc.parse_record(e, r0, r1)[3]:
                for b, p in pairs:
                    toks = [t for t in alpha[b].replace("_sab", "").split("_") if len(t) > 2]
                    tot += 1
                    hit += bool(toks) and all(t in pool[p] for t in toks)
        self.assertGreater(tot, 90000)
        self.assertGreater(hit / tot, 0.95)

    def test_round_trip(self):
        self.assertIn("self-check", self.out)
        desc, li = load_pack(self.pack)
        s_names, s_infos = manifest_tree(self.stock_m)
        names, infos = manifest_tree(li["manifest"])
        self.assertEqual(len(names), len(s_names) + 1)
        new_i = max(s_names) + 1
        self.assertEqual(names[new_i], "nb_test_addbundle")
        h = hashlib.md5(pathlib.Path(self.new).read_bytes()).hexdigest()
        self.assertEqual(infos[new_i], (h, []))
        kit = {n: i for i, n in s_names.items()}["kit_mainmenu_sab"]
        self.assertEqual(infos[kit][1], sorted(s_infos[kit][1] + [new_i]))
        for i in s_names:
            self.assertEqual(infos[i][0], s_infos[i][0])
            if i != kit:
                self.assertEqual(infos[i][1], s_infos[i][1])
        st, ly = apc.parse_extradata(self.stock_e), apc.parse_extradata(li["extra"])
        self.assertEqual(ly.count, st.count + 1)
        for (a0, a1), (b0, b1) in zip(st.records, ly.records):
            self.assertEqual(li["extra"][b0:b1], self.stock_e[a0:a1])
        _, size, crc, assets = apc.parse_record(li["extra"], *ly.records[-1])
        self.assertEqual((size, crc), (os.path.getsize(self.new), 0))
        self.assertEqual(assets, [(b"assets/mods/nb_test_addbundle.bytes", [])])
        self.assertTrue(os.path.isfile(os.path.join(self.pack, h)))
        self.assertEqual(desc["manifestHash"], hashlib.md5(li["manifest"]).hexdigest())

    def test_refuses_an_unreachable_bundle(self):
        r = subprocess.run([sys.executable, str(TOOLS / "add_bundle.py"),
                            "--manifest", str(self.manifest), "--extradata", str(self.extra),
                            "--id", "x", "--name", "x", "--out", os.path.join(self.tmp, "x"),
                            "--add", "nb_orphan=" + self.new, "--depends-on", "common"],
                           capture_output=True, text=True)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("nothing stock will ever request nb_orphan", r.stderr)

    def test_refuses_a_stock_asset_path(self):
        """Unique prefab paths: a path a stock bundle already exports is refused."""
        lay = apc.parse_extradata(self.stock_e)
        taken = next(assets[0][0].decode() for assets in
                     (apc.parse_record(self.stock_e, r0, r1)[3] for r0, r1 in lay.records)
                     if assets)
        r = subprocess.run([sys.executable, str(TOOLS / "add_bundle.py"),
                            "--manifest", str(self.manifest), "--extradata", str(self.extra),
                            "--id", "x", "--name", "x", "--out", os.path.join(self.tmp, "x"),
                            "--add", "nb_dup_path=" + self.new, "--needed-by", "kit_mainmenu_sab",
                            "--asset-path", taken.upper()],
                           capture_output=True, text=True)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("is already exported by", r.stderr)

    EXPORT_PATH = "Assets/Export/Resources/NB_TestGroup/NB_TestGroup_Thing.prefab"

    def _group_pack(self, out, *extra):
        return run_tool("--manifest", str(self.manifest), "--extradata", str(self.extra),
                        "--id", "group-test", "--name", "group test", "--out", out,
                        "--add", "nb_test_addbundle=" + self.new,
                        "--asset-path", self.EXPORT_PATH, *extra)

    def test_export_group_like_joins_the_stock_bundles_groups(self):
        pack = os.path.join(self.tmp, "pack-group")
        out = self._group_pack(pack, "--export-group-like", "armor_dragonplatearmor")
        self.assertIn("export groups untouched, 1 joined", out)
        _, li = load_pack(pack)
        names, _ = manifest_tree(self.stock_m)
        alpha = sorted(names.values())
        st = apc.parse_extradata(self.stock_e)
        s_groups = apc.parse_export_groups(self.stock_e, st)
        l_groups = apc.parse_export_groups(li["extra"])
        armor = alpha.index("armor_dragonplatearmor")
        joined = [g for g, (_, _, m) in enumerate(s_groups) if armor in m]
        self.assertEqual(len(joined), 1)
        for g, (s, l) in enumerate(zip(s_groups, l_groups)):
            if g in joined:
                self.assertEqual(l[:2], s[:2])
                self.assertEqual(l[2], s[2] + [st.count])
            else:
                self.assertEqual(apc.encode_export_groups([l]), apc.encode_export_groups([s]),
                                 "untouched group %d changed" % g)
        # composes with a build_pack_v2.py pack, and the join survives
        other = self._replace_pack("grouptest-other", "audio_sab",
                                   STOCK / "bisect/audio_sab.orig", "grp")
        _, rep = load_pack(other)
        _, extra = apc.compose_layers(self.stock_m, self.stock_e, [li, rep])
        c_groups = apc.parse_export_groups(extra)
        self.assertEqual(c_groups[joined[0]][2], s_groups[joined[0]][2] + [st.count])
        self.assertEqual(extra[6 + 16 * st.count:22 + 16 * st.count].hex(),
                         li["bundles"]["nb_test_addbundle"])

    def test_no_asset_paths(self):
        pack = os.path.join(self.tmp, "pack-nopaths")
        run_tool("--manifest", str(self.manifest), "--extradata", str(self.extra),
                 "--id", "nopaths", "--name", "x", "--out", pack,
                 "--add", "nb_test_addbundle=" + self.new, "--no-asset-paths",
                 "--needed-by", "kit_mainmenu_sab")
        _, li = load_pack(pack)
        ly = apc.parse_extradata(li["extra"])
        self.assertEqual(apc.parse_record(li["extra"], *ly.records[-1])[3], [])

    def test_export_group_by_uid(self):
        st = apc.parse_extradata(self.stock_e)
        uid = apc.parse_export_groups(self.stock_e, st)[3][0].hex()
        pack = os.path.join(self.tmp, "pack-uid")
        self._group_pack(pack, "--export-group", uid)
        _, li = load_pack(pack)
        self.assertEqual(apc.parse_export_groups(li["extra"])[3][2][-1], st.count)

    def test_refuses_export_prefabs_without_a_group(self):
        r = subprocess.run([sys.executable, str(TOOLS / "add_bundle.py"),
                            "--manifest", str(self.manifest), "--extradata", str(self.extra),
                            "--id", "x", "--name", "x", "--out", os.path.join(self.tmp, "x"),
                            "--add", "nb_test_addbundle=" + self.new,
                            "--needed-by", "kit_mainmenu_sab", "--asset-path", self.EXPORT_PATH],
                           capture_output=True, text=True)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("joins no export group", r.stderr)

    def _replace_pack(self, pack_id, name, src, tag):
        """A pack from the EXISTING builder, build_pack_v2.py, replacing `name`."""
        patched = os.path.join(self.tmp, "%s.%s" % (name, tag))
        with open(src, "rb") as fh, open(patched, "wb") as out:
            out.write(fh.read() + tag.encode() * 3)
        names, infos = manifest_tree(self.stock_m)
        hashes = {n: infos[i][0] for i, n in names.items()}
        hpath = os.path.join(self.tmp, "hashes.json")
        pathlib.Path(hpath).write_text(json.dumps(hashes))
        env = dict(os.environ, PACK_BUNDLE_HASHES=hpath,
                   PACK_BUNDLE_SIZES=str(STOCK / "bundle_sizes.json"),
                   PACK_STOCK_EXTRADATA=str(self.extra), PACK_STOCK_MANIFEST=str(self.manifest))
        subprocess.run([sys.executable, str(TOOLS / "build_pack_v2.py"), pack_id, pack_id,
                        "%s=%s" % (name, patched)], env=env, check=True, capture_output=True)
        built = TOOLS / ("pack-" + pack_id)
        dest = os.path.join(self.tmp, "pack-" + pack_id)
        shutil.move(str(built), dest)
        return dest

    def test_combined_replace_and_add(self):
        patched = os.path.join(self.tmp, "audio_sab.combo")
        with open(STOCK / "bisect/audio_sab.orig", "rb") as fh, open(patched, "wb") as out:
            out.write(fh.read() + b"combo")
        pack = os.path.join(self.tmp, "pack-combo")
        out = run_tool("--manifest", str(self.manifest), "--extradata", str(self.extra),
                       "--id", "combo", "--name", "combo", "--out", pack,
                       "--add", "nb_test_addbundle=" + self.new, "--needed-by", "kit_mainmenu_sab",
                       "--replace", "audio_sab=" + patched,
                       "--sizes", str(STOCK / "bundle_sizes.json"))
        self.assertIn("(1 replaced)", out)
        _, li = load_pack(pack)
        names, infos = manifest_tree(li["manifest"])
        target = {n: i for i, n in names.items()}["audio_sab"]
        self.assertEqual(infos[target][0], hashlib.md5(pathlib.Path(patched).read_bytes()).hexdigest())

    def test_composes_with_a_build_pack_v2_pack(self):
        other = self._replace_pack("addtest-other", "audio_sab",
                                   STOCK / "bisect/audio_sab.orig", "other")
        _, add = load_pack(self.pack)
        _, rep = load_pack(other)
        man, extra = apc.compose_layers(self.stock_m, self.stock_e, [add, rep])
        self.assertEqual(apc.compose_layers(self.stock_m, self.stock_e, [rep, add]),
                         (man, extra), "composition depends on order")
        s_names, s_infos = manifest_tree(self.stock_m)
        names, infos = manifest_tree(man)          # UnityPy reads the stdlib output
        by = {n: i for i, n in names.items()}
        self.assertEqual(infos[by["nb_test_addbundle"]][0], add["bundles"]["nb_test_addbundle"])
        self.assertIn(by["nb_test_addbundle"], infos[by["kit_mainmenu_sab"]][1])
        self.assertEqual(infos[by["audio_sab"]][0], rep["bundles"]["audio_sab"])
        for i, n in s_names.items():
            if n not in ("audio_sab",):
                self.assertEqual(infos[i][0], s_infos[i][0], n)
        st, ly = apc.parse_extradata(self.stock_e), apc.parse_extradata(extra)
        self.assertEqual(ly.count, st.count + 1)
        alpha = sorted(s_names.values())
        changed = [alpha[k] for k, ((a0, a1), (b0, b1)) in enumerate(zip(st.records, ly.records))
                   if extra[b0:b1] != self.stock_e[a0:a1]]
        self.assertEqual(changed, ["audio_sab"])
        # And the CLI the mirror's operators use agrees.
        outdir = os.path.join(self.tmp, "composed")
        r = subprocess.run([sys.executable, str(COMPOSER),
                            str(self.manifest), str(self.extra), self.pack, other,
                            "--out", outdir], capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue(os.path.isfile(os.path.join(outdir, hashlib.md5(man).hexdigest())))


if __name__ == "__main__":
    unittest.main(verbosity=2)
