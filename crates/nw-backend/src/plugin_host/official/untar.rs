//! Unpacks a plugin's portable Linux archive (`<program>-linux-<arch>.tar.gz`)
//! into an empty folder, refusing anything that could reach outside it.
//!
//! A small reader of its own (POSIX ustar, GNU long names, pax `path`,
//! `linkpath` and `size`): the archive is gzip (`flate2`), the tar format is
//! simple, and the rules below are easier to keep exact here.
//!
//! Refused: absolute paths and `..`; entries outside `<program>/`; writing
//! through a link or over an earlier entry; symbolic links whose target is
//! absolute, climbs out of `<program>/`, or climbs after descending
//! (`a/../..`): with that rule every link, followed through any others,
//! stays inside; hard links to anything but an earlier file inside; devices,
//! FIFOs and other kinds; more than [`MAX_ENTRIES`] entries or
//! [`MAX_BYTES`] of files; a damaged header. File modes keep their execute
//! bits, never set-id bits or group/other write. Times and owners are not
//! restored.
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub(crate) const MAX_ENTRIES: usize = 4096;
pub(crate) const MAX_BYTES: u64 = 512 * 1024 * 1024;
/// Long names and pax records larger than this are refused.
const MAX_META: u64 = 64 * 1024;
const BLOCK: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub entries: usize,
    pub bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            entries: MAX_ENTRIES,
            bytes: MAX_BYTES,
        }
    }
}

/// What was unpacked.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Unpacked {
    pub entries: usize,
    /// Bytes of files.
    pub bytes: u64,
    /// SHA-256 of the program, computed as it was written (a regular file).
    pub program_sha256: Option<[u8; 32]>,
}

/// Unpack the gzip-compressed tar `archive` into `dest` (an empty folder).
/// Every entry must be under `top/`; `program` (`top/bin/<program>`) is
/// hashed as it is written.
pub(crate) fn unpack_gz(
    archive: impl Read,
    dest: &Path,
    top: &str,
    program: &str,
    limits: Limits,
) -> Result<Unpacked, String> {
    unpack(GzDecoder::new(archive), dest, top, program, limits)
}

/// [`unpack_gz`] for an uncompressed tar.
pub(crate) fn unpack(
    mut tar: impl Read,
    dest: &Path,
    top: &str,
    program: &str,
    limits: Limits,
) -> Result<Unpacked, String> {
    let mut out = Unpacked::default();
    let mut long_name: Option<Vec<u8>> = None;
    let mut long_link: Option<Vec<u8>> = None;
    let mut pax = Pax::default();
    let mut headers = 0usize;
    loop {
        let mut block = [0u8; BLOCK];
        if !read_block(&mut tar, &mut block)? {
            // The end, without the end marker.
            break;
        }
        if block.iter().all(|byte| *byte == 0) {
            break;
        }
        headers += 1;
        if headers > limits.entries.saturating_mul(4) {
            return Err(too_many(limits));
        }
        let header = Header::parse(&block)?;
        match header.kind {
            b'L' => {
                long_name = Some(read_meta(&mut tar, header.size)?);
                continue;
            }
            b'K' => {
                long_link = Some(read_meta(&mut tar, header.size)?);
                continue;
            }
            b'x' => {
                pax = Pax::parse(&read_meta(&mut tar, header.size)?)?;
                continue;
            }
            // Global pax records: nothing in them is used.
            b'g' => {
                read_meta(&mut tar, header.size)?;
                continue;
            }
            _ => {}
        }
        let name = pax
            .path
            .take()
            .or_else(|| long_name.take())
            .unwrap_or(header.name);
        let link = pax
            .linkpath
            .take()
            .or_else(|| long_link.take())
            .unwrap_or(header.link);
        let size = pax.size.take().unwrap_or(header.size);
        pax = Pax::default();
        long_name = None;
        long_link = None;

        out.entries += 1;
        if out.entries > limits.entries {
            return Err(too_many(limits));
        }
        let parts = split_path(&name)?;
        if parts.is_empty() && header.kind == b'5' && size == 0 {
            // `./`: the folder unpacked into.
            continue;
        }
        in_top(&parts, &name, top)?;
        let shown = parts.join("/");
        if !matches!(header.kind, b'0' | b'\0' | b'7') && size != 0 {
            return Err(format!("{shown}: unexpected data in the archive"));
        }
        let parents = parts
            .split_last()
            .map(|(_, parents)| parents)
            .ok_or_else(|| "an entry without a name".to_owned())?;
        let target = join(dest, &parts);
        match header.kind {
            b'0' | b'\0' | b'7' => {
                out.bytes = out.bytes.saturating_add(size);
                if out.bytes > limits.bytes {
                    return Err(format!(
                        "the archive unpacks to more than {} MiB",
                        limits.bytes / (1024 * 1024)
                    ));
                }
                make_parents(dest, parents)?;
                refuse_existing(&target, &shown)?;
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(file_mode(header.mode))
                    .open(&target)
                    .map_err(|error| format!("{shown}: {error}"))?;
                let mut hasher = (shown == program).then(Sha256::new);
                copy_exact(&mut tar, &mut file, size, hasher.as_mut())
                    .map_err(|error| format!("{shown}: {error}"))?;
                skip_padding(&mut tar, size)?;
                if let Some(hasher) = hasher {
                    out.program_sha256 = Some(hasher.finalize().into());
                }
            }
            b'5' => {
                make_parents(dest, parents)?;
                match std::fs::symlink_metadata(&target) {
                    Ok(found) if found.file_type().is_dir() => {}
                    Ok(_) => return Err(format!("{shown}: appears twice in the archive")),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        std::fs::DirBuilder::new()
                            .mode(0o755)
                            .create(&target)
                            .map_err(|error| format!("{shown}: {error}"))?;
                    }
                    Err(error) => return Err(format!("{shown}: {error}")),
                }
            }
            b'2' => {
                let link = text(&link, "a link target")?;
                check_symlink(parents.len(), link, &shown)?;
                make_parents(dest, parents)?;
                refuse_existing(&target, &shown)?;
                std::os::unix::fs::symlink(link, &target)
                    .map_err(|error| format!("{shown}: {error}"))?;
            }
            b'1' => {
                let source_parts = split_path(&link)?;
                in_top(&source_parts, &link, top)?;
                let source_parents = source_parts
                    .split_last()
                    .map(|(_, parents)| parents)
                    .ok_or_else(|| "a link without a target".to_owned())?;
                no_links_on_the_way(dest, source_parents, &shown)?;
                let source = join(dest, &source_parts);
                let is_file = std::fs::symlink_metadata(&source)
                    .is_ok_and(|found| found.file_type().is_file());
                if !is_file {
                    return Err(format!(
                        "{shown}: a hard link to something that is not a file of the archive"
                    ));
                }
                make_parents(dest, parents)?;
                refuse_existing(&target, &shown)?;
                std::fs::hard_link(&source, &target)
                    .map_err(|error| format!("{shown}: {error}"))?;
            }
            b'3' | b'4' => return Err(format!("{shown}: a device file in the archive")),
            b'6' => return Err(format!("{shown}: a FIFO in the archive")),
            other => {
                return Err(format!(
                    "{shown}: an unsupported kind of entry ({:?})",
                    char::from(other)
                ))
            }
        }
    }
    Ok(out)
}

fn too_many(limits: Limits) -> String {
    format!("the archive has more than {} entries", limits.entries)
}

fn join(dest: &Path, parts: &[String]) -> PathBuf {
    parts
        .iter()
        .fold(dest.to_path_buf(), |path, part| path.join(part))
}

/// Owner read/write, execute bits as given; no set-id, sticky or
/// group/other write.
fn file_mode(mode: u32) -> u32 {
    (mode & 0o755) | 0o600
}

/// `name` as UTF-8, or why not.
fn text<'a>(name: &'a [u8], what: &str) -> Result<&'a str, String> {
    std::str::from_utf8(name).map_err(|_| format!("{what} that is not UTF-8"))
}

/// The parts of an entry's path, when it is relative and without `..`. `.`
/// and empty parts are dropped.
fn split_path(name: &[u8]) -> Result<Vec<String>, String> {
    let name = text(name, "a name")?;
    if name.starts_with('/') {
        return Err(format!("{name:.200}: an absolute path in the archive"));
    }
    if name.contains('\\') || name.contains('\0') || name.len() > 4096 {
        return Err(format!("{name:.200}: an unusual name in the archive"));
    }
    let mut parts = Vec::new();
    for part in name.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(format!("{name:.200}: a path leading out of the archive")),
            part if part.len() > 255 => {
                return Err(format!("{name:.200}: a name that is too long"))
            }
            part => parts.push(part.to_owned()),
        }
    }
    Ok(parts)
}

/// `parts` start with `top`.
fn in_top(parts: &[String], name: &[u8], top: &str) -> Result<(), String> {
    if parts.first().map(String::as_str) == Some(top) {
        Ok(())
    } else {
        Err(format!(
            "{:.200}: not in the {top} folder",
            String::from_utf8_lossy(name)
        ))
    }
}

/// A symbolic link at depth `depth` below `top` (its folder's parts after
/// `top`) to `target`: relative, climbing at most to `top`, and never
/// climbing after descending.
fn check_symlink(parents: usize, target: &str, shown: &str) -> Result<(), String> {
    let refuse = |why: &str| Err(format!("{shown}: a link {why} ({target:.200})"));
    if target.is_empty() || target.contains('\0') || target.contains('\\') {
        return refuse("with an unusual target");
    }
    if target.starts_with('/') {
        return refuse("to an absolute path");
    }
    // The link's folder is `parents` parts deep from `dest`, `parents - 1`
    // below `top`.
    let depth = parents.saturating_sub(1);
    let mut climbs = 0usize;
    let mut descended = false;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." if descended => return refuse("that climbs after descending"),
            ".." => climbs += 1,
            _ => descended = true,
        }
    }
    if climbs > depth {
        return refuse("leading out of its folder");
    }
    Ok(())
}

/// Make the folders `parts` below `dest`, refusing any that is a link or a
/// file.
fn make_parents(dest: &Path, parts: &[String]) -> Result<(), String> {
    let mut path = dest.to_path_buf();
    for part in parts {
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(found) if found.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "{}: the archive writes through a link or a file",
                    parts.join("/")
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                std::fs::DirBuilder::new()
                    .mode(0o755)
                    .create(&path)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
            }
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }
    Ok(())
}

/// The folders `parts` below `dest` exist and none is a link.
fn no_links_on_the_way(dest: &Path, parts: &[String], shown: &str) -> Result<(), String> {
    let mut path = dest.to_path_buf();
    for part in parts {
        path.push(part);
        let is_dir = std::fs::symlink_metadata(&path).is_ok_and(|found| found.file_type().is_dir());
        if !is_dir {
            return Err(format!(
                "{shown}: a hard link through a link or a missing folder"
            ));
        }
    }
    Ok(())
}

fn refuse_existing(target: &Path, shown: &str) -> Result<(), String> {
    match std::fs::symlink_metadata(target) {
        Ok(_) => Err(format!("{shown}: appears twice in the archive")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("{shown}: {error}")),
    }
}

/// A whole block; `false` at the end of the input.
fn read_block(tar: &mut impl Read, block: &mut [u8; BLOCK]) -> Result<bool, String> {
    let mut filled = 0usize;
    while filled < BLOCK {
        let Some(rest) = block.get_mut(filled..) else {
            break;
        };
        match tar.read(rest) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(format!("the archive could not be read: {error}")),
        }
    }
    match filled {
        0 => Ok(false),
        BLOCK => Ok(true),
        _ => Err("the archive ended early".to_owned()),
    }
}

fn skip_padding(tar: &mut impl Read, size: u64) -> Result<(), String> {
    let padding = usize::try_from((BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64).unwrap_or(0);
    let mut sink = [0u8; BLOCK];
    let part = sink.get_mut(..padding).unwrap_or_default();
    tar.read_exact(part)
        .map_err(|_| "the archive ended early".to_owned())
}

/// A long name or pax record's data (with its padding).
fn read_meta(tar: &mut impl Read, size: u64) -> Result<Vec<u8>, String> {
    if size > MAX_META {
        return Err("a damaged archive (an oversized header record)".to_owned());
    }
    let mut data = vec![0u8; usize::try_from(size).unwrap_or(0)];
    tar.read_exact(&mut data)
        .map_err(|_| "the archive ended early".to_owned())?;
    skip_padding(tar, size)?;
    while data.last() == Some(&0) {
        data.pop();
    }
    Ok(data)
}

fn copy_exact(
    tar: &mut impl Read,
    out: &mut std::fs::File,
    size: u64,
    mut hasher: Option<&mut Sha256>,
) -> io::Result<()> {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut left = size;
    while left > 0 {
        let want = usize::try_from(left.min(buffer.len() as u64)).unwrap_or(buffer.len());
        let chunk = buffer
            .get_mut(..want)
            .ok_or_else(|| io::Error::other("buffer"))?;
        tar.read_exact(chunk)
            .map_err(|_| io::Error::other("the archive ended early"))?;
        if let Some(hasher) = hasher.as_deref_mut() {
            hasher.update(&*chunk);
        }
        out.write_all(chunk)?;
        left -= want as u64;
    }
    Ok(())
}

/// One 512-byte header.
#[derive(Debug)]
struct Header {
    name: Vec<u8>,
    link: Vec<u8>,
    size: u64,
    mode: u32,
    kind: u8,
}

fn field(block: &[u8; BLOCK], start: usize, length: usize) -> &[u8] {
    block.get(start..start + length).unwrap_or_default()
}

/// Up to the first NUL.
fn c_string(bytes: &[u8]) -> Vec<u8> {
    bytes
        .iter()
        .take_while(|byte| **byte != 0)
        .copied()
        .collect()
}

/// An octal number, padded with spaces or NULs.
fn octal(bytes: &[u8]) -> Result<u64, String> {
    let digits: Vec<u8> = bytes
        .iter()
        .copied()
        .skip_while(|byte| *byte == b' ')
        .take_while(|byte| *byte != 0 && *byte != b' ')
        .collect();
    digits.iter().try_fold(0u64, |value, digit| match digit {
        b'0'..=b'7' => value
            .checked_mul(8)
            .and_then(|value| value.checked_add(u64::from(digit - b'0')))
            .ok_or_else(|| "a damaged archive (a number too large)".to_owned()),
        _ => Err("a damaged archive (an unreadable number)".to_owned()),
    })
}

/// A size: octal, or GNU's base-256 for large ones.
fn number(bytes: &[u8]) -> Result<u64, String> {
    match bytes.split_first() {
        Some((first, rest)) if first & 0x80 != 0 => {
            if first & 0x40 != 0 {
                return Err("a damaged archive (a negative size)".to_owned());
            }
            std::iter::once(first & 0x3f)
                .chain(rest.iter().copied())
                .try_fold(0u64, |value, byte| {
                    value
                        .checked_mul(256)
                        .and_then(|value| value.checked_add(u64::from(byte)))
                        .ok_or_else(|| "a damaged archive (a size too large)".to_owned())
                })
        }
        _ => octal(bytes),
    }
}

impl Header {
    fn parse(block: &[u8; BLOCK]) -> Result<Self, String> {
        let stored = octal(field(block, 148, 8))?;
        let sum: u64 = block
            .iter()
            .enumerate()
            .map(|(at, byte)| {
                if (148..156).contains(&at) {
                    u64::from(b' ')
                } else {
                    u64::from(*byte)
                }
            })
            .sum();
        if stored != sum {
            return Err("a damaged archive (a header checksum does not match)".to_owned());
        }
        let mut name = c_string(field(block, 0, 100));
        // POSIX ustar: a prefix before the name. (GNU's own format keeps
        // other data there and says "ustar  ".)
        if field(block, 257, 6) == b"ustar\0" {
            let prefix = c_string(field(block, 345, 155));
            if !prefix.is_empty() {
                let mut full = prefix;
                full.push(b'/');
                full.extend_from_slice(&name);
                name = full;
            }
        }
        Ok(Self {
            name,
            link: c_string(field(block, 157, 100)),
            size: number(field(block, 124, 12))?,
            mode: u32::try_from(octal(field(block, 100, 8))? & 0o7777).unwrap_or(0o644),
            kind: field(block, 156, 1).first().copied().unwrap_or(0),
        })
    }
}

/// The pax records used: `path`, `linkpath`, `size`.
#[derive(Debug, Default)]
struct Pax {
    path: Option<Vec<u8>>,
    linkpath: Option<Vec<u8>>,
    size: Option<u64>,
}

impl Pax {
    /// Records `"<length> <key>=<value>\n"`, the length counting the whole
    /// record.
    fn parse(data: &[u8]) -> Result<Self, String> {
        let damaged = || "a damaged archive (an unreadable pax record)".to_owned();
        let mut pax = Self::default();
        let mut rest = data;
        while !rest.is_empty() {
            let space = rest
                .iter()
                .position(|byte| *byte == b' ')
                .ok_or_else(damaged)?;
            let length: usize = std::str::from_utf8(rest.get(..space).ok_or_else(damaged)?)
                .ok()
                .and_then(|text| text.parse().ok())
                .ok_or_else(damaged)?;
            let record = rest.get(..length).ok_or_else(damaged)?;
            rest = rest.get(length..).ok_or_else(damaged)?;
            let body = record
                .get(space + 1..)
                .and_then(|body| body.strip_suffix(b"\n"))
                .ok_or_else(damaged)?;
            let equals = body
                .iter()
                .position(|byte| *byte == b'=')
                .ok_or_else(damaged)?;
            let (key, value) = (
                body.get(..equals).ok_or_else(damaged)?,
                body.get(equals + 1..).ok_or_else(damaged)?,
            );
            match key {
                b"path" => pax.path = Some(value.to_vec()),
                b"linkpath" => pax.linkpath = Some(value.to_vec()),
                b"size" => {
                    pax.size = Some(
                        std::str::from_utf8(value)
                            .ok()
                            .and_then(|text| text.parse().ok())
                            .ok_or_else(damaged)?,
                    );
                }
                _ => {}
            }
        }
        Ok(pax)
    }
}

/// Also the archive writer the install tests make plugin archives with.
#[cfg(test)]
#[path = "untar_tests.rs"]
pub(crate) mod tests;
