use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result};

mod cache;
#[cfg(feature = "run-bindgen")]
mod runbindgen;

// Build or locate FLINT, then provide `flint.rs` to the crate.
//
// Normal builds copy the checked-in bindings from `bindgen/flint.rs`.
// `--features run-bindgen` regenerates that file by running bindgen once per
// FLINT header.

fn run(mut command: Command) -> Result<()> {
    let output = command
        .output()
        .with_context(|| format!("Command {command:?} did not execute normally"))?;

    anyhow::ensure!(
        output.status.success(),
        "Command failed\nCommand: {command:?}\n===== stdout\n{}===== stderr\n{}\n",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(())
}

fn main() -> Result<()> {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").context("Missing OUT_DIR")?)
        .canonicalize()
        .context("Failed to canonicalize OUT_DIR")?;

    let (include_dir, lib_dir) = if cfg!(feature = "use-system-libs") {
        system_flint()?
    } else {
        build_bundled_flint(&out_dir)?;
        let lib_dir = out_dir.join("lib");
        anyhow::ensure!(
            lib_dir.join("libflint.a").is_file(),
            "Compilation is successful, but `libflint.a` is not where it should"
        );
        println!("cargo::rustc-link-lib=flint");
        println!("cargo::rustc-link-lib=mpfr");
        println!("cargo::rustc-link-lib=gmp");
        println!("cargo::rustc-link-search=native={}", lib_dir.display());
        (out_dir.join("include"), Some(lib_dir))
    };

    anyhow::ensure!(
        include_dir.join("flint/flint.h").is_file(),
        "Compilation is successful, but `flint/flint.h` is not where it should"
    );

    if let Some(lib_dir) = &lib_dir {
        println!("cargo::metadata=LIB_DIR={}", lib_dir.display());
    }
    println!("cargo::metadata=INCLUDE_DIR={}", include_dir.display());

    if cfg!(feature = "gmp-mpfr-sys") {
        if let Ok(gmp_lib_dir) = std::env::var("DEP_GMP_LIB_DIR") {
            println!("cargo::rustc-link-search=native={gmp_lib_dir}");
        }
    }

    prepare_bindings(&include_dir, &out_dir.join("flint.rs"))
}

fn build_bundled_flint(out_dir: &Path) -> Result<()> {
    cache::watch_inputs();

    let flint_root_dir = out_dir.join("flint");
    let tmp_dir = out_dir.join("tmp");
    fs::create_dir_all(&tmp_dir)
        .with_context(|| format!("Failed to create `{}`", tmp_dir.display()))?;
    let make = || {
        let mut make = Command::new("make");
        make.current_dir(&flint_root_dir).env("TMPDIR", &tmp_dir);
        make
    };

    // FLINT does not support out-of-tree compilation, so Cargo builds a
    // private copy under OUT_DIR. Start with clean configuration and objects.
    if flint_root_dir.exists() {
        fs::remove_dir_all(&flint_root_dir).context("Failed to remove old FLINT build tree")?;
    }
    let mut cp = Command::new("cp");
    cp.arg("-Rp").arg("flint").arg(out_dir);
    run(cp)?;

    let sh = |script: &str| {
        let mut sh = Command::new("sh");
        sh.current_dir(&flint_root_dir)
            .env("TMPDIR", &tmp_dir)
            .arg(script);
        sh
    };
    if !flint_root_dir.join("configure").is_file() {
        run(sh("./bootstrap.sh"))?;
    }
    let mut configure = sh("./configure");
    configure
        .arg("--prefix")
        .arg(out_dir)
        .arg("--disable-shared");
    if cfg!(feature = "gmp-mpfr-sys") {
        configure
            .arg(format!(
                "--with-gmp-lib={}",
                std::env::var("DEP_GMP_LIB_DIR")?
            ))
            .arg(format!(
                "--with-gmp-include={}",
                std::env::var("DEP_GMP_INCLUDE_DIR")?
            ));
    }
    run(configure)?;

    let cache = cache::Cache::new(out_dir, &flint_root_dir, &tmp_dir);
    if !cache.as_ref().is_some_and(|cache| cache.restore(out_dir)) {
        eprintln!("Compiling bundled FLINT");
        let mut build = make();
        if let Some(flags) = std::env::var_os("CARGO_MAKEFLAGS") {
            build.env("MAKEFLAGS", flags);
        }
        run(build)?;

        let install = tempfile::tempdir_in(out_dir).context("Failed to stage FLINT install")?;
        let staged = install.path().display();
        let mut make_install = make();
        make_install.args([
            "install".to_owned(),
            "DESTDIR=".to_owned(),
            format!("INCLUDEDIR={staged}/include"),
            format!("LIBDIR={staged}/lib"),
            format!("BINDIR={staged}/bin"),
        ]);
        run(make_install)?;

        cache::install_artifacts(install.path(), out_dir)?;
        if let Some(cache) = &cache {
            cache.save(out_dir);
        }
    }

    let pkgconfig = out_dir.join("lib/pkgconfig");
    fs::create_dir_all(&pkgconfig)?;
    fs::copy(flint_root_dir.join("flint.pc"), pkgconfig.join("flint.pc"))?;
    Ok(())
}

// Returns the include directory and, if known, the library directory.
#[cfg(feature = "use-system-libs")]
fn system_flint() -> Result<(PathBuf, Option<PathBuf>)> {
    let library = pkg_config::Config::new()
        .statik(false)
        .probe("flint")
        .context("Failed to find system FLINT with pkg-config")?;

    // The checked-in bindings are only valid for the bundled major.minor version.
    if !cfg!(feature = "run-bindgen") {
        println!("cargo::rerun-if-changed=flint/VERSION");
        let bundled =
            fs::read_to_string("flint/VERSION").context("Failed to read `flint/VERSION`")?;
        let major_minor = |version: &str| {
            let mut parts = version.trim().split('.');
            Some((parts.next()?.to_owned(), parts.next()?.to_owned()))
        };
        let bundled_mm = major_minor(&bundled)
            .with_context(|| format!("Could not parse bundled FLINT version `{bundled}`"))?;
        let system_mm = major_minor(&library.version).with_context(|| {
            format!("Could not parse system FLINT version `{}`", library.version)
        })?;
        anyhow::ensure!(
            bundled_mm == system_mm,
            "System FLINT version `{}` is incompatible with checked-in bindings for FLINT {}.{}.x; \
             install a matching FLINT or enable `run-bindgen`",
            library.version,
            bundled_mm.0,
            bundled_mm.1,
        );
    }

    let include_dir = library
        .include_paths
        .iter()
        .find(|path| path.join("flint/flint.h").is_file())
        .cloned()
        .context("pkg-config did not report an include path containing `flint/flint.h`")?;

    println!("cargo::metadata=SYSTEM_LIB=1");
    for var in [
        "PKG_CONFIG_PATH",
        "PKG_CONFIG_LIBDIR",
        "PKG_CONFIG_SYSROOT_DIR",
    ] {
        println!("cargo::rerun-if-env-changed={var}");
    }

    Ok((include_dir, library.link_paths.first().cloned()))
}

#[cfg(not(feature = "use-system-libs"))]
fn system_flint() -> Result<(PathBuf, Option<PathBuf>)> {
    unreachable!("system_flint is only called with `use-system-libs`")
}

// Normal crate builds must not require libclang/bindgen. They use the checked-in
// file generated by `KEEP_BINDGEN_OUTPUT=1 cargo build --features run-bindgen`.
#[cfg(not(feature = "run-bindgen"))]
fn prepare_bindings(_include_dir: &Path, flint_rs: &Path) -> Result<()> {
    const GENERATED_BINDINGS: &str = "bindgen/flint.rs";
    println!("cargo::rerun-if-changed={GENERATED_BINDINGS}");
    fs::copy(GENERATED_BINDINGS, flint_rs).context("Failed to copy pregenerated bindings")?;
    Ok(())
}

#[cfg(feature = "run-bindgen")]
fn prepare_bindings(include_dir: &Path, flint_rs: &Path) -> Result<()> {
    runbindgen::generate_bindings(include_dir, flint_rs)
}
