#!/usr/bin/env python3
"""Regenerate `server/src/town_rules.json`: the town rules the client enforces
from its own data and the server did not have (client6 town spec, gaps S5/S6).

  * siteGroups — every `BuildingSiteGroup` in the district level prefab, keyed by
    its persistent uid (= the town's segment id / a building's segmentGroupId):
        numberOfSites          how many sites the group has (= lotsCleared length)
        allowedBuildingTypes   the types its build list offers
        permanent              not clearable by the player
        upgradableByPlayer     offers Upgrade
  * questGates — per building type, from `BuildingConstructionData`:
        requiredToClear        `_requiredToClearQuestIds` (gates destroy)
        styles[s][level]       `_styles[s]._levels[level]._requiredQuestIds`
                               (gates place / upgrade TO that level in style s)
    Only types with at least one gate are written.

Input is the AssetRipper export of the APK (YAML), as produced for client6:

    python3 script/extract_town_rules.py \\
        --level  <Export>/Assets/export/resources/levels_districts_towndistrict_0/Levels_Districts_TownDistrict_0_Level.prefab \\
        --construction <Export>/Assets/bgs/scriptableobjects/BuildingConstructionData.asset

Stdlib only. The output is embedded in the server (`include_str!`), so a code
merge ships it.
"""
import argparse
import json
import os
import re

OUT_DEFAULT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "server", "src", "town_rules.json")
DOC = re.compile(r"^--- !u!(\d+) &(-?\d+).*$", re.M)
LINE = re.compile(r"^(\s*)(- )?([A-Za-z_][\w]*):\s?(.*)$")


def parse(text):
    return _Parser(text.splitlines()).doc()


class _Parser:
    """Recursive-descent over indentation; robust for Unity's YAML subset."""

    def __init__(self, lines):
        self.lines = [l for l in lines if l.strip() and not l.lstrip().startswith(("%", "---"))]
        self.i = 0

    def doc(self):
        return self.block(0)

    def indent(self, l):
        return len(l) - len(l.lstrip(" "))

    def block(self, ind):
        if self.i >= len(self.lines):
            return None
        l = self.lines[self.i]
        if self.indent(l) < ind:
            return None
        if l.lstrip().startswith("- "):
            return self.seq(self.indent(l))
        return self.map(self.indent(l))

    def seq(self, ind):
        out = []
        while self.i < len(self.lines):
            l = self.lines[self.i]
            if self.indent(l) != ind or not l.lstrip().startswith("- "):
                break
            rest = l.lstrip()[2:]
            m = LINE.match(" " * (ind + 2) + rest)
            if m and not rest.startswith("{"):
                # the item is a map whose first key sits on the dash line
                self.lines[self.i] = " " * (ind + 2) + rest
                out.append(self.map(ind + 2))
            else:
                out.append(rest)
                self.i += 1
        return out

    def map(self, ind):
        out = {}
        while self.i < len(self.lines):
            l = self.lines[self.i]
            if self.indent(l) != ind or l.lstrip().startswith("- "):
                break
            m = LINE.match(l)
            if not m:
                self.i += 1
                continue
            key, val = m.group(3), m.group(4).strip()
            self.i += 1
            if val == "":
                nxt = self.lines[self.i] if self.i < len(self.lines) else ""
                ni = self.indent(nxt)
                if nxt and (ni > ind or (ni == ind and nxt.lstrip().startswith("- "))):
                    out[key] = self.block(ni)
                else:
                    out[key] = None
            elif val == "[]":
                out[key] = []
            else:
                out[key] = val
        return out


def docs(text):
    heads = list(DOC.finditer(text))
    for i, h in enumerate(heads):
        end = heads[i + 1].start() if i + 1 < len(heads) else len(text)
        yield h.group(2), text[h.end():end]


def uid(p):
    return ((p or {}).get("_uid") or {}).get("_id") if isinstance(p, dict) else None


def uids(lst):
    return [u for u in (uid(x) for x in (lst or [])) if u and u != "0"]


def site_groups(level_text):
    persistent, groups = {}, []
    for fid, body in docs(level_text):
        if "_allowedBuildingTypes:" in body:
            groups.append(parse(body)["MonoBehaviour"])
        elif "_uid:" in body and "MonoBehaviour:" in body and body.count("\n") < 20:
            mb = parse(body)["MonoBehaviour"]
            if uid(mb):
                persistent[fid] = uid(mb)
    out = {}
    for g in groups:
        ref = re.search(r"fileID: (-?\d+)", g.get("_persistentUid") or "")
        gid = persistent.get(ref.group(1)) if ref else None
        if not gid:
            continue
        out[gid] = {
            "numberOfSites": int(g["_numberOfSites"]),
            "allowedBuildingTypes": sorted(uids(g.get("_allowedBuildingTypes"))),
            "permanent": g.get("_permanent") == "1",
            "upgradableByPlayer": g.get("_upgradableByPlayer") == "1",
        }
    return dict(sorted(out.items()))


def quest_gates(construction_text):
    root = parse(construction_text)["MonoBehaviour"]
    out = {}
    for t in root["_templateList"]:
        type_id = uid(t["_typePointer"])
        clear = uids(t.get("_requiredToClearQuestIds"))
        styles = {}
        for s in t.get("_styles") or []:
            per_level = [uids(lv.get("_requiredQuestIds")) for lv in (s.get("_levels") or [])]
            if any(per_level):
                styles[uid(s["_stylePointer"])] = per_level
        if clear or styles:
            out[type_id] = {"editorName": t.get("_editorName"), "requiredToClear": clear,
                            "styles": dict(sorted(styles.items()))}
    return dict(sorted(out.items()))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--level", required=True)
    ap.add_argument("--construction", required=True)
    ap.add_argument("--out", default=OUT_DEFAULT)
    a = ap.parse_args()
    with open(a.level, encoding="utf-8") as f:
        groups = site_groups(f.read())
    with open(a.construction, encoding="utf-8") as f:
        gates = quest_gates(f.read())
    with open(a.out, "w", encoding="utf-8") as f:
        json.dump({"_meta": {"generator": "script/extract_town_rules.py",
                             "source": "AssetRipper export: Levels_Districts_TownDistrict_0_Level.prefab + "
                                       "BuildingConstructionData.asset"},
                   "siteGroups": groups, "questGates": gates}, f, indent=1)
        f.write("\n")
    print(f"{len(groups)} site groups, {len(gates)} gated building types -> {a.out}")


if __name__ == "__main__":
    main()
