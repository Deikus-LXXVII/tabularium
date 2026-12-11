use anyhow::{anyhow, bail, Result};
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::Path;
use zstd::zstd_safe::{self, CParameter, DParameter, InBuffer, OutBuffer};

pub fn compress(data: &[u8], level: i32) -> Result<Vec<u8>> {
    Ok(zstd::bulk::compress(data, level)?)
}

pub fn decompress(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    zstd::stream::read::Decoder::new(data)?.read_to_end(&mut out)?;
    Ok(out)
}

pub fn open_read(path: &Path) -> Result<zstd::stream::read::Decoder<'static, BufReader<File>>> {
    Ok(zstd::stream::read::Decoder::new(File::open(path)?)?)
}

pub fn read_all(path: &Path) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    open_read(path)?.read_to_end(&mut out)?;
    Ok(out)
}

pub fn write_file(path: &Path, level: i32, fill: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    let file = File::create(path)?;
    let mut encoder = zstd::stream::write::Encoder::new(file, level)?;
    fill(&mut encoder)?;
    let file = encoder.finish()?;
    file.sync_all()?;
    Ok(())
}

fn window_log(data_len: usize, key_len: usize) -> u32 {
    let longest = data_len.max(key_len) as u64;
    let bits = 64 - longest.leading_zeros();
    (bits + 1).clamp(20, 31)
}

fn check(code: zstd_safe::SafeResult) -> Result<usize> {
    code.map_err(|err| anyhow!("zstd: {}", zstd_safe::get_error_name(err)))
}

pub fn compress_prefix_delta(data: &[u8], key: &[u8], level: i32) -> Result<Vec<u8>> {
    let mut cctx = zstd_safe::CCtx::create();
    check(cctx.set_parameter(CParameter::CompressionLevel(level)))?;
    check(cctx.set_parameter(CParameter::ChecksumFlag(true)))?;
    check(cctx.set_parameter(CParameter::EnableLongDistanceMatching(true)))?;
    check(cctx.set_parameter(CParameter::WindowLog(window_log(data.len(), key.len()))))?;
    check(cctx.ref_prefix(key))?;
    let mut out: Vec<u8> = Vec::with_capacity(zstd_safe::compress_bound(data.len()));
    check(cctx.compress2(&mut out, data))?;
    Ok(out)
}

pub fn decompress_prefix_delta(frame: &[u8], key: &[u8]) -> Result<Vec<u8>> {
    let mut dctx = zstd_safe::DCtx::create();
    check(dctx.set_parameter(DParameter::WindowLogMax(31)))?;
    check(dctx.ref_prefix(key))?;
    let capacity = match zstd_safe::get_frame_content_size(frame) {
        Ok(Some(size)) => size as usize,
        _ => frame.len().saturating_mul(4).max(1 << 16),
    };
    let mut out: Vec<u8> = Vec::with_capacity(capacity.max(1));
    let mut input = InBuffer::around(frame);
    loop {
        if out.len() == out.capacity() {
            out.reserve(out.capacity().max(1 << 16));
        }
        let consumed_before = input.pos();
        let produced_before = out.len();
        let start = out.len();
        let hint = {
            let mut output = OutBuffer::around_pos(&mut out, start);
            check(dctx.decompress_stream(&mut output, &mut input))?
        };
        if hint == 0 {
            break;
        }
        let stalled = input.pos() == consumed_before && out.len() == produced_before;
        if stalled && out.len() < out.capacity() {
            bail!("zstd: truncated delta frame");
        }
    }
    Ok(out)
}
