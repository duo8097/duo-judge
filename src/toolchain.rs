use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::RwLock;

const ZIG_INDEX_URL: &str = "https://ziglang.org/download/index.json";
const PROGRESS_STEP: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct ToolchainStatus {
    pub ready: bool,
    pub phase: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl ToolchainStatus {
    fn initial() -> Self {
        Self {
            ready: false,
            phase: "starting".to_owned(),
            message: "Đang kiểm tra toolchain Zig...".to_owned(),
            version: None,
            source: None,
        }
    }
}

struct Inner {
    status: ToolchainStatus,
    compiler: Option<PathBuf>,
}

#[derive(Clone)]
pub struct Toolchain {
    inner: Arc<RwLock<Inner>>,
    tools_dir: PathBuf,
    client: Client,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReleaseInfo {
    version: String,
    tarball: String,
    shasum: String,
    size: Option<u64>,
}

impl Toolchain {
    pub fn new(tools_dir: impl Into<PathBuf>) -> Result<Self> {
        let client = Client::builder()
            .user_agent(concat!("duo-judge/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(std::time::Duration::from_secs(20))
            .timeout(std::time::Duration::from_secs(15 * 60))
            .build()
            .context("Không tạo được HTTP client")?;
        let tools_dir = tools_dir.into();
        // Keep paths absolute: the compiler runs with a temp directory as cwd,
        // but its cache must stay shared between submissions.
        let tools_dir = if tools_dir.is_absolute() {
            tools_dir
        } else {
            std::env::current_dir()
                .context("Không lấy được thư mục làm việc hiện tại")?
                .join(tools_dir)
        };
        Ok(Self {
            inner: Arc::new(RwLock::new(Inner {
                status: ToolchainStatus::initial(),
                compiler: None,
            })),
            tools_dir,
            client,
        })
    }

    pub async fn status(&self) -> ToolchainStatus {
        self.inner.read().await.status.clone()
    }

    pub async fn compiler(&self) -> Option<PathBuf> {
        self.inner.read().await.compiler.clone()
    }

    /// Shared Zig local cache. Keeping it out of the per-submission temp
    /// directory avoids rebuilding libc++ for every compilation.
    pub fn cache_dir(&self) -> PathBuf {
        self.tools_dir.join("zig-cache")
    }

    pub async fn initialize(&self) -> Result<()> {
        self.set_progress("checking", "Đang kiểm tra Zig trong PATH...")
            .await;

        if let Ok(version) = zig_version(Path::new("zig")).await {
            self.set_ready(PathBuf::from("zig"), version, "PATH").await;
            return Ok(());
        }

        let local = local_zig_exe(&self.tools_dir);
        self.set_progress(
            "checking",
            format!("Không thấy Zig trong PATH, kiểm tra {}...", local.display()),
        )
        .await;
        if local.is_file() {
            match zig_version(&local).await {
                Ok(version) => {
                    self.set_ready(local, version, "tools/zig").await;
                    return Ok(());
                }
                Err(err) => {
                    eprintln!("[zig] Toolchain cục bộ không dùng được: {err:#}");
                }
            }
        }

        match self.download_and_install().await {
            Ok(()) => Ok(()),
            Err(err) => {
                self.set_error(format!("{err:#}")).await;
                Err(err)
            }
        }
    }

    async fn download_and_install(&self) -> Result<()> {
        let platform = platform_key()?;
        self.set_progress(
            "checking",
            format!("Đang đọc danh sách Zig cho {platform}..."),
        )
        .await;

        let response = self
            .client
            .get(ZIG_INDEX_URL)
            .send()
            .await
            .context("Không tải được Zig index.json")?
            .error_for_status()
            .context("Zig index.json trả về lỗi HTTP")?;
        let index_text = response
            .text()
            .await
            .context("Không đọc được Zig index.json")?;
        let index: Value =
            serde_json::from_str(&index_text).context("Zig index.json không phải JSON hợp lệ")?;
        let release = choose_release(&index, &platform)?;

        println!(
            "[zig] Tìm thấy Zig {} cho {} ({})",
            release.version, platform, release.tarball
        );
        self.set_progress(
            "downloading",
            format!("Đang tải Zig {}...", release.version),
        )
        .await;

        tokio::fs::create_dir_all(&self.tools_dir)
            .await
            .with_context(|| format!("Không tạo được {}", self.tools_dir.display()))?;
        let staging = tempfile::Builder::new()
            .prefix(".zig-install-")
            .tempdir_in(&self.tools_dir)
            .with_context(|| {
                format!(
                    "Không tạo được thư mục tạm trong {}",
                    self.tools_dir.display()
                )
            })?;

        let is_zip = release.tarball.ends_with(".zip");
        let archive_path = staging
            .path()
            .join(if is_zip { "zig.zip" } else { "zig.tar.xz" });
        let mut archive_file = tokio::fs::File::create(&archive_path)
            .await
            .with_context(|| format!("Không tạo được {}", archive_path.display()))?;

        let response = self
            .client
            .get(&release.tarball)
            .send()
            .await
            .context("Không tải được Zig")?
            .error_for_status()
            .context("Máy chủ tải Zig trả về lỗi HTTP")?;
        let total = response.content_length().or(release.size);
        let mut stream = response.bytes_stream();
        let mut hasher = Sha256::new();
        let mut downloaded = 0_u64;
        let mut next_report = PROGRESS_STEP;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("Lỗi khi đang tải Zig")?;
            archive_file
                .write_all(&chunk)
                .await
                .context("Không ghi được file tải Zig")?;
            hasher.update(&chunk);
            downloaded += chunk.len() as u64;

            if downloaded >= next_report {
                let message = match total {
                    Some(total) if total > 0 => format!(
                        "Đang tải Zig {}... {:.1}/{:.1} MB",
                        release.version,
                        downloaded as f64 / 1_048_576.0,
                        total as f64 / 1_048_576.0
                    ),
                    _ => format!(
                        "Đang tải Zig {}... {:.1} MB",
                        release.version,
                        downloaded as f64 / 1_048_576.0
                    ),
                };
                println!("[zig] {message}");
                self.set_progress("downloading", message).await;
                next_report += PROGRESS_STEP;
            }
        }
        archive_file
            .flush()
            .await
            .context("Không flush được file tải Zig")?;
        drop(archive_file);

        let actual = to_hex(&hasher.finalize());
        let expected = release.shasum.to_ascii_lowercase();
        if actual != expected {
            bail!(
                "Checksum Zig không khớp: mong đợi {expected}, nhận được {actual}. File tải đã bị bỏ."
            );
        }
        println!(
            "[zig] Đã tải {:.1} MB, checksum SHA-256 hợp lệ.",
            downloaded as f64 / 1_048_576.0
        );

        self.set_progress(
            "extracting",
            format!("Đang giải nén Zig {}...", release.version),
        )
        .await;
        let raw_dir = staging.path().join("raw");
        let final_dir = self.tools_dir.join("zig");
        let archive_for_task = archive_path.clone();
        let raw_for_task = raw_dir.clone();
        let final_for_task = final_dir.clone();
        tokio::task::spawn_blocking(move || {
            extract_and_install(&archive_for_task, &raw_for_task, &final_for_task, is_zip)
        })
        .await
        .context("Tiến trình giải nén Zig dừng bất thường")??;

        let installed = local_zig_exe(&self.tools_dir);
        let version = zig_version(&installed).await.with_context(|| {
            format!(
                "Zig đã giải nén nhưng không chạy được: {}",
                installed.display()
            )
        })?;
        println!("[zig] Sẵn sàng: Zig {version} tại {}", installed.display());
        self.set_ready(installed, version, "tools/zig").await;
        Ok(())
    }

    async fn set_progress(&self, phase: &str, message: impl Into<String>) {
        let mut inner = self.inner.write().await;
        inner.status = ToolchainStatus {
            ready: false,
            phase: phase.to_owned(),
            message: message.into(),
            version: None,
            source: None,
        };
        inner.compiler = None;
    }

    async fn set_ready(&self, compiler: PathBuf, version: String, source: &str) {
        let mut inner = self.inner.write().await;
        inner.status = ToolchainStatus {
            ready: true,
            phase: "ready".to_owned(),
            message: format!("Zig {version} đã sẵn sàng (nguồn: {source})."),
            version: Some(version),
            source: Some(source.to_owned()),
        };
        inner.compiler = Some(compiler);
    }

    async fn set_error(&self, message: String) {
        let mut inner = self.inner.write().await;
        inner.status = ToolchainStatus {
            ready: false,
            phase: "error".to_owned(),
            message,
            version: None,
            source: None,
        };
        inner.compiler = None;
    }
}

async fn zig_version(program: &Path) -> Result<String> {
    let output = Command::new(program)
        .arg("version")
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("Không chạy được {}", program.display()))?;
    if !output.status.success() {
        bail!(
            "`{} version` thất bại: {}",
            program.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if version.is_empty() {
        bail!("`{} version` không in ra phiên bản", program.display());
    }
    Ok(version)
}

fn local_zig_exe(tools_dir: &Path) -> PathBuf {
    tools_dir.join("zig").join(exe_name())
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "zig.exe"
    } else {
        "zig"
    }
}

fn platform_key() -> Result<String> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        other => bail!("Kiến trúc {other} chưa được hỗ trợ để tải Zig"),
    };
    let os = match std::env::consts::OS {
        "windows" => "windows",
        "linux" => "linux",
        "macos" => "macos",
        other => bail!("Hệ điều hành {other} chưa được hỗ trợ để tải Zig"),
    };
    Ok(format!("{arch}-{os}"))
}

fn choose_release(index: &Value, platform: &str) -> Result<ReleaseInfo> {
    let releases = index
        .as_object()
        .context("Zig index.json không phải object")?;

    let mut candidates = Vec::new();
    for (name, value) in releases {
        if name == "master" {
            continue;
        }
        let Some(version_key) = parse_version(name) else {
            continue;
        };
        let Some(artifact) = value.get(platform) else {
            continue;
        };
        let Some(tarball) = artifact.get("tarball").and_then(Value::as_str) else {
            continue;
        };
        let Some(shasum) = artifact.get("shasum").and_then(Value::as_str) else {
            continue;
        };
        let size = artifact.get("size").and_then(|size| match size {
            Value::String(text) => text.parse::<u64>().ok(),
            Value::Number(number) => number.as_u64(),
            _ => None,
        });
        candidates.push((
            version_key,
            ReleaseInfo {
                version: name.clone(),
                tarball: tarball.to_owned(),
                shasum: shasum.to_owned(),
                size,
            },
        ));
    }

    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates
        .into_iter()
        .next()
        .map(|(_, release)| release)
        .with_context(|| format!("Không tìm thấy bản Zig stable nào cho {platform}"))
}

fn parse_version(value: &str) -> Option<Vec<u64>> {
    let parts: Vec<u64> = value
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<Vec<_>>>()?;
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn extract_and_install(
    archive: &Path,
    raw_dir: &Path,
    final_dir: &Path,
    is_zip: bool,
) -> Result<()> {
    fs::create_dir_all(raw_dir).with_context(|| format!("Không tạo được {}", raw_dir.display()))?;
    if is_zip {
        extract_zip(archive, raw_dir)?;
    } else {
        extract_tar_xz(archive, raw_dir)?;
    }

    let exe = find_zig_exe(raw_dir).with_context(|| {
        format!(
            "Không thấy zig{} trong archive",
            if cfg!(windows) { ".exe" } else { "" }
        )
    })?;
    let tool_root = exe
        .parent()
        .context("Đường dẫn Zig executable không có thư mục cha")?;

    if final_dir.exists() {
        fs::remove_dir_all(final_dir)
            .with_context(|| format!("Không xoá được toolchain cũ tại {}", final_dir.display()))?;
    }
    fs::rename(tool_root, final_dir).with_context(|| {
        format!(
            "Không chuyển được Zig từ {} sang {}",
            tool_root.display(),
            final_dir.display()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let installed = final_dir.join(exe_name());
        let mut permissions = fs::metadata(&installed)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&installed, permissions)?;
    }
    Ok(())
}

fn extract_zip(archive: &Path, destination: &Path) -> Result<()> {
    let file =
        fs::File::open(archive).with_context(|| format!("Không mở được {}", archive.display()))?;
    let mut zip = zip::ZipArchive::new(file).context("File ZIP của Zig không hợp lệ")?;
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .with_context(|| format!("Không đọc được entry ZIP #{index}"))?;
        let Some(relative) = entry.enclosed_name() else {
            bail!("Entry ZIP có đường dẫn không an toàn: {}", entry.name());
        };
        let output = destination.join(relative);
        if entry.is_dir() {
            fs::create_dir_all(&output)
                .with_context(|| format!("Không tạo được {}", output.display()))?;
            continue;
        }
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = fs::File::create(&output)
            .with_context(|| format!("Không tạo được {}", output.display()))?;
        std::io::copy(&mut entry, &mut out)
            .with_context(|| format!("Không giải nén được {}", output.display()))?;

        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&output, fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

fn extract_tar_xz(archive: &Path, destination: &Path) -> Result<()> {
    let file =
        fs::File::open(archive).with_context(|| format!("Không mở được {}", archive.display()))?;
    let decoder = xz2::read::XzDecoder::new(std::io::BufReader::new(file));
    let mut tar = tar::Archive::new(decoder);
    for entry in tar.entries().context("File TAR.XZ của Zig không hợp lệ")? {
        let mut entry = entry.context("Không đọc được entry TAR")?;
        let path = entry
            .path()
            .context("Entry TAR có đường dẫn lỗi")?
            .into_owned();
        if path.is_absolute()
            || path.components().any(|part| {
                matches!(
                    part,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            bail!("Entry TAR có đường dẫn không an toàn: {}", path.display());
        }
        let unpacked = entry
            .unpack_in(destination)
            .with_context(|| format!("Không giải nén được {}", path.display()))?;
        if !unpacked {
            bail!("Entry TAR thoát ra ngoài thư mục đích: {}", path.display());
        }
    }
    Ok(())
}

fn find_zig_exe(root: &Path) -> Option<PathBuf> {
    let wanted = exe_name();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_file()
                && path.file_name().and_then(|name| name.to_str()) == Some(wanted)
            {
                return Some(path);
            }
            if file_type.is_dir() {
                stack.push(path);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn picks_the_newest_release_for_the_platform() {
        let index = json!({
            "master": {
                "x86_64-windows": {"tarball": "master.zip", "shasum": "unused"}
            },
            "0.9.1": {
                "x86_64-windows": {"tarball": "old.zip", "shasum": "old"}
            },
            "0.17.1": {
                "x86_64-windows": {
                    "tarball": "https://example.test/new.zip",
                    "shasum": "abc",
                    "size": "123"
                }
            }
        });
        let release = choose_release(&index, "x86_64-windows").expect("release");
        assert_eq!(release.version, "0.17.1");
        assert_eq!(release.tarball, "https://example.test/new.zip");
        assert_eq!(release.shasum, "abc");
        assert_eq!(release.size, Some(123));
    }

    #[test]
    fn skips_releases_without_the_requested_platform() {
        let index = json!({
            "0.16.0": {"x86_64-linux": {"tarball": "linux.tar.xz", "shasum": "x"}},
            "0.15.2": {"x86_64-windows": {"tarball": "win.zip", "shasum": "y"}}
        });
        let release = choose_release(&index, "x86_64-windows").expect("release");
        assert_eq!(release.version, "0.15.2");
    }

    #[test]
    fn version_keys_sort_numerically() {
        assert!(parse_version("0.17.1") > parse_version("0.9.1"));
        assert_eq!(parse_version("not-a-version"), None);
    }
}
