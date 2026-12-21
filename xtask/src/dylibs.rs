//! Copies the Homebrew (or other prefix) libraries an app bundle links to into
//! `Contents/Frameworks` and points every binary in the bundle at those copies.
//!
//! When macOS apps are linked to dynamic libraries, the fully qualified path
//! to the library is embedded in the binary. If the libraries come from
//! Homebrew, Homebrew would have to be installed, with the same libraries in
//! the same place, on the user's machine. Bundling them avoids that.
//!
//! Mach-O load commands are read with goblin; they are rewritten with
//! `install_name_tool` and the bundle is signed ad hoc with `codesign`.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::ErrorKind,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use goblin::mach::{Mach, SingleArch};

use crate::run;

/// Bundles the libraries of the app whose main executable is `exec_path`.
/// `prefix` defaults to `brew --prefix`.
pub fn bundle(exec_path: &Path, prefix: Option<&Path>) -> Result<()> {
    let prefix = match prefix {
        Some(prefix) => prefix.to_path_buf(),
        None => brew_prefix()?,
    };
    // Normalise away a trailing slash so the prefix tests can rely on the
    // separator being present exactly once.
    let prefix = prefix
        .to_str()
        .context("prefix is not valid UTF-8")?
        .trim_end_matches('/')
        .to_string();

    let exec_path = fs::canonicalize(exec_path)
        .with_context(|| format!("executable {} not found", exec_path.display()))?;
    let exec_dir = exec_path.parent().context("executable has no parent")?;
    // <bundle>/Contents/MacOS/<exec>
    let bundle_path = exec_dir
        .parent()
        .and_then(Path::parent)
        .context("executable is not inside an app bundle")?
        .to_path_buf();
    let frameworks = bundle_path.join("Contents/Frameworks");
    fs::create_dir_all(&frameworks)?;

    let mut bundler = Bundler {
        prefix,
        frameworks: frameworks.clone(),
        exec_dir: exec_dir.to_path_buf(),
        bundled_from: HashMap::new(),
        unresolved: Vec::new(),
    };

    bundler.fix_references(&exec_path, exec_dir)?;
    bundler.strip_prefix_rpaths(&exec_path)?;

    // A dependency that could not be found is not a warning to scroll past:
    // the bundle would build successfully and then fail to launch on any
    // machine without Homebrew, which is the whole point of this.
    if !bundler.unresolved.is_empty() {
        eprintln!("\nthe following dependencies are missing from the bundle:");
        for missing in &bundler.unresolved {
            eprintln!("  {missing}");
        }
        bail!("the bundle would fail to launch on a machine without Homebrew");
    }

    let resources = bundle_path.join("Contents/Resources");
    copy_runtime_data(Path::new(&bundler.prefix), &resources.join("share"))?;

    // cargo-bundle preserves the source path under Contents/Resources (so
    // `target/menubar-template.png` lands at `Resources/target/...`). Flatten
    // it so NSBundle pathForResource: finds the file at the Resources root.
    let nested = resources.join("target/menubar-template.png");
    if nested.is_file() {
        fs::rename(&nested, resources.join("menubar-template.png"))?;
        let _ = fs::remove_dir(resources.join("target"));
    }

    // Ensure the main executable has our Frameworks path in its RPATH.
    const FRAMEWORKS_RPATH: &str = "@executable_path/../Frameworks";
    if !macho_info(&exec_path)?.rpaths.contains(FRAMEWORKS_RPATH) {
        println!("Adding RPATH to {}", exec_path.display());
        install_name_tool(&["-add_rpath", FRAMEWORKS_RPATH], &exec_path)?;
    }

    // Nested code has to be signed inside-out: sign the bundled libraries
    // first, then the bundle itself (`codesign --deep` is deprecated).
    // Everything under Frameworks was copied there by bundle_lib, so every
    // file is Mach-O nested code and needs a signature -- matching on *.dylib
    // would leave a differently named library (e.g. a .so) unsigned and the
    // bundle seal invalid.
    let mut nested_code = Vec::new();
    collect_files(&frameworks, &mut nested_code)?;
    if !nested_code.is_empty() {
        run(Command::new("codesign")
            .args(["--force", "--sign", "-"])
            .args(&nested_code))?;
    }
    run(Command::new("codesign")
        .args(["--force", "--sign", "-"])
        .arg(&bundle_path))?;

    println!("Done!");
    Ok(())
}

fn brew_prefix() -> Result<PathBuf> {
    let output = Command::new("brew")
        .arg("--prefix")
        .output()
        .context("running `brew --prefix` (pass --prefix if Homebrew is not installed)")?;
    if !output.status.success() {
        bail!("`brew --prefix` failed: {}", output.status);
    }
    let prefix = String::from_utf8(output.stdout).context("`brew --prefix` output")?;
    Ok(PathBuf::from(prefix.trim()))
}

struct Bundler {
    /// The library prefix, without a trailing slash.
    prefix: String,
    frameworks: PathBuf,
    /// Directory holding the main executable, used to expand
    /// `@executable_path`.
    exec_dir: PathBuf,
    /// Which library each bundled file name came from, as (identity, source
    /// path), to detect two different libraries sharing a name.
    bundled_from: HashMap<String, (PathBuf, PathBuf)>,
    /// References that could not be found on this machine.
    unresolved: Vec<String>,
}

impl Bundler {
    /// Copies every library `bin` references from the prefix (directly or
    /// through `@rpath`, `@loader_path` or `@executable_path`) into
    /// Frameworks, points `bin` at the copies, and recurses into them.
    ///
    /// `origin_dir` is the directory `bin` *originally* lived in: for a copy
    /// under Frameworks, the directory it was copied from. `@loader_path` is
    /// relative to that, both in a load command and inside an `LC_RPATH`
    /// entry.
    ///
    /// The main executable gets Frameworks in its RPATH and each bundled
    /// library gets `@loader_path/.`, so an `@rpath` reference resolves from
    /// anywhere in the bundle.
    fn fix_references(&mut self, bin: &Path, origin_dir: &Path) -> Result<()> {
        let info = macho_info(bin)?;
        // The trailing slash keeps a prefix of /opt/homebrew from also
        // matching a path like /opt/homebrew-testing/lib/....
        let prefix_dir = format!("{}/", self.prefix);

        for old_path in info.libs.iter().filter(|lib| lib.starts_with(&prefix_dir)) {
            let base_name = base_name(old_path);
            // On failure, leave the absolute reference alone: rewriting it to
            // @rpath when nothing was copied to Frameworks would break the
            // binary outright.
            if !self.bundle_lib(&base_name, Path::new(old_path))? {
                self.unresolved
                    .push(format!("{old_path} (referenced by {})", bin.display()));
                continue;
            }
            println!(
                "Updating {} to reference @rpath/{base_name}...",
                bin.display()
            );
            install_name_tool(&["-change", old_path, &format!("@rpath/{base_name}")], bin)?;
        }

        // References made through one of dyld's placeholders. These need
        // resolving against the referencing binary before they can be copied.
        let relative = info.libs.iter().filter(|lib| {
            ["@rpath/", "@loader_path/", "@executable_path/"]
                .iter()
                .any(|placeholder| lib.starts_with(placeholder))
        });
        for reference in relative {
            let base_name = base_name(reference);
            let bundled = self.frameworks.join(&base_name);
            let source = if bundled.exists() {
                bundled
            } else if let Some(source) = self.resolve_ref(reference, origin_dir, &info.rpaths) {
                source
            } else {
                eprintln!(
                    "Warning: Could not resolve {reference} referenced by {}",
                    bin.display()
                );
                self.unresolved
                    .push(format!("{reference} (referenced by {})", bin.display()));
                continue;
            };

            if !self.bundle_lib(&base_name, &source)? {
                self.unresolved
                    .push(format!("{reference} (referenced by {})", bin.display()));
                continue;
            }

            // An @rpath reference can stay as it is -- it resolves to the
            // Frameworks directory through the RPATHs in the load chain.
            // @loader_path and @executable_path are relative to the loading
            // binary and to the executable, which is wrong once the library
            // has been moved into Frameworks, so rewrite those to @rpath.
            if !reference.starts_with("@rpath/") {
                println!(
                    "Updating {} to reference @rpath/{base_name}...",
                    bin.display()
                );
                install_name_tool(&["-change", reference, &format!("@rpath/{base_name}")], bin)?;
            }
        }

        Ok(())
    }

    /// Resolves an `@rpath`/`@loader_path`/`@executable_path` reference to a
    /// real file on this machine. `rpaths` are the `LC_RPATH` entries of the
    /// referencing binary, which dyld tries in order.
    fn resolve_ref(&self, reference: &str, origin_dir: &Path, rpaths: &Ordered) -> Option<PathBuf> {
        let origin = origin_dir.to_string_lossy();
        let exec_dir = self.exec_dir.to_string_lossy();

        let candidates: Vec<PathBuf> = if let Some(rest) = reference.strip_prefix("@loader_path/") {
            vec![origin_dir.join(rest)]
        } else if let Some(rest) = reference.strip_prefix("@executable_path/") {
            vec![self.exec_dir.join(rest)]
        } else if let Some(rest) = reference.strip_prefix("@rpath/") {
            rpaths
                .iter()
                .filter(|rpath| !rpath.is_empty())
                .map(|rpath| {
                    let rpath = if let Some(tail) = rpath.strip_prefix("@loader_path") {
                        format!("{origin}{tail}")
                    } else if let Some(tail) = rpath.strip_prefix("@executable_path") {
                        format!("{exec_dir}{tail}")
                    } else {
                        rpath.to_string()
                    };
                    Path::new(&rpath).join(rest)
                })
                .collect()
        } else {
            vec![]
        };

        candidates
            .into_iter()
            // Fall back to the prefix's library directory, which covers the
            // common case of a formula that symlinks its dylibs there.
            .chain([Path::new(&self.prefix)
                .join("lib")
                .join(base_name(reference))])
            .find(|candidate| candidate.exists())
    }

    /// Copies a library into Frameworks unless it is already there, gives it
    /// an install name of `@rpath/<base_name>` and recursively processes its
    /// own dependencies. Returns `false` (after warning) if `source` does not
    /// exist.
    fn bundle_lib(&mut self, base_name: &str, source: &Path) -> Result<bool> {
        // A reference the bundle already satisfies resolves to the copy itself.
        if source.starts_with(&self.frameworks) {
            return Ok(true);
        }
        if !source.exists() {
            eprintln!(
                "Warning: Could not find {base_name} at {}",
                source.display()
            );
            return Ok(false);
        }

        // Identify a library by its real path, so that the same library
        // reached through different symlinks -- <prefix>/lib/libfoo.dylib and
        // <prefix>/opt/foo/lib/libfoo.dylib both point into the Cellar -- is
        // recognised as one library rather than as a collision.
        let identity = fs::canonicalize(source)?;
        if let Some((previous, previous_source)) = self.bundled_from.get(base_name) {
            // Frameworks is flat, so a file name identifies a library. Two
            // different libraries sharing one name cannot both be bundled,
            // and the second binary's reference would be pointed at the first
            // library instead -- a mismatch that only shows up as a missing
            // symbol at runtime. Refuse rather than produce a bundle that is
            // quietly wrong.
            if *previous != identity {
                bail!(
                    "two different libraries are both named {base_name}:\n  {}\n  {}",
                    previous_source.display(),
                    source.display()
                );
            }
            // Same library, already bundled.
            return Ok(true);
        }
        self.bundled_from
            .insert(base_name.to_string(), (identity, source.to_path_buf()));

        let dest = self.frameworks.join(base_name);
        // Left over from an earlier run: its references were fixed then, so
        // there is nothing to copy or walk.
        if dest.exists() {
            return Ok(true);
        }

        println!("Copying {} -> {}", source.display(), dest.display());
        fs::copy(source, &dest)
            .with_context(|| format!("copying {} to {}", source.display(), dest.display()))?;
        // Writable, so that `xattr -rd ... Lan\ Mouse.app` works.
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o644))?;

        println!(
            "Updating {} to have install_name of @rpath/{base_name}...",
            dest.display()
        );
        install_name_tool(&["-id", &format!("@rpath/{base_name}")], &dest)?;

        // Pass the directory it came from so that @loader_path references can
        // still be resolved against it.
        let origin_dir = source.parent().unwrap_or(Path::new("/"));
        self.fix_references(&dest, origin_dir)?;

        // Only now that its references have been resolved is it safe to drop
        // the build machine's prefix paths.
        self.strip_prefix_rpaths(&dest)?;

        // Let the bundled libraries find each other directly, so they resolve
        // even when loaded outside the main executable's load chain (e.g. via
        // dlopen).
        if !macho_info(&dest)?.rpaths.contains("@loader_path/.") {
            install_name_tool(&["-add_rpath", "@loader_path/."], &dest)?;
        }

        Ok(true)
    }

    /// Removes `LC_RPATH` entries pointing into the prefix.
    ///
    /// dyld searches the loading binary's own RPATHs before those of the
    /// binaries above it in the load chain, so a leftover Cellar path would
    /// win over the bundled copy on a user's machine that happens to have the
    /// same formula installed -- exactly what bundling is meant to prevent.
    fn strip_prefix_rpaths(&self, bin: &Path) -> Result<()> {
        let prefix_dir = format!("{}/", self.prefix);
        for rpath in macho_info(bin)?.rpaths.iter() {
            if rpath.starts_with(&prefix_dir) {
                println!("Removing prefix RPATH {rpath} from {}", bin.display());
                install_name_tool(&["-delete_rpath", rpath], bin)?;
            }
        }
        Ok(())
    }
}

/// Copies the GLib schemas, GTK data and Adwaita icons GTK needs at runtime.
fn copy_runtime_data(prefix: &Path, share: &Path) -> Result<()> {
    fs::create_dir_all(share)?;
    let prefix_share = prefix.join("share");

    let schemas = prefix_share.join("glib-2.0/schemas");
    if schemas.is_dir() {
        let dest = share.join("glib-2.0/schemas");
        replace_dir(&schemas, &dest)?;
        compile_schemas(prefix, &dest)?;
    }

    for dir in ["gtk-4.0", "icons/Adwaita"] {
        let src = prefix_share.join(dir);
        if src.is_dir() {
            replace_dir(&src, &share.join(dir))?;
        }
    }
    Ok(())
}

fn compile_schemas(prefix: &Path, dir: &Path) -> Result<()> {
    let from_prefix = prefix.join("bin/glib-compile-schemas");
    for tool in [Path::new("glib-compile-schemas"), &from_prefix] {
        match Command::new(tool).arg(dir).status() {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => bail!("{} failed: {status}", tool.display()),
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("running {}", tool.display())),
        }
    }
    eprintln!("Warning: glib-compile-schemas not found, schemas left uncompiled");
    Ok(())
}

/// Replaces `dest` with a copy of `src`, following symlinks.
fn replace_dir(src: &Path, dest: &Path) -> Result<()> {
    if dest.exists() {
        fs::remove_dir_all(dest)?;
    }
    copy_dir(src, dest).with_context(|| format!("copying {}", src.display()))
}

fn copy_dir(src: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dest.join(entry.file_name());
        // fs::metadata follows symlinks, like `cp -L`.
        if fs::metadata(entry.path())?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn collect_files(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files(&entry.path(), files)?;
        } else if file_type.is_file() {
            files.push(entry.path());
        }
    }
    Ok(())
}

fn install_name_tool(args: &[&str], bin: &Path) -> Result<()> {
    run(Command::new("install_name_tool").args(args).arg(bin))
}

fn base_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// Strings in first-seen order, without duplicates.
#[derive(Default)]
struct Ordered {
    items: Vec<String>,
    seen: HashSet<String>,
}

impl Ordered {
    fn push(&mut self, item: &str) {
        if self.seen.insert(item.to_string()) {
            self.items.push(item.to_string());
        }
    }

    fn contains(&self, item: &str) -> bool {
        self.seen.contains(item)
    }

    fn iter(&self) -> impl Iterator<Item = &String> {
        self.items.iter()
    }
}

/// The load commands of a Mach-O binary that matter for bundling.
#[derive(Default)]
struct MachInfo {
    /// Libraries loaded (`LC_LOAD_DYLIB` and friends), not the binary's own
    /// install name.
    libs: Ordered,
    /// `LC_RPATH` entries.
    rpaths: Ordered,
}

/// Reads the load commands of `bin`. For a universal binary, the commands of
/// all architectures are merged.
fn macho_info(bin: &Path) -> Result<MachInfo> {
    let data = fs::read(bin).with_context(|| format!("reading {}", bin.display()))?;
    let mach = Mach::parse(&data).with_context(|| format!("parsing {}", bin.display()))?;

    let mut info = MachInfo::default();
    let mut add = |macho: &goblin::mach::MachO| {
        // goblin lists the binary itself as "self" first.
        for lib in macho.libs.iter().skip(1) {
            info.libs.push(lib);
        }
        for rpath in &macho.rpaths {
            info.rpaths.push(rpath);
        }
    };
    match &mach {
        Mach::Binary(macho) => add(macho),
        Mach::Fat(multi) => {
            for arch in multi {
                if let SingleArch::MachO(macho) =
                    arch.with_context(|| format!("parsing {}", bin.display()))?
                {
                    add(&macho);
                }
            }
        }
    }
    Ok(info)
}
