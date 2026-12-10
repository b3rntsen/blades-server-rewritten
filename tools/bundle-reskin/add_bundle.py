#!/usr/bin/env python3
"""Add BRAND-NEW asset bundles to the game's bundle set, as an asset pack.

Every other tool here replaces a bundle the client already knows. This one adds
bundles it has never heard of, and can replace stock bundles in the same pack:

    ./add_bundle.py --manifest Manifests/<version> --extradata Manifests/<version>_ExtraData \\
        --id nb-banner-r1 --name "New banner" \\
        --add nb_banner_sab=build/nb_banner_sab --needed-by town_textures_sab \\
        [--depends-on shaders_sab] [--asset-path Assets/NB/Banner.prefab] \\
        [--export-group-like armor_dragonplatearmor | --export-group <32-hex Uid>] \\
        [--add another_sab=... --needed-by ...] \\
        [--replace town_textures_sab=patched/town_textures_sab --sizes bundle_sizes.json]

`--depends-on`, `--needed-by`, `--asset-path`, `--export-group` and
`--export-group-like` apply to the `--add` before them. Writes `pack-<id>/` (pack.json + files named by hash), the same shape as
build_pack_v2.py, so it registers through the console like any other pack and
the mirror composes it with other packs. docs/add-bundle.md has a worked
example.

## What gets written

Manifest (UnityPy):
  * `AssetBundleNames`: each new name at a NEW index above the highest stock
    index (stock indices have gaps; nothing is renumbered), in name order.
  * `AssetBundleInfos`: Hash128 = md5 of the file (build_pack_v2's rule for any
    bundle we author), dependencies = the `--depends-on` bundles.
  * each `--needed-by` bundle gains the new index in its dependency set. This is
    what makes the client fetch it: nothing else ever asks for a new name.

`_ExtraData` (format in asset_pack_compose.py, decoded from the il2cpp
reader and the real file):
  * the count goes up by one per added bundle;
  * its Hash128 is APPENDED to the table, and its record is appended after the
    last stock record: `u32 size` (the file's size), `u32 crc = 0` ("do not
    verify"), its asset paths, and **no asset dependencies**.

Why appended and not at the alphabetical position: the client loads the table
into a `Dictionary<Hash128, ...>`, so order does not matter for lookup, but a
bundle's table POSITION is what every asset-dependency pair `(bundle index,
pool path index)` and every export group refers to. Inserting in the middle
would renumber ~93,000 references and change most stock records.

Export groups (`--export-group-like BUNDLE` = every group that stock BUNDLE
is in; `--export-group UID` = one group by its Uid): the new bundle's table
slot is appended to each chosen group, nothing else in the section changes.
The client downloads a group's bundles up front
(`ExportGroupBundleDownloadFilter`; measured 2026-12-10: added bundles in the
armour group were fetched at boot with no `--needed-by`), and its prefab NAMES
are registered per package from `gameplaymetadata`'s GlobalResourceList, whose
SceneResourceLists each name their export group (tools/custom-gear adds that
list). So a bundle carrying `Assets/Export/Resources/...` prefabs must join a
group (the tool refuses otherwise) -- usually the group of the stock bundle it
was cloned from. A bundle in an export group counts as requested, so it needs
no `--needed-by`.

Why no asset dependencies: a pair says "asset X of this bundle needs path P
from bundle B". That is per-asset bookkeeping the client uses on top of the
manifest's bundle dependencies; the bundle-level `--depends-on` is what makes
Unity load the dependency bundles. 4,848 stock assets carry no pairs at all.
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import struct
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
# asset_pack_compose.py is a sibling of this file. A checkout that serves the
# mirror may keep the composer in <repo>/scripts/ instead, so look there too.
sys.path.insert(0, os.path.join(HERE, "..", "..", "scripts"))
sys.path.insert(0, HERE)

import asset_pack_compose as apc  # noqa: E402

VERSION = "1.31.0.4306485.26246488"
NAME_RE = re.compile(r"^[a-z0-9][a-z0-9_.-]{0,127}$")
DEFAULT_DESCRIPTION = "Adds new asset bundles."


def md5_file(path):
    h = hashlib.md5()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def hash_hex(info):
    return "".join("%02x" % info["AssetBundleHash"]["bytes[%d]" % k] for k in range(16))


def set_hash(info, hex_):
    raw = bytes.fromhex(hex_)
    for k in range(16):
        info["AssetBundleHash"]["bytes[%d]" % k] = raw[k]


# ---------------------------------------------------------------------------
# Arguments: --depends-on / --needed-by / --asset-path attach to the last --add
# ---------------------------------------------------------------------------

class _Add(argparse.Action):
    def __call__(self, parser, ns, value, option=None):
        name, sep, path = value.partition("=")
        if not sep or not name or not path:
            parser.error("--add wants NAME=FILE, got %r" % value)
        ns.adds = (ns.adds or []) + [{"name": name, "file": path, "depends_on": [],
                                      "needed_by": [], "asset_paths": [],
                                      "export_group": [], "export_group_like": [],
                                      "no_asset_paths": []}]


class _ForLastAdd(argparse.Action):
    def __call__(self, parser, ns, value, option=None):
        if not ns.adds:
            parser.error("%s must follow the --add it belongs to" % option)
        ns.adds[-1][self.dest].append(value)


class _ForLastAddFlag(argparse.Action):
    def __call__(self, parser, ns, value, option=None):
        if not ns.adds:
            parser.error("%s must follow the --add it belongs to" % option)
        ns.adds[-1][self.dest].append(True)


def parse_args(argv):
    ap = argparse.ArgumentParser(
        description="Add new asset bundles (and optionally replace stock ones) as a pack.",
        formatter_class=argparse.RawDescriptionHelpFormatter, epilog=__doc__)
    ap.add_argument("--manifest", required=True, help="stock Manifests/<version>")
    ap.add_argument("--extradata", required=True, help="stock Manifests/<version>_ExtraData")
    ap.add_argument("--id", required=True, help="pack id (lower-case, digits, - or _)")
    ap.add_argument("--name", required=True, help="display name on the console")
    ap.add_argument("--description", default=os.environ.get("PACK_DESCRIPTION",
                                                            DEFAULT_DESCRIPTION))
    ap.add_argument("--platform", default="Android", choices=["Android", "iOS"])
    ap.add_argument("--game-version", default=VERSION)
    ap.add_argument("--out", help="output folder (default: pack-<id> next to this script)")
    ap.add_argument("--add", action=_Add, dest="adds", metavar="NAME=FILE", default=[],
                    help="a new bundle and its file (repeatable)")
    ap.add_argument("--depends-on", action=_ForLastAdd, dest="depends_on", metavar="BUNDLE",
                    help="the last --add depends on BUNDLE (stock or added)")
    ap.add_argument("--needed-by", action=_ForLastAdd, dest="needed_by", metavar="BUNDLE",
                    help="BUNDLE (stock or added) depends on the last --add; at least one "
                         "chain must start at a stock bundle")
    ap.add_argument("--asset-path", action=_ForLastAdd, dest="asset_paths", metavar="PATH",
                    help="asset path for the last --add's _ExtraData record (repeatable; "
                         "default: the bundle's own container paths)")
    ap.add_argument("--no-asset-paths", action=_ForLastAddFlag, dest="no_asset_paths",
                    nargs=0, help="the last --add's record lists NO asset paths (stock art "
                    "bundles, *_sab, carry none: their assets are reached through the "
                    "prefabs, and two clones of one art bundle would share every path)")
    ap.add_argument("--export-group", action=_ForLastAdd, dest="export_group", metavar="UID",
                    help="the last --add joins the _ExtraData export group with this 32-hex "
                         "Uid (repeatable)")
    ap.add_argument("--export-group-like", action=_ForLastAdd, dest="export_group_like",
                    metavar="BUNDLE",
                    help="the last --add joins every export group stock BUNDLE is in "
                         "(repeatable)")
    ap.add_argument("--replace", action="append", default=[], metavar="NAME=FILE",
                    help="also replace a stock bundle, exactly as build_pack_v2.py does "
                         "(FILE may end in @needle or #0xOFFSET)")
    ap.add_argument("--sizes", help="bundle_sizes.json (served sizes; needed by --replace)")
    args = ap.parse_args(argv)
    if not args.adds:
        ap.error("nothing to add: give at least one --add NAME=FILE")
    return args


# ---------------------------------------------------------------------------
# Building
# ---------------------------------------------------------------------------

def load_manifest(path):
    import UnityPy
    env = UnityPy.load(path)
    for obj in env.objects:
        if obj.type.name == "AssetBundleManifest":
            return env, obj, obj.read_typetree()
    raise SystemExit("%s holds no AssetBundleManifest" % path)


def container_paths(path):
    """The asset paths a bundle exports (its AssetBundle m_Container keys)."""
    import UnityPy
    env = UnityPy.load(path)
    out = []
    for obj in env.objects:
        if obj.type.name == "AssetBundle":
            for key, _ in obj.read_typetree().get("m_Container", []):
                if key not in out:
                    out.append(key)
    return out


EXPORT_PREFIX = "assets/export/resources/"


def resolve_groups(a, groups, alpha):
    """Export-group POSITIONS the add joins, from --export-group / --export-group-like."""
    out = []
    by_uid = {uid.hex(): g for g, (uid, _, _) in enumerate(groups)}
    for uid in a.get("export_group", []):
        g = by_uid.get(uid.lower())
        if g is None:
            raise SystemExit("%s: no export group with Uid %s" % (a["name"], uid))
        out.append(g)
    for like in a.get("export_group_like", []):
        if like not in alpha:
            raise SystemExit("%s: --export-group-like %s is not a stock bundle"
                             % (a["name"], like))
        slot = alpha.index(like)
        hit = [g for g, (_, _, members) in enumerate(groups) if slot in members]
        if not hit:
            raise SystemExit("%s: stock bundle %s is in no export group" % (a["name"], like))
        out.extend(hit)
    return sorted(set(out))


def validate(adds, stock_names, stock_hashes):
    """Refuse anything that would build a pack the client cannot use."""
    added = {}
    for a in adds:
        n = a["name"]
        if not NAME_RE.match(n):
            raise SystemExit("%s: bundle names are lower-case letters, digits, _ . -" % n)
        if n in stock_names:
            raise SystemExit("%s is already a stock bundle — use --replace for that" % n)
        if n in added:
            raise SystemExit("%s is added twice" % n)
        if not os.path.isfile(a["file"]):
            raise SystemExit("%s: no such file %s" % (n, a["file"]))
        added[n] = a
    known = set(stock_names) | set(added)
    hashes = set(stock_hashes)
    for a in adds:
        for dep in a["depends_on"] + a["needed_by"]:
            if dep not in known:
                raise SystemExit("%s: unknown bundle %s" % (a["name"], dep))
            if dep == a["name"]:
                raise SystemExit("%s cannot depend on itself" % dep)
        a["hash"] = md5_file(a["file"])
        if a["hash"] in hashes:
            raise SystemExit("%s: its md5 %s is already a bundle hash" % (a["name"], a["hash"]))
        hashes.add(a["hash"])
    # Every added bundle must be reachable from a stock bundle, or nothing will
    # ever ask for it. Edges: stock/added X --needed-by--> new; new --depends-on--> Y.
    parents = {n: set() for n in added}
    for a in adds:
        for p in a["needed_by"]:
            parents[a["name"]].add(p)
        for d in a["depends_on"]:
            if d in parents:
                parents[d].add(a["name"])
    reach = {a["name"] for a in adds if a.get("groups")}
    changed = True
    while changed:
        changed = False
        for n, ps in parents.items():
            if n not in reach and any(p in stock_names or p in reach for p in ps):
                reach.add(n)
                changed = True
    lost = sorted(set(added) - reach)
    if lost:
        raise SystemExit("nothing stock will ever request %s: give --needed-by "
                         "<an existing bundle> (directly or through another added bundle) "
                         "or an export group" % ", ".join(lost))
    return added


def build(args):
    env, obj, tree = load_manifest(args.manifest)
    stock_ed = open(args.extradata, "rb").read()
    names = {i: n for i, n in tree["AssetBundleNames"]}
    infos = {i: info for i, info in tree["AssetBundleInfos"]}
    index = {n: i for i, n in names.items()}
    stock_hashes = {n: hash_hex(infos[i]) for n, i in index.items()}
    alpha = sorted(index)

    # The _ExtraData table must be this manifest's, slot for slot.
    lay = apc.parse_extradata(stock_ed)
    if lay.count != len(alpha):
        raise SystemExit("_ExtraData has %d bundles, manifest %d — not a pair"
                         % (lay.count, len(alpha)))
    for i, n in enumerate(alpha):
        if stock_ed[6 + 16 * i:22 + 16 * i].hex() != stock_hashes[n]:
            raise SystemExit("_ExtraData slot %d is not %s's hash — not a pair" % (i, n))

    groups = apc.parse_export_groups(stock_ed, lay)
    for a in args.adds:
        a["groups"] = resolve_groups(a, groups, alpha)
    added = validate(args.adds, index, stock_hashes.values())
    order = sorted(added)

    out = args.out or os.path.join(HERE, "pack-" + args.id)
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    entries = []

    # 1. Replacements, on the stock-length blob (their locators need stock offsets).
    ed = bytearray(stock_ed)
    replaced = {}
    if args.replace:
        if not args.sizes:
            raise SystemExit("--replace needs --sizes bundle_sizes.json (served sizes)")
        import build_pack_v2
        sizes = json.load(open(args.sizes))
        for spec in args.replace:
            name, sep, patched = spec.partition("=")
            if not sep or name not in index:
                raise SystemExit("--replace %r: not NAME=FILE for a stock bundle" % spec)
            e = build_pack_v2.replace_bundle(ed, alpha, stock_hashes, sizes, name,
                                             patched, out)
            replaced[name] = e["bundleHash"]
            entries.append(e)

    # 2. Added bundles: appended to the table and the records, in name order.
    #    An asset path is how the client finds the bundle that holds an asset,
    #    so a path that a stock bundle (or another added one) already exports
    #    is refused. Compared case-insensitively: UnityPy's container keys are
    #    lower-case, stock records keep the original case.
    taken = {}
    for k, (r0, r1) in enumerate(lay.records):
        for p, _ in apc.parse_record(stock_ed, r0, r1)[3]:
            taken.setdefault(p.decode("utf-8", "replace").lower(), alpha[k])
    records = []
    for n in order:
        a = added[n]
        if a.get("no_asset_paths") and a["asset_paths"]:
            raise SystemExit("%s: --no-asset-paths and --asset-path contradict" % n)
        paths = ([] if a.get("no_asset_paths")
                 else a["asset_paths"] or container_paths(a["file"]))
        if not paths and not a.get("no_asset_paths"):
            print("  warning: %s exports no asset paths; its record lists none" % n)
        for p in paths:
            if p.lower() in taken:
                raise SystemExit("%s: asset path %s is already exported by %s — give "
                                 "your prefab a unique path (see docs/add-bundle.md)"
                                 % (n, p, taken[p.lower()]))
            taken[p.lower()] = n
        if not a["groups"] and any(p.lower().startswith(EXPORT_PREFIX) for p in paths):
            raise SystemExit("%s exports %s prefabs but joins no export group: the client "
                             "would never register their names (docs/trophy-armour.md). "
                             "Give --export-group-like <the stock bundle it was cloned from>"
                             % (n, EXPORT_PREFIX))
        a["paths"] = paths
        a["size"] = os.path.getsize(a["file"])
        rec = apc.encode_record(a["size"], 0, [(p, []) for p in paths])
        records.append((bytes.fromhex(a["hash"]), rec))
    ed_out = apc.extradata_append(bytes(ed), records)
    joins = {}
    for j, n in enumerate(order):
        for g in added[n]["groups"]:
            joins.setdefault(g, []).append(lay.count + j)
    if joins:
        ed_out = apc.extradata_join_groups(ed_out, joins)

    # 3. Manifest.
    top = max(names)
    new_index = {n: top + 1 + j for j, n in enumerate(order)}
    full_index = dict(index, **new_index)
    for n, h in replaced.items():
        set_hash(infos[index[n]], h)
    gained = {}
    for n in order:
        for p in added[n]["needed_by"]:
            gained.setdefault(full_index[p], set()).add(new_index[n])
    for i, extra in gained.items():
        if i in infos:
            deps = infos[i]["AssetBundleDependencies"]
            deps[:] = sorted(set(deps) | extra)
    template = tree["AssetBundleInfos"][0][1]
    for n in order:
        deps = {full_index[d] for d in added[n]["depends_on"]}
        deps |= gained.get(new_index[n], set())   # an added bundle needed by another
        info = json.loads(json.dumps(template))
        set_hash(info, added[n]["hash"])
        info["AssetBundleDependencies"] = sorted(deps)
        tree["AssetBundleNames"].append((new_index[n], n))
        tree["AssetBundleInfos"].append((new_index[n], info))
    obj.save_typetree(tree)
    manifest_bytes = env.file.save(packer="original")

    manifest_hash = hashlib.md5(manifest_bytes).hexdigest()
    ed_hash = hashlib.md5(ed_out).hexdigest()
    with open(os.path.join(out, manifest_hash), "wb") as fh:
        fh.write(manifest_bytes)
    with open(os.path.join(out, ed_hash), "wb") as fh:
        fh.write(ed_out)
    for n in order:
        a = added[n]
        shutil.copy(a["file"], os.path.join(out, a["hash"]))
        entries.append({"bundleName": n, "bundleHash": a["hash"], "sizeBytes": a["size"],
                        "added": True, "neededBy": sorted(a["needed_by"]),
                        "dependsOn": sorted(a["depends_on"]),
                        "exportGroups": [groups[g][0].hex() for g in a["groups"]]})
        print("  + %-32s %s  (%d bytes)  index %d / slot %d  needed by %s  groups %s"
              % (n, a["hash"], a["size"], new_index[n], lay.count + order.index(n),
                 ", ".join(a["needed_by"]) or "-",
                 ", ".join(groups[g][0].hex()[:8] for g in a["groups"]) or "-"))
    desc = {"id": args.id, "name": args.name, "description": args.description,
            "manifestHash": manifest_hash, "extraDataHash": ed_hash,
            "gameVersion": args.game_version, "platform": args.platform,
            "bundles": entries}
    with open(os.path.join(out, "pack.json"), "w") as fh:
        json.dump(desc, fh, indent=1)

    self_check(args.manifest, stock_ed, out, desc, added, replaced, new_index)
    print("  manifest %s   extradata %s" % (manifest_hash, ed_hash))
    print("  wrote %s/pack.json" % out)
    return out


# ---------------------------------------------------------------------------
# Self-check: read everything back
# ---------------------------------------------------------------------------

def self_check(stock_manifest, stock_ed, out, desc, added, replaced, new_index):
    """Re-read the written pair and prove it says exactly what was intended."""
    _, _, stock_tree = load_manifest(stock_manifest)
    _, _, tree = load_manifest(os.path.join(out, desc["manifestHash"]))
    s_names = dict(stock_tree["AssetBundleNames"])
    s_infos = dict(stock_tree["AssetBundleInfos"])
    names = dict(tree["AssetBundleNames"])
    infos = dict(tree["AssetBundleInfos"])
    assert len(names) == len(s_names) + len(added) == len(infos), "manifest counts"
    gained = {}
    for n, a in added.items():
        for p in a["needed_by"]:
            gained.setdefault(p, set()).add(new_index[n])
    by_name = {n: i for i, n in names.items()}
    for i, n in s_names.items():
        assert names[i] == n, "stock index %d renamed" % i
        want = replaced.get(n, hash_hex(s_infos[i]))
        assert hash_hex(infos[i]) == want, "%s hash" % n
        deps = sorted(set(s_infos[i]["AssetBundleDependencies"]) | gained.get(n, set()))
        assert infos[i]["AssetBundleDependencies"] == deps, "%s dependencies" % n
    for n, a in added.items():
        i = new_index[n]
        assert names[i] == n and i > max(s_names), "%s index" % n
        assert hash_hex(infos[i]) == a["hash"], "%s hash" % n
        deps = {by_name[d] for d in a["depends_on"]} | gained.get(n, set())
        assert infos[i]["AssetBundleDependencies"] == sorted(deps), "%s dependencies" % n

    ed = open(os.path.join(out, desc["extraDataHash"]), "rb").read()
    st, ly = apc.parse_extradata(stock_ed), apc.parse_extradata(ed)
    assert ly.count == st.count + len(added), "_ExtraData count"
    table = [ed[6 + 16 * i:22 + 16 * i].hex() for i in range(ly.count)]
    every = {n: replaced.get(n, hash_hex(s_infos[i])) for i, n in s_names.items()}
    every.update({n: a["hash"] for n, a in added.items()})
    for n, h in every.items():
        assert table.count(h) == 1, "%s not found exactly once by hash" % n
    alpha = sorted(s_names.values())
    shift = 16 * len(added)
    assert ed[ly.table_end:ly.pool_end] == stock_ed[st.table_end:st.pool_end], "pool"
    s_groups = apc.parse_export_groups(stock_ed, st)
    l_groups = apc.parse_export_groups(ed, ly)
    assert len(l_groups) == len(s_groups), "export group count"
    want_join = {}
    for j, n in enumerate(sorted(added)):
        for g in added[n]["groups"]:
            want_join.setdefault(g, []).append(st.count + j)
    for g, ((su, sm, smem), (lu, lm, lmem)) in enumerate(zip(s_groups, l_groups)):
        assert (lu, lm) == (su, sm), "export group %d Uid/mask" % g
        assert lmem == smem + want_join.get(g, []), "export group %d members" % g
    untouched = [g for g in range(len(s_groups)) if g not in want_join]
    assert all(apc.encode_export_groups([l_groups[g]]) == apc.encode_export_groups([s_groups[g]])
               for g in untouched), "an untouched export group changed"
    for i, n in enumerate(alpha):
        a0, a1 = st.records[i]
        b0, b1 = ly.records[i]
        assert (b0 - a0, b1 - a1) == (shift, shift), "%s record moved" % n
        old, new = stock_ed[a0:a1], ed[b0:b1]
        if n in replaced:
            size = os.path.getsize(os.path.join(out, replaced[n]))
            assert new[:8] == struct.pack("<II", size, 0) and new[8:] == old[8:], n
            assert table[i] == replaced[n], "%s slot" % n
        else:
            assert new == old, "%s record changed" % n
            assert table[i] == every[n], "%s slot" % n
    for j, n in enumerate(sorted(added)):
        a = added[n]
        assert table[st.count + j] == a["hash"], "%s slot" % n
        r0, r1 = ly.records[st.count + j]
        end, size, crc, assets = apc.parse_record(ed, r0, r1)
        assert end == r1 and size == a["size"] and crc == 0, "%s record" % n
        assert [p.decode() for p, _ in assets] == a["paths"], "%s paths" % n
        assert all(not pairs for _, pairs in assets), "%s pairs" % n

    # And the mirror's composer must accept it as a layer.
    bundles = {b["bundleName"]: b["bundleHash"] for b in desc["bundles"]}
    sizes = {b["bundleHash"]: os.path.getsize(os.path.join(out, b["bundleHash"]))
             for b in desc["bundles"]}
    with open(stock_manifest, "rb") as fh:
        stock_fs = apc.UnityFS(fh.read())
    with open(os.path.join(out, desc["manifestHash"]), "rb") as fh:
        manifest = fh.read()
    layer = apc.analyse_layer(desc["id"], stock_fs, stock_ed, manifest, ed, bundles, sizes)
    assert sorted(layer.added) == sorted(added), "composer sees other added bundles"
    assert layer.groups == {n: a["groups"] for n, a in added.items() if a["groups"]}, \
        "composer sees other export-group joins"
    print("  self-check: %d stock + %d added bundles found by hash; stock records "
          "byte-identical (%d replaced); %d of %d export groups untouched, %d joined; "
          "composer accepts the layer"
          % (len(s_names), len(added), len(replaced), len(untouched), len(s_groups),
             len(want_join)))


def main(argv=None):
    build(parse_args(sys.argv[1:] if argv is None else argv))


if __name__ == "__main__":
    main()
