//! Matches paths against globs, for the comparison with picomatch in `fuzz/globs.py`.
//!
//! Every line on stdin is a glob, followed by the paths to match, separated by tabs. Every line on
//! stdout has a `1` or a `0` for each path, or is `error` for an invalid glob.

use std::io::{self, BufRead, Write};

use staged_core::FilePatterns;

fn main() -> io::Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    for line in io::stdin().lock().lines() {
        let line = line?;
        let mut fields = line.split('\t');
        let glob = fields.next().unwrap_or_default();
        match FilePatterns::glob(glob).compile() {
            Ok(patterns) => {
                let matches: String = fields
                    .map(|path| if patterns.matches(path) { '1' } else { '0' })
                    .collect();
                writeln!(out, "{matches}")?;
            }
            Err(_) => writeln!(out, "error")?,
        }
    }
    out.flush()
}
