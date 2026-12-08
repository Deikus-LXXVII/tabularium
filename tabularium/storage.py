"""Atomic zstd packing, delta compression against keyframes, and integrity verification."""

import hashlib
import io
import json
import os
import stat
import sys
import time
from pathlib import Path

from tabularium import config
from tabularium.config import (
    CHUNK,
    DELTA_MAGIC,
    DELTA_SHARE,
    PACK_AFTER,
    PACK_LEVEL,
    PACK_MIN,
    PACK_VERSIONS_AFTER,
    SHA1_NAME,
    UNREADABLE,
)
from tabularium.zstd_compat import (
    ZstdError,
    compress_prefix_delta,
    decompress_prefix_delta,
    open_zstd_read,
    open_zstd_write,
)


def sha_file(path: Path) -> str:
    digest = hashlib.sha1()
    with open(path, "rb") as handle:
        while chunk := handle.read(CHUNK):
            digest.update(chunk)
    return digest.hexdigest()


def fsync_write(path: Path, mode: str, chunks) -> None:
    with open(path, mode) as handle:
        for chunk in chunks:
            handle.write(chunk)
        handle.flush()
        os.fsync(handle.fileno())


def chunks_of(handle):
    while chunk := handle.read(CHUNK):
        yield chunk


def same_stat(first, second) -> bool:
    return (first.st_size, first.st_mtime_ns) == (second.st_size, second.st_mtime_ns)


def starts_with(src_handle, old_path: Path, size: int) -> bool:
    with open(old_path, "rb") as old_handle:
        while size:
            block = old_handle.read(min(CHUNK, size))
            if not block or block != src_handle.read(len(block)):
                return False
            size -= len(block)
    return True


def on_its_volume(root: Path) -> bool:
    parts = Path(root).resolve().parts
    return not (len(parts) > 2 and parts[1] == "Volumes") or os.path.ismount(Path(*parts[:3]))


def packed_path(root: Path, plain: Path) -> Path:
    *dirs, name = plain.relative_to(root).parts
    return root.joinpath("packed", *(directory + ".d" for directory in dirs), name + ".zst")


def plain_path(root: Path, packed: Path) -> Path:
    *dirs, name = packed.relative_to(root / "packed").parts
    return root.joinpath(*(directory.removesuffix(".d") for directory in dirs), name.removesuffix(".zst"))


def delta_path(root: Path, plain: Path) -> Path:
    return packed_path(root, plain).with_suffix(".zsd")


def kept_somewhere(root: Path, plain: Path) -> bool:
    return plain.exists() or packed_path(root, plain).exists() or delta_path(root, plain).exists()


def open_kept(root: Path, plain: Path):
    if plain.exists():
        return open(plain, "rb")
    packed = packed_path(root, plain)
    if packed.exists() or not delta_path(root, plain).exists():
        return io.BytesIO(read_kept(root, plain))
    return io.BytesIO(read_delta(root, delta_path(root, plain)))


def read_kept(root: Path, plain: Path) -> bytes:
    if plain.exists():
        return plain.read_bytes()
    with open_zstd_read(packed_path(root, plain)) as handle:
        return handle.read()


LEGACY_DELTA_MAGICS = (b"MADELTA1",)


def delta_header(blob: bytes) -> tuple[str, bytes]:
    matched = None
    for magic in (DELTA_MAGIC, *LEGACY_DELTA_MAGICS):
        if blob.startswith(magic):
            matched = magic
            break
    if matched is None:
        raise ZstdError("not a delta")
    name_len = blob[len(matched)]
    start = len(matched) + 1
    return blob[start : start + name_len].decode(), blob[start + name_len :]


def delta_base(path: Path) -> str:
    max_magic = max(len(m) for m in (DELTA_MAGIC, *LEGACY_DELTA_MAGICS))
    with open(path, "rb") as handle:
        return delta_header(handle.read(max_magic + 256))[0]


def make_delta(data: bytes, key_name: str, key: bytes) -> bytes:
    frame = compress_prefix_delta(data, key, level=PACK_LEVEL)
    return DELTA_MAGIC + bytes([len(key_name)]) + key_name.encode() + frame


def apply_delta(blob: bytes, key: bytes) -> bytes:
    return decompress_prefix_delta(delta_header(blob)[1], key)


def read_delta(root: Path, path: Path, keys: dict | None = None) -> bytes:
    blob = path.read_bytes()
    name = delta_header(blob)[0]
    if not SHA1_NAME.fullmatch(name):
        raise ZstdError(f"{path}: bad keyframe name")
    if keys is None or name not in keys:
        key = read_kept(root, plain_path(root, path.with_suffix(".zst")).parent / name)
        if keys is not None:
            keys.clear()
            keys[name] = key
    else:
        key = keys[name]
    return apply_delta(blob, key)


def unpack(root: Path, plain: Path) -> None:
    packed = packed_path(root, plain)
    if not packed.exists():
        return
    tmp = root / "tmp" / f"{os.getpid()}.unpack"
    tmp.parent.mkdir(exist_ok=True)
    with open_zstd_read(packed) as handle:
        fsync_write(tmp, "wb", chunks_of(handle))
    if plain.exists():
        with open(plain, "rb") as handle:
            agree = starts_with(handle, tmp, tmp.stat().st_size)
        kind, *rest = plain.relative_to(root).parts
        if agree:
            tmp.unlink()
        elif kind == "files":
            target = root.joinpath("versions", *rest, sha_file(tmp))
            if kept_somewhere(root, target):
                tmp.unlink()
            else:
                target.parent.mkdir(parents=True, exist_ok=True)
                os.replace(tmp, target)
        else:
            tmp.unlink()
            raise OSError(f"{plain} and its compressed copy differ; both kept, neither touched")
    else:
        plain.parent.mkdir(parents=True, exist_ok=True)
        os.replace(tmp, plain)
    packed.unlink()


def unpack_tree(root: Path, plain_dir: Path) -> None:
    for dirpath, _, names in os.walk(packed_path(root, plain_dir / "x").parent):
        for name in names:
            unpack(root, plain_path(root, Path(dirpath, name)))


def pack_file(root: Path, plain: Path) -> int:
    unpack(root, plain)
    packed = packed_path(root, plain)
    tmp = root / "tmp" / f"{os.getpid()}.pack"
    tmp.parent.mkdir(exist_ok=True)
    before = hashlib.sha1()
    with open(plain, "rb") as src, open(tmp, "wb") as raw:
        with open_zstd_write(raw, level=PACK_LEVEL) as out:
            for chunk in chunks_of(src):
                before.update(chunk)
                out.write(chunk)
        raw.flush()
        os.fsync(raw.fileno())
    size = plain.stat().st_size
    after, total_read = hashlib.sha1(), 0
    with open_zstd_read(tmp) as handle:
        for chunk in chunks_of(handle):
            after.update(chunk)
            total_read += len(chunk)
    if (after.digest(), total_read) != (before.digest(), size):
        tmp.unlink()
        raise OSError(f"{plain}: the compressed copy does not read back; left as it was")
    saved = size - tmp.stat().st_size
    if saved <= 0:
        tmp.unlink()
        return 0
    st = plain.stat()
    os.utime(tmp, ns=(st.st_atime_ns, st.st_mtime_ns))
    packed.parent.mkdir(parents=True, exist_ok=True)
    os.replace(tmp, packed)
    plain.unlink()
    return saved


def keyframe_uses(packed_dir: Path) -> dict[str, int]:
    uses: dict[str, int] = {}
    if packed_dir.is_dir():
        for delta_file in packed_dir.glob("*.zsd"):
            try:
                name = delta_base(delta_file)
            except UNREADABLE:
                continue
            uses[name] = uses.get(name, 0) + 1
    return uses


def latest_keyframe(root: Path, folder: Path, uses: dict[str, int]):
    packed_dir = packed_path(root, folder / "x").parent
    if not packed_dir.is_dir():
        return None
    candidates = []
    for zst_file in packed_dir.glob("*.zst"):
        name = zst_file.name.removesuffix(".zst")
        if SHA1_NAME.fullmatch(name) and not zst_file.with_suffix(".zsd").exists():
            candidates.append((zst_file.stat().st_mtime, name, zst_file))
    if not candidates:
        return None
    _, name, zst_file = max(candidates)
    if uses.get(name, 0) >= config.KEYFRAME_EVERY or zst_file.stat().st_size > config.DELTA_MAX:
        return None
    key = read_kept(root, folder / name)
    if hashlib.sha1(key).hexdigest() != name or not config.DELTA_MIN <= len(key) <= config.DELTA_MAX:
        return None
    return name, key, zst_file.stat().st_size


def pack_versions(root: Path, folder: Path, names: list[str], stats: dict) -> None:
    packed_dir = packed_path(root, folder / "x").parent
    try:
        uses = keyframe_uses(packed_dir)
        key = latest_keyframe(root, folder, uses)
    except UNREADABLE as exc:
        stats["errors"] += 1
        print(f"pack {folder}: keyframe: {type(exc).__name__}: {exc}", file=sys.stderr)
        uses, key = keyframe_uses(packed_dir), None
    for name in names:
        plain = folder / name
        try:
            st = plain.stat()
            data = None
            if (
                name not in uses
                and not packed_path(root, plain).exists()
                and key
                and key[0] != name
                and uses.get(key[0], 0) < config.KEYFRAME_EVERY
            ):
                data = plain.read_bytes()
                if hashlib.sha1(data).hexdigest() == name:
                    blob = make_delta(data, key[0], key[1])
                    if len(blob) < DELTA_SHARE * len(data) * key[2] / len(key[1]):
                        target = delta_path(root, plain)
                        tmp = root / "tmp" / f"{os.getpid()}.delta"
                        tmp.parent.mkdir(exist_ok=True)
                        fsync_write(tmp, "wb", [blob])
                        if apply_delta(tmp.read_bytes(), key[1]) != data or not same_stat(plain.stat(), st):
                            tmp.unlink()
                            raise OSError(f"{plain}: the delta does not read back; left as it was")
                        os.utime(tmp, ns=(st.st_atime_ns, st.st_mtime_ns))
                        target.parent.mkdir(parents=True, exist_ok=True)
                        os.replace(tmp, target)
                        plain.unlink()
                        uses[key[0]] = uses.get(key[0], 0) + 1
                        stats["deltas"] += 1
                        stats["saved"] += len(data) - len(blob)
                        continue
            saved = pack_file(root, plain)
            stats["packed"] += bool(saved)
            stats["saved"] += saved
            if saved and name not in uses and SHA1_NAME.fullmatch(name):
                data = data if data is not None else read_kept(root, plain)
                if hashlib.sha1(data).hexdigest() == name:
                    key = (name, data, packed_path(root, plain).stat().st_size)
        except UNREADABLE as exc:
            stats["errors"] += 1
            print(f"pack {plain}: {type(exc).__name__}: {exc}", file=sys.stderr)


def pack(root: Path, age: float = PACK_AFTER, versions_age: float | None = None) -> dict:
    versions_age = min(age, PACK_VERSIONS_AFTER) if versions_age is None else versions_age
    stats = {"packed": 0, "deltas": 0, "saved": 0, "errors": 0}
    now = time.time()
    for kind, limit in (("files", age), ("versions", versions_age)):
        for dirpath, _, names in os.walk(root / kind):
            due = []
            for name in names:
                plain = Path(dirpath, name)
                try:
                    st = plain.lstat()
                except OSError as exc:
                    stats["errors"] += 1
                    print(f"pack {plain}: {type(exc).__name__}: {exc}", file=sys.stderr)
                    continue
                if stat.S_ISREG(st.st_mode) and st.st_size >= PACK_MIN and now - st.st_mtime >= limit:
                    due.append((st.st_mtime, name, st.st_size))
            due.sort()
            big = [
                name
                for _, name, size in due
                if kind == "versions" and config.DELTA_MIN <= size <= config.DELTA_MAX and SHA1_NAME.fullmatch(name)
            ]
            delta_candidates = set(big)
            for _, name, _ in due:
                if name in delta_candidates:
                    continue
                plain = Path(dirpath, name)
                try:
                    saved = pack_file(root, plain)
                    stats["packed"] += bool(saved)
                    stats["saved"] += saved
                except UNREADABLE as exc:
                    stats["errors"] += 1
                    print(f"pack {plain}: {type(exc).__name__}: {exc}", file=sys.stderr)
            if big:
                pack_versions(root, Path(dirpath), big, stats)
    return stats


def holds(root: Path, plain: Path, digest: str) -> bool:
    packed, delta = packed_path(root, plain), delta_path(root, plain)
    try:
        hasher = hashlib.sha1()
        if packed.exists():
            with open_zstd_read(packed) as handle:
                for chunk in chunks_of(handle):
                    hasher.update(chunk)
        elif delta.exists():
            hasher.update(read_delta(root, delta))
        else:
            return False
        return hasher.hexdigest() == digest
    except UNREADABLE:
        return False


def keep_version(root: Path, store: str, rel: str, dst: Path) -> None:
    digest = sha_file(dst)
    target = root / "versions" / store / rel / digest
    target.parent.mkdir(parents=True, exist_ok=True)
    if not target.exists() and not holds(root, target, digest):
        os.link(dst, target)


def make_room(root: Path, store: str, rel: str) -> None:
    base = root / "files" / store
    for parent in reversed(Path(rel).parents[:-1]):
        unpack(root, base / parent)
        if (base / parent).is_file():
            keep_version(root, store, parent.as_posix(), base / parent)
            (base / parent).unlink()
    unpack_tree(root, base / rel)
    if (base / rel).is_dir():
        target = root / "versions" / store / rel / f"was-a-directory-{time.time_ns()}"
        target.parent.mkdir(parents=True, exist_ok=True)
        os.rename(base / rel, target)


def verify(root: Path, whole: bool = False, report=print) -> dict:
    stats = {"deltas": 0, "whole": 0, "bad": 0, "redundant": 0, "redundant_bytes": 0}
    for dirpath, _, names in os.walk(root / "packed" / "versions.d"):
        folder = Path(dirpath)
        deltas = sorted(name for name in names if name.endswith(".zsd"))
        bases = set()
        keys: dict[str, bytes] = {}
        for name in deltas:
            path = folder / name
            try:
                bases.add(delta_base(path))
                valid = hashlib.sha1(read_delta(root, path, keys)).hexdigest() == name.removesuffix(".zsd")
            except UNREADABLE as exc:
                valid = False
                report(f"verify {path}: {type(exc).__name__}: {exc}")
            stats["deltas"] += 1
            if not valid:
                stats["bad"] += 1
                report(f"BAD delta {path}")
            elif (folder / (name.removesuffix(".zsd") + ".zst")).exists():
                stats["redundant"] += 1
                stats["redundant_bytes"] += (folder / (name.removesuffix(".zsd") + ".zst")).stat().st_size
        for name in names:
            if whole and name.endswith(".zst") and SHA1_NAME.fullmatch(name.removesuffix(".zst")):
                stats["whole"] += 1
                if not holds(root, plain_path(root, folder / name), name.removesuffix(".zst")):
                    stats["bad"] += 1
                    report(f"BAD whole {folder / name}")
        for name in bases:
            if (folder / (name + ".zsd")).exists() and (folder / (name + ".zst")).exists():
                stats["redundant"] -= 1
                stats["redundant_bytes"] -= (folder / (name + ".zst")).stat().st_size
    return stats
