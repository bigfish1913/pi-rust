use crate::prebuilt_extensions::check_hash;
use percent_encoding::percent_decode_str;
use reqwest::Url;
use std::{path::Path, time::Duration};

const CDN_ENV: &str = "RPI_CDN_BASE_URL";
const GITHUB_DOWNLOAD_PREFIX_ENV: &str = "RPI_GITHUB_DOWNLOAD_PREFIX";
const GITHUB_MIRROR_TIMEOUT: Duration = Duration::from_secs(45);
pub(crate) const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(300);
const CLI_REPOSITORY: &str = "https://github.com/bigfish1913/pi-rust";
const EXTENSION_REPOSITORY: &str = "https://github.com/pi-rust/rpi-extension";
/// Extension releases published before the catalog moved to
/// `pi-rust/rpi-extension` still carry the old `repository` metadata, and their
/// archives are already mirrored under the old CDN prefix. Both entries share
/// the same handling; only the path prefixes differ. Keep this pair in sync with
/// `prebuilt_extensions::MOVED_REPOSITORIES`.
const LEGACY_EXTENSION_REPOSITORY: &str = "https://github.com/pi-rust/rpi-package";

/// Resolve and validate the optional CDN base. The CDN is only a transport;
/// manifests and all release identity fields still come from GitHub.
///
/// Precedence is explicit CLI (`--cdn`), environment (`RPI_CDN_BASE_URL`),
/// project `.rpi/settings.json` (`cdnBaseUrl`), then global `settings.json`
/// (`cdnBaseUrl`). Settings are convenience defaults; they never override an
/// explicit invocation or environment configuration.
pub(crate) fn resolve_base(cli_value: Option<&str>) -> Result<Option<Url>, String> {
    let cwd = std::env::current_dir().ok();
    resolve_base_in(cli_value, cwd.as_deref())
}

fn resolve_base_in(cli_value: Option<&str>, cwd: Option<&Path>) -> Result<Option<Url>, String> {
    let global_setting = crate::settings::load_settings()
        .ok()
        .and_then(|settings| settings.cdn_base_url);
    let project_setting = cwd
        .and_then(|path| {
            crate::settings::load_active_project_settings(path)
                .ok()
                .flatten()
        })
        .and_then(|(_, settings)| settings.cdn_base_url);
    let configured_setting = project_setting.or(global_setting);
    let value = cli_value
        .map(str::to_owned)
        .or_else(|| std::env::var(CDN_ENV).ok())
        .or(configured_setting)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let Some(value) = value else { return Ok(None) };
    let mut url = Url::parse(&value).map_err(|_| "invalid CDN base URL".to_string())?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("CDN base URL must be HTTPS without credentials, query, or fragment".into());
    }
    // Rebuild the base path from safe, non-empty segments. This normalizes
    // repeated/trailing slashes while preventing a base path from escaping the
    // fixed CDN namespace below.
    let segments = url
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            percent_decode_str(segment)
                .decode_utf8()
                .map(|value| value.into_owned())
                .map_err(|_| "invalid encoded CDN base path".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    if segments.iter().any(|segment| {
        segment == "."
            || segment == ".."
            || segment.contains(['/', '\\'])
            || segment.chars().any(|ch| ch.is_control())
    }) {
        return Err("CDN base URL contains an unsafe path".into());
    }
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|_| "invalid CDN base URL")?;
        path.clear();
        for segment in &segments {
            path.push(segment);
        }
    }
    Ok(Some(url))
}

/// CDN path prefixes to try for an official repository, in order.
///
/// A moved repository may have its archives mirrored under either prefix: the
/// objects published before the move live under the previous name, and new
/// releases can be mirrored under the new one. Both are attempted so a CDN
/// mirror that has not caught up yet is a cache miss, not an install failure.
fn repository_prefixes(repository: &str) -> Option<&'static [&'static str]> {
    match repository {
        CLI_REPOSITORY => Some(&["rpi"]),
        EXTENSION_REPOSITORY => Some(&["rpi-extension", "rpi-package"]),
        LEGACY_EXTENSION_REPOSITORY => Some(&["rpi-package", "rpi-extension"]),
        _ => None,
    }
}

fn safe_path_segment(value: &str, label: &str) -> Result<String, String> {
    let decoded = percent_decode_str(value)
        .decode_utf8()
        .map_err(|_| format!("invalid encoded {label}"))?;
    if decoded.is_empty()
        || decoded == "."
        || decoded == ".."
        || decoded.contains(['/', '\\'])
        || decoded.chars().any(|ch| ch.is_control())
        || !decoded
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+'))
    {
        return Err(format!("{label} is not a safe URL path segment"));
    }
    Ok(decoded.into_owned())
}

fn safe_archive_filename(value: &str) -> Result<String, String> {
    let url = Url::parse(value).map_err(|_| "invalid archive URL")?;
    let filename = url
        .path_segments()
        .ok_or("archive URL has no path")?
        .next_back()
        .ok_or("archive URL has no filename")?;
    safe_path_segment(filename, "archive filename")
}

/// Construct the CDN candidate URLs for an official repository and only from
/// the already validated GitHub release tag and archive URL filename. An empty
/// list means the repository is not mirrored through this CDN.
pub(crate) fn archive_urls(
    base: &Url,
    repository: &str,
    tag: &str,
    github_archive_url: &str,
) -> Result<Vec<Url>, String> {
    let Some(prefixes) = repository_prefixes(repository) else {
        return Ok(Vec::new());
    };
    let tag = safe_path_segment(tag, "release tag")?;
    let filename = safe_archive_filename(github_archive_url)?;
    let scoped = base
        .path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        .and_then(|segment| prefixes.iter().find(|prefix| **prefix == segment))
        .copied();
    // A base that already ends in a CDN namespace stays inside that one; the
    // other candidates would point outside it.
    let candidates: Vec<&'static str> = match scoped {
        Some(prefix) => vec![prefix],
        None => prefixes.to_vec(),
    };
    let mut urls = Vec::with_capacity(candidates.len());
    for prefix in candidates {
        let mut url = base.clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|_| "invalid CDN base URL")?;
            if scoped.is_none() {
                path.push(prefix);
            }
            path.push("releases").push(&tag).push(&filename);
        }
        urls.push(url);
    }
    Ok(urls)
}

fn https_without_credentials(url: &Url) -> bool {
    url.scheme() == "https"
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
}

fn github_mirror_url(prefix: &str, archive: &str) -> Result<Option<Url>, String> {
    let Ok(archive) = Url::parse(archive) else {
        return Ok(None);
    };
    if !https_without_credentials(&archive)
        || archive.host_str() != Some("github.com")
        || archive.port().is_some()
        || archive.query().is_some()
        || archive.fragment().is_some()
    {
        return Ok(None);
    }
    let segments: Vec<_> = archive.path_segments().into_iter().flatten().collect();
    if !matches!(segments.as_slice(), [owner, repo, "releases", "download", tag, file]
        if [owner, repo, tag, file].iter().all(|segment| !segment.is_empty()))
    {
        return Ok(None);
    }

    let prefix = prefix.trim();
    let invalid = || {
        format!("{GITHUB_DOWNLOAD_PREFIX_ENV} must be an HTTPS base URL without credentials, query, or fragment")
    };
    let (_, rest) = prefix.split_once("://").ok_or_else(invalid)?;
    let authority = rest.split('/').next().unwrap_or_default();
    let base = Url::parse(prefix).map_err(|_| invalid())?;
    if authority.is_empty()
        || authority.contains('@')
        || prefix.contains('\\')
        || prefix
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        || !https_without_credentials(&base)
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return Err(invalid());
    }
    // The proxy expects the entire GitHub URL verbatim as the suffix.
    Url::parse(&format!(
        "{}/{archive}",
        base.as_str().trim_end_matches('/')
    ))
    .map(Some)
    .map_err(|_| invalid())
}

/// Try the configured GitHub archive mirror before the caller's existing sources.
pub(crate) async fn download_github_mirror(
    archive: &str,
    size: u64,
    sha256: &str,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let prefix = std::env::var(GITHUB_DOWNLOAD_PREFIX_ENV).ok()?;
    if prefix.trim().is_empty() {
        return None;
    }
    let result = async {
        let Some(url) = github_mirror_url(&prefix, archive)? else {
            return Ok(None);
        };
        // Use a separate client so authenticated metadata requests and request
        // headers can never carry over to the mirror.
        let client = crate::install_http::client_builder(timeout)?
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(15))
            .referer(false)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 10 || !https_without_credentials(attempt.url()) {
                    attempt.error("invalid GitHub archive mirror redirect")
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .map_err(|error| error.to_string())?;
        download_one(
            &client,
            url.as_str(),
            size,
            sha256,
            "GitHub mirror archive",
            timeout.min(GITHUB_MIRROR_TIMEOUT),
        )
        .await
        .map(Some)
    }
    .await;
    match result {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("warning: GitHub archive mirror failed ({error}); trying the next source");
            None
        }
    }
}

async fn download_one(
    client: &reqwest::Client,
    url: &str,
    limit: u64,
    expected_hash: &str,
    label: &str,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let bytes = crate::install_http::download(|| client.get(url), limit, timeout)
        .await
        .map_err(|error| {
            let hint = if url.starts_with("https://github.com/") {
                ". Try RPI_GITHUB_DOWNLOAD_PREFIX or --cdn for supported repositories"
            } else {
                ""
            };
            format!("{label} at {url}: {error}{hint}")
        })?;
    if bytes.len() as u64 != limit {
        return Err(format!(
            "{label} size {} does not match expected size {limit}",
            bytes.len()
        ));
    }
    check_hash(&bytes, expected_hash)?;
    Ok(bytes)
}

/// CLI and extension archives share the same verified order: optional GitHub
/// prefix, configured CDN candidates, then the original release asset.
pub(crate) async fn download_with_fallback(
    client: &reqwest::Client,
    cdn_urls: &[Url],
    github_url: &str,
    limit: u64,
    expected_hash: &str,
    label: &str,
) -> Result<Vec<u8>, String> {
    if let Some(bytes) =
        download_github_mirror(github_url, limit, expected_hash, ARCHIVE_TIMEOUT).await
    {
        return Ok(bytes);
    }
    for cdn_url in cdn_urls {
        match download_one(
            client,
            cdn_url.as_str(),
            limit,
            expected_hash,
            "CDN archive",
            ARCHIVE_TIMEOUT,
        )
        .await
        {
            Ok(bytes) => return Ok(bytes),
            Err(error) => {
                eprintln!("warning: CDN archive failed ({error}); trying the next source")
            }
        }
    }
    download_one(
        client,
        github_url,
        limit,
        expected_hash,
        label,
        ARCHIVE_TIMEOUT,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    const GITHUB_ARCHIVE: &str =
        "https://github.com/owner/repo/releases/download/v1%2Bbuild/archive.zip";

    #[test]
    fn github_mirror_preserves_the_full_release_url() {
        for (prefix, base) in [
            ("https://mirror.example.test", "https://mirror.example.test"),
            (
                " https://mirror.example.test/gh/// ",
                "https://mirror.example.test/gh",
            ),
        ] {
            let url = github_mirror_url(prefix, GITHUB_ARCHIVE).unwrap().unwrap();
            assert_eq!(url.as_str(), format!("{base}/{GITHUB_ARCHIVE}"));
        }
    }

    #[test]
    fn github_mirror_rejects_invalid_prefixes_and_skips_other_urls() {
        for prefix in [
            "mirror.example.test",
            "http://mirror.example.test",
            "https:/mirror.example.test",
            "https:///mirror.example.test",
            "https://user@mirror.example.test",
            "https://@mirror.example.test",
            "https://mirror.example.test/?token=test",
            "https://mirror.example.test/#fragment",
            "https://mirror.example.test\\other",
            "https://mirror.example.test/with\tcontrol",
        ] {
            assert!(
                github_mirror_url(prefix, GITHUB_ARCHIVE).is_err(),
                "{prefix:?}"
            );
        }
        for archive in [
            "https://github.com.evil.test/owner/repo/releases/download/v1/archive.zip",
            "https://api.github.com/repos/owner/repo/releases/assets/1",
            "https://release-assets.githubusercontent.com/id?signature=fixture",
            "https://github.com/owner/repo/releases/latest/download/archive.zip",
            "https://github.com/owner/repo/releases/download/v1/",
            "https://github.com/owner/repo/releases/download/v1/archive.zip?token=test",
            "https://github.com/owner/repo/releases/download/v1/archive.zip#fragment",
            "https://user@github.com/owner/repo/releases/download/v1/archive.zip",
            "https://github.com:8443/owner/repo/releases/download/v1/archive.zip",
        ] {
            assert_eq!(
                github_mirror_url("https://mirror.example.test", archive),
                Ok(None),
                "{archive}"
            );
        }
    }

    #[test]
    fn validates_and_normalizes_base_and_builds_official_paths() {
        let base = resolve_base(Some("https://assets.example.test///mirror//"))
            .unwrap()
            .unwrap();
        assert_eq!(base.as_str(), "https://assets.example.test/mirror");
        let urls = archive_urls(
            &base,
            CLI_REPOSITORY,
            "v1.2.3",
            "https://github.com/bigfish1913/pi-rust/releases/download/v1.2.3/rpi.zip",
        )
        .unwrap();
        assert_eq!(
            urls.iter().map(Url::as_str).collect::<Vec<_>>(),
            ["https://assets.example.test/mirror/rpi/releases/v1.2.3/rpi.zip"]
        );
        let scoped = resolve_base(Some("https://assets.example.test/rpi"))
            .unwrap()
            .unwrap();
        let scoped_urls = archive_urls(
            &scoped,
            CLI_REPOSITORY,
            "v1.2.3",
            "https://github.com/bigfish1913/pi-rust/releases/download/v1.2.3/rpi.zip",
        )
        .unwrap();
        assert_eq!(
            scoped_urls.iter().map(Url::as_str).collect::<Vec<_>>(),
            ["https://assets.example.test/rpi/releases/v1.2.3/rpi.zip"]
        );
    }

    #[test]
    fn project_settings_provide_the_cdn_default() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join(".rpi")).unwrap();
        std::fs::write(
            project.path().join(".rpi/settings.json"),
            r#"{"cdnBaseUrl":"https://project.example.test/mirror"}"#,
        )
        .unwrap();

        let base = resolve_base_in(None, Some(project.path()))
            .unwrap()
            .unwrap();
        assert_eq!(base.as_str(), "https://project.example.test/mirror");
    }

    #[test]
    fn explicit_value_beats_project_settings() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join(".rpi")).unwrap();
        std::fs::write(
            project.path().join(".rpi/settings.json"),
            r#"{"cdnBaseUrl":"https://project.example.test"}"#,
        )
        .unwrap();

        let explicit = resolve_base_in(Some("https://explicit.example.test"), Some(project.path()))
            .unwrap()
            .unwrap();
        assert_eq!(explicit.as_str(), "https://explicit.example.test/");
    }

    #[tokio::test]
    async fn invalid_cdn_archive_falls_back_to_github() {
        use crate::prebuilt_extensions::hash;
        use std::io::{Read, Write};
        let good = b"canonical archive".to_vec();
        let good_len = good.len() as u64;
        let bad = b"stale CDN archive".to_vec();
        let expected = hash(&good);
        let server_good = good.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for body in [&bad, &server_good] {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                socket.write_all(body).unwrap();
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let cdn = Url::parse(&format!("http://{address}/cdn")).unwrap();
        let github = format!("http://{address}/github");
        let result = download_with_fallback(
            &client,
            std::slice::from_ref(&cdn),
            &github,
            good_len,
            &expected,
            "archive",
        )
        .await
        .unwrap();
        assert_eq!(result, good);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn retries_an_interrupted_archive_from_the_same_source() {
        use crate::prebuilt_extensions::hash;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let archive = b"complete archive";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/cdn", listener.local_addr().unwrap());
        let server = async {
            for body in [&archive[..4], &archive[..]] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                assert!(line.starts_with("GET /cdn "));
                loop {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    archive.len()
                );
                socket.write_all(header.as_bytes()).await.unwrap();
                socket.write_all(body).await.unwrap();
            }
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let cdn = [Url::parse(&url).unwrap()];
        let expected = hash(archive);
        let download = download_with_fallback(
            &client,
            &cdn,
            "http://127.0.0.1:0/unused",
            archive.len() as u64,
            &expected,
            "archive",
        );
        let ((), result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(server, download)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), archive);
    }

    #[test]
    fn rejects_unsafe_bases_and_filenames_and_ignores_other_repositories() {
        for value in [
            "http://assets.example.test",
            "https://user:pass@assets.example.test",
            "https://assets.example.test/x?y=1",
            "https://assets.example.test/x%2Fy",
        ] {
            assert!(resolve_base(Some(value)).is_err(), "{value}");
        }
        let base = resolve_base(Some("https://assets.example.test"))
            .unwrap()
            .unwrap();
        assert!(archive_urls(
            &base,
            CLI_REPOSITORY,
            "v1",
            "https://github.com/a/b/releases/download/v1/a%2Fb.zip"
        )
        .is_err());
        assert!(archive_urls(
            &base,
            "https://github.com/other/repo",
            "v1",
            "https://github.com/other/repo/releases/download/v1/a.zip"
        )
        .unwrap()
        .is_empty());
    }

    #[test]
    fn tries_both_cdn_prefixes_across_a_repository_move() {
        let base = resolve_base(Some("https://assets.example.test"))
            .unwrap()
            .unwrap();
        let archive =
            "https://github.com/pi-rust/rpi-extension/releases/download/rpi-todo-v1/rpi-todo.zip";
        let current = archive_urls(&base, EXTENSION_REPOSITORY, "rpi-todo-v1", archive).unwrap();
        assert_eq!(
            current.iter().map(Url::as_str).collect::<Vec<_>>(),
            [
                "https://assets.example.test/rpi-extension/releases/rpi-todo-v1/rpi-todo.zip",
                "https://assets.example.test/rpi-package/releases/rpi-todo-v1/rpi-todo.zip",
            ]
        );
        let legacy =
            archive_urls(&base, LEGACY_EXTENSION_REPOSITORY, "rpi-todo-v1", archive).unwrap();
        assert_eq!(
            legacy.iter().map(Url::as_str).collect::<Vec<_>>(),
            [
                "https://assets.example.test/rpi-package/releases/rpi-todo-v1/rpi-todo.zip",
                "https://assets.example.test/rpi-extension/releases/rpi-todo-v1/rpi-todo.zip",
            ]
        );
        // A base already scoped to one namespace stays inside it.
        let scoped = resolve_base(Some("https://assets.example.test/rpi-package"))
            .unwrap()
            .unwrap();
        let scoped_urls =
            archive_urls(&scoped, EXTENSION_REPOSITORY, "rpi-todo-v1", archive).unwrap();
        assert_eq!(
            scoped_urls.iter().map(Url::as_str).collect::<Vec<_>>(),
            ["https://assets.example.test/rpi-package/releases/rpi-todo-v1/rpi-todo.zip"]
        );
    }
}
