/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#[cfg(not(feature = "v8"))]
fn main() {}

#[cfg(feature = "v8")]
fn main() {
    use std::{env, path::PathBuf};

    // rusty_v8 does not export an include directory to dependent crates.
    // Vendored builds can supply the headers from the same pinned crate.
    println!("cargo:rerun-if-env-changed=RV8_V8_INCLUDE");
    println!("cargo:rerun-if-changed=src/undetectable.cc");
    let include = env::var_os("RV8_V8_INCLUDE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = env::var_os("CARGO_HOME")
                .map(PathBuf::from)
                .or_else(|| env::home_dir().map(|home| home.join(".cargo")))
                .expect("set CARGO_HOME or RV8_V8_INCLUDE");
            // Only use crates.io sources, never an unrelated private registry.
            [
                "index.crates.io-1949cf8c6b5b557f",
                "github.com-1ecc6299db9ec823",
            ]
            .into_iter()
            .map(|registry| {
                home.join("registry/src")
                    .join(registry)
                    .join("v8-158.1.0/v8/include")
            })
            .find(|path| path.join("v8-template.h").is_file())
            .expect("set RV8_V8_INCLUDE to the pinned rusty_v8 v8/include directory")
        });
    let mut build = cc::Build::new();
    build.cpp(true).std("c++20").cpp_link_stdlib(None);
    if build.get_compiler().is_like_msvc() {
        build.include(include);
    } else {
        build.flag("-isystem").flag(include);
    }
    build
        .file("src/undetectable.cc")
        .compile("rv8_undetectable");
}
