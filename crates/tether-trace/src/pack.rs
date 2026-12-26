//! One-file traces: a tar of the JSONL and the blobs it refers to.
//!
//! ```text
//! <run>.tar
//!   <run>.jsonl
//!   <run>.blobs/blake3/<ab>/<full hex>     only blobs the trace refers to
//! ```
//!
//! A plain, uncompressed tar that any tar tool can read. Packing the same
//! trace twice gives the same bytes: entries are in a fixed order with fixed
//! metadata. A trace is verified before it is packed and after it is
//! unpacked, so a pack is never made from, or opened into, a broken trace.
//!
//! A fork carries its parent's events by reference, and a pack has to stand
//! alone, so the pack of a fork holds what it refers to as well: after the
//! fork's own entries, for each ancestor from the nearest,
//!
//! ```text
//!   <parent>.jsonl                          its lines up to the seq referred to
//!   <parent>.blobs/blake3/<ab>/<full hex>   only blobs those lines refer to
//! ```
//!
//! The first `.jsonl` in a pack is the trace that was packed.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::blob::HASH_PREFIX;
use crate::fork::{ancestors, is_plain_run_id, parent_of};
use crate::reader::blob_refs;
use crate::{verify, BlobStore, Result, TraceError, TraceReader, VerifyReport};

fn pack_error(why: impl Into<String>) -> TraceError {
    TraceError::Pack(why.into())
}

/// The trace's file name without `.jsonl`: the name everything in the pack
/// is filed under.
fn stem(trace: &Path) -> Result<String> {
    trace
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".jsonl"))
        .filter(|stem| !stem.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| pack_error(format!("{} is not a <run>.jsonl", trace.display())))
}

/// Add an entry of `size` bytes read from `data`, which is not held: a
/// trace of any length is packed in the memory of one buffer.
fn append(tar: &mut tar::Builder<File>, name: &str, size: u64, data: impl Read) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(size);
    header.set_mode(0o644);
    // No times, owners or anything else that would differ between two
    // packs of the same trace.
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    // Exactly the size the header gives, whatever the file does meanwhile.
    tar.append_data(&mut header, name, data.take(size))?;
    Ok(())
}

/// How many bytes the first `lines` lines of the file at `path` take.
fn length_of(path: &Path, lines: usize) -> Result<u64> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut total = 0;
    let mut line = Vec::new();
    for _ in 0..lines {
        line.clear();
        total += reader.read_until(b'\n', &mut line)? as u64;
    }
    Ok(total)
}

/// Add the blobs `hashes` name, from `blobs`, under `<stem>.blobs`.
fn append_blobs(
    tar: &mut tar::Builder<File>,
    stem: &str,
    blobs: &BlobStore,
    hashes: BTreeSet<String>,
) -> Result<()> {
    for hash in hashes {
        let hex = hash.strip_prefix(HASH_PREFIX).unwrap_or(&hash);
        let name = format!("{stem}.blobs/blake3/{}/{hex}", &hex[..2]);
        // One blob at a time, checked against its hash as it is read.
        let data = blobs.get(&hash)?;
        append(tar, &name, data.len() as u64, data.as_slice())?;
    }
    Ok(())
}

/// Pack `trace` and the blobs it refers to into `out`, which must not exist.
/// Returns what verifying the trace found.
///
/// The pack of a fork also holds what the fork carries by reference: each
/// ancestor's lines up to the `seq` referred to, and their blobs.
pub fn pack(trace: impl AsRef<Path>, out: impl AsRef<Path>) -> Result<VerifyReport> {
    let (trace, out) = (trace.as_ref(), out.as_ref());
    let stem = stem(trace)?;
    let report = verify(trace)?;

    let mut hashes = BTreeSet::new();
    let mut created = None;
    for event in TraceReader::open(trace)? {
        let event = event?;
        hashes.extend(blob_refs(&event.body));
        if event.seq == 0 {
            created = Some(event);
        }
    }
    let inherited = ancestors(trace, created.as_ref())?;

    let file = OpenOptions::new().write(true).create_new(true).open(out)?;
    let mut tar = tar::Builder::new(file);
    let file = File::open(trace)?;
    let size = file.metadata()?.len();
    append(&mut tar, &format!("{stem}.jsonl"), size, file)?;
    append_blobs(&mut tar, &stem, &BlobStore::for_trace(trace), hashes)?;
    for part in inherited.iter().rev() {
        let stem = &part.parent.run_id;
        let size = length_of(&part.trace, part.events.len())?;
        append(
            &mut tar,
            &format!("{stem}.jsonl"),
            size,
            File::open(&part.trace)?,
        )?;
        let hashes = part
            .events
            .iter()
            .flat_map(|event| blob_refs(&event.body))
            .collect();
        append_blobs(&mut tar, stem, &BlobStore::for_trace(&part.trace), hashes)?;
    }
    let mut file = tar.into_inner()?;
    file.flush()?;
    file.sync_all()?;
    Ok(report)
}

/// Whether `path` names a blob in the store beside `<stem>.jsonl`.
fn is_blob_path(stem: &str, path: &Path) -> bool {
    // Every part must be a plain name: no `..`, no root, nothing that could
    // take the path somewhere other than under the directory unpacked into.
    let mut parts = Vec::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => match name.to_str() {
                Some(name) => parts.push(name),
                None => return false,
            },
            _ => return false,
        }
    }
    let hex = |text: &str| text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    match parts.as_slice() {
        [store, "blake3", prefix, name] => {
            *store == format!("{stem}.blobs")
                && name.len() == 64
                && hex(name)
                && name.starts_with(prefix)
                && prefix.len() == 2
        }
        _ => false,
    }
}

/// Unpack `tar` into `dir` and verify what came out. Returns the path of the
/// trace. Nothing is overwritten, and if the trace does not verify nothing
/// is left behind.
///
/// Only the kinds of entry a pack holds are accepted: a `<run>.jsonl` and
/// blobs under `<run>.blobs/blake3/`, for the trace that was packed and,
/// if it is a fork, for each run it refers to. Anything else, including a
/// path that would land outside `dir`, is refused before anything is
/// written. An ancestor whose trace is in `dir` already is left as it is
/// and used, if it is the one the fork was made from.
pub fn unpack(tar: impl AsRef<Path>, dir: impl AsRef<Path>) -> Result<PathBuf> {
    let (tar, dir) = (tar.as_ref(), dir.as_ref());
    // The tar is read twice: once for its names, with nothing of what the
    // entries hold read at all, and once to write them out, each straight
    // to its file. No entry is ever held in memory, whatever its size.
    let regular_file = |entry: &tar::Entry<File>, path: &Path| {
        if entry.header().entry_type().is_file() {
            Ok(())
        } else {
            Err(pack_error(format!(
                "{} is not a regular file",
                path.display()
            )))
        }
    };
    let is_trace = |path: &Path| {
        path.components().count() == 1 && path.extension().is_some_and(|ext| ext == "jsonl")
    };
    let mut names: Vec<PathBuf> = Vec::new();
    // Each trace in the pack, with the run its first event says it was
    // forked from. Of a trace only that first line is read here.
    let mut traces: Vec<(String, Option<String>)> = Vec::new();
    for entry in tar::Archive::new(File::open(tar)?).entries()? {
        let entry = entry?;
        let path = entry.path()?.into_owned();
        regular_file(&entry, &path)?;
        if names.contains(&path) {
            return Err(pack_error(format!("{} is in it twice", path.display())));
        }
        if is_trace(&path) {
            let mut first = Vec::new();
            BufReader::new(entry.take(crate::MAX_EVENT_BYTES as u64 + 2))
                .read_until(b'\n', &mut first)?;
            let parent = serde_json::from_slice(&first)
                .ok()
                .and_then(|created| parent_of(&created))
                .map(|parent| parent.run_id);
            traces.push((stem(&path)?, parent));
        }
        names.push(path);
    }

    // The traces first: the one that was packed, then the run it was
    // forked from, then the one that was forked from, and so on to a run
    // that is no fork. A pack holds no other trace.
    if traces.is_empty() {
        return Err(pack_error("it holds no <run>.jsonl"));
    }
    for (at, (stem, parent)) in traces.iter().enumerate() {
        let next = traces.get(at + 1).map(|(stem, _)| stem);
        match (parent, next) {
            (None, None) => {}
            (Some(parent), Some(next)) if parent == next && is_plain_run_id(next) => {}
            (Some(parent), None) => {
                return Err(pack_error(format!(
                    "{stem} was forked from {parent}, which is not in it"
                )))
            }
            (_, Some(next)) => {
                return Err(pack_error(format!(
                    "{next}.jsonl is not the run that {stem} was forked from"
                )))
            }
        }
    }
    let stems: Vec<String> = traces.iter().map(|(stem, _)| stem.clone()).collect();
    let (stem, referred) = (&stems[0], &stems[1..]);
    // Which trace an entry belongs to, if it is part of a packed trace.
    let owner = |path: &Path| {
        stems
            .iter()
            .find(|stem| path == Path::new(&format!("{stem}.jsonl")) || is_blob_path(stem, path))
            .ok_or_else(|| pack_error(format!("{} is not part of a packed trace", path.display())))
    };
    for path in &names {
        owner(path)?;
    }

    fs::create_dir_all(dir)?;
    let trace_of = |stem: &str| dir.join(format!("{stem}.jsonl"));
    let store_of = |stem: &str| dir.join(format!("{stem}.blobs"));
    let there = |stem: &str| trace_of(stem).exists() || store_of(stem).exists();
    if there(stem) {
        return Err(pack_error(format!(
            "{} is already unpacked in {}",
            stem,
            dir.display()
        )));
    }
    // A run the fork refers to that is here already stays as it is.
    let kept: Vec<&String> = referred.iter().filter(|stem| there(stem)).collect();
    let trace = trace_of(stem);
    let written = (|| -> Result<()> {
        for entry in tar::Archive::new(File::open(tar)?).entries()? {
            let mut entry = entry?;
            let path = entry.path()?.into_owned();
            // Checked again as it is written: the file was opened anew.
            regular_file(&entry, &path)?;
            if kept.contains(&owner(&path)?) {
                continue;
            }
            let target = dir.join(&path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            // A name that is there already would be a second entry for it.
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target)?;
            std::io::copy(&mut entry, &mut file)?;
        }
        verify(&trace)?;
        Ok(())
    })();
    if let Err(e) = written {
        // Leave nothing half unpacked or unverified.
        for stem in stems.iter().filter(|stem| !kept.contains(stem)) {
            let _ = fs::remove_file(trace_of(stem));
            let _ = fs::remove_dir_all(store_of(stem));
        }
        return Err(e);
    }
    Ok(trace)
}

/// True if `path` looks like a packed trace rather than a `.jsonl`.
pub fn is_packed(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "tar")
}
