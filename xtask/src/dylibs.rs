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
use goblin::mach::{
    Mach, SingleArch,
    load_command::{CommandVariant, PLATFORM_MACOS},
};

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
    let bundle_path = bundle_root(&exec_path)?;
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

    let mut nested_code = Vec::new();
    collect_files(&frameworks, &mut nested_code)?;
    check_references(&exec_path, &nested_code, &frameworks)?;
    // The signature covers Info.plist, so this has to come before signing.
    set_minimum_system_version(&exec_path, &nested_code, &bundle_path.join("Contents"))?;

    // Nested code has to be signed inside-out: sign the bundled libraries
    // first, then the bundle itself (`codesign --deep` is deprecated).
    // Everything under Frameworks was copied there by bundle_lib, so every
    // file is Mach-O nested code and needs a signature -- matching on *.dylib
    // would leave a differently named library (e.g. a .so) unsigned and the
    // bundle seal invalid.
    if !nested_code.is_empty() {
        run(Command::new("codesign")
            .args(["--force", "--sign", "-"])
            .args(&nested_code))?;
    }
    run(Command::new("codesign")
        .args(["--force", "--sign", "-"])
        .arg(bundle_path))?;

    println!("Done!");
    Ok(())
}

/// The app bundle containing `exec_path`, which has to be
/// `<name>.app/Contents/MacOS/<exec>`. Anything else is rejected, so that
/// passing e.g. `target/debug/lan-mouse` does not write to an unrelated
/// directory.
fn bundle_root(exec_path: &Path) -> Result<&Path> {
    exec_path
        .parent()
        .filter(|dir| dir.ends_with("Contents/MacOS"))
        .and_then(|dir| dir.parent()?.parent())
        .filter(|root| root.extension().is_some_and(|ext| ext == "app"))
        .with_context(|| {
            format!(
                "{} is not inside an app bundle (<name>.app/Contents/MacOS/)",
                exec_path.display()
            )
        })
}

/// Fails unless everything the bundle's binaries link to is part of macOS or
/// of the bundle. This catches libraries that come from outside the prefix.
fn check_references(exec_path: &Path, nested_code: &[PathBuf], frameworks: &Path) -> Result<()> {
    let mut outside = Vec::new();
    for bin in nested_code.iter().map(PathBuf::as_path).chain([exec_path]) {
        for lib in macho_info(bin)?.libs.iter() {
            let available = match lib.strip_prefix("@rpath/") {
                Some(name) => frameworks.join(name).is_file(),
                // System libraries only exist in the dyld shared cache, so
                // they cannot be looked up on disk.
                None => lib.starts_with("/usr/lib/") || lib.starts_with("/System/"),
            };
            if !available {
                outside.push(format!("  {lib} (referenced by {})", bin.display()));
            }
        }
    }
    if !outside.is_empty() {
        bail!(
            "the bundle links to libraries it does not contain:\n{}",
            outside.join("\n")
        );
    }
    Ok(())
}

/// Sets `LSMinimumSystemVersion` to the newest macOS version any binary in the
/// bundle requires. Homebrew builds its libraries for the macOS version they
/// are installed on, so this is usually newer than what the executable itself
/// needs. Without it, older systems try to launch the app and dyld fails.
fn set_minimum_system_version(
    exec_path: &Path,
    nested_code: &[PathBuf],
    contents: &Path,
) -> Result<()> {
    let mut min_macos = None;
    for bin in nested_code.iter().map(PathBuf::as_path).chain([exec_path]) {
        min_macos = min_macos.max(macho_info(bin)?.min_macos);
    }
    let version = format_version(min_macos.context("no binary states a minimum macOS version")?);
    println!("Setting the minimum macOS version to {version}");
    run(Command::new("plutil")
        .args(["-replace", "LSMinimumSystemVersion", "-string", &version])
        .arg(contents.join("Info.plist")))
}

/// Formats a Mach-O version, encoded in nibbles as `xxxx.yy.zz`.
fn format_version(version: u32) -> String {
    let (major, minor, patch) = (version >> 16, (version >> 8) & 0xff, version & 0xff);
    if patch == 0 {
        format!("{major}.{minor}")
    } else {
        format!("{major}.{minor}.{patch}")
    }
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
    /// path), to detect two different libraries sharing a name. `None` for a
    /// copy left over from an earlier run, whose origin is not known.
    bundled_from: HashMap<String, Option<(PathBuf, PathBuf)>>,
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

            // An @rpath/<base_name> reference can stay as it is -- it resolves
            // to the Frameworks directory through the RPATHs in the load
            // chain. Frameworks is flat, so one with subdirectories cannot.
            // @loader_path and @executable_path are relative to the loading
            // binary and to the executable, which is wrong once the library
            // has been moved into Frameworks, so rewrite those to @rpath.
            let bundled_reference = format!("@rpath/{base_name}");
            if *reference != bundled_reference {
                println!(
                    "Updating {} to reference {bundled_reference}...",
                    bin.display()
                );
                install_name_tool(&["-change", reference, &bundled_reference], bin)?;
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

    /// Copies a library into Frameworks unless this run already did, gives it
    /// an install name of `@rpath/<base_name>` and recursively processes its
    /// own dependencies. Returns `false` (after warning) if `source` does not
    /// exist.
    ///
    /// A copy left over from an earlier run may only be half processed if that
    /// run was interrupted, so it is replaced, or processed again in place if
    /// `source` is the copy itself.
    fn bundle_lib(&mut self, base_name: &str, source: &Path) -> Result<bool> {
        // A reference the bundle already satisfies resolves to the copy itself.
        if source.starts_with(&self.frameworks) {
            if !self.bundled_from.contains_key(base_name) {
                self.bundled_from.insert(base_name.to_string(), None);
                self.process_copy(base_name, source, &self.frameworks.clone())?;
            }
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
        if let Some(Some((previous, previous_source))) = self.bundled_from.get(base_name) {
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
        self.bundled_from.insert(
            base_name.to_string(),
            Some((identity, source.to_path_buf())),
        );

        let dest = self.frameworks.join(base_name);
        // Remove rather than overwrite: macOS caches code signatures per file
        // and may kill a process loading one that was changed in place.
        if dest.exists() {
            fs::remove_file(&dest)?;
        }

        println!("Copying {} -> {}", source.display(), dest.display());
        fs::copy(source, &dest)
            .with_context(|| format!("copying {} to {}", source.display(), dest.display()))?;
        // Writable, so that `xattr -rd ... Lan\ Mouse.app` works.
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o644))?;

        // Pass the directory it came from so that @loader_path references can
        // still be resolved against it.
        let origin_dir = source.parent().unwrap_or(Path::new("/"));
        self.process_copy(base_name, &dest, origin_dir)?;
        Ok(true)
    }

    /// Makes `dest`, a library in Frameworks that came from `origin_dir`,
    /// independent of the prefix. Processing a finished copy again is harmless.
    fn process_copy(&mut self, base_name: &str, dest: &Path, origin_dir: &Path) -> Result<()> {
        println!(
            "Updating {} to have install_name of @rpath/{base_name}...",
            dest.display()
        );
        install_name_tool(&["-id", &format!("@rpath/{base_name}")], dest)?;

        self.fix_references(dest, origin_dir)?;

        // Only now that its references have been resolved is it safe to drop
        // the build machine's prefix paths.
        self.strip_prefix_rpaths(dest)?;

        // Let the bundled libraries find each other directly, so they resolve
        // even when loaded outside the main executable's load chain (e.g. via
        // dlopen).
        if !macho_info(dest)?.rpaths.contains("@loader_path/.") {
            install_name_tool(&["-add_rpath", "@loader_path/."], dest)?;
        }

        Ok(())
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
    /// The oldest macOS version the binary supports, in Mach-O encoding.
    min_macos: Option<u32>,
}

/// Reads the load commands of `bin`. For a universal binary, the commands of
/// all architectures are merged, keeping the newest minimum macOS version.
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
        for command in &macho.load_commands {
            let version = match command.command {
                CommandVariant::BuildVersion(c) if c.platform == PLATFORM_MACOS => c.minos,
                // Used instead by binaries targeting macOS 10.13 or older.
                CommandVariant::VersionMinMacosx(c) => c.version,
                _ => continue,
            };
            info.min_macos = info.min_macos.max(Some(version));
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

/// These build small binaries with `clang`, which comes with the same command
/// line tools as `install_name_tool`.
#[cfg(test)]
mod tests {
    use super::*;

    /// A directory with a library prefix, `libg` -> `libf` installed in it and
    /// an app bundle whose executable links to `libg`.
    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let fixture = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            fs::create_dir_all(fixture.path("prefix/lib")).unwrap();
            fs::create_dir_all(fixture.path("A.app/Contents/MacOS")).unwrap();
            fs::write(
                fixture.path("A.app/Contents/Info.plist"),
                r#"<?xml version="1.0"?><plist version="1.0"><dict>
                <key>CFBundleExecutable</key><string>app</string>
                <key>CFBundleIdentifier</key><string>com.example.app</string>
                <key>CFBundlePackageType</key><string>APPL</string>
                </dict></plist>"#,
            )
            .unwrap();
            fixture.lib("prefix/lib/libf.dylib", "int f(void) { return 0; }", &[]);
            fixture.lib(
                "prefix/lib/libg.dylib",
                "int f(void); int g(void) { return f(); }",
                &["prefix/lib/libf.dylib"],
            );
            fixture.exe(
                "int g(void); int main() { return g(); }",
                "prefix/lib/libg.dylib",
            );
            fixture
        }

        fn path(&self, path: &str) -> PathBuf {
            // The temp dir is behind a symlink, which `bundle` resolves.
            self.dir.path().canonicalize().unwrap().join(path)
        }

        fn clang(&self, out: &str, code: &str, args: &[&str], libs: &[&str]) {
            let source = self.path("source.c");
            fs::write(&source, code).unwrap();
            run(Command::new("clang")
                .arg("-Wl,-headerpad_max_install_names")
                .args(args)
                .arg(source)
                .args(libs.iter().map(|lib| self.path(lib)))
                .arg("-o")
                .arg(self.path(out)))
            .unwrap();
        }

        fn lib(&self, out: &str, code: &str, libs: &[&str]) {
            let install_name = self.path(out);
            let args = [
                "-dynamiclib",
                "-install_name",
                install_name.to_str().unwrap(),
            ];
            self.clang(out, code, &args, libs);
        }

        fn exe(&self, code: &str, lib: &str) {
            self.clang("A.app/Contents/MacOS/app", code, &[], &[lib]);
        }

        fn bundle(&self) -> Result<()> {
            bundle(
                &self.path("A.app/Contents/MacOS/app"),
                Some(&self.path("prefix")),
            )
        }

        /// Asserts that the app runs without the prefix.
        fn assert_standalone(&self) {
            fs::rename(self.path("prefix"), self.path("hidden")).unwrap();
            run(&mut Command::new(self.path("A.app/Contents/MacOS/app"))).unwrap();
            run(Command::new("codesign")
                .args(["--verify", "--deep", "--strict"])
                .arg(self.path("A.app")))
            .unwrap();
        }
    }

    #[test]
    fn bundles_transitive_libraries() {
        let fixture = Fixture::new();
        fixture.bundle().unwrap();
        fixture.assert_standalone();
    }

    #[test]
    fn bundling_twice_is_harmless() {
        let fixture = Fixture::new();
        fixture.bundle().unwrap();
        fixture.bundle().unwrap();
        fixture.assert_standalone();
    }

    /// An earlier run was interrupted after copying `libg`.
    fn leave_unprocessed_copy(fixture: &Fixture) {
        let frameworks = fixture.path("A.app/Contents/Frameworks");
        fs::create_dir_all(&frameworks).unwrap();
        fs::copy(
            fixture.path("prefix/lib/libg.dylib"),
            frameworks.join("libg.dylib"),
        )
        .unwrap();
    }

    #[test]
    fn repairs_unprocessed_copy() {
        let fixture = Fixture::new();
        leave_unprocessed_copy(&fixture);
        fixture.bundle().unwrap();
        fixture.assert_standalone();
    }

    /// Like above, but the executable already refers to the copy.
    #[test]
    fn repairs_unprocessed_copy_in_place() {
        let fixture = Fixture::new();
        leave_unprocessed_copy(&fixture);
        let old = fixture.path("prefix/lib/libg.dylib");
        install_name_tool(
            &["-change", old.to_str().unwrap(), "@rpath/libg.dylib"],
            &fixture.path("A.app/Contents/MacOS/app"),
        )
        .unwrap();
        fixture.bundle().unwrap();
        fixture.assert_standalone();
    }

    #[test]
    fn rejects_library_outside_prefix() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.path("other")).unwrap();
        fixture.lib("other/libh.dylib", "int h(void) { return 0; }", &[]);
        fixture.exe(
            "int h(void); int main() { return h(); }",
            "other/libh.dylib",
        );
        let error = fixture.bundle().unwrap_err().to_string();
        assert!(error.contains("other/libh.dylib"), "{error}");
    }

    #[test]
    fn rejects_executable_outside_bundle() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.path("target/debug")).unwrap();
        let exe = fixture.path("target/debug/app");
        fs::copy(fixture.path("A.app/Contents/MacOS/app"), &exe).unwrap();

        let error = bundle(&exe, Some(&fixture.path("prefix"))).unwrap_err();
        assert!(error.to_string().contains("not inside an app bundle"));
        assert!(!fixture.path("Contents").exists());
    }

    #[test]
    fn sets_minimum_system_version() {
        let fixture = Fixture::new();
        let build = |out: &str, code: &str, version: &str, args: &[&str], libs: &[&str]| {
            let min = format!("-mmacosx-version-min={version}");
            fixture.clang(out, code, &[&[min.as_str()], args].concat(), libs);
        };
        let (f, g) = ("prefix/lib/libf.dylib", "prefix/lib/libg.dylib");
        let (f_path, g_path) = (fixture.path(f), fixture.path(g));
        let dylib = |path| ["-dynamiclib", "-install_name", path];
        // Only the library reached through another one needs the newest version.
        build(
            f,
            "int f(void) { return 0; }",
            "12.3",
            &dylib(f_path.to_str().unwrap()),
            &[],
        );
        build(
            g,
            "int f(void); int g(void) { return f(); }",
            "11.0",
            &dylib(g_path.to_str().unwrap()),
            &[f],
        );
        build(
            "A.app/Contents/MacOS/app",
            "int g(void); int main() { return g(); }",
            "11.0",
            &[],
            &[g],
        );
        fixture.bundle().unwrap();

        let output = Command::new("plutil")
            .args(["-extract", "LSMinimumSystemVersion", "raw"])
            .arg(fixture.path("A.app/Contents/Info.plist"))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "12.3");
        fixture.assert_standalone();
    }

    #[test]
    fn formats_versions() {
        assert_eq!(format_version(0x000a_0d00), "10.13");
        assert_eq!(format_version(0x000b_0001), "11.0.1");
        assert_eq!(format_version(0x001a_0000), "26.0");
    }

    #[test]
    fn resolves_placeholders() {
        let dir = tempfile::tempdir().unwrap();
        let path = |path: &str| dir.path().join(path);
        for file in ["origin/a", "exec/b", "abs/c", "prefix/lib/d"] {
            fs::create_dir_all(path(file).parent().unwrap()).unwrap();
            fs::write(path(file), "").unwrap();
        }
        let bundler = Bundler {
            prefix: path("prefix").to_str().unwrap().to_string(),
            frameworks: path("Frameworks"),
            exec_dir: path("exec"),
            bundled_from: HashMap::new(),
            unresolved: Vec::new(),
        };
        let mut rpaths = Ordered::default();
        for rpath in ["@loader_path", "@executable_path/."] {
            rpaths.push(rpath);
        }
        rpaths.push(path("abs").to_str().unwrap());

        for (reference, expected) in [
            ("@loader_path/a", Some("origin/a")),
            ("@executable_path/b", Some("exec/b")),
            ("@rpath/a", Some("origin/a")),
            ("@rpath/b", Some("exec/b")),
            ("@rpath/c", Some("abs/c")),
            // Falls back to the prefix's lib directory.
            ("@rpath/d", Some("prefix/lib/d")),
            ("@loader_path/missing", None),
        ] {
            assert_eq!(
                bundler.resolve_ref(reference, &path("origin"), &rpaths),
                expected.map(path),
                "{reference}"
            );
        }
    }
}
