# Adding brand-new bundles (`add_bundle.py`)

Every other tool in `tools/bundle-reskin/` **replaces** a bundle the client
already knows. `add_bundle.py` **adds** bundles it has never seen, such as one
you built in your own Unity project (a new dungeon piece, a banner, a prop). It
can also replace stock bundles in the same pack. The output is an ordinary
asset pack (a `pack.json` plus files named by hash), the same shape
`build_pack_v2.py` writes, so it is delivered like any other pack and
`asset_pack_compose.py` layers it with other packs.

## The three rules

1. **Append, don't insert.** A new bundle goes at the **end** of the
   `_ExtraData` table and after the last record, and at a new manifest index
   above the highest stock one. Never at its alphabetical position. Why is
   under [The `_ExtraData` format](#the-_extradata-format-fully-decoded): a
   bundle's table position is a number that about 93,000 other references and
   every export group point at, so inserting one shifts the slot index of every
   bundle after it and silently retargets those references.
2. **Unique prefab (asset) paths.** The asset paths in a bundle's `_ExtraData`
   record are how the client finds which bundle holds an asset. Build your
   content under its own folder (for example `Assets/Mods/MyDungeon/...`), not
   at a path a stock bundle already exports. `add_bundle.py` refuses a path
   that a stock bundle (or another added bundle) already lists, compared
   case-insensitively.
3. **Unique CAB names.** The file inside a bundle (`CAB-<hash>`) must differ
   from every stock bundle's, or Unity refuses to load both. A fresh build from
   your own Unity project gives you a unique one. Copying a stock bundle and
   editing it does **not**: rename the CAB too (the test's `make_new_bundle`
   shows how with UnityPy).

The tool enforces rule 1 itself (it only ever appends) and rule 2 (it checks
the paths). Rule 3 is up to how you build the bundle.

## Something must need it

The client never asks for a bundle by name out of the blue. It downloads a
bundle because the manifest says another bundle it is loading **depends on
it**. So every added bundle needs at least one `--needed-by <existing bundle>`,
either directly or through another added bundle. Pick a bundle that is loaded
where you want your content available. For example, `kit_mainmenu_sab` is
loaded at the title screen. The tool refuses a bundle that nothing would ever
request.

## Worked example

You built `my_banner_sab` in Unity 2019.4 (the game's version, `2019.4.37f1`,
for Android, LZ4). Its prefab uses the game's shaders, so it depends on
`shaders_sab`. The town should pull it in, so `town_textures_sab` needs it.

```sh
cd tools/bundle-reskin
pip install -r requirements.txt        # UnityPy
./fetch_pack_inputs.py --from-dir <mirror>/Android   # manifest_stock.bin, android_extradata.bin, hashes, sizes

./add_bundle.py \
  --manifest manifest_stock.bin --extradata android_extradata.bin \
  --id my-banner-r1 --name "My banner (r1)" \
  --description "Adds a banner prefab to the town." \
  --add my_banner_sab=~/unity/Build/Android/my_banner_sab \
    --depends-on shaders_sab \
    --needed-by town_textures_sab
```

Output:

```
  + my_banner_sab                    3f0c…  (48211 bytes)  index 1719 / slot 1698  needed by town_textures_sab
  self-check: 1698 stock + 1 added bundles found by hash; stock records byte-identical (0 replaced); composer accepts the layer
  manifest 9a1e…   extradata 51c7…
  wrote …/pack-my-banner-r1/pack.json
```

`index 1719` is the manifest index (stock indices have gaps; the new one is
above the highest). `slot 1698` is the `_ExtraData` table position: one past
the last stock slot, because it was appended.

Then deliver `pack-my-banner-r1/` the way the README's "Delivering a pack"
section describes, or compose it with your other packs first:

```sh
python3 asset_pack_compose.py manifest_stock.bin android_extradata.bin \
    pack-my-banner-r1/ pack-other/ --out composed/
```

### More options

| flag | meaning |
| --- | --- |
| `--add NAME=FILE` | a new bundle (repeatable). The name must be lower-case, as Unity writes it, and must not be a stock name. |
| `--depends-on B` | the preceding `--add` depends on `B` (stock or added). Unity loads `B` first. |
| `--needed-by B` | `B` (stock or added) depends on the preceding `--add`, so loading `B` fetches it. |
| `--asset-path P` | asset paths written into its `_ExtraData` record (repeatable). Default: the bundle's own container paths, read with UnityPy. |
| `--replace NAME=FILE` | also replace a stock bundle in the same pack, exactly as `build_pack_v2.py` does. Needs `--sizes bundle_sizes.json`. |
| `--platform iOS` | build against the iOS stock pair. Pass the iOS manifest and `_ExtraData`. |
| `--out DIR` | output folder (default `pack-<id>/`). |

`--depends-on`, `--needed-by` and `--asset-path` attach to the `--add` before
them, so several bundles go in one command:

```sh
./add_bundle.py --manifest manifest_stock.bin --extradata android_extradata.bin \
  --id my-banners-r1 --name "Banners" \
  --add my_banner_mats_sab=build/my_banner_mats_sab --needed-by my_banner_sab \
  --add my_banner_sab=build/my_banner_sab --needed-by town_textures_sab \
  --replace kit_mainmenu_sab=out/kit_mainmenu_sab --sizes bundle_sizes.json
```

## What it writes

**Manifest** (UnityPy):

- `AssetBundleNames` gets each new name at a new index above the highest stock
  index, in name order. Nothing is renumbered.
- `AssetBundleInfos` gets Hash128 = md5 of the file (the rule used for every
  authored bundle) and the `--depends-on` set.
- each `--needed-by` bundle gets the new index added to its dependency set.

**`_ExtraData`**: the count goes up by one per added bundle. The new Hash128
is **appended** to the table, and its record is appended after the last stock
record: `size` = file size, `crc = 0` ("do not verify"), the asset paths, and
no asset-dependency pairs. Every stock record stays byte-for-byte identical,
and the tool checks that.

After writing, the tool re-reads both files. It checks that every old and new
bundle is found by hash, that the counts match, that the stock records are
unchanged, and that `asset_pack_compose.py` accepts the pack as a layer.

## The `_ExtraData` format, fully decoded

The client reads it in `AssetBundleManifestExtraData.Deserialize`. This parse
consumes the real Android file (1,772,399 bytes) to the last byte:

```
u32 version (1) | u16 N
Hash128[N]                          table; a bundle's INDEX is its slot
u16 P | P x (LEB128 len + UTF-8)    pool of dependency asset paths
N records, in table order:
    u32 size | u32 crc | u16 asset count
    per asset: LEB128 len + UTF-8 path | u16 k | k x (u16 bundle, u16 path)
u16 G | G x (16-byte Uid | u32 download mask | u16 n | n x u16 bundle)   export groups
```

**The "reference pairs" are per-asset dependencies.** `(bundle, path)` means
"this asset needs `pool[path]`, which lives in the bundle in table slot
`bundle`". That is `BundleAssetDependencies.AddDependency(assetName,
dependencyBundle, dependencyName)` in the il2cpp dump. The check against the
real file: if `bundle` is read as a table position, the named bundle owns the
path in about 97% of 92,907 pairs (for example `character_bandit_sab` ->
`Assets/BGS/Art/Character/Bandit/...`). If it is read as a manifest index, it
owns the path in 0.01%. `tests/test_add_bundle.py` pins this when the real
stock pair is available.

Two consequences:

- **Appended, not inserted alphabetically.** The client keys the table by
  Hash128 in a `Dictionary`, so order does not matter for lookups. But every
  pair and every export group refers to table **positions**. Inserting a new
  name in the middle shifts every later slot by one, so ~93,000 references
  would have to be renumbered and most stock records would change. Miss one
  and an asset silently loads its dependency from the wrong bundle.
- **Added bundles carry no pairs.** That is the safe value. Bundle-level
  loading comes from the manifest's `--depends-on`. The pairs are extra
  per-asset bookkeeping, and 4,848 stock assets have none. The record format
  supports them, but the composer refuses pairs that point at an added bundle
  (they would need renumbering when packs combine).

## Layering with other packs

`asset_pack_compose.py` handles adding layers. It proves them structurally:
both files are fully parsed, the appended tail must be exactly the declared
added bundles, and the manifest is compared field by field. When it composes,
it appends every layer's added bundles in one global name order, so the result
depends only on the set of layers, never their order. Two packs adding the same
name, or the same bytes (Hash128), conflict, like two packs replacing the same
bundle.

## Tests

```sh
cd tools/bundle-reskin
python3 -m pytest tests/
```

The default run uses a miniature but structurally real stock pair built in the
test (no game data) and covers the composer, the refusals and `locate_exact`.
With UnityPy installed and the real stock files in `$ADD_BUNDLE_STOCK_DIR` (or
next to `add_bundle.py`): `manifest_stock.bin`, `android_extradata.bin`,
`bundle_sizes.json`, `bisect/wwise_sb_bandit.orig` and `bisect/audio_sab.orig`
(`./fetch_pack_inputs.py --from-dir <mirror>/Android wwise_sb_bandit audio_sab`),
it also runs `add_bundle.py` end to end on the real pair.

## Limitations

- The asset paths default to UnityPy's container keys, which are lower-case.
  Stock records use the original case. Pass `--asset-path` with the original
  case if it matters. Nothing found so far looks paths up case-sensitively for
  a bundle with no pairs.
- Both platforms: build an iOS pack against the iOS pair. The `_ExtraData`
  files are per platform.
