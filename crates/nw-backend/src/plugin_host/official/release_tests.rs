//! The release steps against a server on this computer (`test_server`):
//! which tag is the latest, the redirects followed, the limits, and the
//! published Motion and Detect checksums and signatures (the files of
//! `nw-release-verify`'s tests), checked as the recorder checks them.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)] // test code
use super::*;
use crate::plugin_host::official::jobs::{Jobs, Progress};
use crate::plugin_host::official::test_server::{closed_base, Answer, Body, TestServer};
use crate::plugin_host::provenance::OfficialPlugin;
use std::path::PathBuf;
use std::sync::Arc;

const MOTION: &str = "ttheekw/Neurowatch-Motion";
const DETECT: &str = "ttheekw/Neurowatch-Detector";
const NAME: &str = "NeuroWatch Motion";
const ASSET: &str = "nw-motion-linux-x86_64.tar.gz";
/// `ASSET`'s digest in Motion v0.3.2's signed `SHA256SUMS`.
const ASSET_DIGEST: &str = "d616a782001f4db8be248443dc37469ca9ec5c92322671379f45bdb425c6bc00";

/// A published release's file, as `nw-release-verify`'s tests keep it.
fn fixture(dir: &str, file: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../nw-release-verify/tests/fixtures")
        .join(dir)
        .join(file);
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn unhex(text: &str) -> [u8; 32] {
    let bytes: Vec<u8> = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect();
    bytes.try_into().unwrap()
}

/// `path` as `get` would fetch it: the bytes, `None` for a 404.
async fn fetch_all(
    endpoints: &Endpoints,
    url: &str,
    limit: u64,
) -> Result<Option<Vec<u8>>, Failure> {
    let client = client(endpoints, NAME).await.unwrap();
    let fetch = Fetch {
        client: &client,
        endpoints,
        name: NAME,
        limit,
        job: None,
    };
    let mut bytes = Vec::new();
    let got = get(&fetch, url, &mut |_| Ok(()), &mut |piece| {
        bytes.extend_from_slice(piece);
        Ok(())
    })
    .await?;
    Ok(got.map(|_| bytes))
}

/// A release's `SHA256SUMS` and bundle served for `repository` at `tag`.
fn publish(
    server: &TestServer,
    repository: &str,
    tag: &str,
    sums: Vec<u8>,
    bundle: Option<Vec<u8>>,
) {
    let at = |file: &str| format!("/{repository}/releases/download/{tag}/{file}");
    server.answer(&at(SUMS), Answer::ok(sums));
    match bundle {
        Some(bundle) => server.answer(&at(BUNDLE), Answer::ok(bundle)),
        None => server.forget(&at(BUNDLE)),
    }
}

async fn resolve_here(
    server: &TestServer,
    repository: &str,
    tag: &str,
    asset: &str,
) -> Result<Release, Failure> {
    let endpoints = Endpoints::local(server.base());
    let client = client(&endpoints, NAME).await.unwrap();
    let fetch = Fetch {
        client: &client,
        endpoints: &endpoints,
        name: NAME,
        limit: ASSET_LIMIT,
        job: None,
    };
    resolve(&fetch, &Sigstore, repository, tag, asset).await
}

#[test]
fn release_tags_are_plain_versions() {
    for tag in ["v0.3.2", "v10.0.123", "v0.0.0"] {
        assert!(release_tag(tag), "{tag}");
    }
    for tag in [
        "0.3.2",
        "v0.3",
        "v0.3.2.1",
        "v0.4.0-rc1",
        "v0.3.2+build",
        "v.3.2",
        "v0..2",
        "V0.3.2",
        "v1234567890.0.0",
        "v0.3.2/",
        "",
    ] {
        assert!(!release_tag(tag), "{tag}");
    }
}

#[test]
fn only_the_repositorys_own_release_is_the_latest() {
    let base = "https://github.com";
    let tag = |path: &str| parse_latest(path, base, MOTION);
    assert_eq!(
        tag("https://github.com/ttheekw/Neurowatch-Motion/releases/tag/v0.3.2").unwrap(),
        "v0.3.2"
    );
    for refused in [
        // Another host.
        "https://evil.example/ttheekw/Neurowatch-Motion/releases/tag/v0.3.2",
        "https://github.com.evil.example/ttheekw/Neurowatch-Motion/releases/tag/v0.3.2",
        "http://github.com/ttheekw/Neurowatch-Motion/releases/tag/v0.3.2",
        // Another repository.
        "https://github.com/ttheekw/Neurowatch-Detector/releases/tag/v0.3.2",
        "https://github.com/ttheekw/Neurowatch-Motion-x/releases/tag/v0.3.2",
        "https://github.com/someone/Neurowatch-Motion/releases/tag/v0.3.2",
        // A pre-release, or not a version.
        "https://github.com/ttheekw/Neurowatch-Motion/releases/tag/v0.4.0-rc1",
        "https://github.com/ttheekw/Neurowatch-Motion/releases/tag/v1.2",
        "https://github.com/ttheekw/Neurowatch-Motion/releases/tag/latest",
        // Back to itself, or anything after the tag.
        "https://github.com/ttheekw/Neurowatch-Motion/releases/latest",
        "https://github.com/ttheekw/Neurowatch-Motion/releases",
        "https://github.com/ttheekw/Neurowatch-Motion/releases/tag/v0.3.2/",
        "https://github.com/ttheekw/Neurowatch-Motion/releases/tag/v0.3.2?x=1",
        "https://github.com/ttheekw/Neurowatch-Motion/releases/tag/v0.3.2/../../tag/v9.9.9",
        "/ttheekw/Neurowatch-Motion/releases/tag/v0.3.2",
        "",
    ] {
        assert!(tag(refused).is_err(), "{refused}");
    }
}

#[test]
fn redirects_stay_on_githubs_own_hosts() {
    let github = Endpoints::github();
    let from = Url::parse(
        "https://github.com/ttheekw/Neurowatch-Motion/releases/download/v0.3.2/a.tar.gz",
    )
    .unwrap();
    for allowed in [
        "https://objects.githubusercontent.com/github-production-release-asset/1?sig=x",
        "https://release-assets.githubusercontent.com/github-production-release-asset/1",
        "https://github.com:443/ttheekw/Neurowatch-Motion/a",
    ] {
        let next = next_hop(&from, allowed, &github).unwrap();
        assert_eq!(next.scheme(), "https", "{allowed}");
    }
    // A path on the same host is followed there.
    let next = next_hop(&from, "/ttheekw/Neurowatch-Motion/b", &github).unwrap();
    assert_eq!(next.host_str(), Some("github.com"));
    for refused in [
        "http://objects.githubusercontent.com/a",
        "https://evil.example/a",
        "https://objects.githubusercontent.com.evil.example/a",
        "https://githubusercontent.com/a",
        "https://objects.githubusercontent.com:8443/a",
        "https://user:secret@objects.githubusercontent.com/a",
        "https://user@github.com/a",
        "//evil.example/a",
        "file:///etc/passwd",
        "ftp://github.com/a",
    ] {
        assert!(next_hop(&from, refused, &github).is_err(), "{refused}");
    }
    // A test server's endpoints allow plain HTTP to 127.0.0.1 only.
    let local = Endpoints::local("http://127.0.0.1:9/");
    let from = Url::parse("http://127.0.0.1:9/a").unwrap();
    assert!(next_hop(&from, "/b", &local).is_ok());
    assert!(next_hop(&from, "http://localhost:9/b", &local).is_err());
    assert!(next_hop(&from, "https://github.com/b", &local).is_err());
    assert_eq!(
        local.file_url(MOTION, "v0.3.2", SUMS),
        format!("http://127.0.0.1:9/{MOTION}/releases/download/v0.3.2/SHA256SUMS")
    );
    assert_eq!(
        Endpoints::github().file_url(MOTION, "v0.3.2", ASSET),
        format!("https://github.com/{MOTION}/releases/download/v0.3.2/{ASSET}")
    );
}

#[test]
fn githubs_endpoints_are_secure_with_the_usual_limits() {
    let github = Endpoints::github();
    assert_eq!(
        github.timing,
        NetTiming {
            connect: Duration::from_secs(15),
            stall: Duration::from_secs(60),
            file: Duration::from_secs(600),
        }
    );
    assert_eq!(USER_AGENT, "NeuroWatch-PluginInstall");
    assert_eq!((SMALL_LIMIT, ASSET_LIMIT), (64 * 1024, 128 * 1024 * 1024));
    let plain = Url::parse("http://github.com/a").unwrap();
    assert!(allowed(&plain, &github).is_err());
}

#[tokio::test]
async fn the_latest_release_is_read_from_its_redirect_alone() {
    let server = TestServer::start().await;
    let endpoints = Endpoints::local(server.base());
    let client = client(&endpoints, NAME).await.unwrap();
    let latest = format!("/{MOTION}/releases/latest");
    let tag_page = format!("/{MOTION}/releases/tag/v0.3.2");
    server.answer(&latest, Answer::redirect(302, &server.url(&tag_page)));
    server.answer(&tag_page, Answer::ok("a release page"));

    assert_eq!(
        latest_tag(&client, &endpoints, MOTION, NAME).await.unwrap(),
        "v0.3.2"
    );
    // One HEAD, the redirect not followed.
    assert_eq!(server.requests(), vec![("HEAD".to_owned(), latest.clone())]);

    // Another repository's release, a pre-release, no address: refused.
    for location in [
        server.url(&format!("/{DETECT}/releases/tag/v0.3.2")),
        server.url(&format!("/{MOTION}/releases/tag/v0.4.0-rc1")),
        "https://github.com/ttheekw/Neurowatch-Motion/releases/tag/v0.3.2".to_owned(),
    ] {
        server.answer(&latest, Answer::redirect(302, &location));
        let failure = latest_tag(&client, &endpoints, MOTION, NAME)
            .await
            .unwrap_err();
        assert_eq!(failure.code, DOWNLOAD_FAILED, "{location}");
    }
    server.answer(
        &latest,
        Answer {
            status: 302,
            headers: Vec::new(),
            body: Body::Bytes(Vec::new()),
        },
    );
    let failure = latest_tag(&client, &endpoints, MOTION, NAME)
        .await
        .unwrap_err();
    assert!(
        failure.message.contains("did not say"),
        "{}",
        failure.message
    );

    // A page instead of a redirect.
    server.answer(&latest, Answer::ok("no redirect"));
    let failure = latest_tag(&client, &endpoints, MOTION, NAME)
        .await
        .unwrap_err();
    assert_eq!(failure.code, DOWNLOAD_FAILED);
    assert!(failure.message.contains("200"), "{}", failure.message);

    // Nothing published.
    server.forget(&latest);
    let failure = latest_tag(&client, &endpoints, MOTION, NAME)
        .await
        .unwrap_err();
    assert_eq!(failure.code, DOWNLOAD_FAILED);
    assert!(
        failure.message.contains("no release"),
        "{}",
        failure.message
    );
    assert!(server
        .requests()
        .iter()
        .all(|(method, path)| method == "HEAD" && *path == latest));
}

#[tokio::test]
async fn without_a_connection_it_says_offline_and_names_the_proxy() {
    let endpoints = Endpoints::local(&closed_base().await);
    let client = client(&endpoints, NAME).await.unwrap();
    let failure = latest_tag(&client, &endpoints, MOTION, NAME)
        .await
        .unwrap_err();
    assert_eq!(failure.code, OFFLINE);
    assert!(
        failure.message.contains("HTTPS_PROXY"),
        "{}",
        failure.message
    );
    assert!(failure.message.contains(NAME), "{}", failure.message);
    let url = endpoints.file_url(MOTION, "v0.3.2", SUMS);
    assert_eq!(
        fetch_all(&endpoints, &url, SMALL_LIMIT)
            .await
            .unwrap_err()
            .code,
        OFFLINE
    );
}

#[tokio::test]
async fn a_download_follows_at_most_five_redirects_and_no_circle() {
    let server = TestServer::start().await;
    let endpoints = Endpoints::local(server.base());
    server.answer("/file", Answer::ok("the file"));

    // Five redirects, relative and absolute: followed.
    for hop in 0..5 {
        let next = if hop == 4 {
            "/file".to_owned()
        } else {
            format!("/five/{}", hop + 1)
        };
        let next = if hop % 2 == 0 {
            server.url(&next)
        } else {
            next
        };
        server.answer(&format!("/five/{hop}"), Answer::redirect(302, &next));
    }
    let got = fetch_all(&endpoints, &server.url("/five/0"), 100)
        .await
        .unwrap();
    assert_eq!(got.as_deref(), Some(&b"the file"[..]));

    // Six: refused before the sixth is followed.
    for hop in 0..6 {
        let next = if hop == 5 {
            "/file".to_owned()
        } else {
            format!("/six/{}", hop + 1)
        };
        server.answer(&format!("/six/{hop}"), Answer::redirect(307, &next));
    }
    server.clear_requests();
    let failure = fetch_all(&endpoints, &server.url("/six/0"), 100)
        .await
        .unwrap_err();
    assert_eq!(failure.code, DOWNLOAD_FAILED);
    assert!(failure.message.contains("too many"), "{}", failure.message);
    assert!(!server.requests().iter().any(|(_, path)| path == "/file"));

    // Round in a circle.
    server.answer("/a", Answer::redirect(302, "/b"));
    server.answer("/b", Answer::redirect(301, "/a"));
    let failure = fetch_all(&endpoints, &server.url("/a"), 100)
        .await
        .unwrap_err();
    assert!(failure.message.contains("circle"), "{}", failure.message);

    // Away from the allowed hosts: refused without being asked.
    server.answer("/away", Answer::redirect(302, "https://evil.example/file"));
    let failure = fetch_all(&endpoints, &server.url("/away"), 100)
        .await
        .unwrap_err();
    assert_eq!(failure.code, DOWNLOAD_FAILED);
    assert!(
        failure.message.contains("outside GitHub"),
        "{}",
        failure.message
    );
    server.answer("/local", Answer::redirect(302, "http://localhost/file"));
    assert!(fetch_all(&endpoints, &server.url("/local"), 100)
        .await
        .is_err());

    // Not there; an error.
    assert_eq!(
        fetch_all(&endpoints, &server.url("/none"), 100)
            .await
            .unwrap(),
        None
    );
    server.answer(
        "/broken",
        Answer {
            status: 500,
            headers: Vec::new(),
            body: Body::Bytes(Vec::new()),
        },
    );
    let failure = fetch_all(&endpoints, &server.url("/broken"), 100)
        .await
        .unwrap_err();
    assert_eq!(failure.code, DOWNLOAD_FAILED);
    // A first address off the allowed hosts is never asked for.
    let failure = fetch_all(&endpoints, "https://evil.example/file", 100)
        .await
        .unwrap_err();
    assert_eq!(failure.code, DOWNLOAD_FAILED);
}

#[tokio::test]
async fn files_over_the_limit_are_refused_announced_or_not() {
    let server = TestServer::start().await;
    let endpoints = Endpoints::local(server.base());
    server.answer("/fits", Answer::ok(vec![7u8; 50]));
    server.answer("/big", Answer::ok(vec![7u8; 51]));
    server.answer(
        "/chunked",
        Answer::body(Body::Chunked(vec![vec![1u8; 30], vec![2u8; 30]])),
    );
    server.answer(
        "/chunked-fits",
        Answer::body(Body::Chunked(vec![vec![1u8; 25], vec![2u8; 25]])),
    );

    assert_eq!(
        fetch_all(&endpoints, &server.url("/fits"), 50)
            .await
            .unwrap()
            .unwrap()
            .len(),
        50
    );
    let failure = fetch_all(&endpoints, &server.url("/big"), 50)
        .await
        .unwrap_err();
    assert_eq!(failure.code, TOO_LARGE);
    assert!(failure.message.contains(NAME), "{}", failure.message);
    let failure = fetch_all(&endpoints, &server.url("/chunked"), 50)
        .await
        .unwrap_err();
    assert_eq!(failure.code, TOO_LARGE);
    let fits = fetch_all(&endpoints, &server.url("/chunked-fits"), 50)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fits.len(), 50);
}

#[tokio::test]
async fn a_download_that_stalls_or_ends_early_fails() {
    let server = TestServer::start().await;
    let endpoints = Endpoints::local(server.base());
    server.answer(
        "/stall",
        Answer::body(Body::Stall {
            first: vec![1u8; 10],
            length: 100,
        }),
    );
    server.answer(
        "/short",
        Answer::body(Body::Short {
            first: vec![1u8; 10],
            length: 100,
        }),
    );
    let started = std::time::Instant::now();
    let failure = fetch_all(&endpoints, &server.url("/stall"), 1000)
        .await
        .unwrap_err();
    assert_eq!(failure.code, DOWNLOAD_FAILED);
    assert!(
        failure.message.contains("stopped arriving"),
        "{}",
        failure.message
    );
    // The stall limit (here 0.6 s), not the server's 30 s.
    assert!(started.elapsed() < Duration::from_secs(10));
    let failure = fetch_all(&endpoints, &server.url("/short"), 1000)
        .await
        .unwrap_err();
    assert_eq!(failure.code, DOWNLOAD_FAILED);
}

#[tokio::test]
async fn a_download_reports_its_bytes_and_stops_when_cancelled() {
    let server = TestServer::start().await;
    let endpoints = Endpoints::local(server.base());
    let client = client(&endpoints, NAME).await.unwrap();
    server.answer(
        "/slow",
        Answer::body(Body::Slow {
            pieces: vec![vec![1u8; 1000], vec![2u8; 1000], vec![3u8; 1000]],
            pause: Duration::from_millis(50),
        }),
    );
    let jobs = Arc::new(Jobs::default());
    let job = jobs.begin(OfficialPlugin::Motion, "install").unwrap();
    let fetch = Fetch {
        client: &client,
        endpoints: &endpoints,
        name: NAME,
        limit: 10_000,
        job: Some(&job),
    };
    let mut announced = None;
    let got = get(
        &fetch,
        &server.url("/slow"),
        &mut |length| {
            announced = Some(length);
            Ok(())
        },
        &mut |_| Ok(()),
    )
    .await
    .unwrap();
    assert_eq!(got, Some(3000));
    assert_eq!(announced, Some(Some(3000)));
    assert_eq!(
        jobs.get(job.id()).unwrap().progress,
        Some(Progress {
            done: 3000,
            total: Some(3000)
        })
    );

    // Cancelled once the first piece arrived: no more is read.
    let mut pieces = 0;
    let failure = get(&fetch, &server.url("/slow"), &mut |_| Ok(()), &mut |_| {
        pieces += 1;
        jobs.cancel(job.id());
        Ok(())
    })
    .await
    .unwrap_err();
    assert_eq!(failure.code, crate::plugin_host::official::CANCELLED);
    assert_eq!(pieces, 1);
    job.finish(Err(failure));
}

#[tokio::test]
async fn a_release_file_is_hashed_as_it_arrives() {
    let server = TestServer::start().await;
    let endpoints = Endpoints::local(server.base());
    let client = client(&endpoints, NAME).await.unwrap();
    let fetch = Fetch {
        client: &client,
        endpoints: &endpoints,
        name: NAME,
        limit: ASSET_LIMIT,
        job: None,
    };
    let content: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
    server.answer("/asset", Answer::redirect(302, "/stored/asset"));
    server.answer("/stored/asset", Answer::ok(content.clone()));
    let dir = std::env::temp_dir().join(format!("nw-rel-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();

    let path = dir.join("asset");
    let mut file = std::fs::File::create(&path).unwrap();
    let downloaded = download(&fetch, &server.url("/asset"), &mut file, &mut |length| {
        assert_eq!(length, Some(200_000));
        Ok(())
    })
    .await
    .unwrap();
    drop(file);
    assert_eq!(downloaded.size, 200_000);
    assert_eq!(
        downloaded.sha256,
        <[u8; 32]>::from(Sha256::digest(&content))
    );
    assert_eq!(std::fs::read(&path).unwrap(), content);

    // Refused by its announced size (not enough space): nothing written.
    let refused = dir.join("refused");
    let mut file = std::fs::File::create(&refused).unwrap();
    let failure = download(&fetch, &server.url("/asset"), &mut file, &mut |_| {
        Err(Failure::new("disk_full", "no room"))
    })
    .await
    .unwrap_err();
    drop(file);
    assert_eq!(failure.code, "disk_full");
    assert_eq!(std::fs::metadata(&refused).unwrap().len(), 0);

    // Not published for this computer.
    let mut file = std::fs::File::create(dir.join("none")).unwrap();
    let failure = download(&fetch, &server.url("/none"), &mut file, &mut |_| Ok(()))
        .await
        .unwrap_err();
    assert_eq!(failure.code, DOWNLOAD_FAILED);
    assert!(
        failure.message.contains("no file for this computer"),
        "{}",
        failure.message
    );
    drop(file);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_published_release_is_verified_with_its_signature() {
    let server = TestServer::start().await;
    publish(
        &server,
        MOTION,
        "v0.3.2",
        fixture("motion-v0.3.2", SUMS),
        Some(fixture("motion-v0.3.2", BUNDLE)),
    );
    let release = resolve_here(&server, MOTION, "v0.3.2", ASSET)
        .await
        .unwrap();
    assert_eq!(
        release,
        Release {
            tag: "v0.3.2".into(),
            version: "0.3.2".into(),
            asset: ASSET.into(),
            url: server.url(&format!("/{MOTION}/releases/download/v0.3.2/{ASSET}")),
            digest: unhex(ASSET_DIGEST),
        }
    );
    // Only the two small files were asked for; never the release file.
    let asked: Vec<String> = server
        .requests()
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    assert_eq!(
        asked,
        vec![
            format!("/{MOTION}/releases/download/v0.3.2/{SUMS}"),
            format!("/{MOTION}/releases/download/v0.3.2/{BUNDLE}"),
        ]
    );

    // A file the release does not list.
    let failure = resolve_here(&server, MOTION, "v0.3.2", "nw-motion-freebsd-x86_64.tar.gz")
        .await
        .unwrap_err();
    assert_eq!(failure.code, VERIFY_FAILED);
    assert!(failure.message.contains("lists no"), "{}", failure.message);
}

#[tokio::test]
async fn a_changed_or_unsigned_release_is_refused() {
    let server = TestServer::start().await;
    // One digest changed.
    let mut sums = fixture("motion-v0.3.2", SUMS);
    let at = sums.iter().position(|byte| *byte == b'd').unwrap();
    sums[at] = b'e';
    publish(
        &server,
        MOTION,
        "v0.3.2",
        sums,
        Some(fixture("motion-v0.3.2", BUNDLE)),
    );
    let failure = resolve_here(&server, MOTION, "v0.3.2", ASSET)
        .await
        .unwrap_err();
    assert_eq!(failure.code, VERIFY_FAILED, "{}", failure.message);

    // Released before releases were signed: no bundle.
    publish(
        &server,
        MOTION,
        "v0.2.1",
        fixture("motion-v0.2.1", SUMS),
        None,
    );
    let failure = resolve_here(&server, MOTION, "v0.2.1", ASSET)
        .await
        .unwrap_err();
    assert_eq!(failure.code, VERIFY_FAILED);
    assert!(
        failure.message.contains("not signed"),
        "{}",
        failure.message
    );

    // No checksums at all.
    let failure = resolve_here(&server, MOTION, "v9.9.9", ASSET)
        .await
        .unwrap_err();
    assert_eq!(failure.code, VERIFY_FAILED);
    assert!(
        failure.message.contains("no checksums"),
        "{}",
        failure.message
    );

    // Checksums larger than accepted.
    publish(
        &server,
        MOTION,
        "v9.9.8",
        vec![b'a'; 70 * 1024],
        Some(Vec::new()),
    );
    let failure = resolve_here(&server, MOTION, "v9.9.8", ASSET)
        .await
        .unwrap_err();
    assert_eq!(failure.code, TOO_LARGE);
}

#[tokio::test]
async fn a_release_signed_for_another_tag_or_repository_is_refused() {
    let server = TestServer::start().await;
    // v0.3.1's signed files, offered as v0.3.2.
    publish(
        &server,
        MOTION,
        "v0.3.2",
        fixture("motion-v0.3.1", SUMS),
        Some(fixture("motion-v0.3.1", BUNDLE)),
    );
    let failure = resolve_here(&server, MOTION, "v0.3.2", ASSET)
        .await
        .unwrap_err();
    assert_eq!(failure.code, IDENTITY_MISMATCH, "{}", failure.message);
    assert!(
        failure.message.contains("not by its own release workflow"),
        "{}",
        failure.message
    );

    // Motion's signed files, offered as Detect's.
    publish(
        &server,
        DETECT,
        "v0.3.2",
        fixture("motion-v0.3.2", SUMS),
        Some(fixture("motion-v0.3.2", BUNDLE)),
    );
    let failure = resolve_here(&server, DETECT, "v0.3.2", ASSET)
        .await
        .unwrap_err();
    assert_eq!(failure.code, IDENTITY_MISMATCH, "{}", failure.message);

    // Detect's own release verifies as Detect's.
    publish(
        &server,
        DETECT,
        "v0.2.2",
        fixture("detect-v0.2.2", SUMS),
        Some(fixture("detect-v0.2.2", BUNDLE)),
    );
    let release = resolve_here(&server, DETECT, "v0.2.2", "nw-detect-linux-x86_64.tar.gz")
        .await
        .unwrap();
    assert_eq!(release.version, "0.2.2");
}
