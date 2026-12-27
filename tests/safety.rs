//! Untrusted and damaged input: nothing may panic, destroy existing files or
//! report success for data that was not written.

use sqx_unpack::{extract, header};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn synthetic() -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/synthetic.sqx")).unwrap()
}

/// File entry block with 32-bit sizes (layout: docs/SQX-format.md).
fn entry(name: &[u8], method: u8, crc: u32, usize_: u32, stream: &[u8]) -> Vec<u8> {
    let hsz = 0x23 + name.len();
    let mut h = vec![0u8; hsz];
    h[2] = b'D';
    h[3..5].copy_from_slice(&0x14u16.to_le_bytes());
    h[5..7].copy_from_slice(&(hsz as u16).to_le_bytes());
    h[12] = method;
    h[13..17].copy_from_slice(&crc.to_le_bytes());
    h[0x19..0x1d].copy_from_slice(&(stream.len() as u32).to_le_bytes());
    h[0x1d..0x21].copy_from_slice(&usize_.to_le_bytes());
    h[0x21..0x23].copy_from_slice(&(name.len() as u16).to_le_bytes());
    h[0x23..].copy_from_slice(name);
    h.extend_from_slice(stream);
    h
}

/// Entry `from` of the synthetic archive, stored under another name.
fn renamed(from: &str, name: &[u8]) -> Vec<u8> {
    let d = synthetic();
    let e = header::parse(&d).unwrap().into_iter().find(|e| e.name == from).unwrap();
    let stream = &d[e.data_offset..e.data_offset + e.csize as usize];
    entry(name, e.method, e.crc_field, e.usize as u32, stream)
}

fn content(from: &str) -> Vec<u8> {
    let d = synthetic();
    let e = header::parse(&d).unwrap().into_iter().find(|e| e.name == from).unwrap();
    let mut out = Vec::new();
    extract::unpack_entry(&d, &e, &mut out).unwrap();
    out
}

const END: [u8; 7] = [0, 0, b'X', 0, 0, 7, 0];

fn archive(blocks: &[Vec<u8>]) -> Vec<u8> {
    let mut a = vec![0u8; 25];
    a[2] = b'R';
    a[5] = 25;
    a[7..12].copy_from_slice(b"-sqx-");
    for b in blocks {
        a.extend_from_slice(b);
    }
    a.extend_from_slice(&END);
    a
}

/// Fresh empty directory, removed on drop.
struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("sqx-safety-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
    fn write(&self, name: &str, data: &[u8]) -> PathBuf {
        let p = self.0.join(name);
        std::fs::write(&p, data).unwrap();
        p
    }
    fn files(&self) -> Vec<String> {
        let mut v: Vec<String> =
            std::fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sqx(args: &[&OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sqx")).args(args).output().unwrap()
}

/// Run `sqx <cmd> <archive> [dir]` on an archive built in memory.
fn run(tag: &str, cmd: &str, data: &[u8], dir: Option<&Path>) -> (Option<i32>, String, String) {
    let t = Tmp::new(&format!("{tag}-arc"));
    let arc = t.write("a.sqx", data);
    let mut args = vec![OsStr::new(cmd), arc.as_os_str()];
    args.extend(dir.map(Path::as_os_str));
    let o = sqx(&args);
    let s = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (o.status.code(), s(&o.stdout), s(&o.stderr))
}

#[test]
fn failed_entry_keeps_existing_file() {
    // Unsupported method, and method 6 with an undecodable stream.
    for (tag, method) in [("unsupported", 1), ("corrupt", 6)] {
        let out = Tmp::new(tag);
        out.write("keep.txt", b"precious");
        let a = archive(&[entry(b"keep.txt", method, 1, 100, &[0, 0x20, 8, 0])]);
        let (code, stdout, _) = run(tag, "x", &a, Some(&out.0));
        assert_eq!(code, Some(1), "{stdout}");
        assert_eq!(std::fs::read(out.0.join("keep.txt")).expect(tag), b"precious", "{tag}");
        assert_eq!(out.files(), ["keep.txt"], "temporary file left behind");
    }
}

#[test]
fn verified_entry_replaces_existing_file() {
    let out = Tmp::new("replace");
    out.write("hello.txt", b"old");
    let (code, stdout, _) = run("replace", "x", &archive(&[renamed("hello.txt", b"hello.txt")]), Some(&out.0));
    assert_eq!(code, Some(0), "{stdout}");
    assert_eq!(std::fs::read(out.0.join("hello.txt")).unwrap(), content("hello.txt"));
    assert_eq!(out.files(), ["hello.txt"]);
}

#[test]
fn read_only_file_is_not_replaced() {
    let out = Tmp::new("readonly");
    let p = out.write("hello.txt", b"old");
    let mut perm = std::fs::metadata(&p).unwrap().permissions();
    perm.set_readonly(true);
    std::fs::set_permissions(&p, perm.clone()).unwrap();
    let (code, stdout, _) = run("readonly", "x", &archive(&[renamed("hello.txt", b"hello.txt")]), Some(&out.0));
    let kept = std::fs::read(&p);
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    let _ = std::fs::set_permissions(&p, perm);
    assert_eq!(code, Some(1), "{stdout}");
    assert_eq!(kept.unwrap(), b"old");
}

/// Some write bit is set, but not one that applies to the owner.
#[cfg(unix)]
#[test]
fn file_the_user_cannot_write_is_not_replaced() {
    use std::os::unix::fs::PermissionsExt;
    let out = Tmp::new("unwritable");
    let p = out.write("hello.txt", b"old");
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o464)).unwrap();
    if std::fs::OpenOptions::new().write(true).open(&p).is_ok() {
        return; // root may write anything
    }
    let (code, stdout, _) = run("unwritable", "x", &archive(&[renamed("hello.txt", b"hello.txt")]), Some(&out.0));
    assert_eq!(code, Some(1), "{stdout}");
    assert_eq!(std::fs::read(&p).unwrap(), b"old");
    assert_eq!(out.files(), ["hello.txt"]);
}

#[cfg(unix)]
#[test]
fn symlink_is_replaced_not_followed_and_mode_is_kept() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let outside = Tmp::new("outside");
    let victim = outside.write("victim", b"precious");
    let out = Tmp::new("symlink");
    symlink(&victim, out.0.join("hello.txt")).unwrap();
    let private = out.write("repeat.txt", b"old");
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o600)).unwrap();
    let a = archive(&[renamed("hello.txt", b"hello.txt"), renamed("repeat.txt", b"repeat.txt")]);
    let (code, stdout, _) = run("symlink", "x", &a, Some(&out.0));
    assert_eq!(code, Some(0), "{stdout}");
    assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
    assert!(std::fs::symlink_metadata(out.0.join("hello.txt")).unwrap().is_file());
    assert_eq!(std::fs::metadata(&private).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn same_target_name_does_not_overwrite_earlier_entry() {
    // 0x9c and 0x9f are both control characters in Latin-1, so both become `_`.
    let out = Tmp::new("collision");
    let a = archive(&[renamed("hello.txt", b"a\x9c"), renamed("repeat.txt", b"a\x9f")]);
    let (code, stdout, _) = run("collision", "x", &a, Some(&out.0));
    assert_eq!(code, Some(0), "{stdout}");
    assert_eq!(out.files(), ["a_", "a_~2"], "{stdout}");
    assert_eq!(std::fs::read(out.0.join("a_")).unwrap(), content("hello.txt"));
    assert_eq!(std::fs::read(out.0.join("a_~2")).unwrap(), content("repeat.txt"));
}

#[test]
fn write_error_on_final_flush_is_reported() {
    struct Full;
    impl std::io::Write for Full {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("disk full"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let d = synthetic();
    let e = &header::parse(&d).unwrap()[0];
    let r = extract::unpack_entry(&d, e, std::io::BufWriter::new(Full));
    assert!(r.is_err(), "lost write error: {r:?}");
}

#[test]
fn huge_size_field_does_not_panic() {
    // 64-bit sizes (flag 0x80): csize puts the next block just below usize::MAX.
    let mut h = vec![0u8; 0x2c];
    h[2] = b'D';
    h[3] = 0x94;
    h[5] = 0x2c;
    h[0x19..0x21].copy_from_slice(&(u64::MAX - (25 + 0x2c) - 2).to_le_bytes());
    h[0x29] = 1;
    h[0x2b] = b'a';
    let (code, _, stderr) = run("huge", "l", &archive(&[h]), None);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn damaged_listing_fails() {
    let good = archive(&[entry(b"a", 1, 0, 0, b""), entry(b"b", 1, 0, 0, b"")]);
    assert_eq!(run("good", "l", &good, None).0, Some(0));
    // Header size of the second entry damaged: it must not just disappear.
    let mut bad = good.clone();
    bad[25 + 0x24 + 5] = 3;
    let (code, _, stderr) = run("badsize", "l", &bad, None);
    assert_eq!(code, Some(1), "{stderr}");
    // Cut in the middle of the second entry's header.
    let (code, _, stderr) = run("cut", "t", &good[..25 + 0x24 + 3], None);
    assert_eq!(code, Some(1), "{stderr}");
}

#[test]
fn control_characters_in_names_are_escaped() {
    let a = archive(&[entry(b"x\x1b[2J\nOK    fake", 1, 0, 0, b"")]);
    for cmd in ["l", "t"] {
        let (_, stdout, _) = run("escape", cmd, &a, None);
        assert!(!stdout.contains('\x1b'), "{cmd}: {stdout:?}");
        assert_eq!(stdout.lines().count(), 1, "{cmd}: {stdout:?}");
    }
}

#[test]
fn closed_output_pipe_does_not_panic() {
    let blocks: Vec<Vec<u8>> = (0..5000).map(|i| entry(format!("file{i:05}").as_bytes(), 1, 0, 0, b"")).collect();
    let t = Tmp::new("pipe");
    let arc = t.write("a.sqx", &archive(&blocks));
    for cmd in ["l", "t"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_sqx"))
            .arg(cmd)
            .arg(&arc)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stdout.take());
        let o = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(!stderr.contains("panicked"), "{cmd}: {stderr}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn listing_write_error_fails() {
    let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
    let arc = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/synthetic.sqx");
    let status = Command::new(env!("CARGO_BIN_EXE_sqx")).arg("l").arg(arc).stdout(full).status().unwrap();
    assert_eq!(status.code(), Some(1));
}

#[cfg(unix)]
#[test]
fn non_unicode_argument_does_not_panic() {
    use std::os::unix::ffi::OsStrExt;
    let o = sqx(&[OsStr::new("l"), OsStr::from_bytes(b"missing-\xff")]);
    assert_eq!(o.status.code(), Some(1), "{}", String::from_utf8_lossy(&o.stderr));
}
