//! The lexical and naming foundations of an atomic file transaction.
//!
//! The lexical guard runs before any system call: a path that names another
//! host, a device, or a fork of a file is rejected from its text alone, so the
//! transaction never opens it. The temp name gives each writer its own file so
//! two writers cannot truncate one another's half-written bytes. Both are pure
//! over their inputs so a host with no Windows kernel can still exercise every
//! branch.

#[cfg(not(target_os = "windows"))]
use nix::fcntl::OFlag;
use std::fs::OpenOptions;
#[cfg(target_os = "windows")]
use std::fs::{symlink_metadata, write};
use std::io;
#[cfg(target_os = "windows")]
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::Duration;
#[cfg(windows)]
use std::{ffi::OsString, path::Component};
#[cfg(unix)]
use std::{
    fs::{Permissions, metadata, set_permissions},
    os::unix::fs::{MetadataExt, PermissionsExt},
};
#[cfg(not(target_os = "windows"))]
use std::{
    fs::{remove_file, rename},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    process::id,
    sync::atomic::{AtomicU64, Ordering},
};

/// The mode a newly created file lands at when only its owner may read it.
pub const OWNER_ONLY_FILE_MODE: u32 = 0o600;

/// Restrict an existing file to its owner. A file an earlier build left wider
/// stays wider until this runs, so a caller that opens a long-lived file calls
/// it on every open rather than only on creation. On a host without file modes
/// this does nothing, like set_creation_mode.
pub fn tighten_owner_only(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        set_permissions(path, Permissions::from_mode(OWNER_ONLY_FILE_MODE))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// The mode a newly created file lands at when its readers include
/// teammates working from the same checkout.
pub const SHARED_FILE_MODE: u32 = 0o644;

/// Whether the host file system treats backslash as a path separator. Upper
/// layers query this constant instead of scattering OS conditionals.
pub const BACKSLASH_SEPARATOR: bool = cfg!(target_os = "windows");

/// Translate a supplied path string into a native host path. On Windows,
/// translates POSIX drive mounts (/d/work, /cygdrive/d/work) into native drive
/// paths so joining against a drive-rooted workspace never duplicates the
/// drive letter (D:\d\work). On Unix every spelling stays unchanged.
pub fn normalize_host_path(raw: &str) -> PathBuf {
    #[cfg(target_os = "windows")]
    if let Some(native) = translate_posix_drive(raw) {
        return PathBuf::from(native);
    }
    PathBuf::from(raw)
}

/// Ask the host for the creation mode of a file this writer opens. A posix
/// host honors the mode; a host without file modes ignores it, so an upper
/// layer states its intent once and carries no platform conditional.
pub fn set_creation_mode(opts: &mut OpenOptions, mode: u32) {
    #[cfg(not(target_os = "windows"))]
    {
        opts.mode(mode);
    }
    #[cfg(target_os = "windows")]
    {
        let _ = (opts, mode);
    }
}

#[cfg(test)]
mod tests;

/// The reason a path was rejected at the lexical gate, before any handle was
/// opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LexicalRejection {
    /// A UNC path names a share on another host, which is a network read with
    /// credential exposure rather than a local file.
    UncShare,
    /// A DOS reserved device name resolves to a device rather than a file, so
    /// a write to it reaches hardware or a null sink.
    ReservedDevice,
    /// An alternate data stream names a fork of a file, which the transaction
    /// does not replace.
    AlternateDataStream,
}

/// Reject a path that cannot be opened safely from its text alone.
///
/// The check is lexical on purpose: a UNC path that reaches another host over
/// SMB can stall on a dead server and leak credentials, and a reparse point
/// check that opens the handle first has already paid that cost. The device and
/// stream checks run on each path component so a name buried under directories
/// is still caught.
pub fn reject(path: &str) -> Option<LexicalRejection> {
    if is_unc(path) {
        return Some(LexicalRejection::UncShare);
    }
    for component in components(path) {
        if is_alternate_data_stream(&component) {
            return Some(LexicalRejection::AlternateDataStream);
        }
        if is_reserved_device(&component) {
            return Some(LexicalRejection::ReservedDevice);
        }
    }
    None
}

/// Translate a POSIX drive path a Git Bash shell hands the transaction into the
/// Windows path it names, or None when the path is not one of those forms.
///
/// The MSYS forms are a drive letter behind a single slash and behind the
/// cygdrive mount. The translation is lexical so the transaction does not pay a
/// probe to learn what the shell already named.
pub fn translate_posix_drive(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    if bytes.len() >= 2
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && (bytes.len() == 2 || bytes[2] == b'/' || bytes[2] == b'\\')
    {
        return Some(drive_path(bytes[1], &path[2..]));
    }
    if let Some(rest) = path
        .strip_prefix("/cygdrive/")
        .or_else(|| path.strip_prefix("/CYGDRIVE/"))
    {
        let bytes = rest.as_bytes();
        if !bytes.is_empty()
            && bytes[0].is_ascii_alphabetic()
            && (bytes.len() == 1 || bytes[1] == b'/' || bytes[1] == b'\\')
        {
            return Some(drive_path(bytes[0], &rest[1..]));
        }
    }
    None
}

/// A unique temp file name for one writer, beside the file it replaces.
///
/// The pid and the counter together name a writer that no other writer shares,
/// so the temp file one truncates while it writes is never the temp file
/// another is mid-flight in. The leading dot marks the file as transient so a
/// listing can hide it, and the original extension is kept so a reader that
/// filters by extension still sees it.
pub fn temp_name_for(name: &str, pid: u32, seq: u64) -> String {
    let (stem, extension) = split_extension(name);
    match extension {
        Some(ext) => format!(".{stem}.{pid}.{seq}.{ext}"),
        None => format!(".{stem}.{pid}.{seq}.tmp"),
    }
}

/// Whether a path is a UNC share path: a network share, not a local path
/// behind an extended-length or device prefix.
///
/// The backslash and forward-slash double leaders name a network share only
/// when they are not the local path prefix. The prefixes that name a local
/// path or a local device are not a share, with the one exception of the
/// network form under that prefix.
fn is_unc(path: &str) -> bool {
    let bytes = path.as_bytes();
    if !((bytes.len() >= 2 && bytes[0] == b'\\' && bytes[1] == b'\\')
        || (bytes.len() >= 2 && bytes[0] == b'/' && bytes[1] == b'/'))
    {
        return false;
    }
    let rest = &path[2..];
    // The prefix forms name a local path or a local device, not a share, with
    // the one exception of the network form under that prefix.
    if rest.starts_with('?') || rest.starts_with('.') {
        return rest.starts_with("?\\UNC\\")
            || rest.starts_with("?/UNC/")
            || rest.starts_with(".\\UNC\\")
            || rest.starts_with("./UNC/");
    }
    true
}

/// The path components, split on either separator and with empties dropped.
fn components(path: &str) -> Vec<String> {
    path.split(['\\', '/'])
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Whether a component is an alternate data stream: a colon that does not belong
/// to a drive letter. A drive letter is exactly two bytes, one alphabetic and
/// one colon; anything longer with a colon is a stream fork or a drive-relative
/// path the transaction does not open, so it is rejected rather than guessed at.
fn is_alternate_data_stream(component: &str) -> bool {
    let bytes = component.as_bytes();
    if !bytes.contains(&b':') {
        return false;
    }
    !(bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

/// Whether a component names a DOS reserved device. The stem before the first
/// dot is the name a device answers to, so the check reads it past an
/// extension the way the kernel does.
fn is_reserved_device(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "NUL"
            | "CON"
            | "PRN"
            | "AUX"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Build the Windows path for a drive letter and the rest that follows it. The
/// rest keeps the separators it had, with forward slashes turned to backslashes
/// so the path is one the Windows kernel reads.
fn drive_path(letter: u8, rest: &str) -> String {
    let upper = letter.to_ascii_uppercase();
    let mut out = String::from(upper as char);
    out.push_str(":\\");
    let rest = rest.trim_start_matches(['/', '\\']).replace('/', "\\");
    if !rest.is_empty() {
        out.push_str(&rest);
    }
    out
}

/// Split a file name into its stem and its extension, where the extension is the
/// part after the last dot and is None when the name has no dot.
fn split_extension(name: &str) -> (&str, Option<&str>) {
    match name.rfind('.') {
        Some(0) | None => (name, None),
        Some(index) => (&name[..index], Some(&name[index + 1..])),
    }
}

/// The backoff schedule a sharing violation retries through before the replace
/// gives up. Each step doubles, capped at 32 milliseconds, so a transient lock
/// a reader or an antivirus scan holds clears without a long stall.
pub fn backoff_schedule() -> [Duration; 5] {
    [2, 4, 8, 16, 32].map(Duration::from_millis)
}

/// The identity of a file on a volume, the pair an atomic replace checks to
/// tell the file it replaced from one a concurrent writer swapped underneath
/// it. The volume serial and the 128-bit file id are the pair the kernel
/// reports, which lines up with the device and inode pair on a posix host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    /// The serial number of the volume the file lives on.
    pub volume: u64,
    /// The 128-bit file id the volume reports for the file.
    pub file_id: u128,
}

/// The per-writer counter that names one temp file after another on a posix
/// host, so two replaces in the same process never share the temp path.
#[cfg(not(target_os = "windows"))]
static POSIX_SEQ: AtomicU64 = AtomicU64::new(0);

/// Replace the target file's contents atomically, so a reader never sees the
/// file half-written and two writers cannot truncate one another's bytes.
///
/// On Windows the replace renames a temp over the target with POSIX semantics,
/// so a reader holding the target open does not block it. On a posix host the
/// rename is already atomic and overwriting, so the same temp-and-rename runs
/// through the standard library.
pub fn atomic_replace(target: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        crate::windows::atomic_replace(target, bytes)
    }
    #[cfg(not(target_os = "windows"))]
    {
        atomic_replace_std(target, bytes)
    }
}

/// The posix replace: write a uniquely-named temp beside the target, opened with
/// owner-only permissions, and rename it over. The rename is atomic and
/// overwrites on a posix host, which is the guarantee the Windows kernel needs
/// the POSIX-semantics flag for. A failed write or rename deletes the temp so no
/// transient file is left behind.
#[cfg(not(target_os = "windows"))]
fn atomic_replace_std(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let file_name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let seq = POSIX_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let temp_name = temp_name_for(&file_name, id(), seq);
    let temp_path = parent.join(&temp_name);
    // The temp is opened owner-only so the value never sits on disk in a file a
    // later reader could open before the rename completes.
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temp_path)?;
    if let Err(error) = file.write_all(bytes) {
        drop(remove_file(&temp_path));
        return Err(error);
    }
    drop(file);
    if let Err(error) = rename(&temp_path, target) {
        drop(remove_file(&temp_path));
        return Err(error);
    }
    Ok(())
}

/// Write bytes to the path, refusing to follow a symbolic link in its final
/// component.
///
/// A caller resolves a path and then writes it; a link swapped into the final
/// position between the two steps would redirect the bytes to the link's
/// target. On a posix host the open carries the no-follow flag, so the open
/// itself fails when the final component is a link and the swap cannot take
/// effect. A Windows host has no flag that rides the open, so it rejects a
/// final-component link it can see before writing; that check keeps the
/// ordinary case honest but leaves a window a racing linker could still win,
/// so the Windows form is best effort rather than atomic. Parent directories
/// are followed on both, which matches the resolution the caller already did;
/// the guard covers only the final component.
pub fn write_no_follow(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(not(target_os = "windows"))]
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(OFlag::O_NOFOLLOW.bits())
            .open(path)?;
        file.write_all(bytes)
    }
    #[cfg(target_os = "windows")]
    {
        if symlink_metadata(path)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "refusing to write through symlink",
            ));
        }
        write(path, bytes)
    }
}

/// Whether two paths live on the same filesystem. A missing path is measured
/// through its nearest existing ancestor, so a directory that has not been
/// created yet is judged by the volume it would be created on. An unresolvable path
/// answers no, so the caller falls back to the location that is guaranteed to
/// work.
#[cfg(unix)]
pub fn same_volume(a: &Path, b: &Path) -> bool {
    match (volume_id(a), volume_id(b)) {
        (Some(device_a), Some(device_b)) => device_a == device_b,
        _ => false,
    }
}

#[cfg(unix)]
fn volume_id(path: &Path) -> Option<u64> {
    let mut cursor = path;
    loop {
        if let Ok(data) = metadata(cursor) {
            return Some(data.dev());
        }
        cursor = cursor.parent()?;
    }
}

/// Whether two paths live on the same volume. Windows measures through the
/// nearest existing ancestor and compares the volume prefix; drive letters are written in either case.
#[cfg(windows)]
pub fn same_volume(a: &Path, b: &Path) -> bool {
    match (volume_prefix(a), volume_prefix(b)) {
        (Some(volume_a), Some(volume_b)) => volume_a.eq_ignore_ascii_case(&volume_b),
        _ => false,
    }
}

/// The volume a path lives on, read from its nearest existing ancestor's
/// drive letter or UNC share.
#[cfg(windows)]
fn volume_prefix(path: &Path) -> Option<OsString> {
    let mut cursor = path;
    loop {
        if let Ok(canonical) = dunce::canonicalize(cursor) {
            return canonical
                .components()
                .next()
                .filter(|component| matches!(component, Component::Prefix(_)))
                .map(|component| component.as_os_str().to_os_string());
        }
        cursor = cursor.parent()?;
    }
}

#[cfg(not(any(unix, windows)))]
pub fn same_volume(_a: &Path, _b: &Path) -> bool {
    false
}
