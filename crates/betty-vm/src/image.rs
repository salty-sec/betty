//! The base image every VM starts from: Ubuntu 24.04 LTS's cloud image, downloaded once and checked.
//!
//! The image comes from `https://cloud-images.ubuntu.com/noble/current/`, and the `SHA256SUMS` file in the same
//! folder says what its checksum must be. The download goes to a `.part` file, is hashed as it arrives, and only
//! becomes the image once the checksum matches; a mismatch is refused and the partial file removed, so a damaged or
//! tampered download never boots. Once downloaded, the image is kept read-only and reused by every VM (each VM's disk
//! is a thin copy-on-write layer over it), and no network is needed again.
//!
//! The person can choose another image in their settings: a local file (used as it is, since it is their own), or
//! another URL, which must come with a checksum, either given in the settings or published as `SHA256SUMS` beside
//! it.

use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

/// Where Ubuntu publishes its current 24.04 cloud images.
pub const UBUNTU_FOLDER: &str = "https://cloud-images.ubuntu.com/noble/current/";

/// The cloud image's file name for this machine's processor.
pub fn ubuntu_file_name() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "noble-server-cloudimg-arm64.img"
    } else {
        "noble-server-cloudimg-amd64.img"
    }
}

/// Where the base image comes from.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// A file already on this machine.
    Local(PathBuf),
    /// A download, with the checksum it must have (None: look for `SHA256SUMS` in the same folder).
    Url { url: String, sha256: Option<String> },
}

impl Source {
    /// The source from the person's setting (a path or a URL) and optional checksum; Ubuntu's image when unset.
    pub fn from_setting(image: Option<&str>, sha256: Option<&str>) -> Source {
        match image.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) if s.starts_with("https://") || s.starts_with("http://") => Source::Url {
                url: s.to_string(),
                sha256: sha256.map(|h| h.trim().to_lowercase()),
            },
            Some(s) => Source::Local(betty_tools::paths::expand_home(s)),
            None => Source::Url {
                url: format!("{UBUNTU_FOLDER}{}", ubuntu_file_name()),
                sha256: sha256.map(|h| h.trim().to_lowercase()),
            },
        }
    }
}

/// The checksum `SHA256SUMS` gives for `file`, if it lists it. Lines look like `<hex> *<name>` or `<hex>  <name>`.
pub fn sum_for(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, name) = line.trim().split_once(char::is_whitespace)?;
        let name = name.trim().trim_start_matches('*');
        (name == file && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit())).then(|| hash.to_lowercase())
    })
}

/// The file name at the end of a URL.
fn url_file_name(url: &str) -> Option<&str> {
    let path = url.split(['?', '#']).next()?;
    let name = path.rsplit('/').next()?;
    (!name.is_empty()).then_some(name)
}

/// An HTTP client that goes through the person's proxy (reqwest reads `HTTPS_PROXY` itself) and also trusts the
/// certificates in `SSL_CERT_FILE`, as a company proxy that inspects HTTPS needs.
fn client() -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .user_agent("vm-image-fetch");
    if let Some(file) = std::env::var_os("SSL_CERT_FILE")
        && let Ok(pem) = std::fs::read(file)
        && let Ok(certs) = reqwest::Certificate::from_pem_bundle(&pem)
    {
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    builder
        .build()
        .map_err(|e| format!("the HTTP client couldn't be set up: {e}"))
}

/// Where a downloaded image is kept, whether or not it has been downloaded yet; the file itself for a local image.
pub fn cached_path(source: &Source, images: &Path) -> Option<PathBuf> {
    match source {
        Source::Local(path) => Some(path.clone()),
        Source::Url { url, .. } => url_file_name(url).map(|name| images.join(name)),
    }
}

/// Make sure the base image is in `images`, downloading and checking it if need be, and return its path. `progress`
/// is told each whole percent as the download goes (or each 50 MB when the size isn't known).
pub async fn ensure(
    source: &Source,
    images: &Path,
    progress: &(dyn Fn(String) + Send + Sync),
) -> Result<PathBuf, String> {
    let (url, sha256) = match source {
        Source::Local(path) => {
            return if path.is_file() {
                Ok(path.clone())
            } else {
                Err(format!(
                    "The image file {} set in the settings ([vms] image) doesn't exist.",
                    path.display()
                ))
            };
        }
        Source::Url { url, sha256 } => (url, sha256),
    };
    let name = url_file_name(url).ok_or_else(|| format!("The image URL {url} doesn't end in a file name."))?;
    let target = images.join(name);
    if target.is_file() {
        return Ok(target);
    }
    std::fs::create_dir_all(images).map_err(|e| format!("The folder {} couldn't be made: {e}", images.display()))?;
    let client = client()?;
    let expected = match sha256 {
        Some(h) => h.clone(),
        None => {
            let folder = &url[..url.len() - name.len()];
            let sums_url = format!("{folder}SHA256SUMS");
            let sums = fetch_text(&client, &sums_url).await.map_err(|e| {
                format!(
                    "The checksum list {sums_url} couldn't be fetched ({e}), so the image can't be checked. Give its \
                     checksum as [vms] image_sha256, or point [vms] image at a file on this machine."
                )
            })?;
            sum_for(&sums, name).ok_or_else(|| format!("{sums_url} doesn't list {name}, so it can't be checked."))?
        }
    };
    let part = images.join(format!("{name}.part"));
    let result = download(&client, url, &part, &expected, progress).await;
    if let Err(e) = result {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    // Read-only, so nothing changes the file every VM's disk is built on.
    let _ = set_read_only(&part);
    std::fs::rename(&part, &target).map_err(|e| format!("The image couldn't be moved into place: {e}"))?;
    Ok(target)
}

fn set_read_only(path: &Path) -> std::io::Result<()> {
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(path, perms)
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let resp = client.get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    if bytes.len() > 1024 * 1024 {
        return Err("the list is too large to be a checksum list".into());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Download `url` to `part`, hashing as it goes, and fail unless the hash is `expected`.
async fn download(
    client: &reqwest::Client,
    url: &str,
    part: &Path,
    expected: &str,
    progress: &(dyn Fn(String) + Send + Sync),
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("The image {url} couldn't be downloaded: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "The image {url} couldn't be downloaded: HTTP {}.",
            resp.status()
        ));
    }
    let total = resp.content_length();
    let mut file = tokio::fs::File::create(part)
        .await
        .map_err(|e| format!("{} couldn't be written: {e}", part.display()))?;
    let mut hasher = Sha256::new();
    let mut got: u64 = 0;
    let mut last_note: u64 = 0;
    loop {
        let chunk = resp
            .chunk()
            .await
            .map_err(|e| format!("The download of {url} broke off: {e}"))?;
        let Some(chunk) = chunk else { break };
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("{} couldn't be written: {e}", part.display()))?;
        got += chunk.len() as u64;
        let mark = match total {
            Some(t) if t > 0 => got * 100 / t,
            _ => got / (50 * 1024 * 1024),
        };
        if mark > last_note {
            last_note = mark;
            progress(match total {
                Some(t) => format!("Downloading the VM image: {mark}% of {} MB", t / 1_048_576),
                None => format!("Downloading the VM image: {} MB", got / 1_048_576),
            });
        }
    }
    file.flush().await.map_err(|e| e.to_string())?;
    file.sync_all().await.map_err(|e| e.to_string())?;
    let hash: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if hash != expected {
        return Err(format!(
            "The downloaded image's checksum ({hash}) doesn't match the published one ({expected}), so it was thrown \
             away. The download may have been damaged or tampered with; try again later."
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_are_found_by_file_name() {
        let sums = "\
8b30889c4dd7210ebb9a875fb57ea0a678064afcbeea2c73fc921352dacf8757 *noble-server-cloudimg-amd64.img
1111111111111111111111111111111111111111111111111111111111111111 *noble-server-cloudimg-amd64.img.manifest
2222222222222222222222222222222222222222222222222222222222222222  noble-server-cloudimg-arm64.img
";
        assert_eq!(
            sum_for(sums, "noble-server-cloudimg-amd64.img").as_deref(),
            Some("8b30889c4dd7210ebb9a875fb57ea0a678064afcbeea2c73fc921352dacf8757")
        );
        assert_eq!(
            sum_for(sums, "noble-server-cloudimg-arm64.img").as_deref(),
            Some("2222222222222222222222222222222222222222222222222222222222222222")
        );
        assert_eq!(sum_for(sums, "other.img"), None);
    }

    #[test]
    fn the_setting_picks_the_source() {
        assert!(
            matches!(Source::from_setting(None, None), Source::Url { url, sha256: None } if url.starts_with(UBUNTU_FOLDER))
        );
        assert_eq!(
            Source::from_setting(Some("/srv/img.qcow2"), None),
            Source::Local(PathBuf::from("/srv/img.qcow2"))
        );
        assert_eq!(
            Source::from_setting(Some("https://example.com/a/b.img"), Some("ABC")),
            Source::Url {
                url: "https://example.com/a/b.img".into(),
                sha256: Some("abc".into())
            }
        );
    }

    #[test]
    fn url_file_names_ignore_queries() {
        assert_eq!(url_file_name("https://h/x/y.img?a=1"), Some("y.img"));
        assert_eq!(url_file_name("https://h/x/"), None);
    }

    #[tokio::test]
    async fn a_missing_local_image_is_explained() {
        let err = ensure(
            &Source::Local(PathBuf::from("/nonexistent/x.img")),
            Path::new("/tmp"),
            &|_| {},
        )
        .await
        .unwrap_err();
        assert!(err.contains("doesn't exist"));
    }
}
