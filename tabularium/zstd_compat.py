"""Zstandard compatibility layer for Python 3.14+ stdlib and Python 3.11-3.13 zstandard."""

from contextlib import contextmanager
from pathlib import Path
from typing import BinaryIO, Iterator

try:
    from compression import zstd as _stdlib_zstd

    HAS_STDLIB_ZSTD = True
except ImportError:
    _stdlib_zstd = None
    HAS_STDLIB_ZSTD = False

if HAS_STDLIB_ZSTD:
    ZstdError = _stdlib_zstd.ZstdError
else:
    import zstandard as _zstandard

    ZstdError = _zstandard.ZstdError


def compress(data: bytes, level: int = 6) -> bytes:
    if HAS_STDLIB_ZSTD:
        return _stdlib_zstd.compress(data, level=level)
    return _zstandard.ZstdCompressor(level=level).compress(data)


def decompress(data: bytes) -> bytes:
    if HAS_STDLIB_ZSTD:
        return _stdlib_zstd.decompress(data)
    dctx = _zstandard.ZstdDecompressor()
    try:
        return dctx.decompress(data)
    except _zstandard.ZstdError:
        with dctx.stream_reader(data) as reader:
            return reader.read()


@contextmanager
def open_zstd_read(path: Path) -> Iterator[BinaryIO]:
    if HAS_STDLIB_ZSTD:
        with _stdlib_zstd.open(path, "rb") as handle:
            yield handle
    else:
        with open(path, "rb") as raw:
            with _zstandard.ZstdDecompressor().stream_reader(raw) as reader:
                yield reader


@contextmanager
def open_zstd_write(raw_handle: BinaryIO, level: int = 6) -> Iterator[BinaryIO]:
    if HAS_STDLIB_ZSTD:
        with _stdlib_zstd.ZstdFile(raw_handle, "w", level=level) as writer:
            yield writer
    else:
        with _zstandard.ZstdCompressor(level=level).stream_writer(raw_handle, closefd=False) as writer:
            yield writer


def compress_prefix_delta(data: bytes, key: bytes, level: int = 9) -> bytes:
    window_log = min(31, max(20, max(len(data), len(key)).bit_length() + 1))
    if HAS_STDLIB_ZSTD:
        cp = _stdlib_zstd.CompressionParameter
        options = {
            cp.compression_level: level,
            cp.checksum_flag: 1,
            cp.enable_long_distance_matching: 1,
            cp.window_log: window_log,
        }
        return _stdlib_zstd.compress(
            data,
            options=options,
            zstd_dict=_stdlib_zstd.ZstdDict(key, is_raw=True).as_prefix,
        )
    params = _zstandard.ZstdCompressionParameters(
        compression_level=level,
        write_checksum=True,
        enable_ldm=True,
        window_log=window_log,
    )
    cctx = _zstandard.ZstdCompressor(
        compression_params=params,
        dict_data=_zstandard.ZstdCompressionDict(key, dict_type=_zstandard.DICT_TYPE_RAWCONTENT),
    )
    return cctx.compress(data)


def decompress_prefix_delta(frame: bytes, key: bytes) -> bytes:
    if HAS_STDLIB_ZSTD:
        dp = _stdlib_zstd.DecompressionParameter
        return _stdlib_zstd.decompress(
            frame,
            zstd_dict=_stdlib_zstd.ZstdDict(key, is_raw=True).as_prefix,
            options={dp.window_log_max: 31},
        )
    dctx = _zstandard.ZstdDecompressor(
        max_window_size=1 << 31,
        dict_data=_zstandard.ZstdCompressionDict(key, dict_type=_zstandard.DICT_TYPE_RAWCONTENT),
    )
    return dctx.decompress(frame)
