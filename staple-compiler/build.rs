//! Hashes the compiler's sources into `STAPLE_COMPILER_SOURCE_HASH`.
//!
//! Macro libraries are cached by the identity of the compiler that built them.
//! The `staple` executable hashes its own bytes, but a program that embeds the
//! compiler (its integration tests, each a different executable) would then
//! rebuild every library once per executable. They use this hash of the
//! sources they were built from instead.

use std::path::{Path, PathBuf};

const FNV_OFFSET: u128 = 0x6c62272e07bb014262b821756295c58d;
const FNV_PRIME: u128 = 0x0000000001000000000000000000013B;

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let workspace = manifest.parent().expect("workspace root").to_path_buf();
    let roots = [
        manifest.join("src"),
        manifest.join("Cargo.toml"),
        workspace.join("staple-syntax/src"),
        workspace.join("staple-project/src"),
        workspace.join("Cargo.lock"),
    ];
    let mut files = Vec::new();
    for root in &roots {
        println!("cargo:rerun-if-changed={}", root.display());
        collect(root, &mut files);
    }
    files.sort();
    let mut hash = FNV_OFFSET;
    let mut write = |bytes: &[u8]| {
        for byte in (bytes.len() as u64).to_le_bytes().iter().chain(bytes) {
            hash ^= u128::from(*byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    };
    for file in &files {
        let relative = file.strip_prefix(&workspace).unwrap_or(file);
        write(relative.to_string_lossy().as_bytes());
        write(&std::fs::read(file).unwrap_or_default());
    }
    println!("cargo:rustc-env=STAPLE_COMPILER_SOURCE_HASH={hash:032x}");
}

fn collect(path: &Path, files: &mut Vec<PathBuf>) {
    if path.is_file() {
        files.push(path.to_path_buf());
        return;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        collect(&entry.path(), files);
    }
}
