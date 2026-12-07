//! Getting libmpv onto a Windows PC that doesn't have it. DVRDesk doesn't
//! ship libmpv: the available Windows builds are GPLv3 with many libraries
//! compiled in, and redistributing one means publishing the corresponding
//! source for all of it with every release. Instead, on request, the app
//! downloads `libmpv-2.dll` straight from shinchiro/mpv-winbuild-cmake's
//! GitHub releases — the user fetches it from its publisher, as they would
//! by hand. (winget's mpv package doesn't help: it only contains mpv.exe.)
//!
//! shinchiro keeps only the ~30 most recent releases, so a pinned version
//! would stop working within months. The latest release is used instead,
//! verified against the SHA-256 digest GitHub's API reports for the asset.
//!
//! Linux and macOS get libmpv from the system package manager, so only the
//! path helper exists there.

use std::path::PathBuf;

/// Where a downloaded libmpv lives (and where `mpv_sys` looks first).
pub fn downloaded_libmpv_path() -> Option<PathBuf> {
    let file = if cfg!(target_os = "macos") {
        "libmpv.2.dylib"
    } else {
        "libmpv-2.dll"
    };
    crate::paths::local_data_dir().map(|d| d.join("mpv").join(file))
}

/// shinchiro's name for this build's architecture in its archive names.
#[cfg(target_arch = "aarch64")]
#[cfg_attr(not(windows), allow(dead_code))]
const ARCHIVE_ARCH: &str = "aarch64";
#[cfg(not(target_arch = "aarch64"))]
#[cfg_attr(not(windows), allow(dead_code))]
const ARCHIVE_ARCH: &str = "x86_64";

/// `mpv-dev-<arch>-YYYYMMDD-git-<hash>.7z` — on x86-64 the baseline build,
/// not the `-v3` one that needs AVX2.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_dev_archive(name: &str, arch: &str) -> bool {
    name.strip_prefix("mpv-dev-")
        .and_then(|rest| rest.strip_prefix(arch))
        .and_then(|rest| rest.strip_prefix('-'))
        .and_then(|rest| rest.strip_suffix(".7z"))
        .and_then(|rest| rest.split('-').next())
        .is_some_and(|date| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(windows)]
pub use windows::*;

#[cfg(windows)]
mod windows {
    use std::io::Write as _;
    use std::sync::{Arc, Mutex};

    use serde::Deserialize;
    use sha2::Digest as _;

    const RELEASES_URL: &str =
        "https://api.github.com/repos/shinchiro/mpv-winbuild-cmake/releases/latest";

    #[derive(Debug, Clone)]
    pub enum InstallState {
        Starting,
        Downloading { done: u64, total: u64 },
        Extracting,
        Done { vulkan_missing: bool },
        Failed(String),
    }

    #[derive(Deserialize)]
    struct Release {
        assets: Vec<Asset>,
    }

    #[derive(Deserialize)]
    struct Asset {
        name: String,
        browser_download_url: String,
        size: u64,
        digest: Option<String>,
    }

    /// Downloads and installs libmpv, reporting progress through `state`.
    pub async fn install(state: Arc<Mutex<InstallState>>, ctx: egui::Context) {
        let set = |s: InstallState| {
            *state.lock().unwrap() = s;
            ctx.request_repaint();
        };
        set(InstallState::Starting);
        match run(&set).await {
            Ok(vulkan_missing) => set(InstallState::Done { vulkan_missing }),
            Err(e) => {
                crate::logline!("mpv install: {e}");
                set(InstallState::Failed(e));
            }
        }
    }

    async fn run(set: &impl Fn(InstallState)) -> Result<bool, String> {
        let dest = super::downloaded_libmpv_path().ok_or("No app data folder is available.")?;
        let dir = dest.parent().expect("libmpv path has a parent").to_path_buf();
        std::fs::create_dir_all(&dir).map_err(|e| format!("Couldn't create {}: {e}", dir.display()))?;

        let client = reqwest::Client::builder()
            .user_agent("dvrdesk-native")
            .build()
            .map_err(|e| e.to_string())?;
        let release: Release = client
            .get(RELEASES_URL)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("Couldn't reach GitHub to find mpv: {e}"))?
            .json()
            .await
            .map_err(|e| format!("Unexpected reply from GitHub: {e}"))?;
        let asset = release
            .assets
            .into_iter()
            .find(|a| super::is_dev_archive(&a.name, super::ARCHIVE_ARCH))
            .ok_or("The latest mpv build doesn't include the expected download.")?;
        let expected = asset
            .digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"))
            .map(str::to_ascii_lowercase)
            .ok_or("GitHub didn't provide a checksum for the mpv download, so it can't be verified.")?;

        let archive = dir.join("mpv-dev.7z.part");
        let mut file = std::fs::File::create(&archive).map_err(|e| e.to_string())?;
        let mut hasher = sha2::Sha256::new();
        let mut resp = client
            .get(&asset.browser_download_url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("Download failed: {e}"))?;
        let total = resp.content_length().unwrap_or(asset.size);
        let mut done = 0u64;
        set(InstallState::Downloading { done, total });
        while let Some(chunk) = resp.chunk().await.map_err(|e| format!("Download failed: {e}"))? {
            hasher.update(&chunk);
            file.write_all(&chunk).map_err(|e| e.to_string())?;
            done += chunk.len() as u64;
            set(InstallState::Downloading { done, total });
        }
        drop(file);
        let actual = format!("{:x}", hasher.finalize());
        if actual != expected {
            let _ = std::fs::remove_file(&archive);
            return Err("The mpv download didn't match its published checksum, so it wasn't installed.".into());
        }

        set(InstallState::Extracting);
        let tmp = dir.join("libmpv-2.dll.part");
        let (archive2, tmp2) = (archive.clone(), tmp.clone());
        tokio::task::spawn_blocking(move || extract_libmpv(&archive2, &tmp2))
            .await
            .map_err(|e| e.to_string())??;
        let _ = std::fs::remove_file(&archive);
        std::fs::rename(&tmp, &dest).map_err(|e| format!("Couldn't save libmpv: {e}"))?;
        crate::logline!("mpv install: installed {} from {}", dest.display(), asset.name);

        // libmpv-2.dll hard-links vulkan-1.dll, which GPU drivers install.
        let vulkan_missing = std::env::var("SystemRoot")
            .map(|root| !std::path::Path::new(&root).join("System32").join("vulkan-1.dll").is_file())
            .unwrap_or(false);
        Ok(vulkan_missing)
    }

    fn extract_libmpv(archive: &std::path::Path, out: &std::path::Path) -> Result<(), String> {
        let mut found = false;
        sevenz_rust2::decompress_file_with_extract_fn(archive, ".", |entry, reader, _| {
            if entry.name() == "libmpv-2.dll" {
                let mut f = std::fs::File::create(out)?;
                std::io::copy(reader, &mut f)?;
                found = true;
            } else {
                std::io::copy(reader, &mut std::io::sink())?;
            }
            Ok(true)
        })
        .map_err(|e| format!("Couldn't unpack the mpv download: {e}"))?;
        if found {
            Ok(())
        } else {
            Err("The mpv download didn't contain libmpv-2.dll.".into())
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "macos")]
mod macos {
    use std::io::Write as _;
    use std::sync::{Arc, Mutex};

    use serde::Deserialize;
    use sha2::Digest as _;

    const RELEASES_URL: &str =
        "https://api.github.com/repos/AIOStreams/libs/releases/latest";

    #[cfg(target_arch = "aarch64")]
    const ASSET_NAME: &str = "libs-macos-arm64.zip";
    #[cfg(not(target_arch = "aarch64"))]
    const ASSET_NAME: &str = "libs-macos-x86_64.zip";

    #[derive(Deserialize)]
    struct Release {
        assets: Vec<Asset>,
    }

    #[derive(Deserialize)]
    struct Asset {
        name: String,
        browser_download_url: String,
        size: u64,
        digest: Option<String>,
    }

    #[derive(Debug, Clone)]
    pub enum InstallState {
        Starting,
        Downloading { done: u64, total: u64 },
        Extracting,
        Done { vulkan_missing: bool },
        Failed(String),
    }

    /// Downloads and installs libmpv for macOS, reporting progress through `state`.
    pub async fn install(state: Arc<Mutex<InstallState>>, ctx: egui::Context) {
        let set = |s: InstallState| {
            *state.lock().unwrap() = s;
            ctx.request_repaint();
        };
        set(InstallState::Starting);
        match run(&set).await {
            Ok(()) => set(InstallState::Done {
                vulkan_missing: false,
            }),
            Err(e) => {
                crate::logline!("mpv install: {e}");
                set(InstallState::Failed(e));
            }
        }
    }

    async fn run(set: &impl Fn(InstallState)) -> Result<(), String> {
        let dest = super::downloaded_libmpv_path().ok_or("No app data folder is available.")?;
        let dir = dest.parent().expect("libmpv path has a parent").to_path_buf();
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Couldn't create {}: {e}", dir.display()))?;

        let client = reqwest::Client::builder()
            .user_agent("dvrdesk-native")
            .build()
            .map_err(|e| e.to_string())?;

        let release: Release = client
            .get(RELEASES_URL)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("Couldn't reach GitHub to find mpv: {e}"))?
            .json()
            .await
            .map_err(|e| format!("Unexpected reply from GitHub: {e}"))?;
        let asset = release
            .assets
            .into_iter()
            .find(|a| a.name == ASSET_NAME)
            .ok_or("The latest mpv release doesn't include a macOS build for this Mac.")?;
        let expected = asset
            .digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"))
            .map(str::to_ascii_lowercase);

        let archive = dir.join("libs-macos.zip.part");
        let mut file = std::fs::File::create(&archive).map_err(|e| e.to_string())?;
        let mut hasher = sha2::Sha256::new();
        let mut resp = client
            .get(&asset.browser_download_url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("Download failed: {e}"))?;
        let total = resp.content_length().unwrap_or(asset.size);
        let mut done = 0u64;
        set(InstallState::Downloading { done, total });
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("Download failed: {e}"))?
        {
            hasher.update(&chunk);
            file.write_all(&chunk).map_err(|e| e.to_string())?;
            done += chunk.len() as u64;
            set(InstallState::Downloading { done, total });
        }
        drop(file);
        if let Some(expected) = expected {
            let actual = format!("{:x}", hasher.finalize());
            if actual != expected {
                let _ = std::fs::remove_file(&archive);
                return Err("The mpv download didn't match its published checksum, so it wasn't installed.".into());
            }
        }

        set(InstallState::Extracting);
        let (archive2, dir2) = (archive.clone(), dir.clone());
        tokio::task::spawn_blocking(move || extract_libmpv(&archive2, &dir2))
            .await
            .map_err(|e| e.to_string())??;
        let _ = std::fs::remove_file(&archive);
        if !dest.is_file() {
            return Err("The mpv download didn't contain libmpv.2.dylib.".into());
        }
        crate::logline!("mpv install: installed {} from {}", dest.display(), asset.name);
        Ok(())
    }

    fn extract_libmpv(archive: &std::path::Path, dir: &std::path::Path) -> Result<(), String> {
        let unpack_dir = dir.join("unpack_tmp");
        let _ = std::fs::remove_dir_all(&unpack_dir);
        std::fs::create_dir_all(&unpack_dir)
            .map_err(|e| format!("Couldn't create temp folder: {e}"))?;

        let status = std::process::Command::new("/usr/bin/ditto")
            .arg("-xk")
            .arg(archive)
            .arg(&unpack_dir)
            .status()
            .map_err(|e| format!("Couldn't run ditto: {e}"))?;
        if !status.success() {
            let _ = std::fs::remove_dir_all(&unpack_dir);
            return Err("Couldn't unpack the mpv download.".into());
        }

        fn copy_dylibs(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
            for entry in std::fs::read_dir(src)? {
                let path = entry?.path();
                if path.is_dir() {
                    copy_dylibs(&path, dst)?;
                } else if path.extension().and_then(|s| s.to_str()) == Some("dylib") {
                    if let Some(name) = path.file_name() {
                        std::fs::copy(&path, dst.join(name))?;
                    }
                }
            }
            Ok(())
        }

        if let Err(e) = copy_dylibs(&unpack_dir, dir) {
            let _ = std::fs::remove_dir_all(&unpack_dir);
            return Err(format!("Couldn't copy mpv libraries: {e}"));
        }
        let _ = std::fs::remove_dir_all(&unpack_dir);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn picks_baseline_x86_64_archive() {
        let pick = |name| super::is_dev_archive(name, "x86_64");
        assert!(pick("mpv-dev-x86_64-20260928-git-e470f8986e.7z"));
        assert!(!pick("mpv-dev-x86_64-v3-20260928-git-e470f8986e.7z"));
        assert!(!pick("mpv-dev-aarch64-20260928-git-e470f8986e.7z"));
        assert!(!pick("mpv-x86_64-20260928-git-e470f8986e.7z"));
    }

    #[test]
    fn picks_aarch64_archive() {
        let pick = |name| super::is_dev_archive(name, "aarch64");
        assert!(pick("mpv-dev-aarch64-20260928-git-e470f8986e.7z"));
        assert!(!pick("mpv-dev-x86_64-20260928-git-e470f8986e.7z"));
        assert!(!pick("mpv-aarch64-20260928-git-e470f8986e.7z"));
    }
}
