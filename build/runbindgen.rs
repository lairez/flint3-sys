use std::{
    fs,
    io::{self, Write},
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

use anyhow::{Context, Result};

// Headers that we don't want to expose
static SKIP_HEADERS: &[&str] = &[
    // dependend on NTL
    r"^NTL-interface\.h$",
    // platform dependent variables. In principle, it could be interesting to
    // expose them, but since we ship the rust bindings, instead of building
    // them at each compilation, it makes not much sense.
    r"^config\.h$",
    r"^flint-config\.h$",
    r"^flint-mparam\.h$",
    r"^thread_pool\.h$",
    // Irrelevant, or too low-level (platform-dependent)
    r"^crt_helpers\.h$",
    r"^gettimeofday\.h$",
    r"^machine_vectors\.h$",
    r"^gmpcompat\.h$",
    r"^longlong.*\.h$",
    r"^fft_small\.h$",
    r"^profiler\.h$",
    r"^test_helpers\.h$",
    r"^.*templates\.h$",
    r"^.*_tables\.h$",
    r"^.*impl\.h$",
    // depend on GMP. FIXME
    r"^fft\.h$",
    r"^mpn_extras\.h$",
];

// Some public headers repeat declarations from other headers. In principle
// bindgen can handle that, but since we call bindgen separately on every header
// file, it loses the information. We Keep this as a small hand-curated list
// rather than adding complex global dedup logic.
static SKIP_ITEMS: &[(&str, &[&str])] = &[
    (
        "flint.h",
        &["n_randlimb", "n_randtest", "n_randtest_not_zero"],
    ),
    (
        "gr_generic.h",
        &[
            "gr_generic_ctx_predicate",
            "gr_generic_ctx_predicate_true",
            "gr_generic_ctx_predicate_false",
        ],
    ),
    ("mpn_mod.h", &["gr_ctx_init_mpn_mod"]),
    // Shipped by some system FLINT builds, not by the bundled source.
    ("secondary_zeta.h", &["acb_dirichlet_secondary_zeta"]),
];

// Temporary bindgen workaround for FLINT headers where `mpoly_void_ring_t` is
// an array typedef over an anonymous struct. Bindgen then emits unstable
// `_bindgen_ty_*` names in unrelated headers. Naming the struct gives bindgen a
// stable Rust type. Remove this when upstream FLINT has the fix.
fn patch_flint_mpoly_void_ring_type(header_dir: &Path) -> Result<()> {
    let header = header_dir.join("mpoly_types.h");
    let source = fs::read_to_string(&header)
        .with_context(|| format!("Failed to read `{}`", header.display()))?;

    if source.contains("mpoly_void_ring_struct") {
        return Ok(());
    }

    let patched = source.replace(
        "} mpoly_void_ring_t[1];",
        "} mpoly_void_ring_struct;\n\ntypedef mpoly_void_ring_struct mpoly_void_ring_t[1];",
    );
    anyhow::ensure!(
        patched != source,
        "Could not find anonymous `mpoly_void_ring_t` declaration in `{}`",
        header.display()
    );

    fs::write(&header, patched).with_context(|| format!("Failed to patch `{}`", header.display()))
}

// Copy all FLINT headers to `overlay_dir`, and apply patches.
// Returns the names of the FLINT headers that bindgen should visit, sorted.
fn flint_headers(flint_include_dir: &Path, overlay_dir: &Path) -> Result<Vec<String>> {
    let skip_patterns = SKIP_HEADERS
        .iter()
        .map(|pattern| regex::Regex::new(pattern))
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("Invalid SKIP_HEADERS regex")?;

    let header_dir = flint_include_dir.join("flint");
    anyhow::ensure!(
        header_dir.join("flint.h").is_file(),
        "Cannot find FLINT header `flint/flint.h` in `{}`",
        flint_include_dir.display()
    );

    let mut headers = Vec::new();
    for entry in fs::read_dir(&header_dir)? {
        let path = entry?.path();
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !file_name.ends_with(".h") {
            continue;
        }

        // Copy ALL the header files, since the visited ones include the others.
        println!("cargo::rerun-if-changed={}", path.display());
        fs::copy(&path, overlay_dir.join(file_name))
            .with_context(|| format!("Failed to copy `{}`", path.display()))?;

        if !skip_patterns.iter().any(|re| re.is_match(file_name)) {
            headers.push(file_name.to_owned());
        }
    }
    headers.sort();

    patch_flint_mpoly_void_ring_type(overlay_dir)?;
    Ok(headers)
}

fn bindgen_header(header_name: &str, path: &str, inline_macros: &[String]) -> Result<String> {
    let mut builder = bindgen::Builder::default()
        .clang_arg("-DFLINT_NOSTDARG")
        .clang_args(inline_macros.iter().map(|name| format!("-D{name}")))
        .disable_header_comment()
        .header(path)
        .allowlist_file(regex::escape(path))
        .allowlist_recursively(false)
        .blocklist_var(".*")
        .blocklist_function(".*_mpn.*")
        .blocklist_function(".*_mpz.*")
        .derive_default(true)
        .derive_copy(false)
        .derive_debug(false)
        .default_non_copy_union_style(bindgen::NonCopyUnionStyle::ManuallyDrop)
        .generate_cstr(true)
        .merge_extern_blocks(true)
        .rust_target(bindgen::RustTarget::stable(82, 0).expect("valid Rust target"))
        .rust_edition(bindgen::RustEdition::Edition2021)
        .layout_tests(false)
        .formatter(bindgen::Formatter::Prettyplease);

    let stem = header_name
        .strip_suffix(".h")
        .context("FLINT header has no .h suffix")?;

    // FLINT instantiates the fq matrix and polynomial APIs from
    // `fq_{mat,poly}_templates.h`. Clang attributes those declarations to the
    // included template file rather than to the public `fq*_mat.h` /
    // `fq*_poly.h` entry point, so the per-header file allowlist above would
    // otherwise discard the complete instantiated API. The referenced types are
    // still emitted from their own headers, since allowlisting is not recursive.
    if matches!(
        stem,
        "fq_mat" | "fq_nmod_mat" | "fq_zech_mat" | "fq_poly" | "fq_nmod_poly" | "fq_zech_poly"
    ) {
        builder = builder.allowlist_function(format!("^{stem}_.*"));
    }

    for (_, items) in SKIP_ITEMS
        .iter()
        .filter(|(header, _)| *header == header_name)
    {
        for item in *items {
            builder = builder.blocklist_function(format!("^{item}$"));
        }
    }

    let bindings = builder
        .generate()
        .with_context(|| format!("Failed to generate bindings for `{header_name}`"))?;

    // Each bindgen run starts anonymous names at `_bindgen_ty_1`. Prefix them
    // with the header stem before concatenating all generated fragments.
    Ok(bindings
        .to_string()
        .replace("_bindgen_", &format!("_{stem}_bindgen_")))
}

pub fn generate_bindings(flint_include_dir: &Path, flint_rs: &Path) -> Result<()> {
    let overlay_dir = tempfile::tempdir()?;
    let headers = flint_headers(flint_include_dir, overlay_dir.path())?;
    let paths = headers
        .iter()
        .map(|name| {
            let path = overlay_dir.path().join(name);
            path.to_str()
                .map(str::to_owned)
                .context("Non unicode header path")
        })
        .collect::<Result<Vec<_>>>()?;

    // FLINT implements many inline functions by compiling module-specific
    // `inlines.c` files into libflint. Defining the matching `*_INLINES_C`
    // macros tells headers to expose those functions as external
    // declarations, so bindgen can generate Rust bindings without creating
    // wrapper C files.
    let inline_macro_pattern = regex::Regex::new(r"(?m)^\s*#\s*ifdef\s+([A-Z0-9_]+_INLINES_C)\b")
        .context("Invalid inline macro regex")?;
    let mut inline_macros = Vec::new();
    for path in &paths {
        let source =
            fs::read_to_string(path).with_context(|| format!("Failed to read `{path}`"))?;
        inline_macros.extend(
            inline_macro_pattern
                .captures_iter(&source)
                .map(|captures| captures[1].to_owned()),
        );
    }
    inline_macros.sort();
    inline_macros.dedup();

    // Bindgen is invoked once per header. This keeps each clang parse small
    // and makes the work easy to parallelize. The final file is assembled in
    // sorted header order, so output remains deterministic.
    let next_header = AtomicUsize::new(0);
    let worker_count = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(headers.len());
    let mut generated = std::thread::scope(|scope| -> Result<Vec<(usize, String)>> {
        let workers: Vec<_> = (0..worker_count)
            .map(|_| {
                scope.spawn(|| -> Result<Vec<(usize, String)>> {
                    let mut generated = Vec::new();
                    loop {
                        let index = next_header.fetch_add(1, Ordering::Relaxed);
                        let Some(path) = paths.get(index) else {
                            return Ok(generated);
                        };
                        generated.push((
                            index,
                            bindgen_header(&headers[index], path, &inline_macros)?,
                        ));
                    }
                })
            })
            .collect();
        let mut generated = Vec::new();
        for worker in workers {
            generated.extend(worker.join().expect("bindgen worker panicked")?);
        }
        Ok(generated)
    })?;
    generated.sort_unstable_by_key(|(index, _)| *index);

    let mut out = io::BufWriter::new(fs::File::create(flint_rs)?);
    write!(out, "/*  automatically generated by rust-bindgen */")?;
    for (index, bindings) in generated {
        write!(out, "\n\n/* {} */\n\n{}", headers[index], bindings)?;
    }
    out.flush()?;
    drop(out);

    println!("cargo::rerun-if-env-changed=KEEP_BINDGEN_OUTPUT");
    if std::env::var_os("KEEP_BINDGEN_OUTPUT").is_some() {
        fs::copy(flint_rs, "bindgen/flint.rs").context("Failed to copy generated bindings")?;
    }

    Ok(())
}
