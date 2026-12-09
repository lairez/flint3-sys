use std::{
    collections::BTreeSet,
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};

const CACHE_ENV: &str = "FLINT_SYS_CACHE";
const CACHE_VERSION: &str = "v1";
const RECORD: &str = "flint-cache-manifest";
const ARCHIVE: &str = "lib/libflint.a";
const HEADERS: &str = "include/flint";
const NATIVE_ENV: &[&str] = &[
    "CC",
    "CXX",
    "CPP",
    "CFLAGS",
    "CXXFLAGS",
    "CPPFLAGS",
    "LDFLAGS",
    "LIBS",
    "AR",
    "ARFLAGS",
    "AS",
    "ASFLAGS",
    "LD",
    "NM",
    "RANLIB",
    "M4",
    "STRIP",
    "DLLTOOL",
    "OBJDUMP",
    "OBJCOPY",
    "PATH",
    "CPATH",
    "C_INCLUDE_PATH",
    "CPLUS_INCLUDE_PATH",
    "LIBRARY_PATH",
    "COMPILER_PATH",
    "GCC_EXEC_PREFIX",
    "SDKROOT",
    "MACOSX_DEPLOYMENT_TARGET",
    "SOURCE_DATE_EPOCH",
];
// These settings can change make or configure beyond what the probe observes.
const CUSTOM_CONFIG: &[&str] = &[
    "CONFIG_SITE",
    "MAKEFILES",
    "GNUMAKEFLAGS",
    "MAKEFLAGS",
    "MAKEOVERRIDES",
    "MFLAGS",
    "DESTDIR",
];

pub(super) fn watch_inputs() {
    println!("cargo::rerun-if-changed=flint");
    for name in NATIVE_ENV.iter().chain(CUSTOM_CONFIG).copied().chain([
        CACHE_ENV,
        "HOME",
        "XDG_CACHE_HOME",
        "LOCALAPPDATA",
    ]) {
        println!("cargo::rerun-if-env-changed={name}");
    }
}

pub(super) struct Cache {
    key: String,
    // Shared cache directory for this key, unless the shared cache is disabled.
    entry: Option<PathBuf>,
}

impl Cache {
    // Fingerprints a configured FLINT tree. Returns None when the build cannot
    // be fingerprinted reliably; it is then built locally without caching.
    pub(super) fn new(out: &Path, flint: &Path, tmp: &Path) -> Option<Self> {
        match build_key(out, flint, tmp) {
            Ok(key) => Some(Cache {
                entry: entry_path(&key),
                key,
            }),
            Err(error) => {
                eprintln!("FLINT cache unavailable: {error:#}");
                None
            }
        }
    }

    // Installs cached artifacts into `out`, from OUT_DIR itself or from the
    // shared cache. Returns false if FLINT must be compiled.
    pub(super) fn restore(&self, out: &Path) -> bool {
        if let Some(record) = local_record(out, &self.key) {
            eprintln!("Reusing bundled FLINT from OUT_DIR");
            self.publish(out, &record);
            return true;
        }
        let Some(entry) = &self.entry else {
            return false;
        };
        let restored = (|| -> Result<()> {
            let record = fs::read_to_string(entry.join(RECORD))?;
            let staging = tempfile::tempdir_in(out)?;
            copy_artifacts(entry, staging.path())?;
            ensure!(
                manifest(staging.path(), &self.key)? == record,
                "Invalid FLINT cache artifacts"
            );
            install_artifacts(staging.path(), out)?;
            write_record(out, &record)
        })();
        if restored.is_ok() {
            eprintln!("Restored bundled FLINT from cache");
        }
        restored.is_ok()
    }

    // Records freshly built artifacts in OUT_DIR and the shared cache.
    pub(super) fn save(&self, out: &Path) {
        match manifest(out, &self.key).and_then(|record| {
            write_record(out, &record)?;
            Ok(record)
        }) {
            Ok(record) => self.publish(out, &record),
            Err(error) => eprintln!("Could not record FLINT cache artifacts: {error:#}"),
        }
    }

    fn publish(&self, out: &Path, record: &str) {
        let Some(entry) = self.entry.as_deref().filter(|path| !path.exists()) else {
            return;
        };
        let published = (|| -> Result<()> {
            let parent = entry.parent().context("Missing FLINT cache parent")?;
            fs::create_dir_all(parent)?;
            let staging = tempfile::tempdir_in(parent)?;
            copy_artifacts(out, staging.path())?;
            fs::write(staging.path().join(RECORD), record)?;
            match fs::rename(staging.path(), entry) {
                Err(_) if entry.exists() => Ok(()), // A concurrent build published first.
                result => Ok(result?),
            }
        })();
        if let Err(error) = published {
            eprintln!("Could not save FLINT cache artifacts: {error:#}");
        }
    }
}

fn entry_path(key: &str) -> Option<PathBuf> {
    let root = match env::var_os(CACHE_ENV) {
        Some(value) if value.is_empty() || value == "_" => return None,
        Some(value) => env::current_dir().ok()?.join(value),
        None => default_cache_root()?.join("flint3-sys"),
    };
    Some(root.join(CACHE_VERSION).join(key))
}

fn default_cache_root() -> Option<PathBuf> {
    let absolute = |name| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    if cfg!(target_os = "macos") {
        absolute("HOME").map(|home| home.join("Library/Caches"))
    } else if cfg!(windows) {
        absolute("LOCALAPPDATA")
    } else if cfg!(unix) {
        absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|home| home.join(".cache")))
    } else {
        None
    }
}

// Hashes everything that determines the compiled artifacts: the pristine FLINT
// sources (the crate's `flint` directory, which the build tree copies), the
// build environment, the configure output, and the native toolchain and
// GMP/MPFR libraries.
fn build_key(out: &Path, flint: &Path, tmp: &Path) -> Result<String> {
    let source = Path::new("flint");
    let host = env::var("HOST")?;
    let target = env::var("TARGET")?;
    ensure!(host == target, "cross-compilation");
    ensure!(
        !CUSTOM_CONFIG
            .iter()
            .any(|name| env::var_os(name).is_some_and(|value| !value.is_empty())),
        "custom make or configure settings"
    );

    let mut hash = Sha256::new();
    for value in [CACHE_VERSION, env!("CARGO_PKG_VERSION"), &host, &target] {
        field(&mut hash, value.as_bytes());
    }
    field(&mut hash, &[u8::from(cfg!(feature = "gmp-mpfr-sys"))]);
    for name in NATIVE_ENV {
        field(&mut hash, name.as_bytes());
        let value = env::var_os(name);
        field(&mut hash, &[u8::from(value.is_some())]);
        if let Some(value) = value {
            field(&mut hash, value.as_encoded_bytes());
        }
    }
    let canonical_source = source.canonicalize()?;
    for path in tree_files(source)? {
        field(
            &mut hash,
            path.strip_prefix(source)?.as_os_str().as_encoded_bytes(),
        );
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_symlink() {
            ensure!(
                path.canonicalize()?.starts_with(&canonical_source),
                "FLINT source symlink points outside the source tree"
            );
            field(
                &mut hash,
                fs::read_link(&path)?.as_os_str().as_encoded_bytes(),
            );
        } else {
            field(&mut hash, b"");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            field(
                &mut hash,
                &(metadata.permissions().mode() & 0o111).to_le_bytes(),
            );
        }
        field(&mut hash, &file_digest(&path)?);
    }
    fingerprint(hash, out, flint, tmp)
}

fn fingerprint(mut hash: Sha256, out: &Path, flint: &Path, tmp: &Path) -> Result<String> {
    let mut relocated = Vec::new();
    if cfg!(feature = "gmp-mpfr-sys") {
        for name in ["DEP_GMP_LIB_DIR", "DEP_GMP_INCLUDE_DIR"] {
            let value = env::var(name)?;
            ensure!(!value.is_empty(), "empty {name}");
            relocated.push((value, format!("<{}>", &name[4..])));
        }
    }
    let out = out.to_str().context("non-UTF-8 Cargo output path")?;
    relocated.push((out.to_owned(), "<OUT_DIR>".to_owned()));

    for name in [
        "Makefile",
        "src/config.h",
        "src/flint-config.h",
        "config.m4",
    ] {
        let mut data = match fs::read_to_string(flint.join(name)) {
            Ok(data) => data,
            Err(error) if name == "config.m4" && error.kind() == io::ErrorKind::NotFound => {
                String::new()
            }
            Err(error) => return Err(error).with_context(|| format!("Reading FLINT {name}")),
        };
        // Cargo relocates these directories when the target directory changes.
        for (value, placeholder) in &relocated {
            data = data.replace(value, placeholder);
        }
        field(&mut hash, data.as_bytes());
    }
    probe_native_inputs(flint, tmp, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

// Run through FLINT's configured make variables so the probes use the same
// compiler, search paths, and flags as the native build.
const PROBE_MAKEFILE: &str = r#"
.PHONY: flint-sys-cache-probe
flint-sys-cache-probe:
	@test '$(words $(CC))' = 1
	@$(CC) --version > .flint-sys-compiler
	@for tool in $(CC) $(firstword $(AR)) $(firstword $(LD)) $(firstword $(M4)) make; do command -v "$$tool" || exit 1; done > .flint-sys-tools
	@for tool in as ld; do name=$$($(CC) -print-prog-name=$$tool) || exit 1; command -v "$$name" || exit 1; done >> .flint-sys-tools
	@$(CC) $(CFLAGS) $(CPPFLAGS) $(LIB_CPPFLAGS) -E .flint-sys-probe.c -o .flint-sys-headers
	@$(CC) $(CFLAGS) $(CPPFLAGS) $(LIB_CPPFLAGS) $(LDFLAGS) -Wl,-t .flint-sys-probe.c -o .flint-sys-probe$(EXEEXT) $(LIBS) > .flint-sys-libraries 2>&1
"#;
const PROBE_SOURCE: &str = r#"
#include <gmp.h>
#include <mpfr.h>
int main(void) {
    mpz_t z;
    mpfr_t f;
    mpz_init(z);
    mpfr_init2(f, 32);
    mpfr_clear(f);
    mpz_clear(z);
    return 0;
}
"#;

fn probe_native_inputs(flint: &Path, tmp: &Path, hash: &mut Sha256) -> Result<()> {
    fs::write(flint.join(".flint-sys-probe.mk"), PROBE_MAKEFILE)?;
    fs::write(flint.join(".flint-sys-probe.c"), PROBE_SOURCE)?;
    super::run({
        let mut make = Command::new("make");
        make.current_dir(flint).env("TMPDIR", tmp).args([
            "-f",
            "Makefile",
            "-f",
            ".flint-sys-probe.mk",
            "flint-sys-cache-probe",
        ]);
        make
    })?;

    field(hash, &fs::read(flint.join(".flint-sys-compiler"))?);
    let tools = fs::read_to_string(flint.join(".flint-sys-tools"))?;
    for tool in tools.lines().collect::<BTreeSet<_>>() {
        let tool = flint.join(tool);
        let resolved = tool.canonicalize()?;
        watch_file(&tool)?;
        field(hash, resolved.as_os_str().as_encoded_bytes());
        let metadata = resolved.metadata()?;
        field(hash, &metadata.len().to_le_bytes());
        field(hash, format!("{:?}", metadata.modified()?).as_bytes());
    }

    let headers = fs::read_to_string(flint.join(".flint-sys-headers"))?;
    let libraries = fs::read_to_string(flint.join(".flint-sys-libraries"))?;
    for name in ["gmp", "mpfr"] {
        let header_name = format!("{name}.h");
        let header = headers
            .lines()
            .filter(|line| line.starts_with("# "))
            .filter_map(|line| line.split('"').nth(1))
            .map(|path| flint.join(path))
            .find(|path| {
                path.file_name()
                    .is_some_and(|file| file == header_name.as_str())
            })
            .with_context(|| format!("could not locate {header_name}"))?;
        watch_file(&header)?;
        field(hash, &file_digest(&header)?);

        let prefix = format!("lib{name}.");
        let mut found = false;
        let mut seen = BTreeSet::new();
        for line in libraries.lines() {
            let library = flint.join(line.trim());
            let Some(file) = library.file_name().and_then(|file| file.to_str()) else {
                continue;
            };
            if file.starts_with(&prefix) && library.is_file() && seen.insert(library.clone()) {
                found = true;
                watch_file(&library)?;
                field(hash, file.as_bytes());
                field(hash, &file_digest(&library)?);
            }
        }
        ensure!(found, "could not locate the configured {name} library");
        field(hash, b"");
    }
    Ok(())
}

fn watch_file(path: &Path) -> Result<()> {
    println!("cargo::rerun-if-changed={}", path.display());
    let resolved = path.canonicalize()?;
    if resolved != path {
        println!("cargo::rerun-if-changed={}", resolved.display());
    }
    Ok(())
}

fn field(hash: &mut Sha256, data: &[u8]) {
    hash.update((data.len() as u64).to_le_bytes());
    hash.update(data);
}

fn file_digest(path: &Path) -> Result<[u8; 32]> {
    let mut file = fs::File::open(path).with_context(|| format!("Opening {}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            return Ok(hash.finalize().into());
        }
        hash.update(&buffer[..count]);
    }
}

fn tree_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if dir == root && entry.file_name() == ".git" {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file() || kind.is_symlink() {
                files.push(entry.path());
            } else {
                bail!("Unexpected file type at {}", entry.path().display());
            }
        }
    }
    files.sort_unstable();
    Ok(files)
}

fn manifest(root: &Path, key: &str) -> Result<String> {
    let archive = root.join(ARCHIVE);
    ensure!(
        archive.symlink_metadata()?.file_type().is_file(),
        "Invalid FLINT archive"
    );
    let headers = root.join(HEADERS);
    ensure!(
        headers.symlink_metadata()?.is_dir(),
        "Invalid FLINT header directory"
    );
    ensure!(headers.join("flint.h").is_file(), "Missing FLINT header");

    let mut hash = Sha256::new();
    field(&mut hash, &file_digest(&archive)?);
    for header in tree_files(&headers)? {
        field(
            &mut hash,
            header
                .strip_prefix(&headers)?
                .as_os_str()
                .as_encoded_bytes(),
        );
        field(&mut hash, &file_digest(&header)?);
    }
    Ok(format!("{key}\n{:x}\n", hash.finalize()))
}

fn local_record(root: &Path, key: &str) -> Option<String> {
    let record = fs::read_to_string(root.join(RECORD)).ok()?;
    (record.lines().next() == Some(key) && manifest(root, key).ok()? == record).then_some(record)
}

fn copy_artifacts(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to.join("lib"))?;
    fs::copy(from.join(ARCHIVE), to.join(ARCHIVE))?;
    let headers = from.join(HEADERS);
    fs::create_dir_all(to.join(HEADERS))?;
    for header in tree_files(&headers)? {
        let dest = to.join(HEADERS).join(header.strip_prefix(&headers)?);
        fs::create_dir_all(dest.parent().expect("header has parent directory"))?;
        fs::copy(header, dest)?;
    }
    Ok(())
}

pub(super) fn install_artifacts(from: &Path, to: &Path) -> Result<()> {
    let headers = to.join(HEADERS);
    match fs::remove_dir_all(&headers) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error).context("Removing old FLINT headers"),
    }
    fs::create_dir_all(to.join("include"))?;
    fs::create_dir_all(to.join("lib"))?;
    fs::rename(from.join(HEADERS), headers).context("Installing FLINT headers")?;
    fs::rename(from.join(ARCHIVE), to.join(ARCHIVE)).context("Installing the FLINT archive")?;
    Ok(())
}

fn write_record(out: &Path, record: &str) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(out)?;
    file.write_all(record.as_bytes())?;
    file.persist(out.join(RECORD))?;
    Ok(())
}
