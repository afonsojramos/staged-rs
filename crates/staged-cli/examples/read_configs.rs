//! Reads JavaScript configs without Node.js, for the comparison in `fuzz/configs.py`.
//!
//! Every line on stdin is the path of a config. Every line on stdout has a `1` when no pattern of it
//! starts with `../` for sure, or a `0`. After that comes the config as JSON, or nothing when it has
//! code or Node.js cannot load it.

use std::io::{self, BufRead, Write};
use std::path::Path;

#[path = "../src/js_text.rs"]
mod js_text;

fn main() -> io::Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    for path in io::stdin().lock().lines() {
        let path = path?;
        let path = Path::new(&path);
        let bytes = std::fs::read(path)?;
        let text = String::from_utf8_lossy(&bytes);
        let stays_inside = u8::from(js_text::stays_inside(&text));
        let data = js_text::data(&text).filter(|data| {
            js_text::node_accepts(path, data, &js_text::PackageTypeCache::default())
        });
        let json = data.map(|data| data.to_fuzz_json()).unwrap_or_default();
        writeln!(out, "{stays_inside}{json}")?;
    }
    out.flush()
}
