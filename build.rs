//! Embeds dashboard assets: `frontend/dist` when built, otherwise the no-build `ui-fallback/`.
use std::{env, fs, path::Path};

fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, std::path::PathBuf)>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.path());
    for e in entries {
        let p = e.path();
        if p.is_dir() {
            walk(base, &p, out);
        } else {
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
            out.push((rel, p));
        }
    }
}

fn mime(p: &str) -> &'static str {
    match p.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

/// Build identification: a digest of every input that affects behaviour, so an installed
/// binary can be matched to a source tree even without git history.
fn source_identity(root: &Path) {
    let mut files = Vec::new();
    for d in ["src", "migrations", "prompts", "schemas"] {
        println!("cargo:rerun-if-changed={d}");
        walk(root, &root.join(d), &mut files);
    }
    for f in ["Cargo.toml", "Cargo.lock", "build.rs"] {
        println!("cargo:rerun-if-changed={f}");
        files.push((f.to_string(), root.join(f)));
    }
    files.sort();
    let mut h = blake3::Hasher::new();
    for (rel, p) in &files {
        let bytes = fs::read(p).unwrap_or_default();
        h.update(rel.as_bytes());
        h.update(&[0]);
        h.update(&(bytes.len() as u64).to_le_bytes());
        h.update(&bytes);
    }
    let digest = h.finalize().to_hex().to_string();
    let git = std::process::Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .current_dir(root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "none".into());
    println!("cargo:rustc-env=CCMEM_SOURCE_DIGEST={}", &digest[..16]);
    println!("cargo:rustc-env=CCMEM_SOURCE_FILES={}", files.len());
    println!("cargo:rustc-env=CCMEM_GIT_REV={git}");
    println!("cargo:rustc-env=CCMEM_BUILD_PROFILE={}", env::var("PROFILE").unwrap_or_default());
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    source_identity(root);
    let dist = root.join("frontend/dist");
    let fallback = root.join("ui-fallback");
    println!("cargo:rerun-if-changed=frontend/dist");
    println!("cargo:rerun-if-changed=ui-fallback");
    let (kind, base) = if dist.join("index.html").exists() { ("frontend", dist) } else { ("fallback", fallback) };
    let mut files = Vec::new();
    walk(&base, &base, &mut files);
    let mut src = format!("pub const KIND: &str = {kind:?};\npub static FILES: &[(&str, &str, &[u8])] = &[\n");
    for (rel, p) in &files {
        println!("cargo:rerun-if-changed={}", p.display());
        src.push_str(&format!("    ({rel:?}, {:?}, include_bytes!({:?})),\n", mime(rel), p.display().to_string()));
    }
    src.push_str("];\n");
    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("assets_gen.rs");
    fs::write(out, src).unwrap();
}
