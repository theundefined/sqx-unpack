use sqx_unpack::extract;
use sqx_unpack::header;
use std::ffi::OsString;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: sqx l ARCHIVE\n       sqx t ARCHIVE\n       sqx x ARCHIVE [DIR]";

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2)
}

fn main() {
    // `args_os`: a file name that is not valid Unicode must not panic.
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let cmd = args.first().and_then(|a| a.to_str()).unwrap_or("");
    match cmd {
        "-h" | "--help" => {
            println!("{USAGE}");
            return;
        }
        "-V" | "--version" => {
            println!("sqx {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        "l" | "t" | "x" if args.len() >= 2 => {}
        _ => usage(),
    }
    let archive = Path::new(&args[1]);
    let data = std::fs::read(archive).unwrap_or_else(|e| {
        eprintln!("{}: {e}", archive.display());
        std::process::exit(1)
    });
    let (entries, damage) = header::parse_checked(&data).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(1)
    });
    let mut failed = false;
    if cmd == "l" {
        let mut out = std::io::stdout().lock();
        for e in entries {
            let name = extract::display_name(&e.name);
            if let Err(x) = writeln!(out, "{:>12} {:>12} m{} {:08x} {name}", e.usize, e.csize, e.method, e.crc_field) {
                // Stop quietly when the reader goes away (`sqx l ... | head`).
                if x.kind() != ErrorKind::BrokenPipe {
                    eprintln!("error: writing the listing: {x}");
                    failed = true;
                }
                break;
            }
        }
    } else {
        let dir = (cmd == "x").then(|| args.get(2).map_or_else(|| PathBuf::from("."), PathBuf::from));
        failed = extract::run(&data, &entries, dir.as_deref()) > 0;
    }
    if let Some(msg) = damage {
        eprintln!("error: {msg}; some entries may be missing");
        failed = true;
    }
    if failed {
        std::process::exit(1);
    }
}
