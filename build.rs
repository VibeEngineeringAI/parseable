/*
 * Parseable Server (C) 2022 - 2025 Parseable, Inc.
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as
 * published by the Free Software Foundation, either version 3 of the
 * License, or (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU Affero General Public License for more details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 *
 */

use std::{env, io};

#[path = "build_support/git_sha.rs"]
mod git_sha;

#[path = "build_support/native_ui.rs"]
mod native_ui;

pub fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_support/native_ui.rs");
    println!("cargo:rerun-if-changed=build_support/git_sha.rs");

    ui::setup()?;
    emit_git_sha();

    Ok(())
}

fn emit_git_sha() {
    println!("cargo:rerun-if-env-changed=VERGEN_GIT_SHA");
    let resolved = git_sha::resolve(
        env::var("VERGEN_GIT_SHA").ok().as_deref(),
        env::var("PROFILE").as_deref() == Ok("debug"),
    );
    for path in resolved.rerun_paths {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    println!("cargo:rustc-env=VERGEN_GIT_SHA={}", resolved.sha);
}

mod ui {
    use static_files::resource_dir;
    use std::{env, io, path::PathBuf};

    use crate::native_ui;

    const NO_UI_STUB: &str = "pub fn generate() -> ::std::collections::HashMap<&'static str, ::static_files::Resource> { ::std::collections::HashMap::new() }\n";

    pub fn setup() -> io::Result<()> {
        for name in ["NEXT_ASSETS_PATH", "P_BUILD_NO_UI", "LOCAL_ASSETS_PATH"] {
            println!("cargo:rerun-if-env-changed={name}");
        }
        if env::var_os("LOCAL_ASSETS_PATH").is_some() {
            return Err(io::Error::other(
                "LOCAL_ASSETS_PATH was removed with the classic UI; build frontend/ and set NEXT_ASSETS_PATH to its dist directory",
            ));
        }
        let assets = env::var_os("NEXT_ASSETS_PATH").map(PathBuf::from);
        let disabled = native_ui::no_ui(
            env::var("P_BUILD_NO_UI").ok().as_deref(),
            env::var("PROFILE").as_deref() == Ok("debug"),
            assets.is_some(),
        )?;
        if disabled {
            println!(
                "cargo:warning=Building without a UI for backend development (P_BUILD_NO_UI=1)"
            );
            println!("cargo:rustc-env=UI_VERSION=disabled");
            let generated = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("generated.rs");
            return native_ui::write_if_changed(&generated, NO_UI_STUB);
        }
        let path = assets.ok_or_else(|| io::Error::other(
            "Native UI assets are required. Run `cd frontend && npm ci && npm run build`, then set NEXT_ASSETS_PATH to frontend/dist. For backend-only debug development, set P_BUILD_NO_UI=1.",
        ))?;
        println!("cargo:rerun-if-changed={}", path.display());
        native_ui::validate(&path)?;
        println!(
            "cargo:rustc-env=UI_VERSION=native-{}",
            env!("CARGO_PKG_VERSION")
        );
        resource_dir(path).build()
    }
}
