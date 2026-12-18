//! The releases of NeuroWatch's own plugins on GitHub: which is the latest,
//! its signed checksums, and its file for this computer.
//!
//! 1. **Latest**: `HEAD https://github.com/<repo>/releases/latest`, without
//!    following the redirect; its `Location` must be exactly
//!    `https://github.com/<repo>/releases/tag/vX.Y.Z` (a release, never a
//!    pre-release or another repository). That tag is used for everything
//!    below.
//! 2. **Signed checksums**: `SHA256SUMS` and `SHA256SUMS.sigstore.json` of
//!    that tag (each at most 64 KiB), checked offline with
//!    [`nw_release_verify::verify_sums`] against the trust root built into
//!    NeuroWatch, for the identity `{repository, .github/workflows/release.yml,
//!    tag}`.
//! 3. **The file**: downloaded for the same tag (at most 128 MiB), hashed as
//!    it arrives; the caller compares it with the signed digest.
//!
//! Redirects are followed by hand, at most [`MAX_REDIRECTS`], to `https:`
//! addresses on GitHub's own hosts only. The user agent names no version and
//! no computer. Connecting may take 15 s; a download that receives nothing
//! for 60 s, or takes over 10 minutes, fails. Proxies: `HTTPS_PROXY`,
//! `ALL_PROXY` and `NO_PROXY` (and on Windows the system proxy settings) are
//! used as for any reqwest client.
//!
//! **Trusted certificates**: the built-in web roots plus this computer's own
//! (`rustls-native-certs`), so a network whose proxy inspects HTTPS with a
//! certificate installed on the computer still works. That does not lower
//! what is installed: every byte is checked against checksums signed by the
//! plugin's own release workflow, whatever the connection; a connection
//! can at most fail a download, or hold back the newest release.
use super::jobs::JobHandle;
use super::Failure;
use nw_release_verify::{ReleaseIdentity, TrustRoot, VerifyError, DEFAULT_WORKFLOW};
use reqwest::{StatusCode, Url};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::time::{Duration, Instant};

pub(crate) const OFFLINE: &str = "offline";
pub(crate) const DOWNLOAD_FAILED: &str = "download_failed";
pub(crate) const TOO_LARGE: &str = "too_large";
pub(crate) const VERIFY_FAILED: &str = "verify_failed";
pub(crate) const IDENTITY_MISMATCH: &str = "identity_mismatch";

/// What the recorder calls itself when downloading (no version, nothing
/// about the computer).
pub(crate) const USER_AGENT: &str = "NeuroWatch-PluginInstall";
pub(crate) const SUMS: &str = "SHA256SUMS";
pub(crate) const BUNDLE: &str = "SHA256SUMS.sigstore.json";
/// The largest `SHA256SUMS` or bundle accepted.
pub(crate) const SMALL_LIMIT: u64 = 64 * 1024;
/// The largest release file accepted.
pub(crate) const ASSET_LIMIT: u64 = 128 * 1024 * 1024;
pub(crate) const MAX_REDIRECTS: usize = 5;

const GITHUB: &str = "https://github.com";
/// Where GitHub serves release files from.
const GITHUB_HOSTS: [&str; 3] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// How long each part may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NetTiming {
    pub connect: Duration,
    /// Without a byte (or an answer).
    pub stall: Duration,
    /// One whole file.
    pub file: Duration,
}

impl Default for NetTiming {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(15),
            stall: Duration::from_secs(60),
            file: Duration::from_secs(10 * 60),
        }
    }
}

/// Where releases are asked for. A release build has only [`Self::github`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Endpoints {
    /// `https://github.com` (no trailing slash).
    base: String,
    /// Hosts a download may be redirected to.
    hosts: Vec<String>,
    /// `https:` only, with the computer's own trusted certificates.
    secure: bool,
    pub timing: NetTiming,
}

impl Endpoints {
    pub(crate) fn github() -> Self {
        Self {
            base: GITHUB.to_owned(),
            hosts: GITHUB_HOSTS.iter().map(|host| (*host).to_owned()).collect(),
            secure: true,
            timing: NetTiming::default(),
        }
    }

    /// A test server on this computer (`http://127.0.0.1:<port>`), plain
    /// HTTP, no proxy, short waits.
    #[cfg(test)]
    pub(crate) fn local(base: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            hosts: vec!["127.0.0.1".to_owned()],
            secure: false,
            timing: NetTiming {
                connect: Duration::from_secs(2),
                stall: Duration::from_millis(600),
                file: Duration::from_secs(10),
            },
        }
    }

    fn latest_url(&self, repository: &str) -> String {
        format!("{}/{repository}/releases/latest", self.base)
    }

    pub(crate) fn file_url(&self, repository: &str, tag: &str, file: &str) -> String {
        format!("{}/{repository}/releases/download/{tag}/{file}", self.base)
    }
}

/// The HTTP client for `endpoints`: no redirects followed by itself, the
/// connect limit, the plain user agent and (for GitHub) the computer's own
/// trusted certificates beside the built-in ones.
pub(crate) async fn client(endpoints: &Endpoints, name: &str) -> Result<reqwest::Client, Failure> {
    let extra = if endpoints.secure {
        tokio::task::spawn_blocking(computer_roots)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let build = |roots: &[reqwest::Certificate]| {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(endpoints.timing.connect)
            .user_agent(USER_AGENT);
        if !endpoints.secure {
            builder = builder.no_proxy();
        }
        for root in roots {
            builder = builder.add_root_certificate(root.clone());
        }
        builder.build()
    };
    match build(&extra) {
        Ok(client) => Ok(client),
        // A certificate of the computer's that the TLS library still
        // refused: the built-in ones alone.
        Err(_) if !extra.is_empty() => build(&[]),
        Err(error) => Err(error),
    }
    .map_err(|error| {
        Failure::new(
            DOWNLOAD_FAILED,
            format!("NeuroWatch could not prepare to download {name}: {error}"),
        )
    })
}

/// The computer's trusted certificates that the TLS library accepts.
fn computer_roots() -> Vec<reqwest::Certificate> {
    let found = rustls_native_certs::load_native_certs();
    found
        .certs
        .into_iter()
        .filter(|der| rustls::RootCertStore::empty().add(der.clone()).is_ok())
        .filter_map(|der| reqwest::Certificate::from_der(der.as_ref()).ok())
        .collect()
}

pub(crate) fn offline(name: &str) -> Failure {
    Failure::new(
        OFFLINE,
        format!(
            "NeuroWatch could not reach GitHub, where {name} is published. Check this computer's internet connection. If it reaches the internet through a proxy, set HTTPS_PROXY (and NO_PROXY) for NeuroWatch's background service; a proxy that inspects secure connections also needs its certificate among this computer's trusted certificates"
        ),
    )
}

fn network_failure(name: &str, error: &reqwest::Error) -> Failure {
    if error.is_connect() || error.is_timeout() {
        offline(name)
    } else {
        Failure::new(
            DOWNLOAD_FAILED,
            format!("Downloading {name} did not work ({error}); try again"),
        )
    }
}

fn download_failed(name: &str, why: impl std::fmt::Display) -> Failure {
    Failure::new(
        DOWNLOAD_FAILED,
        format!("Downloading {name} did not work: {why}"),
    )
}

fn too_large(name: &str, limit: u64) -> Failure {
    Failure::new(
        TOO_LARGE,
        format!(
            "{name}'s release file is larger than NeuroWatch accepts ({} MiB); it was not installed",
            limit / (1024 * 1024)
        ),
    )
}

/// `vX.Y.Z`: a release tag (no pre-release, no build data).
pub(crate) fn release_tag(tag: &str) -> bool {
    let Some(numbers) = tag.strip_prefix('v') else {
        return false;
    };
    let parts: Vec<&str> = numbers.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|part| {
            !part.is_empty() && part.len() <= 9 && part.bytes().all(|b| b.is_ascii_digit())
        })
}

/// The tag `location` names, when it is exactly
/// `<base>/<repository>/releases/tag/vX.Y.Z`.
pub(crate) fn parse_latest(location: &str, base: &str, repository: &str) -> Result<String, String> {
    let prefix = format!("{base}/{repository}/releases/tag/");
    let tag = location
        .strip_prefix(&prefix)
        .ok_or_else(|| format!("GitHub pointed somewhere unexpected ({location:.200})"))?;
    if release_tag(tag) {
        Ok(tag.to_owned())
    } else {
        Err(format!(
            "the latest release is not a plain version ({tag:.80})"
        ))
    }
}

/// The latest release's tag, by the redirect GitHub answers
/// `/releases/latest` with (not followed).
pub(crate) async fn latest_tag(
    client: &reqwest::Client,
    endpoints: &Endpoints,
    repository: &str,
    name: &str,
) -> Result<String, Failure> {
    let request = client.head(endpoints.latest_url(repository)).send();
    let response = tokio::time::timeout(endpoints.timing.stall, request)
        .await
        .map_err(|_| offline(name))?
        .map_err(|error| network_failure(name, &error))?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND {
        return Err(download_failed(name, "no release of it is published"));
    }
    if !status.is_redirection() {
        return Err(download_failed(
            name,
            format!("GitHub answered {status} when asked for its latest release"),
        ));
    }
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| download_failed(name, "GitHub did not say which release is the latest"))?;
    parse_latest(location, &endpoints.base, repository).map_err(|why| download_failed(name, why))
}

/// `url` may be fetched: `https:` (plain `http:` only for a test server),
/// on an allowed host, its usual port, with no user name.
fn allowed(url: &Url, endpoints: &Endpoints) -> Result<(), String> {
    let scheme = url.scheme();
    if !(scheme == "https" || (!endpoints.secure && scheme == "http")) {
        return Err("a download address that is not secure (https)".to_owned());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("a download address with a user name".to_owned());
    }
    let host = url.host_str().unwrap_or_default();
    if !endpoints.hosts.iter().any(|allowed| allowed == host) {
        return Err(format!("a download address outside GitHub ({host:.100})"));
    }
    if endpoints.secure && url.port().is_some_and(|port| port != 443) {
        return Err("a download address on an unusual port".to_owned());
    }
    Ok(())
}

/// Where a redirect from `from` to `location` leads, when it may be followed.
pub(crate) fn next_hop(from: &Url, location: &str, endpoints: &Endpoints) -> Result<Url, String> {
    let next = from
        .join(location)
        .map_err(|_| "an unreadable redirect".to_owned())?;
    allowed(&next, endpoints)?;
    Ok(next)
}

/// One download, as [`get`] needs it.
pub(crate) struct Fetch<'a> {
    pub client: &'a reqwest::Client,
    pub endpoints: &'a Endpoints,
    /// The plugin's name, for messages.
    pub name: &'a str,
    pub limit: u64,
    /// Reports progress and notices a cancel.
    pub job: Option<&'a JobHandle>,
}

type LengthCheck<'a> = dyn FnMut(Option<u64>) -> Result<(), Failure> + Send + 'a;
type Sink<'a> = dyn FnMut(&[u8]) -> Result<(), Failure> + Send + 'a;

/// GET `url`, following allowed redirects, giving each piece to `sink`
/// (after `length` approved the announced size). The number of bytes;
/// `None` when it is not there (404).
pub(crate) async fn get(
    fetch: &Fetch<'_>,
    url: &str,
    length: &mut LengthCheck<'_>,
    sink: &mut Sink<'_>,
) -> Result<Option<u64>, Failure> {
    let name = fetch.name;
    let timing = fetch.endpoints.timing;
    let deadline = Instant::now() + timing.file;
    let cancelled = || fetch.job.is_some_and(JobHandle::cancelled);
    let mut url = Url::parse(url).map_err(|_| download_failed(name, "an unreadable address"))?;
    allowed(&url, fetch.endpoints).map_err(|why| download_failed(name, why))?;
    let mut seen = vec![url.clone()];
    let mut response = loop {
        if cancelled() {
            return Err(Failure::cancelled());
        }
        let wait = timing
            .stall
            .min(deadline.saturating_duration_since(Instant::now()));
        // No answer at all: as for the latest release, GitHub is out of reach.
        let response = tokio::time::timeout(wait, fetch.client.get(url.clone()).send())
            .await
            .map_err(|_| offline(name))?
            .map_err(|error| network_failure(name, &error))?;
        let status = response.status();
        if status.is_redirection() {
            if seen.len() > MAX_REDIRECTS {
                return Err(download_failed(name, "too many redirects"));
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| download_failed(name, "a redirect without an address"))?;
            let next = next_hop(&url, location, fetch.endpoints)
                .map_err(|why| download_failed(name, why))?;
            if seen.contains(&next) {
                return Err(download_failed(name, "the redirects go round in a circle"));
            }
            seen.push(next.clone());
            url = next;
            continue;
        }
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(download_failed(name, format!("GitHub answered {status}")));
        }
        break response;
    };
    let total = response.content_length();
    if total.is_some_and(|total| total > fetch.limit) {
        return Err(too_large(name, fetch.limit));
    }
    length(total)?;
    let mut done: u64 = 0;
    loop {
        if cancelled() {
            return Err(Failure::cancelled());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(download_failed(name, "it took longer than 10 minutes"));
        }
        let chunk = match tokio::time::timeout(timing.stall.min(left), response.chunk()).await {
            Err(_) => {
                return Err(download_failed(
                    name,
                    "it stopped arriving (nothing for a minute)",
                ))
            }
            Ok(Err(error)) => return Err(network_failure(name, &error)),
            Ok(Ok(None)) => break,
            Ok(Ok(Some(chunk))) => chunk,
        };
        done = done.saturating_add(chunk.len() as u64);
        if done > fetch.limit {
            return Err(too_large(name, fetch.limit));
        }
        sink(&chunk)?;
        if let Some(job) = fetch.job {
            job.progress(done, total);
        }
    }
    if total.is_some_and(|total| total != done) {
        return Err(download_failed(name, "it ended early"));
    }
    Ok(Some(done))
}

/// A small file (checksums, bundle) in memory; `None` when not published.
pub(crate) async fn fetch_small(fetch: &Fetch<'_>, url: &str) -> Result<Option<Vec<u8>>, Failure> {
    let mut bytes = Vec::new();
    let got = get(fetch, url, &mut |_| Ok(()), &mut |piece| {
        bytes.extend_from_slice(piece);
        Ok(())
    })
    .await?;
    Ok(got.map(|_| bytes))
}

/// A release file that arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Downloaded {
    pub size: u64,
    pub sha256: [u8; 32],
}

/// The release file at `url` into `file`, hashed as it arrives. `length`
/// approves the announced size before anything is written (free space).
pub(crate) async fn download(
    fetch: &Fetch<'_>,
    url: &str,
    file: &mut std::fs::File,
    length: &mut LengthCheck<'_>,
) -> Result<Downloaded, Failure> {
    let name = fetch.name;
    let mut hasher = Sha256::new();
    let size = get(fetch, url, length, &mut |piece| {
        hasher.update(piece);
        file.write_all(piece)
            .map_err(|error| write_failure(name, &error))
    })
    .await?
    .ok_or_else(|| download_failed(name, "this release has no file for this computer"))?;
    file.flush().map_err(|error| write_failure(name, &error))?;
    Ok(Downloaded {
        size,
        sha256: hasher.finalize().into(),
    })
}

/// Writing the download failed (a full disk among others).
pub(crate) fn write_failure(name: &str, error: &std::io::Error) -> Failure {
    if super::download_dir::disk_full(error) {
        super::download_dir::no_space(name)
    } else {
        Failure::new(
            DOWNLOAD_FAILED,
            format!("NeuroWatch could not save the download of {name}: {error}"),
        )
    }
}

/// Checks a release's `SHA256SUMS` against its Sigstore bundle; the names and
/// digests it lists. The recorder uses [`Sigstore`]; tests stand in for it
/// where a release they make up cannot be signed.
pub(crate) trait SumsCheck: Send + Sync {
    fn verify(
        &self,
        sums: &[u8],
        bundle: &[u8],
        identity: &ReleaseIdentity,
    ) -> Result<Vec<(String, [u8; 32])>, VerifyError>;
}

/// [`nw_release_verify::verify_sums`] with the trust root built into
/// NeuroWatch.
pub(crate) struct Sigstore;

impl SumsCheck for Sigstore {
    fn verify(
        &self,
        sums: &[u8],
        bundle: &[u8],
        identity: &ReleaseIdentity,
    ) -> Result<Vec<(String, [u8; 32])>, VerifyError> {
        let root = TrustRoot::embedded()?;
        let signed = nw_release_verify::verify_sums(sums, bundle, identity, &root)?;
        Ok(signed
            .entries()
            .map(|(name, digest)| (name.to_owned(), *digest))
            .collect())
    }
}

pub(crate) fn verify_failure(name: &str, error: &VerifyError) -> Failure {
    match error {
        VerifyError::IdentityMismatch(why) => Failure::new(
            IDENTITY_MISMATCH,
            format!(
                "{name}'s release is signed, but not by its own release workflow ({why}); it was not installed"
            ),
        ),
        other => Failure::new(
            VERIFY_FAILED,
            format!("{name}'s release could not be verified ({other}); it was not installed"),
        ),
    }
}

/// A release, resolved: its file for this computer and that file's signed
/// digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Release {
    pub tag: String,
    /// The tag without its `v`.
    pub version: String,
    pub asset: String,
    pub url: String,
    pub digest: [u8; 32],
}

/// Download `tag`'s checksums and bundle, check the signature for
/// `repository`'s release workflow and that tag, and find `asset`'s digest.
pub(crate) async fn resolve(
    fetch: &Fetch<'_>,
    check: &dyn SumsCheck,
    repository: &str,
    tag: &str,
    asset: &str,
) -> Result<Release, Failure> {
    let name = fetch.name;
    let small = Fetch {
        limit: SMALL_LIMIT,
        job: fetch.job,
        ..*fetch
    };
    let endpoints = fetch.endpoints;
    let sums = fetch_small(&small, &endpoints.file_url(repository, tag, SUMS))
        .await?
        .ok_or_else(|| {
            Failure::new(
                VERIFY_FAILED,
                format!("{name} {tag} publishes no checksums; it was not installed"),
            )
        })?;
    let bundle = fetch_small(&small, &endpoints.file_url(repository, tag, BUNDLE))
        .await?
        .ok_or_else(|| {
            Failure::new(
                VERIFY_FAILED,
                format!("{name} {tag} is not signed; it was not installed"),
            )
        })?;
    let identity = ReleaseIdentity::new(repository, DEFAULT_WORKFLOW, tag)
        .map_err(|error| verify_failure(name, &error))?;
    let listed = check
        .verify(&sums, &bundle, &identity)
        .map_err(|error| verify_failure(name, &error))?;
    let digest = listed
        .iter()
        .find(|(listed, _)| listed == asset)
        .map(|(_, digest)| *digest)
        .ok_or_else(|| {
            Failure::new(
                VERIFY_FAILED,
                format!("{name} {tag} lists no {asset} among its signed checksums"),
            )
        })?;
    Ok(Release {
        tag: tag.to_owned(),
        version: tag.trim_start_matches('v').to_owned(),
        asset: asset.to_owned(),
        url: endpoints.file_url(repository, tag, asset),
        digest,
    })
}

#[cfg(test)]
#[path = "release_tests.rs"]
mod tests;
