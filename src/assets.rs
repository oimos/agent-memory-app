//! Dashboard static assets embedded at build time (see build.rs).
include!(concat!(env!("OUT_DIR"), "/assets_gen.rs"));

pub fn count() -> usize {
    FILES.len()
}

pub fn get(path: &str) -> Option<(&'static str, &'static [u8])> {
    let p = path.trim_start_matches('/');
    let p = if p.is_empty() { "index.html" } else { p };
    FILES.iter().find(|(n, _, _)| *n == p).map(|(_, m, b)| (*m, *b))
}
