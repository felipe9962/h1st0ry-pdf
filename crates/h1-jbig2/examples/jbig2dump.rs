//! Decodes one raw JBIG2 stream to a binary PBM (P4) file.
//!
//! ```text
//! jbig2dump <stream> [--globals <file>] [-o <out.pbm>]
//! ```
//!
//! `<stream>` is what a PDF image stream with `/JBIG2Decode` contains (standalone `.jbig2` files also work),
//! `--globals` the contents of its `/JBIG2Globals` stream. Without `-o` the PBM goes to standard output.
//! PBM uses the same layout and polarity as the decoder (rows padded to a byte, 1 = black).

use std::io::Write;
use std::process::ExitCode;

fn run() -> Result<(), String> {
    let mut stream = None;
    let mut globals = None;
    let mut output = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--globals" | "-g" => globals = Some(args.next().ok_or("--globals needs a file name")?),
            "--output" | "-o" => output = Some(args.next().ok_or("-o needs a file name")?),
            _ if stream.is_none() => stream = Some(arg),
            _ => return Err(format!("unexpected argument: {arg}")),
        }
    }
    let stream = stream.ok_or("usage: jbig2dump <stream> [--globals <file>] [-o <out.pbm>]")?;

    let read = |path: &str| std::fs::read(path).map_err(|e| format!("{path}: {e}"));
    let data = read(&stream)?;
    let globals = globals.as_deref().map(read).transpose()?;

    let bitmap = h1_jbig2::decode(&data, globals.as_deref(), &h1_jbig2::Limits::default())
        .map_err(|e| format!("{stream}: {e}"))?;

    let mut pbm = format!("P4\n{} {}\n", bitmap.width, bitmap.height).into_bytes();
    pbm.extend_from_slice(&bitmap.data);
    match output {
        Some(path) => std::fs::write(&path, &pbm).map_err(|e| format!("{path}: {e}")),
        None => std::io::stdout().write_all(&pbm).map_err(|e| e.to_string()),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("jbig2dump: {message}");
            ExitCode::FAILURE
        }
    }
}
