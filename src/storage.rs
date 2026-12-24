use crate::config::{
    is_sha1_name, CHUNK, DELTA_MAGIC, DELTA_MAX, DELTA_MIN, DELTA_SHARE, KEYFRAME_EVERY, LEGACY_DELTA_MAGICS,
    PACK_AFTER, PACK_LEVEL, PACK_MIN, PACK_VERSIONS_AFTER,
};
use crate::zstd_compat;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn sha1_hex(data: &[u8]) -> String {
    hex::encode(Sha1::digest(data))
}

pub fn sha_file(path: &Path) -> Result<String> {
    let mut digest = Sha1::new();
    let mut file = File::open(path)?;
    let mut buffer = vec![0u8; CHUNK];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(hex::encode(digest.finalize()))
}

pub fn fsync_write(path: &Path, append: bool, chunks: &mut dyn Read) -> Result<u64> {
    let mut file = OpenOptions::new().create(true).write(true).append(append).truncate(!append).open(path)?;
    let copied = std::io::copy(chunks, &mut file)?;
    file.flush()?;
    file.sync_all()?;
    Ok(copied)
}

pub fn write_bytes_synced(path: &Path, data: &[u8]) -> Result<()> {
    let mut file = File::create(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

pub fn same_stat(first: &fs::Metadata, second: &fs::Metadata) -> bool {
    first.size() == second.size() && mtime_ns(first) == mtime_ns(second)
}

pub fn mtime_ns(meta: &fs::Metadata) -> i64 {
    meta.mtime() * 1_000_000_000 + meta.mtime_nsec()
}

pub fn mtime_secs(meta: &fs::Metadata) -> f64 {
    meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9
}

pub fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn now_ns() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

pub fn utc_stamp() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

pub fn utc_day() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

pub fn utc_iso_seconds() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn utc_iso_precise() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

pub fn create_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !path.is_dir() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub fn copy_times(target: &Path, meta: &fs::Metadata) -> Result<()> {
    let mut times = FileTimes::new();
    if let Ok(accessed) = meta.accessed() {
        times = times.set_accessed(accessed);
    }
    if let Ok(modified) = meta.modified() {
        times = times.set_modified(modified);
    }
    OpenOptions::new().write(true).open(target)?.set_times(times)?;
    Ok(())
}

pub fn starts_with(src: &mut dyn Read, old_path: &Path, mut size: u64) -> Result<bool> {
    let mut old = File::open(old_path)?;
    let mut old_buf = vec![0u8; CHUNK];
    let mut src_buf = vec![0u8; CHUNK];
    while size > 0 {
        let want = (CHUNK as u64).min(size) as usize;
        let got = read_up_to(&mut old, &mut old_buf[..want])?;
        if got == 0 {
            return Ok(false);
        }
        let src_got = read_up_to(src, &mut src_buf[..got])?;
        if src_got != got || old_buf[..got] != src_buf[..got] {
            return Ok(false);
        }
        size -= got as u64;
    }
    Ok(true)
}

pub fn read_up_to(reader: &mut dyn Read, buffer: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        let read = reader.read(&mut buffer[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

pub fn on_its_volume(root: &Path) -> bool {
    let resolved = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let parts: Vec<Component> = resolved.components().collect();
    let on_volumes = parts.len() > 2 && parts[1].as_os_str() == "Volumes";
    if !on_volumes {
        return true;
    }
    let mount: PathBuf = parts[..3].iter().collect();
    is_mount(&mount)
}

fn is_mount(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else { return false };
    let Some(parent) = path.parent() else { return true };
    match fs::metadata(parent) {
        Ok(parent_meta) => parent_meta.dev() != meta.dev() || parent_meta.ino() == meta.ino(),
        Err(_) => false,
    }
}

fn rel_parts(base: &Path, path: &Path) -> Result<Vec<String>> {
    let rel = path.strip_prefix(base).map_err(|_| anyhow!("{} is not under {}", path.display(), base.display()))?;
    Ok(rel.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect())
}

pub fn packed_path(root: &Path, plain: &Path) -> Result<PathBuf> {
    let parts = rel_parts(root, plain)?;
    let (name, dirs) = parts.split_last().ok_or_else(|| anyhow!("empty archive path"))?;
    let mut out = root.join("packed");
    for dir in dirs {
        out.push(format!("{dir}.d"));
    }
    out.push(format!("{name}.zst"));
    Ok(out)
}

pub fn plain_path(root: &Path, packed: &Path) -> Result<PathBuf> {
    let parts = rel_parts(&root.join("packed"), packed)?;
    let (name, dirs) = parts.split_last().ok_or_else(|| anyhow!("empty packed path"))?;
    let mut out = root.to_path_buf();
    for dir in dirs {
        out.push(dir.strip_suffix(".d").unwrap_or(dir));
    }
    out.push(name.strip_suffix(".zst").unwrap_or(name));
    Ok(out)
}

pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    path.with_extension(suffix.trim_start_matches('.'))
}

pub fn delta_path(root: &Path, plain: &Path) -> Result<PathBuf> {
    Ok(with_suffix(&packed_path(root, plain)?, ".zsd"))
}

pub fn kept_somewhere(root: &Path, plain: &Path) -> bool {
    plain.exists()
        || packed_path(root, plain).map(|p| p.exists()).unwrap_or(false)
        || delta_path(root, plain).map(|p| p.exists()).unwrap_or(false)
}

pub fn read_kept(root: &Path, plain: &Path) -> Result<Vec<u8>> {
    if plain.exists() {
        return Ok(fs::read(plain)?);
    }
    zstd_compat::read_all(&packed_path(root, plain)?)
}

pub fn open_kept(root: &Path, plain: &Path) -> Result<Vec<u8>> {
    if plain.exists() {
        return Ok(fs::read(plain)?);
    }
    let packed = packed_path(root, plain)?;
    let delta = delta_path(root, plain)?;
    if packed.exists() || !delta.exists() {
        return read_kept(root, plain);
    }
    read_delta(root, &delta, None)
}

pub fn delta_header(blob: &[u8]) -> Result<(String, &[u8])> {
    let matched = std::iter::once(DELTA_MAGIC)
        .chain(LEGACY_DELTA_MAGICS)
        .find(|magic| blob.starts_with(magic))
        .ok_or_else(|| anyhow!("not a delta"))?;
    let name_len = *blob.get(matched.len()).ok_or_else(|| anyhow!("truncated delta header"))? as usize;
    let start = matched.len() + 1;
    if blob.len() < start + name_len {
        bail!("truncated delta header");
    }
    let name = String::from_utf8(blob[start..start + name_len].to_vec())?;
    Ok((name, &blob[start + name_len..]))
}

pub fn delta_base(path: &Path) -> Result<String> {
    let max_magic = std::iter::once(DELTA_MAGIC).chain(LEGACY_DELTA_MAGICS).map(<[u8]>::len).max().unwrap_or(8);
    let mut head = vec![0u8; max_magic + 256];
    let got = read_up_to(&mut File::open(path)?, &mut head)?;
    Ok(delta_header(&head[..got])?.0)
}

pub fn make_delta(data: &[u8], key_name: &str, key: &[u8]) -> Result<Vec<u8>> {
    let frame = zstd_compat::compress_prefix_delta(data, key, PACK_LEVEL)?;
    let mut out = Vec::with_capacity(frame.len() + key_name.len() + 9);
    out.extend_from_slice(DELTA_MAGIC);
    out.push(key_name.len() as u8);
    out.extend_from_slice(key_name.as_bytes());
    out.extend_from_slice(&frame);
    Ok(out)
}

pub fn apply_delta(blob: &[u8], key: &[u8]) -> Result<Vec<u8>> {
    zstd_compat::decompress_prefix_delta(delta_header(blob)?.1, key)
}

pub fn read_delta(root: &Path, path: &Path, keys: Option<&mut HashMap<String, Vec<u8>>>) -> Result<Vec<u8>> {
    let blob = fs::read(path)?;
    let name = delta_header(&blob)?.0;
    if !is_sha1_name(&name) {
        bail!("{}: bad keyframe name", path.display());
    }
    let key_location = || -> Result<PathBuf> {
        let plain = plain_path(root, &with_suffix(path, ".zst"))?;
        Ok(plain.parent().unwrap_or(root).join(&name))
    };
    match keys {
        Some(cache) => {
            if !cache.contains_key(&name) {
                let key = read_kept(root, &key_location()?)?;
                cache.clear();
                cache.insert(name.clone(), key);
            }
            apply_delta(&blob, &cache[&name])
        }
        None => apply_delta(&blob, &read_kept(root, &key_location()?)?),
    }
}

fn tmp_path(root: &Path, tag: &str) -> Result<PathBuf> {
    let dir = root.join("tmp");
    fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("{}.{tag}", std::process::id())))
}

pub fn unpack(root: &Path, plain: &Path) -> Result<()> {
    let packed = packed_path(root, plain)?;
    if !packed.exists() {
        return Ok(());
    }
    let tmp = tmp_path(root, "unpack")?;
    fsync_write(&tmp, false, &mut zstd_compat::open_read(&packed)?)?;
    if plain.exists() {
        let tmp_size = fs::metadata(&tmp)?.len();
        let agree = starts_with(&mut File::open(plain)?, &tmp, tmp_size)?;
        let parts = rel_parts(root, plain)?;
        if agree {
            fs::remove_file(&tmp)?;
        } else if parts.first().map(String::as_str) == Some("files") {
            let mut target = root.join("versions");
            for part in &parts[1..] {
                target.push(part);
            }
            target.push(sha_file(&tmp)?);
            if kept_somewhere(root, &target) {
                fs::remove_file(&tmp)?;
            } else {
                fs::create_dir_all(target.parent().unwrap_or(root))?;
                fs::rename(&tmp, &target)?;
            }
        } else {
            fs::remove_file(&tmp)?;
            bail!("{} and its compressed copy differ; both kept, neither touched", plain.display());
        }
    } else {
        fs::create_dir_all(plain.parent().unwrap_or(root))?;
        fs::rename(&tmp, plain)?;
    }
    fs::remove_file(&packed)?;
    Ok(())
}

pub fn unpack_tree(root: &Path, plain_dir: &Path) -> Result<()> {
    let packed_dir = packed_path(root, &plain_dir.join("x"))?.parent().map(Path::to_path_buf).unwrap_or_default();
    for file in walk_files(&packed_dir) {
        unpack(root, &plain_path(root, &file)?)?;
    }
    Ok(())
}

pub fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk_dirs(dir, &mut |_, names| out.extend(names.iter().cloned()));
    out
}

pub fn walk_dirs(dir: &Path, visit: &mut dyn FnMut(&Path, &[PathBuf])) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut files = Vec::new();
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            subdirs.push(entry.path());
        } else {
            files.push(entry.path());
        }
    }
    visit(dir, &files);
    for sub in subdirs {
        walk_dirs(&sub, visit);
    }
}

pub fn pack_file(root: &Path, plain: &Path) -> Result<u64> {
    unpack(root, plain)?;
    let packed = packed_path(root, plain)?;
    let tmp = tmp_path(root, "pack")?;
    let mut before = Sha1::new();
    {
        let mut src = File::open(plain)?;
        zstd_compat::write_file(&tmp, PACK_LEVEL, |out| {
            let mut buffer = vec![0u8; CHUNK];
            loop {
                let read = src.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                before.update(&buffer[..read]);
                out.write_all(&buffer[..read])?;
            }
            Ok(())
        })?;
    }
    let size = fs::metadata(plain)?.len();
    let mut after = Sha1::new();
    let mut total_read = 0u64;
    {
        let mut reader = zstd_compat::open_read(&tmp)?;
        let mut buffer = vec![0u8; CHUNK];
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            after.update(&buffer[..read]);
            total_read += read as u64;
        }
    }
    if after.finalize() != before.finalize() || total_read != size {
        fs::remove_file(&tmp)?;
        bail!("{}: the compressed copy does not read back; left as it was", plain.display());
    }
    let tmp_size = fs::metadata(&tmp)?.len();
    if tmp_size >= size {
        fs::remove_file(&tmp)?;
        return Ok(0);
    }
    copy_times(&tmp, &fs::metadata(plain)?)?;
    fs::create_dir_all(packed.parent().unwrap_or(root))?;
    fs::rename(&tmp, &packed)?;
    fs::remove_file(plain)?;
    Ok(size - tmp_size)
}

pub fn keyframe_uses(packed_dir: &Path) -> HashMap<String, usize> {
    let mut uses = HashMap::new();
    let Ok(entries) = fs::read_dir(packed_dir) else { return uses };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("zsd") {
            if let Ok(name) = delta_base(&path) {
                *uses.entry(name).or_insert(0) += 1;
            }
        }
    }
    uses
}

pub struct Keyframe {
    pub name: String,
    pub data: Vec<u8>,
    pub packed_size: u64,
}

pub fn latest_keyframe(root: &Path, folder: &Path, uses: &HashMap<String, usize>) -> Result<Option<Keyframe>> {
    let packed_dir = packed_path(root, &folder.join("x"))?.parent().map(Path::to_path_buf).unwrap_or_default();
    let Ok(entries) = fs::read_dir(&packed_dir) else { return Ok(None) };
    let mut best: Option<(f64, String, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let file_name = entry.file_name().to_string_lossy().to_string();
        let Some(name) = file_name.strip_suffix(".zst") else { continue };
        if !is_sha1_name(name) || with_suffix(&path, ".zsd").exists() {
            continue;
        }
        let mtime = mtime_secs(&fs::metadata(&path)?);
        let candidate = (mtime, name.to_string(), path);
        let replace = match &best {
            None => true,
            Some(current) => (candidate.0, &candidate.1) > (current.0, &current.1),
        };
        if replace {
            best = Some(candidate);
        }
    }
    let Some((_, name, zst_file)) = best else { return Ok(None) };
    let packed_size = fs::metadata(&zst_file)?.len();
    if uses.get(&name).copied().unwrap_or(0) >= KEYFRAME_EVERY || packed_size > DELTA_MAX {
        return Ok(None);
    }
    let key = read_kept(root, &folder.join(&name))?;
    if sha1_hex(&key) != name || !(DELTA_MIN..=DELTA_MAX).contains(&(key.len() as u64)) {
        return Ok(None);
    }
    Ok(Some(Keyframe { name, data: key, packed_size }))
}

#[derive(Default)]
pub struct PackStats {
    pub packed: u64,
    pub deltas: u64,
    pub saved: u64,
    pub errors: u64,
}

impl PackStats {
    pub fn to_json(&self) -> Value {
        json!({"packed": self.packed, "deltas": self.deltas, "saved": self.saved, "errors": self.errors})
    }
}

fn try_delta(root: &Path, plain: &Path, name: &str, key: &Keyframe, stats: &mut PackStats) -> Result<Option<Vec<u8>>> {
    let meta = fs::metadata(plain)?;
    let data = fs::read(plain)?;
    if sha1_hex(&data) != name {
        return Ok(Some(data));
    }
    let blob = make_delta(&data, &key.name, &key.data)?;
    let budget = DELTA_SHARE * data.len() as f64 * key.packed_size as f64 / key.data.len() as f64;
    if (blob.len() as f64) >= budget {
        return Ok(Some(data));
    }
    let target = delta_path(root, plain)?;
    let tmp = tmp_path(root, "delta")?;
    write_bytes_synced(&tmp, &blob)?;
    if apply_delta(&fs::read(&tmp)?, &key.data)? != data || !same_stat(&fs::metadata(plain)?, &meta) {
        fs::remove_file(&tmp)?;
        bail!("{}: the delta does not read back; left as it was", plain.display());
    }
    copy_times(&tmp, &meta)?;
    fs::create_dir_all(target.parent().unwrap_or(root))?;
    fs::rename(&tmp, &target)?;
    fs::remove_file(plain)?;
    stats.deltas += 1;
    stats.saved += (data.len() - blob.len()) as u64;
    Ok(None)
}

pub fn pack_versions(root: &Path, folder: &Path, names: &[String], stats: &mut PackStats) {
    let packed_dir = match packed_path(root, &folder.join("x")) {
        Ok(path) => path.parent().map(Path::to_path_buf).unwrap_or_default(),
        Err(_) => return,
    };
    let mut uses = keyframe_uses(&packed_dir);
    let mut key = match latest_keyframe(root, folder, &uses) {
        Ok(found) => found,
        Err(err) => {
            stats.errors += 1;
            eprintln!("pack {}: keyframe: {err}", folder.display());
            None
        }
    };
    for name in names {
        let plain = folder.join(name);
        let outcome = (|| -> Result<()> {
            let mut data = None;
            let packed_exists = packed_path(root, &plain)?.exists();
            if let Some(current) = key.as_ref() {
                let eligible = !uses.contains_key(name)
                    && !packed_exists
                    && current.name != *name
                    && uses.get(&current.name).copied().unwrap_or(0) < KEYFRAME_EVERY;
                if eligible {
                    match try_delta(root, &plain, name, current, stats)? {
                        None => {
                            *uses.entry(current.name.clone()).or_insert(0) += 1;
                            return Ok(());
                        }
                        Some(read) => data = Some(read),
                    }
                }
            }
            let saved = pack_file(root, &plain)?;
            stats.packed += u64::from(saved > 0);
            stats.saved += saved;
            if saved > 0 && !uses.contains_key(name) && is_sha1_name(name) {
                let bytes = match data {
                    Some(bytes) => bytes,
                    None => read_kept(root, &plain)?,
                };
                if sha1_hex(&bytes) == *name {
                    let packed_size = fs::metadata(packed_path(root, &plain)?)?.len();
                    key = Some(Keyframe { name: name.clone(), data: bytes, packed_size });
                }
            }
            Ok(())
        })();
        if let Err(err) = outcome {
            stats.errors += 1;
            eprintln!("pack {}: {err}", plain.display());
        }
    }
}

pub fn pack(root: &Path, age: f64, versions_age: Option<f64>) -> PackStats {
    let versions_age = versions_age.unwrap_or_else(|| age.min(PACK_VERSIONS_AFTER));
    let mut stats = PackStats::default();
    let now = now_secs();
    for (kind, limit) in [("files", age), ("versions", versions_age)] {
        let mut folders: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
        walk_dirs(&root.join(kind), &mut |dir, files| folders.push((dir.to_path_buf(), files.to_vec())));
        for (dir, files) in folders {
            let mut due: Vec<(f64, String, u64)> = Vec::new();
            for plain in files {
                let meta = match fs::symlink_metadata(&plain) {
                    Ok(meta) => meta,
                    Err(err) => {
                        stats.errors += 1;
                        eprintln!("pack {}: {err}", plain.display());
                        continue;
                    }
                };
                let mtime = mtime_secs(&meta);
                if meta.file_type().is_file() && meta.len() >= PACK_MIN && now - mtime >= limit {
                    let name = plain.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    due.push((mtime, name, meta.len()));
                }
            }
            due.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let big: Vec<String> = due
                .iter()
                .filter(|(_, name, size)| {
                    kind == "versions" && (DELTA_MIN..=DELTA_MAX).contains(size) && is_sha1_name(name)
                })
                .map(|(_, name, _)| name.clone())
                .collect();
            let delta_candidates: HashSet<&String> = big.iter().collect();
            for (_, name, _) in &due {
                if delta_candidates.contains(name) {
                    continue;
                }
                let plain = dir.join(name);
                match pack_file(root, &plain) {
                    Ok(saved) => {
                        stats.packed += u64::from(saved > 0);
                        stats.saved += saved;
                    }
                    Err(err) => {
                        stats.errors += 1;
                        eprintln!("pack {}: {err}", plain.display());
                    }
                }
            }
            if !big.is_empty() {
                pack_versions(root, &dir, &big, &mut stats);
            }
        }
    }
    stats
}

pub fn pack_default(root: &Path) -> PackStats {
    pack(root, PACK_AFTER, None)
}

pub fn holds(root: &Path, plain: &Path, digest: &str) -> bool {
    let check = || -> Result<bool> {
        let packed = packed_path(root, plain)?;
        let delta = delta_path(root, plain)?;
        if packed.exists() {
            let mut hasher = Sha1::new();
            let mut reader = zstd_compat::open_read(&packed)?;
            let mut buffer = vec![0u8; CHUNK];
            loop {
                let read = reader.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
            }
            Ok(hex::encode(hasher.finalize()) == digest)
        } else if delta.exists() {
            Ok(sha1_hex(&read_delta(root, &delta, None)?) == digest)
        } else {
            Ok(false)
        }
    };
    check().unwrap_or(false)
}

pub fn keep_version(root: &Path, store: &str, rel: &str, dst: &Path) -> Result<()> {
    let digest = sha_file(dst)?;
    let target = root.join("versions").join(store).join(rel).join(&digest);
    fs::create_dir_all(target.parent().unwrap_or(root))?;
    if !target.exists() && !holds(root, &target, &digest) {
        fs::hard_link(dst, &target)?;
    }
    Ok(())
}

pub fn make_room(root: &Path, store: &str, rel: &str) -> Result<()> {
    let base = root.join("files").join(store);
    let rel_path = Path::new(rel);
    let mut parents: Vec<&Path> = rel_path.ancestors().skip(1).filter(|p| !p.as_os_str().is_empty()).collect();
    parents.reverse();
    for parent in parents {
        let candidate = base.join(parent);
        unpack(root, &candidate)?;
        if candidate.is_file() {
            keep_version(root, store, &parent.to_string_lossy(), &candidate)?;
            fs::remove_file(&candidate)?;
        }
    }
    unpack_tree(root, &base.join(rel))?;
    let full = base.join(rel);
    if full.is_dir() {
        let target = root.join("versions").join(store).join(rel).join(format!("was-a-directory-{}", now_ns()));
        fs::create_dir_all(target.parent().unwrap_or(root))?;
        fs::rename(&full, &target)?;
    }
    Ok(())
}

#[derive(Default)]
pub struct VerifyStats {
    pub deltas: u64,
    pub whole: u64,
    pub bad: u64,
    pub redundant: i64,
    pub redundant_bytes: i64,
}

impl VerifyStats {
    pub fn to_json(&self) -> Value {
        json!({
            "deltas": self.deltas,
            "whole": self.whole,
            "bad": self.bad,
            "redundant": self.redundant,
            "redundant_bytes": self.redundant_bytes,
        })
    }
}

pub fn verify(root: &Path, whole: bool, report: &mut dyn FnMut(String)) -> VerifyStats {
    let mut stats = VerifyStats::default();
    let mut folders: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    walk_dirs(&root.join("packed").join("versions.d"), &mut |dir, files| {
        folders.push((dir.to_path_buf(), files.to_vec()))
    });
    for (folder, files) in folders {
        let names: Vec<String> =
            files.iter().filter_map(|f| f.file_name().map(|n| n.to_string_lossy().to_string())).collect();
        let mut deltas: Vec<&String> = names.iter().filter(|n| n.ends_with(".zsd")).collect();
        deltas.sort();
        let mut bases = HashSet::new();
        let mut keys: HashMap<String, Vec<u8>> = HashMap::new();
        for name in deltas {
            let path = folder.join(name);
            let stem = name.trim_end_matches(".zsd");
            let valid = match delta_base(&path).and_then(|base| {
                bases.insert(base);
                read_delta(root, &path, Some(&mut keys))
            }) {
                Ok(data) => sha1_hex(&data) == stem,
                Err(err) => {
                    report(format!("verify {}: {err}", path.display()));
                    false
                }
            };
            stats.deltas += 1;
            let twin = folder.join(format!("{stem}.zst"));
            if !valid {
                stats.bad += 1;
                report(format!("BAD delta {}", path.display()));
            } else if twin.exists() {
                stats.redundant += 1;
                stats.redundant_bytes += fs::metadata(&twin).map(|m| m.len() as i64).unwrap_or(0);
            }
        }
        if whole {
            for name in &names {
                if let Some(stem) = name.strip_suffix(".zst") {
                    if is_sha1_name(stem) {
                        stats.whole += 1;
                        let plain = plain_path(root, &folder.join(name));
                        if !plain.map(|p| holds(root, &p, stem)).unwrap_or(false) {
                            stats.bad += 1;
                            report(format!("BAD whole {}", folder.join(name).display()));
                        }
                    }
                }
            }
        }
        for base in bases {
            let delta = folder.join(format!("{base}.zsd"));
            let packed = folder.join(format!("{base}.zst"));
            if delta.exists() && packed.exists() {
                stats.redundant -= 1;
                stats.redundant_bytes -= fs::metadata(&packed).map(|m| m.len() as i64).unwrap_or(0);
            }
        }
    }
    stats
}
