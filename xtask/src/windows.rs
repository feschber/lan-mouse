//! Builds the Windows installers from the WiX projects in `wix/`: an MSI and a
//! bundle (.exe) that contains the MSI and chains the Visual C++ runtime.
//!
//! WiX is restored from NuGet by the .NET SDK, which has to be installed.

use std::{
    ffi::OsString,
    path::{self, Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use cargo_metadata::semver::Version;

use crate::run;

pub struct Installer<'a> {
    pub root: &'a Path,
    /// The application to install.
    pub exe: &'a Path,
    pub icon: &'a Path,
    /// Prefix the GTK libraries are installed under.
    pub gtk_dir: &'a Path,
    pub version: &'a Version,
    pub release: bool,
    pub out_dir: &'a Path,
}

impl Installer<'_> {
    /// Builds the MSI, then the bundle that contains it.
    pub fn build(&self) -> Result<()> {
        // WiX would resolve a relative path from the directory of the .wxs file.
        let gtk_dir = path::absolute(self.gtk_dir)?;
        // WiX only warns if one of these is missing.
        for dir in ["bin", "share/icons", "lib/gdk-pixbuf-2.0"] {
            let dir = gtk_dir.join(dir);
            if !dir.is_dir() {
                bail!(
                    "{} not found (GTK and adwaita-icon-theme have to be installed, \
                     set the location with --gtk-dir)",
                    dir.display()
                );
            }
        }

        self.dotnet_build(
            "wix/lan-mouse/LanMouse.wixproj",
            &[("LanMouseExe", self.exe), ("GtkDir", &gtk_dir)],
        )?;
        // WiX puts localized packages in a directory named after the culture.
        let msi = self.out_dir.join("en-US").join("LanMouse.msi");
        self.dotnet_build("wix/bundle/Bundle.wixproj", &[("MsiFile", &msi)])?;

        println!("Wrote {}", msi.display());
        println!("Wrote {}", self.out_dir.join("Bundle.exe").display());
        Ok(())
    }

    fn dotnet_build(&self, project: &str, properties: &[(&str, &Path)]) -> Result<()> {
        let mut cmd = Command::new("dotnet");
        // The properties are not inputs of the incremental build, so changing
        // e.g. only the version would otherwise not rebuild anything.
        cmd.arg("build")
            .arg(self.root.join(project))
            .arg("--no-incremental")
            .args([
                "--configuration",
                if self.release { "Release" } else { "Debug" },
            ])
            .arg("--output")
            .arg(self.out_dir)
            .arg(format!("-p:LanMouseVersion={}", msi_version(self.version)))
            .arg(property("IconFile", self.icon));
        for (name, path) in properties {
            cmd.arg(property(name, path));
        }
        run(&mut cmd).with_context(|| {
            format!("building {project} failed (it needs the .NET SDK, https://dot.net/download)")
        })
    }
}

fn property(name: &str, path: &Path) -> OsString {
    let mut arg = OsString::from(format!("-p:{name}="));
    arg.push(path);
    arg
}

/// MSI versions are numeric, so pre-release and build metadata are dropped.
fn msi_version(version: &Version) -> String {
    format!("{}.{}.{}", version.major, version.minor, version.patch)
}

/// Where gvsbuild installs GTK by default.
pub fn default_gtk_dir() -> PathBuf {
    PathBuf::from(r"C:\gtk-build\gtk\x64\release")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msi_version_is_numeric() {
        let version = Version::parse("0.11.0-rc.1+abc").unwrap();
        assert_eq!(msi_version(&version), "0.11.0");
    }
}
