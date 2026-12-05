//! Build script for `victory`:
//! 1. Exports the D3D12 Agility SDK opt-in symbols (`D3D12SDKVersion`,
//!    `D3D12SDKPath`, defined in `src/main.rs`) from `victory.exe` and
//!    delay-loads `d3d12.dll`, so `agility::init()` runs before `d3d12.dll`
//!    loads and picks up a local `D3D12\D3D12Core.dll` on Windows 10 without
//!    breaking Windows 11 hosts where the folder is absent.
//! 2. Compresses the bundled FidelityFX and Streamline DLLs with `zlib-rs`
//!    (level 9) into `OUT_DIR` and generates `bundled_dlls.rs`, shrinking the
//!    standalone single-file executable while verifying integrity via BLAKE3.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const FIDELITYFX_DIR: &str = "../../bin/fidelityfx-2.4.0";
const FIDELITYFX_FILES: [&str; 4] = [
    "LICENSE.txt",
    "amd_fidelityfx_loader_dx12.dll",
    "amd_fidelityfx_upscaler_dx12.dll",
    "amd_fidelityfx_framegeneration_dx12.dll",
];

const STREAMLINE_DIR: &str = "../../bin/streamline";
const STREAMLINE_FILES: [&str; 8] = [
    "sl.interposer.dll",
    "sl.common.dll",
    "sl.dlss.dll",
    "sl.dlss_g.dll",
    "sl.pcl.dll",
    "sl.reflex.dll",
    "nvngx_dlss.dll",
    "nvngx_dlssg.dll",
];

struct PackedEntry {
    name: &'static str,
    raw_len: usize,
    hash: [u8; 32],
    out_file: String,
}

fn pack_group(manifest_dir: &Path, out_dir: &Path, prefix: &str, rel_dir: &str, files: &[&'static str]) -> Vec<PackedEntry> {
    let mut entries = Vec::with_capacity(files.len());
    for &name in files {
        let rel = format!("{rel_dir}/{name}");
        println!("cargo:rerun-if-changed={rel}");
        let src_path = manifest_dir.join(&rel);
        let raw = std::fs::read(&src_path).unwrap_or_else(|e| panic!("reading {}: {e}", src_path.display()));
        let hash = *blake3::hash(&raw).as_bytes();
        let hex = blake3::Hash::from_bytes(hash).to_hex();

        let safe = format!("{prefix}_{name}.zlib");
        let zpath: PathBuf = out_dir.join(&safe);
        let mpath: PathBuf = out_dir.join(format!("{safe}.meta"));
        let expected_meta = format!("{hex} {}", raw.len());

        let cached_ok = zpath.is_file()
            && std::fs::read_to_string(&mpath).is_ok_and(|m| m.trim() == expected_meta);

        if !cached_ok {
            let mut buf = vec![0u8; zlib_rs::compress_bound(raw.len())];
            let (packed, rc) = zlib_rs::compress_slice(&mut buf, &raw, zlib_rs::DeflateConfig::new(9));
            assert_eq!(rc, zlib_rs::ReturnCode::Ok, "zlib compress failed for {name}");
            std::fs::write(&zpath, packed)
                .unwrap_or_else(|e| panic!("writing {}: {e}", zpath.display()));
            std::fs::write(&mpath, &expected_meta)
                .unwrap_or_else(|e| panic!("writing {}: {e}", mpath.display()));
        }

        entries.push(PackedEntry {
            name,
            raw_len: raw.len(),
            hash,
            out_file: safe,
        });
    }
    entries
}

fn emit_array(out: &mut String, const_name: &str, entries: &[PackedEntry]) {
    let _ = writeln!(out, "const {const_name}: [BundledFile; {}] = [", entries.len());
    for e in entries {
        let _ = writeln!(out, "    BundledFile {{");
        let _ = writeln!(out, "        name: {:?},", e.name);
        let _ = writeln!(out, "        raw_len: {},", e.raw_len);
        let _ = writeln!(out, "        hash: {:?},", e.hash);
        let _ = writeln!(
            out,
            "        compressed: include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{}\")),",
            e.out_file
        );
        let _ = writeln!(out, "    }},");
    }
    let _ = writeln!(out, "];");
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if windows && msvc {
        println!("cargo:rustc-link-arg-bin=victory=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bin=victory=/EXPORT:D3D12SDKPath,DATA");
        // Delay-load `d3d12.dll` so `agility::init()` at the top of `main()`
        // runs BEFORE `d3d12.dll` loads and reads `D3D12SDKVersion`.
        println!("cargo:rustc-link-arg-bin=victory=/DELAYLOAD:d3d12.dll");
        println!("cargo:rustc-link-arg-bin=victory=delayimp.lib");
    }

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());

    let ffx = pack_group(&manifest_dir, &out_dir, "ffx", FIDELITYFX_DIR, &FIDELITYFX_FILES);
    let sl = pack_group(&manifest_dir, &out_dir, "sl", STREAMLINE_DIR, &STREAMLINE_FILES);

    let mut code = String::new();
    code.push_str(
        "struct BundledFile {\n    name: &'static str,\n    raw_len: usize,\n    hash: [u8; 32],\n    compressed: &'static [u8],\n}\n\n",
    );
    emit_array(&mut code, "FIDELITYFX", &ffx);
    code.push('\n');
    emit_array(&mut code, "STREAMLINE", &sl);

    let gen_path = out_dir.join("bundled_dlls.rs");
    if std::fs::read_to_string(&gen_path).ok().as_deref() != Some(code.as_str()) {
        std::fs::write(&gen_path, code)
            .unwrap_or_else(|e| panic!("writing {}: {e}", gen_path.display()));
    }
}
