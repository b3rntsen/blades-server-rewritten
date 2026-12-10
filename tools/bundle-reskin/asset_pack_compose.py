#!/usr/bin/env python3
"""Compose several asset packs into ONE manifest + ``_ExtraData`` pair.

Why this exists: an audience used to point at exactly one pack, so putting
"Halloween" on beta evicted "Inventory cap 9999" and keeping both meant
hand-building a combined pack. Packs are now **layers** — independent sets of
bundle overrides — and an audience is the set of layers enabled for it. The
client still reads one manifest and one ``_ExtraData``, so something has to
merge the layers' variants into one pair. This is that something.

Stdlib only, Python 3.9+, so it can run on a server that has no UnityPy (the
original deployment ran it inside the bundle-mirror service).

## It replays edits, it does not locate anything

A pack builder (``tools/bundle-reskin/build_pack_v2.py``) already did the hard
part on a workstation: it found each bundle's ``_ExtraData`` record with
``extradata.locate`` (anchors, path-list tail, size tolerance) and repointed the
manifest with UnityPy. Its ``_ExtraData`` differs from stock in exactly the
bytes it edited, in place. So the composer diffs each layer's ``_ExtraData``
against stock and **replays those bytes**, after proving that every changed
byte is explained by the layer's own declaration:

* hash table — one aligned 16-byte slot per declared bundle, now holding that
  bundle's new hash; the stock hash that slot held is the bundle's OLD hash;
* records — every changed byte lies in an 8-byte ``size, crc`` window that
  reads ``(served size of that bundle, 0)``, and the windows appear in the same
  order as the bundles' table slots (records follow table order).

The manifest cannot be diffed — UnityPy re-serialises the SerializedFile on
save, so the variant's layout moves (measured: data offset 4096 -> 4000). Its
half is carried as "old hash -> new hash" on the STOCK manifest, where the old
hash comes from the ``_ExtraData`` slot above and must occur exactly once in
the stock manifest. The variant manifest must name each new hash once, no
longer name the old one, and still name every undeclared bundle's stock hash —
so a variant that repointed something it does not declare is refused rather
than having that change silently dropped.

Anything unexplained refuses that layer. There is no size search over the stock
file anywhere here: a coincidental hit is impossible because only bytes the
builder changed are ever candidates.

## Packs that ADD bundles (tools/bundle-reskin/add_bundle.py)

A declared bundle the stock manifest does not name is an added bundle. Its
`_ExtraData` hash is appended after the last table slot and its record after
the last record (format below, at ``parse_extradata``), so the file grows and
the byte diff above cannot apply. Such a layer is proven structurally instead:
both files are parsed in full, the appended tail must be exactly the declared
added bundles (in name order, record = served size, crc 0), cutting it out must
leave a file the in-place rules accept for the layer's replaced bundles, and
the manifest is compared field by field (``ManifestFile``) -- every stock entry
unchanged except a declared replacement's hash and dependency sets that only
gained added bundles. Composition appends every layer's added bundles in one
global name order and rewrites the AssetBundleManifest object, so the result
still depends only on the set of layers. A set with no added bundle takes
exactly the old code path and produces exactly the old bytes.

## Added bundles may JOIN export groups

The client downloads a group's bundles up front
(``ExportGroupBundleDownloadFilter``), and registers prefab names per package
from ``gameplaymetadata``'s GlobalResourceList, each SceneResourceList naming
its export group (measured with Frida, 2026-12-10; docs/custom-gear.md). A new
prefab bundle needs both: its package listed there, and its bundle in the
group. So an adding layer may append its added bundles' table slots to
existing groups. Nothing else in the section may change: the group count, every
group's Uid and download mask, and every stock member list (in order) stay
byte-for-byte; a group may only GROW by added slots of the same layer, once
each. Composition renumbers those slots with the bundles (global name order)
and appends them to the same groups, so an untouched group stays byte-identical
and a joined one is its stock bytes plus the new members at the end. The client
reads a group into a ``HashSet<Hash128>``, so member order carries no meaning.

## Why the manifest needs a container rewrite

The manifest is a UnityFS bundle whose payload is LZ4-compressed, so a byte
diff of the FILE says nothing. We decompress both, diff the payload, patch the
stock payload, and write the container back with the stock header, flags and
block layout. A block whose content changed is re-encoded as a literal-only LZ4
block — valid LZ4 by the format spec (a stream may end in a literal run and
need contain no match), so the compression flags the client already accepts
stay exactly as they were. Unchanged blocks are copied verbatim.

## Determinism is the versioning

Output depends only on the stock pair and the SET of layers, never their order
or the time, so an unchanged composition always yields the same bytes, the same
md5 and therefore the same bundle version (a mirror can key its version
ledger on that md5). One layer on its own is returned verbatim — the
exact files the builder produced — so today's single-pack audiences keep their
current hash and version across the upgrade.

    python3 asset_pack_compose.py STOCK_MANIFEST STOCK_EXTRADATA \\
        PACK_DIR [PACK_DIR ...] --out DIR
"""

import hashlib
import json
import os
import struct
import sys

#: Refuse to inflate anything bigger. The real manifest payload is ~170 KB; a
#: pack file is attacker-adjacent input parsed by a root process.
MAX_PAYLOAD = 64 * 1024 * 1024

HASH_LEN = 16


class ComposeError(Exception):
    """A layer cannot be used, or two layers cannot be used together."""


class LayerConflict(ComposeError):
    """Two layers touch the same bundle or the same bytes. Never resolved here."""


# ---------------------------------------------------------------------------
# LZ4 block format
# ---------------------------------------------------------------------------

def lz4_decompress(src, size):
    """Decode one LZ4 block into exactly `size` bytes, or raise ComposeError."""
    if size > MAX_PAYLOAD:
        raise ComposeError("LZ4 block claims %d bytes" % size)
    out = bytearray()
    i, n = 0, len(src)
    while i < n:
        token = src[i]
        i += 1
        lit = token >> 4
        if lit == 15:
            while True:
                if i >= n:
                    raise ComposeError("truncated LZ4 literal length")
                b = src[i]
                i += 1
                lit += b
                if b != 255:
                    break
        if i + lit > n:
            raise ComposeError("truncated LZ4 literals")
        out += src[i:i + lit]
        i += lit
        if i >= n:
            break  # the last sequence is literals only
        if i + 2 > n:
            raise ComposeError("truncated LZ4 match offset")
        offset = src[i] | (src[i + 1] << 8)
        i += 2
        if offset == 0 or offset > len(out):
            raise ComposeError("bad LZ4 match offset")
        mlen = token & 15
        if mlen == 15:
            while True:
                if i >= n:
                    raise ComposeError("truncated LZ4 match length")
                b = src[i]
                i += 1
                mlen += b
                if b != 255:
                    break
        mlen += 4
        if len(out) + mlen > size:
            raise ComposeError("LZ4 block overruns its declared size")
        start = len(out) - offset
        if offset >= mlen:
            out += out[start:start + mlen]
        else:  # overlapping copy: byte by byte is the defined behaviour
            for k in range(mlen):
                out.append(out[start + k])
    if len(out) != size:
        raise ComposeError("LZ4 block is %d bytes, header says %d" % (len(out), size))
    return bytes(out)


def lz4_literal_block(data):
    """`data` as a valid LZ4 block made of one literal run and no match."""
    n = len(data)
    if n < 15:
        return bytes([n << 4]) + data
    out = bytearray([0xF0])
    rest = n - 15
    while rest >= 255:
        out.append(255)
        rest -= 255
    out.append(rest)
    return bytes(out) + data


# ---------------------------------------------------------------------------
# UnityFS container
# ---------------------------------------------------------------------------

def _cstring(buf, pos):
    end = buf.find(b"\0", pos)
    if end < 0:
        raise ComposeError("unterminated string in UnityFS header")
    return buf[pos:end], end + 1


def _align(pos, to=16):
    return (pos + to - 1) // to * to


def _inflate(data, flags, size):
    kind = flags & 0x3F
    if kind == 0:
        if len(data) != size:
            raise ComposeError("uncompressed block size mismatch")
        return bytes(data)
    if kind in (2, 3):
        return lz4_decompress(data, size)
    raise ComposeError("unsupported UnityFS compression %d" % kind)


def _deflate(data, flags):
    kind = flags & 0x3F
    if kind == 0:
        return data
    if kind in (2, 3):
        return lz4_literal_block(data)
    raise ComposeError("unsupported UnityFS compression %d" % kind)


def _deflate_or_store(data, flags):
    """`data` encoded for a block whose flags are `flags`, and the flags to write.

    A literal-only LZ4 block is always LONGER than its input (a token plus
    length bytes). For a full 128 KiB block that makes the compressed block
    exceed the block size, and Unity refuses it: "Failed to decompress data for
    the AssetBundle …/Manifests/…" on 2026-09-24, the first time two packs were
    layered (a Pixel stuck on 0-1000-2). The bytes were valid LZ4 — a reference
    decoder read every block — so the limit is Unity's buffer, not the format.

    So when encoding would not make the block smaller, store it UNCOMPRESSED
    and clear the compression bits for that block. UnityFS carries compression
    per block (and separately for the block directory), so an uncompressed
    block among LZ4HC ones is ordinary for the format; every unchanged block
    keeps its original bytes and flags.
    """
    comp = _deflate(data, flags)
    if (flags & 0x3F) and len(comp) >= len(data):
        return bytes(data), flags & ~0x3F
    return comp, flags


class UnityFS(object):
    """Just enough of a UnityFS bundle to swap bytes inside its payload."""

    def __init__(self, raw, max_payload=MAX_PAYLOAD):
        # Every malformed input must surface as ComposeError: callers drop
        # the layer on that, and anything else escapes as "resolver crashed".
        try:
            self._parse(bytes(raw), max_payload)
        except ComposeError:
            raise
        except (struct.error, IndexError, ValueError, OverflowError, MemoryError) as e:
            raise ComposeError("malformed UnityFS bundle: %s" % e)

    def _parse(self, raw, max_payload):
        self.raw = raw
        buf = self.raw
        sig, pos = _cstring(buf, 0)
        if sig != b"UnityFS":
            raise ComposeError("not a UnityFS bundle")
        (self.fmt,) = struct.unpack_from(">I", buf, pos)
        pos += 4
        _, pos = _cstring(buf, pos)  # player version
        _, pos = _cstring(buf, pos)  # engine revision
        self.size_at = pos
        size, csize, usize, flags = struct.unpack_from(">qIII", buf, pos)
        pos += 20
        if size != len(buf):
            raise ComposeError("UnityFS says %d bytes, file is %d" % (size, len(buf)))
        if flags & 0x80:
            # Directory at the end of the file. Never seen in this game's
            # bundles; refusing is cheaper than an untested writer.
            raise ComposeError("UnityFS directory-at-end layout is not supported")
        self.flags = flags
        self.header_end = pos
        if self.fmt >= 7:
            pos = _align(pos)
        self.info_at = pos
        if usize > 1024 * 1024:
            raise ComposeError("UnityFS directory claims %d bytes" % usize)
        info = _inflate(buf[pos:pos + csize], flags, usize)
        pos += csize
        if flags & 0x200:
            pos = _align(pos)
        self.data_at = pos

        self.info_hash = info[:16]
        (nblocks,) = struct.unpack_from(">i", info, 16)
        if not 0 < nblocks <= (len(info) - 20) // 10:
            raise ComposeError("UnityFS declares %d blocks its directory cannot hold"
                               % nblocks)
        p = 20
        self.blocks = []
        for _ in range(nblocks):
            bu, bc, bf = struct.unpack_from(">IIH", info, p)
            p += 10
            self.blocks.append((bu, bc, bf))
        self.nodes_raw = info[p:]
        # Checked BEFORE inflating anything: a small upload of 0xFF runs can
        # otherwise inflate to the cap on a 4 GB box.
        if sum(b[0] for b in self.blocks) > max_payload:
            raise ComposeError("UnityFS payload too large")

        chunks, at = [], self.data_at
        for bu, bc, bf in self.blocks:
            if at + bc > len(buf):
                raise ComposeError("UnityFS block runs past the end of the file")
            chunks.append(_inflate(buf[at:at + bc], bf, bu))
            at += bc
        self.block_payloads = chunks
        self.payload = b"".join(chunks)

    #: Unity's own block size for LZ4 bundles; a new block is never larger.
    BLOCK = 128 * 1024

    def with_payload(self, payload, nodes_raw=None):
        """The same container holding `payload`.

        Same length: the original block layout, unchanged blocks copied byte
        for byte. A different length (a manifest that gained bundles) needs the
        caller to pass `nodes_raw` with the file node's new size; the blocks
        that still hold the same bytes at the same place are kept and the rest
        of the payload is cut into new blocks of at most 128 KiB.
        """
        if len(payload) != len(self.payload):
            if nodes_raw is None:
                raise ComposeError("payload length changed")
        elif payload == self.payload and nodes_raw in (None, self.nodes_raw):
            return self.raw
        nodes_raw = self.nodes_raw if nodes_raw is None else nodes_raw
        buf = self.raw
        plan, at, src = [], 0, self.data_at
        for (bu, bc, bf), old in zip(self.blocks, self.block_payloads):
            if at + bu > len(payload):
                break
            plan.append((bu, bf, buf[src:src + bc] if payload[at:at + bu] == old else None))
            at += bu
            src += bc
        if at < len(payload):
            # Every block after the first changed one is re-cut; the flags of
            # the original last block are the template.
            while plan and plan[-1][2] is None:
                at -= plan.pop()[0]
            template = self.blocks[min(len(plan), len(self.blocks) - 1)][2]
            while at < len(payload):
                n = min(self.BLOCK, len(payload) - at)
                plan.append((n, template, None))
                at += n
        blocks_out, info_blocks, at = [], [], 0
        for bu, bf, verbatim in plan:
            new = payload[at:at + bu]
            at += bu
            if verbatim is not None:
                comp = verbatim
            else:
                comp, bf = _deflate_or_store(new, bf)
            blocks_out.append(comp)
            info_blocks.append(struct.pack(">IIH", bu, len(comp), bf))
        if at != len(payload):
            raise ComposeError("block plan does not cover the payload")
        info = (self.info_hash + struct.pack(">i", len(plan))
                + b"".join(info_blocks) + nodes_raw)
        info_c, head_flags = _deflate_or_store(info, self.flags)

        head = bytearray(buf[:self.size_at])
        head += b"\0" * 20  # size, csize, usize, flags: filled in below
        if self.fmt >= 7:
            head += b"\0" * (_align(len(head)) - len(head))
        head += info_c
        if self.flags & 0x200:
            head += b"\0" * (_align(len(head)) - len(head))
        body = b"".join(blocks_out)
        total = len(head) + len(body)
        struct.pack_into(">qIII", head, self.size_at, total, len(info_c), len(info),
                         head_flags)
        out = bytes(head) + body
        # Read it back. A writer bug here is a manifest no client can open, so
        # it is caught now, on the box, instead of on a player's title screen.
        if UnityFS(out).payload != payload:
            raise ComposeError("rewritten manifest does not read back")
        return out


# ---------------------------------------------------------------------------
# Diffing and per-layer analysis
# ---------------------------------------------------------------------------

def changed_positions(a, b, lo=0, hi=None):
    """Indices in [lo, hi) where equal-length `a` and `b` differ."""
    hi = len(a) if hi is None else hi
    out, step = [], 4096
    for start in range(lo, hi, step):
        end = min(start + step, hi)
        if a[start:end] == b[start:end]:
            continue
        for k in range(start, end):
            if a[k] != b[k]:
                out.append(k)
    return out


def _find_all(blob, needle, lo=0, hi=None):
    hi = len(blob) if hi is None else hi
    hits, at = [], blob.find(needle, lo, hi)
    while at >= 0:
        hits.append(at)
        at = blob.find(needle, at + 1, hi)
    return hits


def _hash_bytes(value):
    try:
        raw = bytes.fromhex(value)
    except (TypeError, ValueError):
        raise ComposeError("not a hash: %r" % (value,))
    if len(raw) != HASH_LEN:
        raise ComposeError("not a Hash128: %r" % (value,))
    return raw


def _extradata_count(blob):
    if len(blob) < 6:
        raise ComposeError("_ExtraData is too short")
    version, count = struct.unpack_from("<IH", blob, 0)
    if version != 1 or not count or 6 + HASH_LEN * count > len(blob):
        raise ComposeError("_ExtraData header is not version 1 with a table")
    return count


# ---------------------------------------------------------------------------
# _ExtraData, fully parsed (needed only for packs that ADD bundles)
# ---------------------------------------------------------------------------
#
# The client's reader is ``AssetBundleManifestExtraData.Deserialize`` (il2cpp
# dump, reference/il2cpp/dump.cs). Decoded against the real Android file, which
# this parse consumes to the last byte:
#
#   u32 version (1) | u16 bundle count N
#   Hash128[N]                    -- table; a bundle's INDEX is its slot here
#   u16 P | P x (LEB128 len, UTF-8) -- pool of dependency asset paths
#   N records, in table order:
#       u32 size | u32 crc | u16 asset count
#       per asset: LEB128 len + UTF-8 path | u16 dep count | dep count x
#                  (u16 bundle index into the TABLE, u16 index into the POOL)
#   u16 G | G x export group: 16-byte Uid | u32 download mask |
#                              u16 n | n x u16 bundle index into the TABLE
#
# A dependency pair therefore reads "this asset needs pool[path] from the
# bundle in table slot [bundle]" -- ``BundleAssetDependencies.AddDependency
# (assetName, dependencyBundle, dependencyName)``. The client keys its entries
# by Hash128 in a Dictionary, so table ORDER is irrelevant to lookups, but
# table POSITION is what every pair and every export group refers to. That is
# why an added bundle is APPENDED to the table (and its record appended after
# the last record): inserting it alphabetically would renumber every index
# after it in ~93,000 pairs and 26 export groups.

#: Bounds for attacker-adjacent input. The real file: 1,698 bundles, a pool of
#: 9,353 paths, at most a few hundred assets in one record.
MAX_ASSETS_PER_RECORD = 16384
MAX_PATH_LEN = 4096


def _leb128(blob, i):
    value, shift = 0, 0
    while True:
        if i >= len(blob):
            raise ComposeError("_ExtraData: truncated LEB128")
        b = blob[i]
        i += 1
        value |= (b & 0x7F) << shift
        if not b & 0x80:
            return value, i
        shift += 7
        if shift > 28:
            raise ComposeError("_ExtraData: LEB128 too long")


def _leb128_bytes(value):
    out = bytearray()
    while True:
        b = value & 0x7F
        value >>= 7
        if value:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


class ExtraDataLayout(object):
    """Where everything in one `_ExtraData` file sits (absolute offsets)."""

    def __init__(self, count, table_end, pool_count, pool_end, records,
                 records_end):
        self.count = count
        self.table_end = table_end
        self.pool_count = pool_count
        self.pool_end = pool_end
        self.records = records          # [(start, end)] in table order
        self.records_end = records_end  # start of the export-group section


def parse_record(blob, at, end=None):
    """One record at `at`: ``(end offset, size, crc, [(path, [(bundle, pool)])])``."""
    end = len(blob) if end is None else end
    if at + 10 > end:
        raise ComposeError("_ExtraData: truncated record")
    size, crc, n = struct.unpack_from("<IIH", blob, at)
    if n > MAX_ASSETS_PER_RECORD:
        raise ComposeError("_ExtraData: record claims %d assets" % n)
    i, assets = at + 10, []
    for _ in range(n):
        length, i = _leb128(blob, i)
        if not 0 < length <= MAX_PATH_LEN or i + length > end:
            raise ComposeError("_ExtraData: bad asset path length")
        path = blob[i:i + length]
        i += length
        if i + 2 > end:
            raise ComposeError("_ExtraData: truncated dependency count")
        (deps,) = struct.unpack_from("<H", blob, i)
        i += 2
        if i + 4 * deps > end:
            raise ComposeError("_ExtraData: truncated dependency list")
        pairs = [struct.unpack_from("<HH", blob, i + 4 * k) for k in range(deps)]
        i += 4 * deps
        assets.append((path, pairs))
    return i, size, crc, assets


def encode_record(size, crc, assets):
    """The bytes of one record. `assets` is ``[(path bytes, [(bundle, pool)])]``."""
    if len(assets) > MAX_ASSETS_PER_RECORD:
        raise ComposeError("too many assets in one record")
    out = bytearray(struct.pack("<IIH", size, crc, len(assets)))
    for path, pairs in assets:
        if isinstance(path, str):
            path = path.encode("utf-8")
        if not 0 < len(path) <= MAX_PATH_LEN:
            raise ComposeError("asset path length %d" % len(path))
        out += _leb128_bytes(len(path)) + path
        out += struct.pack("<H", len(pairs))
        for b, p in pairs:
            out += struct.pack("<HH", b, p)
    return bytes(out)


def parse_extradata(blob):
    """The layout of a whole `_ExtraData`, which must parse to its last byte."""
    try:
        return _parse_extradata(bytes(blob))
    except ComposeError:
        raise
    except (struct.error, IndexError, ValueError, OverflowError) as e:
        raise ComposeError("malformed _ExtraData: %s" % e)


def _parse_extradata(blob):
    count = _extradata_count(blob)
    table_end = 6 + HASH_LEN * count
    if table_end + 2 > len(blob):
        raise ComposeError("_ExtraData: truncated path pool")
    (pool_count,) = struct.unpack_from("<H", blob, table_end)
    i = table_end + 2
    for _ in range(pool_count):
        length, i = _leb128(blob, i)
        if not 0 < length <= MAX_PATH_LEN or i + length > len(blob):
            raise ComposeError("_ExtraData: bad pool path length")
        i += length
    pool_end = i
    records = []
    for _ in range(count):
        end = parse_record(blob, i)[0]
        records.append((i, end))
        i = end
    records_end = i
    if i + 2 > len(blob):
        raise ComposeError("_ExtraData: truncated export groups")
    (groups,) = struct.unpack_from("<H", blob, i)
    i += 2
    for _ in range(groups):
        if i + 22 > len(blob):
            raise ComposeError("_ExtraData: truncated export group")
        (n,) = struct.unpack_from("<H", blob, i + 20)
        i += 22 + 2 * n
    if i != len(blob):
        raise ComposeError("_ExtraData: %d trailing byte(s) after the export groups"
                           % (len(blob) - i))
    return ExtraDataLayout(count, table_end, pool_count, pool_end, records,
                           records_end)


def extradata_append(blob, added):
    """`blob` with bundles appended: `added` is ``[(16-byte hash, record bytes)]``.

    Each hash goes after the last table slot (so it takes the next INDEX) and
    each record after the last record, in the order given. Nothing that was in
    the file moves relative to its own section, and no index changes.
    """
    lay = parse_extradata(blob)
    if lay.count + len(added) > 0xFFFF:
        raise ComposeError("_ExtraData cannot hold %d bundles" % (lay.count + len(added)))
    for h, rec in added:
        if len(h) != HASH_LEN:
            raise ComposeError("not a Hash128")
        if parse_record(rec, 0)[0] != len(rec):
            raise ComposeError("record does not parse to its own length")
    head = blob[:4] + struct.pack("<H", lay.count + len(added))
    return (head + blob[6:lay.table_end] + b"".join(h for h, _ in added)
            + blob[lay.table_end:lay.records_end] + b"".join(r for _, r in added)
            + blob[lay.records_end:])


def parse_export_groups(blob, lay=None):
    """The export groups of a whole `_ExtraData`: ``[(uid16, mask, [table index])]``."""
    blob = bytes(blob)
    lay = lay or parse_extradata(blob)
    i = lay.records_end
    (count,) = struct.unpack_from("<H", blob, i)
    i += 2
    groups = []
    for _ in range(count):
        uid = blob[i:i + HASH_LEN]
        mask, n = struct.unpack_from("<IH", blob, i + HASH_LEN)
        members = list(struct.unpack_from("<%dH" % n, blob, i + 22))
        groups.append((uid, mask, members))
        i += 22 + 2 * n
    return groups


def encode_export_groups(groups):
    """The bytes of an export-group section (inverse of `parse_export_groups`)."""
    out = bytearray(struct.pack("<H", len(groups)))
    for uid, mask, members in groups:
        if len(uid) != HASH_LEN:
            raise ComposeError("export group Uid is not 16 bytes")
        if len(members) > 0xFFFF:
            raise ComposeError("export group cannot hold %d bundles" % len(members))
        out += uid + struct.pack("<IH", mask, len(members))
        out += struct.pack("<%dH" % len(members), *members)
    return bytes(out)


def extradata_join_groups(blob, joins):
    """`blob` with table slots appended to export groups.

    `joins` is ``{group position: [table index]}``. Each index must be a table
    slot of this file that the group does not hold yet; it is appended after
    the group's existing members. Every other byte of the file is unchanged."""
    blob = bytes(blob)
    lay = parse_extradata(blob)
    groups = parse_export_groups(blob, lay)
    out = []
    for g, (uid, mask, members) in enumerate(groups):
        extra = list(joins.get(g, []))
        for x in extra:
            if not 0 <= x < lay.count:
                raise ComposeError("export group %d: slot %d is not in the table" % (g, x))
            if x in members or extra.count(x) > 1:
                raise ComposeError("export group %d already holds slot %d" % (g, x))
        out.append((uid, mask, members + extra))
    stray = [g for g in joins if not 0 <= g < len(groups)]
    if stray:
        raise ComposeError("no export group %d" % stray[0])
    return blob[:lay.records_end] + encode_export_groups(out)


# ---------------------------------------------------------------------------
# The AssetBundleManifest object, read and written without UnityPy
# ---------------------------------------------------------------------------
#
# Adding a bundle grows AssetBundleNames, AssetBundleInfos and the dependency
# sets of the bundles that need it, so the payload changes length and the hash
# swap above is not enough. The manifest's SerializedFile holds two objects
# (the AssetBundle, then the AssetBundleManifest, which runs to the end of the
# file), so the manifest object can be rewritten in place: replace its bytes,
# then fix its size in the object table and the file size in the header.
#
# Its layout (type tree, Unity 2019.4):
#   string m_Name
#   map<int, string> AssetBundleNames        (sorted by key)
#   set<int> AssetBundlesWithVariant
#   map<int, AssetBundleInfo> AssetBundleInfos
#       AssetBundleInfo = Hash128 (16 x u8) + set<int> AssetBundleDependencies
# Strings are i32 length + bytes, padded to 4. Every decode is re-encoded and
# must reproduce the input byte for byte, or the manifest is refused.

MANIFEST_CLASS_ID = 290
MAX_MANIFEST_ENTRIES = 0xFFFF


class _Reader(object):
    def __init__(self, data, pos=0, endian="<"):
        self.data, self.pos, self.e = data, pos, endian

    def take(self, fmt):
        vals = struct.unpack_from(self.e + fmt, self.data, self.pos)
        self.pos += struct.calcsize(self.e + fmt)
        return vals if len(vals) > 1 else vals[0]

    def raw(self, n):
        if n < 0 or self.pos + n > len(self.data):
            raise ComposeError("read past the end")
        out = self.data[self.pos:self.pos + n]
        self.pos += n
        return out

    def cstring(self):
        end = self.data.find(b"\0", self.pos)
        if end < 0:
            raise ComposeError("unterminated string")
        out = self.data[self.pos:end]
        self.pos = end + 1
        return out

    def align(self, base=0):
        self.pos = base + (self.pos - base + 3) // 4 * 4

    def count(self, limit=MAX_MANIFEST_ENTRIES):
        n = self.take("i")
        if not 0 <= n <= limit:
            raise ComposeError("implausible element count %d" % n)
        return n


class ManifestModel(object):
    """The AssetBundleManifest's fields. Hashes are 16 raw bytes."""

    def __init__(self, name, names, variants, infos):
        self.name = name          # bytes
        self.names = names        # [(index, name bytes)]
        self.variants = variants  # [int]
        self.infos = infos        # [(index, hash16, [dependency index])]

    def by_name(self):
        return {n.decode("utf-8", "replace"): i for i, n in self.names}

    def info(self):
        return {i: (h, deps) for i, h, deps in self.infos}


def decode_manifest_object(data):
    r = _Reader(data)

    def string():
        n = r.count(1 << 20)
        s = r.raw(n)
        r.align()
        return s

    name = string()
    names = []
    for _ in range(r.count()):
        idx = r.take("i")
        names.append((idx, string()))
    variants = [r.take("i") for _ in range(r.count())]
    infos = []
    for _ in range(r.count()):
        idx = r.take("i")
        h = r.raw(HASH_LEN)
        deps = [r.take("i") for _ in range(r.count())]
        infos.append((idx, h, deps))
    if r.pos != len(data):
        raise ComposeError("AssetBundleManifest has %d unread byte(s)" % (len(data) - r.pos))
    model = ManifestModel(name, names, variants, infos)
    if encode_manifest_object(model) != data:
        raise ComposeError("AssetBundleManifest does not re-encode to itself")
    return model


def encode_manifest_object(m):
    out = bytearray()

    def string(s):
        out.extend(struct.pack("<i", len(s)) + s)
        out.extend(b"\0" * ((4 - len(s) % 4) % 4))

    string(m.name)
    out += struct.pack("<i", len(m.names))
    for idx, s in m.names:
        out += struct.pack("<i", idx)
        string(s)
    out += struct.pack("<i", len(m.variants))
    for v in m.variants:
        out += struct.pack("<i", v)
    out += struct.pack("<i", len(m.infos))
    for idx, h, deps in m.infos:
        if len(h) != HASH_LEN:
            raise ComposeError("not a Hash128")
        out += struct.pack("<i", idx) + h + struct.pack("<i", len(deps))
        for d in deps:
            out += struct.pack("<i", d)
    return bytes(out)


class ManifestFile(object):
    """The manifest bundle's SerializedFile, with its AssetBundleManifest object
    located through the real object table (never by searching)."""

    def __init__(self, fs):
        try:
            self._parse(fs)
        except ComposeError:
            raise
        except (struct.error, IndexError, ValueError, OverflowError) as e:
            raise ComposeError("malformed manifest SerializedFile: %s" % e)

    def _parse(self, fs):
        self.fs = fs
        p = fs.payload
        r = _Reader(fs.nodes_raw, endian=">")
        if r.take("i") != 1:
            raise ComposeError("manifest bundle must hold exactly one file")
        n_off, n_size, _flags = r.take("qqI")
        if n_off != 0 or n_size != len(p):
            raise ComposeError("manifest file node does not span the payload")
        self.node_size_at = 4 + 8  # within nodes_raw
        r = _Reader(p, endian=">")
        meta_size, file_size, version, data_offset = r.take("IIII")
        if not 17 <= version <= 21:
            raise ComposeError("SerializedFile version %d is not supported" % version)
        if file_size != len(p) or not 0 < data_offset <= file_size:
            raise ComposeError("SerializedFile header does not match the payload")
        endian = "<" if r.raw(4)[0] == 0 else ">"
        r.e = endian
        r.cstring()                       # unity version
        r.take("i")                       # target platform
        tree = r.take("B")
        types = []
        for _ in range(r.count(4096)):
            class_id = r.take("i")
            r.take("B")                   # is stripped
            r.take("h")                   # script type index
            if class_id == 114:           # MonoBehaviour (v16+ rule)
                r.raw(16)                 # script id
            r.raw(16)                     # old type hash
            if tree:
                nodes, strings = r.count(1 << 20), r.count(1 << 24)
                r.raw(nodes * (32 if version >= 19 else 24) + strings)
                if version >= 21:
                    r.raw(4 * r.count(1 << 20))
            types.append(class_id)
        objects = []
        for _ in range(r.count(1 << 20)):
            r.align()
            path_id = r.take("q")
            size_at = r.pos + 4
            start, size, type_index = r.take("IIi")
            if not 0 <= type_index < len(types):
                raise ComposeError("object has no type")
            objects.append((start, size, types[type_index], size_at, path_id))
        if r.pos > 20 + meta_size + 20:
            raise ComposeError("object table runs past the metadata")
        manifests = [o for o in objects if o[2] == MANIFEST_CLASS_ID]
        if len(manifests) != 1:
            raise ComposeError("%d AssetBundleManifest objects" % len(manifests))
        start, size, _, size_at, _ = manifests[0]
        end = data_offset + start + size
        # UnityPy pads the file after the last object (to 8); Unity does not.
        if (max(o[0] for o in objects) != start or not 0 <= file_size - end < 16
                or p[end:].strip(b"\0")):
            raise ComposeError("AssetBundleManifest is not the last object in the file")
        self.endian = endian
        self.obj_start = data_offset + start
        self.obj_size_at = size_at
        self.model = decode_manifest_object(p[self.obj_start:end])

    def rewritten(self, model):
        """The whole manifest bundle holding `model` instead."""
        obj = encode_manifest_object(model)
        p = bytearray(self.fs.payload[:self.obj_start] + obj)
        struct.pack_into(">I", p, 4, len(p))
        struct.pack_into(self.endian + "I", p, self.obj_size_at, len(obj))
        nodes = bytearray(self.fs.nodes_raw)
        struct.pack_into(">q", nodes, self.node_size_at, len(p))
        out = self.fs.with_payload(bytes(p), nodes_raw=bytes(nodes))
        back = ManifestFile(UnityFS(out))
        if encode_manifest_object(back.model) != obj:
            raise ComposeError("rewritten manifest does not read back")
        return out


class Layer(object):
    """One pack's edits, proven against the stock pair."""

    def __init__(self, pack_id, bundles, manifest_slots, table_slots, windows,
                 added=None, needed_by=None, groups=None):
        self.pack_id = pack_id
        self.bundles = bundles              # {name: new hash hex}
        self.manifest_slots = manifest_slots  # {payload offset: 16 new bytes}
        self.table_slots = table_slots      # {table index: 16 new bytes}
        self.windows = windows              # {record offset: 8 new bytes}
        # Bundles the stock manifest does not have: {name: (hash16, [dependency
        # names], record bytes)}, and {stock bundle name: {added names it now
        # depends on}}. Empty for every pack that only replaces.
        self.added = added or {}
        self.needed_by = needed_by or {}
        # {added name: [export group positions it joins]}; empty for most packs.
        self.groups = groups or {}


def analyse_layer(pack_id, stock_fs, stock_ed, manifest, extra, bundles, sizes):
    """Prove `pack_id`'s variant pair is exactly its declared overrides.

    Raises ComposeError, and only ComposeError, for anything wrong with it.
    """
    try:
        return _analyse_layer(pack_id, stock_fs, stock_ed, manifest, extra,
                              bundles, sizes)
    except ComposeError:
        raise
    except (struct.error, IndexError, ValueError, TypeError, AttributeError,
            OverflowError, KeyError) as e:
        raise ComposeError("%s: malformed layer: %s" % (pack_id, e))


def _analyse_layer(pack_id, stock_fs, stock_ed, manifest, extra, bundles, sizes):
    """See `analyse_layer`.

    `bundles` is ``{bundle name: new hash}``; `sizes` is ``{new hash: served
    byte count}`` — the size of the file the mirror will actually serve for it,
    which is what its ``_ExtraData`` record must say.

    ``_ExtraData`` is edited in place by the builder, so it is checked by a
    byte diff. The manifest is NOT: UnityPy re-serialises the whole
    SerializedFile when it saves (on the real manifest the metadata shrinks by 8
    bytes and the data offset moves from 4096 to 4000), so the variant's layout
    says nothing about where the stock hash sits. The manifest half is instead
    carried as "replace the stock hash with the new one", where the stock hash
    is read from the ``_ExtraData`` table slot the builder repointed and must
    occur exactly once in the stock manifest — the two halves have to agree on
    which bundle moved, or the layer is refused.
    """
    if not bundles:
        raise ComposeError("%s declares no bundles" % pack_id)
    if len(extra) != len(stock_ed):
        # Not an in-place edit. The only other shape a pack may have is one
        # that ADDS bundles; anything else is refused in there.
        return _analyse_added_layer(pack_id, stock_fs, stock_ed, manifest, extra,
                                    bundles, sizes)
    return _analyse_inplace_layer(pack_id, stock_fs, stock_ed, manifest, extra,
                                  bundles, sizes)


def _analyse_inplace_layer(pack_id, stock_fs, stock_ed, manifest, extra, bundles,
                           sizes):
    if len(extra) != len(stock_ed):
        raise ComposeError("%s _ExtraData is not the stock length" % pack_id)
    count = _extradata_count(stock_ed)
    if extra[:6] != stock_ed[:6]:
        raise ComposeError("%s _ExtraData header differs from stock" % pack_id)
    table_end = 6 + HASH_LEN * count

    def slot(blob, i):
        return blob[6 + HASH_LEN * i:6 + HASH_LEN * (i + 1)]

    # The hash table: aligned slots, one per declared bundle.
    table_slots, index_of, old_hash = {}, {}, {}
    for name, new_hex in sorted(bundles.items()):
        new = _hash_bytes(new_hex)
        slots = [i for i in range(count) if slot(extra, i) == new]
        if len(slots) != 1:
            raise ComposeError("%s: %s's hash occurs %d times in its _ExtraData table"
                               % (pack_id, name, len(slots)))
        i = slots[0]
        if slot(stock_ed, i) == new:
            raise ComposeError("%s: %s is not repointed in its _ExtraData" % (pack_id, name))
        table_slots[i] = new
        index_of[name] = i
        old_hash[name] = slot(stock_ed, i)
    covered = set()
    for i in table_slots:
        covered.update(range(6 + HASH_LEN * i, 6 + HASH_LEN * (i + 1)))
    stray = [k for k in changed_positions(stock_ed, extra, 0, table_end) if k not in covered]
    if stray:
        raise ComposeError("%s _ExtraData table changes %d byte(s) no declared bundle "
                           "explains" % (pack_id, len(stray)))

    # The records: an 8-byte (size, crc 0) window per bundle, only where the
    # builder changed bytes, in table order.
    # Two bundles of one pack can have the same served size, and then their
    # windows read identically; records follow table order, so the k-th such
    # window belongs to the k-th such bundle by table index.
    by_size = {}
    for name, new_hex in bundles.items():
        size = sizes.get(new_hex.lower())
        if not size:
            raise ComposeError("%s: no served size for %s (%s)" % (pack_id, name, new_hex))
        by_size.setdefault(size, []).append(name)
    windows, found = {}, []
    for size, names in sorted(by_size.items()):
        want = struct.pack("<II", size, 0)
        hits = [o for o in _find_all(extra, want, table_end)
                if stock_ed[o:o + 8] != want]
        if len(hits) != len(names):
            raise ComposeError("%s: %s: %d changed (size %d, crc 0) record(s), need %d"
                               % (pack_id, ", ".join(sorted(names)), len(hits), size,
                                  len(names)))
        for o, name in zip(sorted(hits), sorted(names, key=lambda n: index_of[n])):
            windows[o] = want
            found.append((index_of[name], o, name))
    found.sort()
    offsets = [o for _, o, _ in found]
    if offsets != sorted(offsets):
        raise ComposeError("%s: records are not in table order (%s)"
                           % (pack_id, ", ".join(n for _, _, n in found)))
    for a, b in zip(offsets, offsets[1:]):
        if b - a < 10:  # a record is at least size + crc + u16 path count
            raise ComposeError("%s: two record windows overlap" % pack_id)
    covered = set()
    for o in windows:
        covered.update(range(o, o + 8))
    stray = [k for k in changed_positions(stock_ed, extra, table_end) if k not in covered]
    if stray:
        raise ComposeError("%s _ExtraData records change %d byte(s) no declared bundle "
                           "explains (first at 0x%x)" % (pack_id, len(stray), stray[0]))

    # The manifest. Its payload must be about the stock size (it holds the
    # same entries); anything far bigger is refused before it is inflated.
    try:
        layer_p = UnityFS(manifest, max_payload=2 * len(stock_fs.payload) + 65536).payload
    except ComposeError as e:
        raise ComposeError("%s manifest: %s" % (pack_id, e))
    stock_p = stock_fs.payload
    manifest_slots = {}
    for name, new_hex in sorted(bundles.items()):
        new, old = _hash_bytes(new_hex), old_hash[name]
        if layer_p.count(new) != 1:
            raise ComposeError("%s: %s's new hash occurs %d times in its manifest"
                               % (pack_id, name, layer_p.count(new)))
        if old in layer_p:
            raise ComposeError("%s: its manifest still names %s's stock hash"
                               % (pack_id, name))
        hits = _find_all(stock_p, old)
        if len(hits) != 1:
            raise ComposeError("%s: %s's stock hash occurs %d times in the stock manifest"
                               % (pack_id, name, len(hits)))
        manifest_slots[hits[0]] = new
    # Every bundle the layer does NOT declare must still be named by its stock
    # hash: a variant that repointed something it does not declare would have
    # that change silently dropped here, so it is refused instead.
    undeclared = [i for i in range(count)
                  if i not in table_slots and slot(stock_ed, i) in stock_p
                  and slot(stock_ed, i) not in layer_p]
    if undeclared:
        raise ComposeError("%s manifest repoints %d bundle(s) it does not declare "
                           "(first: stock hash %s)"
                           % (pack_id, len(undeclared), slot(stock_ed, undeclared[0]).hex()))
    return Layer(pack_id, dict(bundles), manifest_slots, table_slots, windows)


def _analyse_added_layer(pack_id, stock_fs, stock_ed, manifest, extra, bundles,
                         sizes):
    """A layer that adds bundles (and may also replace some), proven in full.

    The declared names the stock manifest does not have are the added ones.
    Their `_ExtraData` hashes and records must be exactly the appended tail
    `tools/bundle-reskin/add_bundle.py` writes (in name order, after the last
    stock slot / record). Cutting that tail out must leave a file the in-place
    rules accept for the replaced bundles (or stock itself when there are
    none). The manifest is compared field by field: every stock entry is
    unchanged except a replaced bundle's hash and dependency sets that gained
    added bundles, and the added entries are exactly the declared ones.
    """
    stock_mf = ManifestFile(stock_fs)
    stock_m = stock_mf.model
    stock_idx = stock_m.by_name()
    added = sorted(n for n in bundles if n not in stock_idx)
    replaced = {n: h for n, h in bundles.items() if n in stock_idx}
    if not added:
        raise ComposeError("%s _ExtraData is not the stock length" % pack_id)

    st = parse_extradata(stock_ed)
    try:
        ly = parse_extradata(extra)
    except ComposeError as e:
        raise ComposeError("%s: %s" % (pack_id, e))
    k = len(added)
    if extra[:4] != stock_ed[:4] or ly.count != st.count + k:
        raise ComposeError("%s _ExtraData holds %d bundles; stock %d + %d added"
                           % (pack_id, ly.count, st.count, k))
    shift = HASH_LEN * k
    new_hashes = [_hash_bytes(bundles[n]) for n in added]
    # The client loads the table into a Dictionary<Hash128, ...>: a repeated
    # key throws while it deserialises, which hangs the downloader.
    stock_table = set(stock_ed[6 + HASH_LEN * i:6 + HASH_LEN * (i + 1)]
                      for i in range(st.count))
    declared = new_hashes + [_hash_bytes(h) for h in replaced.values()]
    if len(set(declared)) != len(declared) or stock_table & set(new_hashes):
        raise ComposeError("%s: an added bundle's hash repeats another bundle's hash"
                           % pack_id)
    if extra[st.table_end:st.table_end + shift] != b"".join(new_hashes):
        raise ComposeError("%s: the added hashes are not appended to the table in "
                           "name order" % pack_id)
    if (ly.pool_count != st.pool_count
            or extra[st.table_end + shift:ly.pool_end] != stock_ed[st.table_end:st.pool_end]):
        raise ComposeError("%s: the dependency path pool differs from stock" % pack_id)
    for (a0, a1), (b0, b1) in zip(st.records, ly.records):
        if b0 - a0 != shift or b1 - a1 != shift:
            raise ComposeError("%s: a stock record changed length" % pack_id)
    joins = _export_group_joins(pack_id, stock_ed, st, extra, ly, added)
    added_info = {}
    for name, h, (r0, r1) in zip(added, new_hashes, ly.records[st.count:]):
        _, size, crc, assets = parse_record(extra, r0, r1)
        served = sizes.get(bundles[name].lower())
        if not served or size != served or crc != 0:
            raise ComposeError("%s: %s's record says (%d, crc %d), need (%s, crc 0)"
                               % (pack_id, name, size, crc, served))
        for _, pairs in assets:
            for b, p in pairs:
                # A pair naming an ADDED bundle would need renumbering when
                # layers combine; the builder never writes one.
                if b >= st.count or p >= st.pool_count:
                    raise ComposeError("%s: %s has an asset dependency outside "
                                       "the stock bundles / path pool" % (pack_id, name))
        added_info[name] = (h, extra[r0:r1])

    reduced = (stock_ed[:6] + extra[6:st.table_end]
               + extra[st.table_end + shift:ly.records[st.count - 1][1]]
               + stock_ed[st.records_end:])
    if len(reduced) != len(stock_ed):
        raise ComposeError("%s: _ExtraData does not reduce to the stock length" % pack_id)
    if replaced:
        base = _analyse_inplace_layer(pack_id, stock_fs, stock_ed, manifest, reduced,
                                      replaced, sizes)
    else:
        if reduced != stock_ed:
            raise ComposeError("%s _ExtraData changes stock bytes no declared bundle "
                               "explains" % pack_id)
        base = Layer(pack_id, {}, {}, {}, {})

    # The manifest, field by field.
    try:
        layer_m = ManifestFile(UnityFS(
            manifest, max_payload=2 * len(stock_fs.payload) + 65536)).model
    except ComposeError as e:
        raise ComposeError("%s manifest: %s" % (pack_id, e))
    if layer_m.name != stock_m.name or layer_m.variants != stock_m.variants:
        raise ComposeError("%s manifest: name or variants differ from stock" % pack_id)
    n_stock = len(stock_m.names)
    if layer_m.names[:n_stock] != stock_m.names:
        raise ComposeError("%s manifest renames or renumbers a stock bundle" % pack_id)
    top = max(i for i, _ in stock_m.names)
    tail = layer_m.names[n_stock:]
    if sorted(n.decode("utf-8", "replace") for _, n in tail) != added:
        raise ComposeError("%s manifest adds %s, pack declares %s"
                           % (pack_id, sorted(n.decode("utf-8", "replace") for _, n in tail),
                              added))
    if any(i <= top for i, _ in tail) or len({i for i, _ in tail}) != k:
        raise ComposeError("%s manifest: an added index is not above the stock ones" % pack_id)
    name_of = {i: n.decode("utf-8", "replace") for i, n in layer_m.names}
    s_info, l_info = stock_m.info(), layer_m.info()
    if len(l_info) != len(layer_m.infos) or set(l_info) != set(name_of):
        raise ComposeError("%s manifest: names and infos disagree" % pack_id)
    added_idx = {i for i, _ in tail}
    needed_by = {}
    for i, (h, deps) in s_info.items():
        lh, ldeps = l_info[i]
        name = name_of[i]
        want = _hash_bytes(replaced[name]) if name in replaced else h
        if lh != want:
            raise ComposeError("%s manifest: %s has a hash the pack does not declare"
                               % (pack_id, name))
        if ldeps[:len(deps)] != deps or any(d not in added_idx for d in ldeps[len(deps):]):
            raise ComposeError("%s manifest: %s's dependencies changed beyond the added "
                               "bundles" % (pack_id, name))
        if ldeps[len(deps):]:
            needed_by[name] = set(name_of[d] for d in ldeps[len(deps):])
    out_added = {}
    for i, _ in tail:
        name = name_of[i]
        lh, ldeps = l_info[i]
        if lh != added_info[name][0]:
            raise ComposeError("%s manifest: %s's hash differs from its _ExtraData slot"
                               % (pack_id, name))
        if ldeps != sorted(set(ldeps)):
            raise ComposeError("%s manifest: %s's dependency set is not sorted" % (pack_id, name))
        if i in ldeps:
            raise ComposeError("%s manifest: %s depends on itself" % (pack_id, name))
        unknown = [d for d in ldeps if d not in name_of]
        if unknown:
            raise ComposeError("%s manifest: %s depends on index %d, which names no bundle"
                               % (pack_id, name, unknown[0]))
        out_added[name] = (lh, [name_of[d] for d in ldeps], added_info[name][1])
    return Layer(pack_id, dict(bundles), base.manifest_slots, base.table_slots,
                 base.windows, added=out_added, needed_by=needed_by, groups=joins)


def _export_group_joins(pack_id, stock_ed, st, extra, ly, added):
    """Which export groups each added bundle joins: ``{name: [group position]}``.

    The layer's group section must be the stock one with nothing changed but
    added table slots of THIS layer appended to some groups, each at most once
    per group. Anything else -- a group added, dropped, reordered, its Uid or
    download mask changed, a stock member removed or moved, a stock bundle
    added to a group, an index past the table -- refuses the layer."""
    if extra[ly.records_end:] == stock_ed[st.records_end:]:
        return {}
    try:
        s_groups = parse_export_groups(stock_ed, st)
        l_groups = parse_export_groups(extra, ly)
    except (struct.error, IndexError) as e:
        raise ComposeError("%s: malformed export groups: %s" % (pack_id, e))
    if len(l_groups) != len(s_groups):
        raise ComposeError("%s: the export groups differ from stock (%d groups, stock %d)"
                           % (pack_id, len(l_groups), len(s_groups)))
    joins = {}
    for g, ((su, sm, smem), (lu, lm, lmem)) in enumerate(zip(s_groups, l_groups)):
        if (lu, lm) != (su, sm):
            raise ComposeError("%s: export group %d's Uid or download mask differs from "
                               "stock" % (pack_id, g))
        if lmem[:len(smem)] != smem:
            raise ComposeError("%s: export group %d's stock members changed"
                               % (pack_id, g))
        grown = lmem[len(smem):]
        if len(set(grown)) != len(grown):
            raise ComposeError("%s: export group %d lists a bundle twice" % (pack_id, g))
        for x in grown:
            if not st.count <= x < st.count + len(added):
                raise ComposeError("%s: export group %d gains slot %d, which is not one "
                                   "of this pack's added bundles" % (pack_id, g, x))
            joins.setdefault(added[x - st.count], []).append(g)
    # The parse is exact, but prove it: re-encoding must give the layer's bytes.
    if encode_export_groups(l_groups) != extra[ly.records_end:]:
        raise ComposeError("%s: export groups do not re-encode" % pack_id)
    return joins


def check_conflicts(layers):
    """Raise LayerConflict if any two layers overlap, by name or by byte."""
    owner = {}
    for layer in layers:
        for name in layer.bundles:
            if name in owner:
                raise LayerConflict("%s and %s both override %s"
                                    % (owner[name], layer.pack_id, name))
            owner[name] = layer.pack_id
    # Every new Hash128 becomes a table key; two layers shipping the same
    # bytes under different names would put one key in the table twice.
    hash_owner = {}
    for layer in layers:
        for name, h in layer.bundles.items():
            h = h.lower()
            if h in hash_owner:
                raise LayerConflict("%s (%s) and %s (%s) declare the same hash %s"
                                    % (hash_owner[h][0], hash_owner[h][1],
                                       layer.pack_id, name, h))
            hash_owner[h] = (layer.pack_id, name)
    for field, width in (("manifest_slots", HASH_LEN), ("table_slots", 1),
                         ("windows", 8)):
        claimed = {}
        for layer in layers:
            for at in getattr(layer, field):
                for k in range(at, at + width):
                    if k in claimed:
                        raise LayerConflict("%s and %s edit the same bytes (%s)"
                                            % (claimed[k], layer.pack_id, field))
                    claimed[k] = layer.pack_id


def compose_layers(stock_manifest, stock_extra, layers_input):
    """Merge several packs into one (manifest bytes, _ExtraData bytes).

    `layers_input` is a list of dicts: ``id``, ``manifest`` (bytes), ``extra``
    (bytes), ``bundles`` ({name: hash}), ``sizes`` ({hash: served bytes}).
    One layer is returned verbatim. Raises ComposeError / LayerConflict.
    """
    if not layers_input:
        raise ComposeError("nothing to compose")
    if len(layers_input) == 1:
        only = layers_input[0]
        return bytes(only["manifest"]), bytes(only["extra"])
    stock_fs = UnityFS(stock_manifest)
    _extradata_count(stock_extra)
    layers = [analyse_layer(li["id"], stock_fs, stock_extra, li["manifest"],
                            li["extra"], li["bundles"], li["sizes"])
              for li in sorted(layers_input, key=lambda x: x["id"])]
    check_conflicts(layers)

    payload = bytearray(stock_fs.payload)
    extra = bytearray(stock_extra)
    for layer in layers:
        for at, new in layer.manifest_slots.items():
            payload[at:at + HASH_LEN] = new
        for i, new in layer.table_slots.items():
            extra[6 + HASH_LEN * i:6 + HASH_LEN * (i + 1)] = new
        for at, new in layer.windows.items():
            extra[at:at + 8] = new
    if not any(layer.added for layer in layers):
        return stock_fs.with_payload(bytes(payload)), bytes(extra)
    return _compose_added(stock_fs, bytes(payload), bytes(extra), layers)


def _compose_added(stock_fs, payload, extra, layers):
    """The in-place edits are already in `payload`/`extra`; append the added
    bundles of every layer, in one global name order, so the result depends on
    the set of layers only. Indices: manifest = above the highest stock index;
    `_ExtraData` = the next table slots."""
    mf = ManifestFile(UnityFS(stock_fs.with_payload(payload)))
    m = mf.model
    added = {}
    for layer in layers:
        added.update(layer.added)
    order = sorted(added)
    top = max(i for i, _ in m.names)
    index = dict(m.by_name())
    for j, name in enumerate(order):
        index[name] = top + 1 + j
    info = m.info()
    extra_deps = {}
    for layer in layers:
        for stock_name, names in layer.needed_by.items():
            extra_deps.setdefault(index[stock_name], set()).update(index[n] for n in names)
    infos = []
    for i, h, deps in m.infos:
        if i in extra_deps:
            deps = sorted(set(deps) | extra_deps[i])
        infos.append((i, h, deps))
    names = list(m.names)
    for name in order:
        h, dep_names, _ = added[name]
        missing = [d for d in dep_names if d not in index]
        if missing:
            raise ComposeError("%s depends on %s, which no layer provides"
                               % (name, ", ".join(missing)))
        names.append((index[name], name.encode("utf-8")))
        infos.append((index[name], h, sorted(set(index[d] for d in dep_names))))
    if len(names) > MAX_MANIFEST_ENTRIES:
        raise ComposeError("too many bundles")
    model = ManifestModel(m.name, names, list(m.variants), infos)
    out_manifest = mf.rewritten(model)
    out_extra = extradata_append(extra, [(added[n][0], added[n][2]) for n in order])
    groups = {}
    for layer in layers:
        groups.update(layer.groups)
    if groups:
        first = _extradata_count(extra)     # the first added slot
        joins = {}
        for j, name in enumerate(order):
            for g in groups.get(name, ()):
                joins.setdefault(g, []).append(first + j)
        out_extra = extradata_join_groups(out_extra, joins)
    return out_manifest, out_extra


def md5_hex(data):
    return hashlib.md5(data).hexdigest()


# ---------------------------------------------------------------------------
# Workstation CLI: compose pack folders the way the mirror would, and write the
# result as a pack folder. Useful to inspect a composition before it is live.
# ---------------------------------------------------------------------------

def _load_pack_dir(path):
    with open(os.path.join(path, "pack.json")) as fh:
        desc = json.load(fh)

    def read(h):
        with open(os.path.join(path, h), "rb") as fh:
            return fh.read()

    bundles = {b["bundleName"]: b["bundleHash"].lower() for b in desc["bundles"]}
    sizes = {}
    for b in desc["bundles"]:
        p = os.path.join(path, b["bundleHash"])
        sizes[b["bundleHash"].lower()] = (os.path.getsize(p) if os.path.isfile(p)
                                          else int(b.get("sizeBytes") or 0))
    return desc, {"id": desc["id"], "manifest": read(desc["manifestHash"]),
                  "extra": read(desc["extraDataHash"]), "bundles": bundles,
                  "sizes": sizes}


def main(argv=None):
    import argparse
    ap = argparse.ArgumentParser(description="Compose asset packs into one pair.")
    ap.add_argument("stock_manifest")
    ap.add_argument("stock_extradata")
    ap.add_argument("packs", nargs="+", help="pack folders (each with pack.json)")
    ap.add_argument("--out", required=True, help="directory to write the composed pair")
    args = ap.parse_args(argv)
    with open(args.stock_manifest, "rb") as fh:
        stock_m = fh.read()
    with open(args.stock_extradata, "rb") as fh:
        stock_e = fh.read()
    loaded = [_load_pack_dir(p) for p in args.packs]
    try:
        manifest, extra = compose_layers(stock_m, stock_e, [li for _, li in loaded])
    except ComposeError as e:
        print("refused: %s" % e, file=sys.stderr)
        return 2
    os.makedirs(args.out, exist_ok=True)
    mh, eh = md5_hex(manifest), md5_hex(extra)
    for h, data in ((mh, manifest), (eh, extra)):
        with open(os.path.join(args.out, h), "wb") as fh:
            fh.write(data)
    print("manifest %s (%d bytes)\nextradata %s (%d bytes)\nlayers: %s"
          % (mh, len(manifest), eh, len(extra), ", ".join(sorted(d["id"] for d, _ in loaded))))
    return 0


if __name__ == "__main__":
    sys.exit(main())
