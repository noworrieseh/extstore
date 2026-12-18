// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=wrapper.h");
    println!("cargo:rerun-if-changed=csrc/shim.c");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        panic!("extstore targets macOS (macFUSE) only");
    }

    // macFUSE installs fuse3.pc in /usr/local/lib/pkgconfig. Make sure that
    // directory is searched even when pkg-config's default path omits it.
    let macfuse_pc = "/usr/local/lib/pkgconfig";
    let pc_path = match env::var("PKG_CONFIG_PATH") {
        Ok(p) if p.split(':').any(|d| d == macfuse_pc) => p,
        Ok(p) if !p.is_empty() => format!("{p}:{macfuse_pc}"),
        _ => macfuse_pc.to_string(),
    };
    // SAFETY: build scripts are single-threaded at this point.
    unsafe { env::set_var("PKG_CONFIG_PATH", pc_path) };

    let fuse = pkg_config::Config::new()
        .atleast_version("3.17")
        .probe("fuse3")
        .expect("libfuse3 from macFUSE 5.x not found (expected /usr/local/lib/pkgconfig/fuse3.pc)");

    let include_args: Vec<String> = fuse.include_paths.iter().map(|p| format!("-I{}", p.display())).collect();

    let bindings = bindgen::Builder::default()
        .header("wrapper.h")
        .clang_args(&include_args)
        .allowlist_function("fuse_.*")
        .allowlist_type("fuse_.*")
        .allowlist_var("FUSE_.*")
        .derive_default(true)
        .layout_tests(false)
        .generate_comments(false)
        .rust_edition(bindgen::RustEdition::Edition2024)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()
        .expect("bindgen failed on libfuse3 headers");

    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("fuse_bindings.rs");
    bindings.write_to_file(&out).expect("writing fuse_bindings.rs");

    let mut shim = cc::Build::new();
    shim.file("csrc/shim.c").warnings(true);
    for p in &fuse.include_paths {
        shim.include(p);
    }
    shim.compile("extstore_shim");
}
