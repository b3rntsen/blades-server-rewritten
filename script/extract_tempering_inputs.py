#!/usr/bin/env python3
"""Extract what each retail temper costs into blades_lib/src/tempering_inputs.json.

Why: tempering on this server charged nothing (craft.rs: "A temper charges nothing").
Retail charges, per target level, the TemperingRecipe's `_levels[level - 1]._inputs`
(gold f8d27767 as a wallet currency, the rest backpack materials) when the temper starts.

Source: the client's `TemperingRecipeList` MonoBehaviour (571 recipes, 10 levels each),
read from an AssetRipper YAML export of the retail bundles (outside git):

  python3 script/extract_tempering_inputs.py \
      <export>/ExportedProject/Assets/MonoBehaviour/TemperingRecipeList.asset \
      --out blades_lib/src/tempering_inputs.json

Identity check: every level's `_duration` must equal recipe_durations.json (extracted
independently from the APK with UnityPy), or the script refuses to write.
"""
import argparse, hashlib, json, re, sys
from pathlib import Path

ENTRY_SPLIT = re.compile(r"^  - ", re.M)
LEVEL_SPLIT = re.compile(r"^    - _duration: ", re.M)
INPUT = re.compile(r"_itemTemplate:\n\s+_uid:\n\s+_id: ([0-9a-f-]{36})(?:\n\s+.*?)*?\n\s+_quantity: (\d+)")


def uid_after(chunk, field):
    m = re.search(r"^    " + field + r":\n(?:      .*\n)*?      _uid:\n        _id: ([0-9a-f-]{36})", chunk, re.M) \
        or re.search(r"^    " + field + r":\n      _id: ([0-9a-f-]{36})", chunk, re.M)
    return m.group(1) if m else None


def parse(text):
    body = text.split("  _recipes:\n", 1)[1]
    out = {}
    for e in ENTRY_SPLIT.split(body)[1:]:
        rid = re.search(r"^    _uid:\n      _id: ([0-9a-f-]{36})", e, re.M)
        tpl = uid_after(e, "_inputItemType")
        if not rid or not tpl or "    _levels:\n" not in e:
            continue
        levels = []
        for lv in LEVEL_SPLIT.split(e.split("    _levels:\n", 1)[1])[1:]:
            secs = int(float(lv.split("\n", 1)[0].strip()))
            ins = {}
            for t, q in INPUT.findall(lv):
                if int(q) > 0:
                    ins[t] = ins.get(t, 0) + int(q)
            levels.append({"durationSecs": secs, "inputs": dict(sorted(ins.items()))})
        out[rid.group(1)] = {"inputItemType": tpl, "levels": levels}
    return dict(sorted(out.items()))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("asset")
    ap.add_argument("--out", default="blades_lib/src/tempering_inputs.json")
    ap.add_argument("--durations", default="blades_lib/src/recipe_durations.json")
    a = ap.parse_args()
    raw = Path(a.asset).read_bytes()
    recipes = parse(raw.decode())
    dur = json.loads(Path(a.durations).read_text())["recipes"]
    bad = 0
    for rid, r in recipes.items():
        want = dur.get(rid)
        got = [l["durationSecs"] for l in r["levels"]]
        lv = want.get("levelSeconds") if isinstance(want, dict) else None
        if lv is None or [int(x) for x in lv] != got:
            bad += 1
            if bad <= 5:
                print(f"duration mismatch {rid}: asset {got} vs recipe_durations {want}", file=sys.stderr)
        if not all(l["inputs"] for l in r["levels"]):
            bad += 1
            print(f"{rid}: a level with no inputs", file=sys.stderr)
    if bad:
        sys.exit(f"refusing to write: {bad} recipes fail the identity check")
    doc = {
        "_meta": {
            "description": "TemperingRecipe id -> the item template it tempers and, per target level "
                           "(levels[temperingLevel - 1]), the inputs a temper consumes when it starts "
                           "(gold f8d27767 is a wallet currency, the rest backpack materials) and its duration.",
            "source": "retail TemperingRecipeList MonoBehaviour (AssetRipper YAML export of the retail bundles)",
            "assetSha256": hashlib.sha256(raw).hexdigest(),
            "producedBy": "script/extract_tempering_inputs.py",
            "identityCheck": "every level's durationSecs equals recipe_durations.json levelSeconds",
        },
        "recipes": recipes,
    }
    meta = json.dumps(doc["_meta"], indent=1)
    rows = ",\n".join(f" {json.dumps(k)}: {json.dumps(v, separators=(',', ':'))}" for k, v in recipes.items())
    Path(a.out).write_text("{\n \"_meta\": " + meta + ",\n \"recipes\": {\n" + rows + "\n }\n}\n")
    print(f"wrote {len(recipes)} tempering recipes to {a.out}")


if __name__ == "__main__":
    main()
