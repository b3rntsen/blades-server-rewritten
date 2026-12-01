#!/usr/bin/env python3
"""Extract what each retail alchemy brew and decoration craft costs into
blades_lib/src/craft_inputs.json.

Why: alchemy (potions, poisons) and Workshop decoration crafts charged nothing on this
server (craft.rs: "Alchemy / decoration craft: still LENIENT"). Retail charged the
recipe's `_inputs` (gold f8d27767 as a wallet currency, the rest backpack materials)
per batch unit when the craft started, the same rule as a forge craft.

Source: the client's `AlchemyRecipeList` and `DecorationRecipeList` MonoBehaviours,
read from an AssetRipper YAML export of the retail bundles (outside git):

  python3 script/extract_craft_inputs.py \
      <export>/ExportedProject/Assets/MonoBehaviour/AlchemyRecipeList.asset \
      <export>/ExportedProject/Assets/MonoBehaviour/DecorationRecipeList.asset \
      --smithing <export>/ExportedProject/Assets/MonoBehaviour/SmithingRecipeList.asset \
      --out blades_lib/src/craft_inputs.json

Identity checks (the script refuses to write unless all hold):
  * every recipe's `_duration` and crafting type equal recipe_durations.json and every
    output equals recipe_outputs.json (both extracted independently from the APK with
    UnityPy);
  * with --smithing, the same parser run over `SmithingRecipeList` reproduces
    smithing_inputs.json's inputs for all 617 recipes exactly, so the input parsing is
    the APK's own data.
Retail check (capture snapshot 2026-06-07): brew 16538 (recipe e8034051, batch 1) took
6/4/2/8 materials and 1,090 gold; decoration craft 17250 (Ancient Tree, 6d164b3d) took
25 + 10 materials and 22,500 gold, both exactly this table's inputs.
"""
import argparse, hashlib, json, re, sys
from pathlib import Path

ENTRY_SPLIT = re.compile(r"^  - ", re.M)
INPUT = re.compile(r"_itemTemplate:\n\s+_uid:\n\s+_id: ([0-9a-f-]{36})(?:\n\s+.*?)*?\n\s+_quantity: (\d+)")
OUTPUT = re.compile(r"_itemTemplate:\n\s+_uid:\n\s+_id: ([0-9a-f-]{36})")


def parse(text):
    body = text.split("  _recipes:\n", 1)[1]
    out = {}
    for e in ENTRY_SPLIT.split(body)[1:]:
        rid = re.search(r"^    _uid:\n      _id: ([0-9a-f-]{36})", e, re.M)
        if not rid:
            continue
        dur = re.search(r"^    _duration: ([\d.]+)", e, re.M)
        batch = re.search(r"^    _maxBatchSize: (\d+)", e, re.M)
        ins_txt = e.split("    _inputs:", 1)[1].split("    _outputs:", 1)[0] if "    _inputs:" in e else ""
        out_txt = e.split("    _outputs:", 1)[1] if "    _outputs:" in e else ""
        ins = {}
        for t, q in INPUT.findall(ins_txt):
            if int(q) > 0:
                ins[t] = ins.get(t, 0) + int(q)
        outs = OUTPUT.findall(out_txt)
        out[rid.group(1)] = {
            "durationSecs": int(float(dur.group(1))) if dur else None,
            "maxBatchSize": int(batch.group(1)) if batch else 1,
            "outputItemTemplateId": outs[0] if outs else None,
            "inputs": dict(sorted(ins.items())),
        }
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("alchemy")
    ap.add_argument("decoration")
    ap.add_argument("--smithing", help="SmithingRecipeList.asset, to cross-check the parser")
    ap.add_argument("--out", default="blades_lib/src/craft_inputs.json")
    ap.add_argument("--durations", default="blades_lib/src/recipe_durations.json")
    ap.add_argument("--outputs", default="blades_lib/src/recipe_outputs.json")
    ap.add_argument("--smithing-json", default="blades_lib/src/smithing_inputs.json")
    a = ap.parse_args()

    dur = json.loads(Path(a.durations).read_text())["recipes"]
    outs = json.loads(Path(a.outputs).read_text())
    outs = outs.get("recipes", outs)
    bad = 0
    recipes, shas = {}, {}
    for path, kind in ((a.alchemy, "Alchemy"), (a.decoration, "DecorationCrafting")):
        raw = Path(path).read_bytes()
        shas[Path(path).name] = hashlib.sha256(raw).hexdigest()
        for rid, r in parse(raw.decode()).items():
            want = dur.get(rid) or {}
            o = outs.get(rid) or {}
            o_t = o.get("outputItemTemplateId") if isinstance(o, dict) else o
            problems = []
            if want.get("craftingType") != kind:
                problems.append(f"type {want.get('craftingType')} != {kind}")
            if want.get("seconds") != r["durationSecs"]:
                problems.append(f"duration {r['durationSecs']} != {want.get('seconds')}")
            if o_t != r["outputItemTemplateId"]:
                problems.append(f"output {r['outputItemTemplateId']} != {o_t}")
            if not r["inputs"]:
                problems.append("no inputs")
            if problems:
                bad += 1
                if bad <= 8:
                    print(f"{rid}: " + "; ".join(problems), file=sys.stderr)
            recipes[rid] = {"craftingType": kind, "maxBatchSize": r["maxBatchSize"],
                            "outputItemTemplateId": r["outputItemTemplateId"], "inputs": r["inputs"]}

    smithing_check = "not run"
    if a.smithing:
        mine = parse(Path(a.smithing).read_text())
        theirs = json.loads(Path(a.smithing_json).read_text())["recipes"]
        diff = [rid for rid in theirs if (mine.get(rid) or {}).get("inputs") != dict(sorted(theirs[rid]["inputs"].items()))]
        if diff or len(mine) != len(theirs):
            bad += 1
            print(f"smithing cross-check: {len(diff)} of {len(theirs)} differ, {len(mine)} parsed; e.g. {diff[:3]}",
                  file=sys.stderr)
        smithing_check = f"the same parser reproduces smithing_inputs.json for all {len(theirs)} recipes"

    if bad:
        sys.exit(f"refusing to write: {bad} identity checks fail")
    recipes = dict(sorted(recipes.items()))
    counts = {k: sum(1 for r in recipes.values() if r["craftingType"] == k) for k in ("Alchemy", "DecorationCrafting")}
    doc = {
        "_meta": {
            "description": "Alchemy / DecorationCrafting recipe id -> the inputs ONE batch unit consumes when the "
                           "craft starts (x batchSize; gold f8d27767 is a wallet currency, the rest backpack "
                           "materials), the recipe's max batch size and its output template.",
            "source": "retail AlchemyRecipeList / DecorationRecipeList MonoBehaviours (AssetRipper YAML export "
                      "of the retail bundles)",
            "assetSha256": shas,
            "producedBy": "script/extract_craft_inputs.py",
            "identityCheck": "durations and crafting types equal recipe_durations.json, outputs equal "
                             "recipe_outputs.json; " + smithing_check,
            "retailCheck": "capture 16538 (brew e8034051, batch 1) and 17250 (decoration 6d164b3d) consumed "
                           "exactly these inputs",
            "recipeCounts": counts,
        },
        "recipes": recipes,
    }
    meta = json.dumps(doc["_meta"], indent=1)
    rows = ",\n".join(f" {json.dumps(k)}: {json.dumps(v, separators=(',', ':'))}" for k, v in recipes.items())
    Path(a.out).write_text("{\n \"_meta\": " + meta + ",\n \"recipes\": {\n" + rows + "\n }\n}\n")
    print(f"wrote {len(recipes)} recipes ({counts}) to {a.out}")


if __name__ == "__main__":
    main()
