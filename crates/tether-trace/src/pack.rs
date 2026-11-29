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

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::blob::HASH_PREFIX;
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

/// Pack `trace` and the blobs it refers to into `out`, which must not exist.
/// Returns what verifying the trace found.
pub fn pack(trace: impl AsRef<Path>, out: impl AsRef<Path>) -> Result<VerifyReport> {
    let (trace, out) = (trace.as_ref(), out.as_ref());
    let stem = stem(trace)?;
    let report = verify(trace)?;

    let mut hashes = BTreeSet::new();
    for event in TraceReader::open(trace)? {
        hashes.extend(blob_refs(&event?.body));
    }
    let blobs = BlobStore::for_trace(trace);

    let file = OpenOptions::new().write(true).create_new(true).open(out)?;
    let mut tar = tar::Builder::new(file);
    let file = File::open(trace)?;
    let size = file.metadata()?.len();
    append(&mut tar, &format!("{stem}.jsonl"), size, file)?;
    for hash in hashes {
        let hex = hash.strip_prefix(HASH_PREFIX).unwrap_or(&hash);
        let name = format!("{stem}.blobs/blake3/{}/{hex}", &hex[..2]);
        // One blob at a time, checked against its hash as it is read.
        let data = blobs.get(&hash)?;
        append(&mut tar, &name, data.len() as u64, data.as_slice())?;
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
/// Only the two kinds of entry a pack holds are accepted: one `<run>.jsonl`
/// and blobs under `<run>.blobs/blake3/`. Anything else, including a path
/// that would land outside `dir`, is refused before anything is written.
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
    let mut names: Vec<PathBuf> = Vec::new();
    for entry in tar::Archive::new(File::open(tar)?).entries()? {
        let entry = entry?;
        let path = entry.path()?.into_owned();
        regular_file(&entry, &path)?;
        if names.contains(&path) {
            return Err(pack_error(format!("{} is in it twice", path.display())));
        }
        names.push(path);
    }

    // The trace first, by name; then every other entry must be one of its blobs.
    let is_trace = |path: &Path| {
        path.components().count() == 1 && path.extension().is_some_and(|ext| ext == "jsonl")
    };
    let mut traces = names.iter().filter(|path| is_trace(path));
    let (Some(trace_name), None) = (traces.next(), traces.next()) else {
        return Err(pack_error("it does not hold exactly one <run>.jsonl"));
    };
    let stem = stem(trace_name)?;
    let accepted = |path: &Path| {
        if path == trace_name.as_path() || is_blob_path(&stem, path) {
            Ok(())
        } else {
            Err(pack_error(format!(
                "{} is not part of a packed trace",
                path.display()
            )))
        }
    };
    for path in &names {
        accepted(path)?;
    }

    fs::create_dir_all(dir)?;
    let trace = dir.join(trace_name);
    let store = dir.join(format!("{stem}.blobs"));
    if trace.exists() || store.exists() {
        return Err(pack_error(format!(
            "{} is already unpacked in {}",
            stem,
            dir.display()
        )));
    }
    let written = (|| -> Result<()> {
        for entry in tar::Archive::new(File::open(tar)?).entries()? {
            let mut entry = entry?;
            let path = entry.path()?.into_owned();
            // Checked again as it is written: the file was opened anew.
            regular_file(&entry, &path)?;
            accepted(&path)?;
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
        let _ = fs::remove_file(&trace);
        let _ = fs::remove_dir_all(&store);
        return Err(e);
    }
    Ok(trace)
}

/// True if `path` looks like a packed trace rather than a `.jsonl`.
pub fn is_packed(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "tar")
}
