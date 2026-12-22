//! Build and packaging tasks, run with `cargo xtask <command>`.

#[cfg(target_os = "macos")]
mod dylibs;
mod icon;

use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use cargo_metadata::MetadataCommand;
use clap::{Parser, Subcommand};

/// Where `[package.metadata.bundle]` in Cargo.toml expects the macOS icon. This
/// is relative to the workspace root, not to the cargo target directory.
/// cargo-bundle uses the first SVG that exists, so it has to be listed before
/// the app SVG, which the Linux packages fall back to.
const MACOS_SVG: &str = "target/icon-macos.svg";
const SVG: &str = "lan-mouse-gtk/resources/de.feschber.LanMouse.svg";
const APP_NAME: &str = "Lan Mouse.app";
const EXECUTABLE: &str = "lan-mouse";

#[derive(Parser)]
#[command(about = "Lan Mouse build and packaging tasks")]
struct Cli {
    #[command(subcommand)]
    command: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Build the macOS app bundle: generate the icon, run `cargo bundle`, then
    /// copy the libraries it links to into the bundle and sign it.
    BundleMacos {
        /// Build in release mode.
        #[arg(long)]
        release: bool,
        /// Target triple to build for.
        #[arg(long)]
        target: Option<String>,
        /// Prefix the GTK libraries are installed under [default: `brew --prefix`].
        #[arg(long)]
        prefix: Option<PathBuf>,
    },
    /// Generate the macOS icon (.svg) and, next to it, the menu bar template
    /// image (menubar-template.png) from the app SVG.
    Icon {
        /// The SVG to start from [default: the Lan Mouse icon].
        #[arg(long)]
        svg: Option<PathBuf>,
        /// The macOS icon to write [default: target/icon-macos.svg].
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Copy the libraries an app bundle links to from a prefix (Homebrew by
    /// default) into the bundle, point the bundle at them and sign it.
    Dylibs {
        /// Prefix the libraries are installed under [default: `brew --prefix`].
        #[arg(long)]
        prefix: Option<PathBuf>,
        /// The main executable in the app bundle
        /// [default: target/debug/bundle/osx/Lan Mouse.app/Contents/MacOS/lan-mouse].
        exec_path: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    let root = workspace_root();
    match Cli::parse().command {
        Task::BundleMacos {
            release,
            target,
            prefix,
        } => {
            // Fail before building anything.
            if !cfg!(target_os = "macos") {
                bail!("bundle-macos only runs on macOS");
            }
            icon::make(&root.join(SVG), &root.join(MACOS_SVG))?;
            cargo_bundle(&root, release, target.as_deref())?;
            let exec_path = bundle_executable(&root, release, target.as_deref())?;
            bundle_dylibs(&exec_path, prefix.as_deref())
        }
        Task::Icon { svg, out } => icon::make(
            &svg.unwrap_or_else(|| root.join(SVG)),
            &out.unwrap_or_else(|| root.join(MACOS_SVG)),
        ),
        Task::Dylibs { prefix, exec_path } => {
            let exec_path = match exec_path {
                Some(exec_path) => exec_path,
                None => bundle_executable(&root, false, None)?,
            };
            bundle_dylibs(&exec_path, prefix.as_deref())
        }
    }
}

#[cfg(target_os = "macos")]
fn bundle_dylibs(exec_path: &Path, prefix: Option<&Path>) -> Result<()> {
    dylibs::bundle(exec_path, prefix)
}

#[cfg(not(target_os = "macos"))]
fn bundle_dylibs(_exec_path: &Path, _prefix: Option<&Path>) -> Result<()> {
    bail!("bundling libraries needs the Xcode command line tools and only runs on macOS")
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace root")
        .to_path_buf()
}

/// The target directory, which the environment or a Cargo config can change.
/// cargo-bundle determines it the same way.
fn target_dir(root: &Path) -> Result<PathBuf> {
    let metadata = MetadataCommand::new()
        .current_dir(root)
        .no_deps()
        .exec()
        .context("reading cargo metadata")?;
    Ok(metadata.target_directory.into())
}

fn cargo_bundle(root: &Path, release: bool, target: Option<&str>) -> Result<()> {
    let mut cmd = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    // Only the .app: by default cargo-bundle also builds a .dmg, which would
    // contain the app before its libraries are bundled.
    cmd.current_dir(root).args(["bundle", "--format", "osx"]);
    if release {
        cmd.arg("--release");
    }
    if let Some(target) = target {
        cmd.args(["--target", target]);
    }
    run(&mut cmd)
        .context("cargo bundle failed (install it with `cargo install --locked cargo-bundle`)")
}

/// The main executable of the bundle `cargo bundle` creates.
fn bundle_executable(root: &Path, release: bool, target: Option<&str>) -> Result<PathBuf> {
    let mut dir = target_dir(root)?;
    if let Some(target) = target {
        dir.push(target);
    }
    dir.push(if release { "release" } else { "debug" });
    Ok(dir
        .join("bundle/osx")
        .join(APP_NAME)
        .join("Contents/MacOS")
        .join(EXECUTABLE))
}

/// Runs `cmd`, failing if it does not exit successfully.
fn run(cmd: &mut Command) -> Result<()> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let status = cmd.status().with_context(|| format!("running {program}"))?;
    if !status.success() {
        bail!("{program} failed: {status}");
    }
    Ok(())
}
