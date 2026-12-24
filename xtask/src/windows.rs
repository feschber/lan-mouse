//! Builds the Windows installers from the WiX projects in `wix/`: an MSI and a
//! bundle (.exe) that contains the MSI and chains the Visual C++ runtime.
//!
//! WiX is restored from NuGet by the .NET SDK, which has to be installed.

use std::{
    ffi::OsString,
    fs,
    path::{self, Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use cargo_metadata::semver::Version;

use crate::run;

/// `OutputName` in Bundle.wixproj.
const SETUP_EXE: &str = "lan-mouse-setup-x86_64.exe";
/// The application without a console window, for the start menu.
const WINDOWED_EXE: &str = "lan-mousew.exe";
const BUNDLE_WXS: &str = "wix/bundle/Bundle.wxs";

pub struct Installer<'a> {
    pub root: &'a Path,
    /// The application to install.
    pub exe: &'a Path,
    pub icon: &'a Path,
    /// Shown in the window of the setup.
    pub logo: &'a Path,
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

        self.check_vc_redist(&gtk_dir)?;

        let windowed_exe = self.exe.with_file_name(WINDOWED_EXE);
        make_windowed(self.exe, &windowed_exe)?;

        self.dotnet_build(
            "wix/lan-mouse/LanMouse.wixproj",
            &[
                ("LanMouseExe", self.exe),
                ("LanMouseWindowedExe", &windowed_exe),
                ("GtkDir", &gtk_dir),
            ],
        )?;
        // WiX puts localized packages in a directory named after the culture.
        let msi = self.out_dir.join("en-US").join("LanMouse.msi");
        self.dotnet_build(
            "wix/bundle/Bundle.wixproj",
            &[("MsiFile", &msi), ("LogoFile", self.logo)],
        )?;

        println!("Wrote {}", msi.display());
        println!("Wrote {}", self.out_dir.join(SETUP_EXE).display());
        Ok(())
    }

    /// Binaries need a Visual C++ runtime that is at least as new as the toolset
    /// they are built with, so the one the bundle installs must not be older.
    fn check_vc_redist(&self, gtk_dir: &Path) -> Result<()> {
        let wxs = self.root.join(BUNDLE_WXS);
        let wxs = fs::read_to_string(&wxs).with_context(|| format!("reading {}", wxs.display()))?;
        let redist = vc_redist_version(&wxs)
            .with_context(|| format!("no VcRedistVersion in {BUNDLE_WXS}"))?;

        let mut binaries = vec![self.exe.to_path_buf()];
        for entry in fs::read_dir(gtk_dir.join("bin"))? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "dll") {
                binaries.push(path);
            }
        }
        for binary in binaries {
            let data =
                fs::read(&binary).with_context(|| format!("reading {}", binary.display()))?;
            let linker = linker_version(&data)
                .with_context(|| format!("{} is not a PE file", binary.display()))?;
            if linker > redist {
                bail!(
                    "{} is built with MSVC {}.{}, but the setup installs the Visual C++ \
                     runtime {}.{}: update VcRedistVersion in {BUNDLE_WXS}",
                    binary.display(),
                    linker.0,
                    linker.1,
                    redist.0,
                    redist.1
                );
            }
        }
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

/// Major and minor version of the Visual C++ runtime the bundle installs.
fn vc_redist_version(wxs: &str) -> Option<(u8, u8)> {
    let (_, version) = wxs.split_once("<?define VcRedistVersion = \"")?;
    let mut parts = version.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Offset of the optional header of a PE file.
fn optional_header(pe: &[u8]) -> Option<usize> {
    let offset = u32::from_le_bytes(pe.get(0x3c..0x40)?.try_into().ok()?) as usize;
    // signature (4 bytes), file header (20 bytes)
    pe.get(offset..)?
        .starts_with(b"PE\0\0")
        .then_some(offset + 24)
}

/// The linker version of a PE file, which is the version of the MSVC toolset.
fn linker_version(pe: &[u8]) -> Option<(u8, u8)> {
    let header = pe.get(optional_header(pe)?..)?;
    Some((*header.get(2)?, *header.get(3)?))
}

/// Copies the console application `exe` to `out` as a windows application, for
/// which Windows does not open a console. Shells do not wait for these, so the
/// command line needs the console application.
fn make_windowed(exe: &Path, out: &Path) -> Result<()> {
    let mut data = fs::read(exe).with_context(|| format!("reading {}", exe.display()))?;
    set_windowed(&mut data)
        .with_context(|| format!("{} is not a console application", exe.display()))?;
    fs::write(out, data).with_context(|| format!("writing {}", out.display()))
}

/// Changes the subsystem of a PE file from console to windows.
fn set_windowed(pe: &mut [u8]) -> Option<()> {
    const WINDOWS_GUI: [u8; 2] = 2u16.to_le_bytes();
    const WINDOWS_CUI: [u8; 2] = 3u16.to_le_bytes();

    let offset = optional_header(pe)? + 68;
    let subsystem = pe.get_mut(offset..offset + 2)?;
    if subsystem != WINDOWS_CUI {
        return None;
    }
    subsystem.copy_from_slice(&WINDOWS_GUI);
    Some(())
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

    #[test]
    fn vc_redist_version_is_defined() {
        let wxs = include_str!("../../wix/bundle/Bundle.wxs");
        assert!(vc_redist_version(wxs).is_some_and(|(major, _)| major == 14));
    }

    #[test]
    fn linker_version_of_pe() {
        let mut pe = vec![0; 0x60];
        pe[0x3c] = 0x40;
        pe[0x40..0x44].copy_from_slice(b"PE\0\0");
        pe[0x40 + 26] = 14;
        pe[0x40 + 27] = 52;
        assert_eq!(linker_version(&pe), Some((14, 52)));
        assert_eq!(linker_version(&[0; 0x60]), None);
    }

    #[test]
    fn windowed_only_changes_subsystem() {
        let mut pe = vec![0; 0xa0];
        pe[0x3c] = 0x40;
        pe[0x40..0x44].copy_from_slice(b"PE\0\0");
        pe[0x40 + 92] = 3;
        let mut expected = pe.clone();
        expected[0x40 + 92] = 2;
        assert!(set_windowed(&mut pe).is_some());
        assert_eq!(pe, expected);
        assert!(set_windowed(&mut pe).is_none());
    }
}
