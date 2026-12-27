//! Extraction / testing of archive entries with length and CRC verification.

use crate::crc32::Crc32;
use crate::header::Entry;
use crate::ppmd;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};

/// Turn an archived name into a relative path that cannot escape the
/// destination directory: both separators are accepted, empty / `.` / `..`
/// components and drive prefixes are dropped, control characters replaced.
pub fn sanitize_name(name: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in name.split(|c| c == '/' || c == '\\') {
        let part = part.trim_matches(|c: char| c == ' ' || c == '.');
        if part.is_empty() || part.ends_with(':') && part.len() <= 2 {
            continue;
        }
        let clean: String = part.chars().map(|c| if c.is_control() || c == ':' { '_' } else { c }).collect();
        out.push(clean);
    }
    // Defence in depth: only normal components may remain.
    if out.as_os_str().is_empty() || out.components().any(|c| !matches!(c, Component::Normal(_))) {
        None
    } else {
        Some(out)
    }
}

struct CrcWriter<W: Write> {
    inner: W,
    crc: Crc32,
    len: u64,
}

impl<W: Write> Write for CrcWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.crc.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Decode one entry into `sink`, verifying size and CRC.
pub fn unpack_entry<W: Write>(archive: &[u8], e: &Entry, sink: W) -> Result<(), String> {
    if e.method != 6 {
        return Err(format!("unsupported compression method {}", e.method));
    }
    let start = e.data_offset;
    let end = usize::try_from(e.csize)
        .ok()
        .and_then(|c| start.checked_add(c))
        .filter(|&end| end <= archive.len())
        .ok_or("compressed data extends past end of archive")?;
    let mut w = CrcWriter { inner: sink, crc: Crc32::new(), len: 0 };
    ppmd::decode_sqx(&archive[start..end], e.usize, &mut w)
        .map_err(|x| x.to_string())?;
    // A buffered sink would otherwise lose its last write error on drop.
    w.flush().map_err(|x| format!("I/O error: {x}"))?;
    if w.len != e.usize {
        return Err(format!("size mismatch: got {}, expected {}", w.len, e.usize));
    }
    let crc = !w.crc.finish();
    if crc != e.crc_field {
        return Err(format!("CRC mismatch: got {crc:08x}, expected {:08x}", e.crc_field));
    }
    Ok(())
}

/// A name safe to print: control characters (terminal escape sequences,
/// newlines that could fake a status line) are shown escaped.
pub fn display_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// Test (`dir == None`) or extract all entries.  Returns the number of failures.
pub fn run(archive: &[u8], entries: &[Entry], dir: Option<&Path>) -> usize {
    let mut failures = 0;
    let mut written = HashMap::new();
    for e in entries {
        let res = match dir {
            None => unpack_entry(archive, e, std::io::sink()).map(|()| None),
            Some(d) => extract_one(archive, e, d, &mut written),
        };
        let name = display_name(&e.name);
        let line = match res {
            Ok(None) => format!("OK    {name}"),
            Ok(Some(other)) => format!("OK    {name} -> {} (name already used)", display_name(&other)),
            Err(msg) => {
                failures += 1;
                format!("FAIL  {name}: {msg}")
            }
        };
        // A closed pipe (`sqx x ... | head`) must not abort the extraction.
        let _ = writeln!(std::io::stdout(), "{line}");
    }
    failures
}

/// Key under which two paths name the same file.
fn path_key(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(any(windows, target_os = "macos")) {
        s.to_lowercase()
    } else {
        s.into_owned()
    }
}

/// `rel` itself, or `rel~2`, `rel~3`... if an earlier entry of this run took it.
/// `written` maps the paths in use to the last suffix tried for them, so that an
/// archive with thousands of equal names does not start from `~2` each time.
fn unused_path(rel: &Path, written: &mut HashMap<String, u32>) -> PathBuf {
    let key = path_key(rel);
    let Some(&last) = written.get(&key) else {
        return rel.to_path_buf();
    };
    let mut n = last;
    loop {
        n += 1;
        let mut s = rel.as_os_str().to_os_string();
        s.push(format!("~{n}"));
        let candidate = PathBuf::from(s);
        if !written.contains_key(&path_key(&candidate)) {
            written.insert(key, n);
            return candidate;
        }
    }
}

/// Create a new, empty file in `dir` to decode into.
fn create_temp(dir: &Path) -> std::io::Result<(PathBuf, File)> {
    let mut n = 0u32;
    loop {
        let path = dir.join(format!(".sqx-tmp-{}-{n}", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => return Ok((path, f)),
            Err(x) if x.kind() == ErrorKind::AlreadyExists && n < 1000 => n += 1,
            Err(x) => return Err(x),
        }
    }
}

/// Extract one entry.  The data is decoded into a temporary file which replaces
/// the destination only after size and CRC have been verified, so a failure
/// leaves an existing file untouched.  Returns the path used (relative to
/// `dir`) if it had to differ from the entry's name.
fn extract_one(archive: &[u8], e: &Entry, dir: &Path, written: &mut HashMap<String, u32>) -> Result<Option<String>, String> {
    let wanted = sanitize_name(&e.name).ok_or("unsafe or empty file name")?;
    let rel = unused_path(&wanted, written);
    let path = dir.join(&rel);
    let show = |x: std::io::Error| format!("{}: {x}", display_name(&path.display().to_string()));
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(show)?;
    // Permissions of a regular file being replaced are kept; a symlink is
    // replaced itself, never written through.
    let old = std::fs::symlink_metadata(&path).ok().filter(|m| m.is_file()).map(|m| m.permissions());
    if old.is_some() {
        // Replacing needs no write permission on the file itself; ask for it anyway.
        OpenOptions::new().write(true).open(&path).map_err(show)?;
    }
    let (tmp, f) = create_temp(parent).map_err(show)?;
    let r = old
        .map_or(Ok(()), |p| f.set_permissions(p).map_err(show))
        // The writer (and file) is closed here, before the rename.
        .and_then(|()| unpack_entry(archive, e, std::io::BufWriter::new(f)))
        .and_then(|()| std::fs::rename(&tmp, &path).map_err(show));
    if let Err(msg) = r {
        let _ = std::fs::remove_file(&tmp);
        return Err(msg);
    }
    written.insert(path_key(&rel), 1);
    Ok((rel != wanted).then(|| rel.display().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_equal_names_get_distinct_suffixes_quickly() {
        // Would take minutes if the search started from `~2` for every entry.
        const N: u32 = 100_000;
        let mut written = HashMap::new();
        written.insert(path_key(Path::new("a~3")), 1);
        let mut last = PathBuf::new();
        for _ in 0..N {
            last = unused_path(Path::new("a"), &mut written);
            assert!(written.insert(path_key(&last), 1).is_none() || last == Path::new("a"));
        }
        // `a`, then `a~2`, `a~4`... (`a~3` was taken by another entry)
        assert_eq!(last, Path::new(&format!("a~{}", N + 1)));
    }


    #[test]
    fn sanitize_blocks_traversal() {
        assert_eq!(sanitize_name("a/b.txt"), Some(PathBuf::from("a/b.txt")));
        assert_eq!(sanitize_name("..\\..\\etc\\passwd"), Some(PathBuf::from("etc/passwd")));
        assert_eq!(sanitize_name("/abs/../x"), Some(PathBuf::from("abs/x")));
        assert_eq!(sanitize_name("C:\\dir\\f.bak"), Some(PathBuf::from("dir/f.bak")));
        assert_eq!(sanitize_name(".."), None);
        assert_eq!(sanitize_name(""), None);
        assert_eq!(sanitize_name("a\0b"), Some(PathBuf::from("a_b")));
    }
}
