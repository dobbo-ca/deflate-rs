//! The Rust side of the encoder parity check: `encode_oracle <inputs> <manifest>` compresses every
//! input at every level like `tests/parity/go/oracle/encode.go` and writes one manifest line per
//! input, operation and level: `<name>.<op>-l<level> out <len> <fnv64a-hex>`, the compressed
//! bytes. The manifests of the two must be equal (`docs/parity.md`, "The encoder").

use deflate::{Writer, zlib};
use std::env;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;

/// FNV-1a 64 of `b`.
fn fnv(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &c| {
        (h ^ u64::from(c)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The operations: one write, writes of 1000 bytes (`c`), and a flush after a third (`s`).
const OPS: [(&str, bool, &str); 5] = [
    ("flate", false, ""),
    ("flate-c", false, "c"),
    ("flate-s", false, "s"),
    ("zlib", true, ""),
    ("zlib-s", true, "s"),
];

fn feed(w: &mut impl Write, data: &[u8], mode: &str) -> io::Result<()> {
    match mode {
        "c" => {
            for c in data.chunks(1000) {
                w.write_all(c)?;
            }
        }
        "s" => {
            let k = data.len() / 3;
            w.write_all(&data[..k])?;
            w.flush()?;
            w.write_all(&data[k..])?;
        }
        _ => w.write_all(data)?,
    }
    Ok(())
}

fn compress(data: &[u8], level: i32, z: bool, mode: &str) -> io::Result<Vec<u8>> {
    if z {
        let mut w = zlib::Writer::new(Vec::new(), level).map_err(io::Error::other)?;
        feed(&mut w, data, mode)?;
        w.finish()
    } else {
        let mut w = Writer::new(Vec::new(), level).map_err(io::Error::other)?;
        feed(&mut w, data, mode)?;
        w.finish()
    }
}

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().collect();
    let [_, input, manifest] = args.as_slice() else {
        eprintln!("usage: encode_oracle <inputs> <manifest>");
        std::process::exit(2);
    };
    // Sorted bytewise, as Go's `os.ReadDir`.
    let mut names = Vec::new();
    for entry in fs::read_dir(input)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    let mut m = BufWriter::with_capacity(1 << 20, File::create(manifest)?);
    for name in &names {
        let data = fs::read(Path::new(input).join(name))?;
        for level in -2..=9 {
            for (op, z, mode) in OPS {
                let out = compress(&data, level, z, mode)?;
                writeln!(
                    m,
                    "{name}.{op}-l{level} out {} {:016x}",
                    out.len(),
                    fnv(&out)
                )?;
            }
        }
    }
    m.flush()
}
