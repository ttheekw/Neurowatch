//! Who must have signed: a GitHub repository's release workflow, run for a
//! stable release tag.

use crate::der::{self, oid, tag};
use crate::x509::Certificate;
use crate::VerifyError;

/// The OIDC issuer of GitHub Actions' workflow identities.
pub const GITHUB_ACTIONS_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// The release workflow, when none is named.
pub const DEFAULT_WORKFLOW: &str = ".github/workflows/release.yml";

/// The identity a release's signature must carry.
///
/// The signing certificate must name exactly
/// `https://github.com/{repository}/{workflow}@refs/tags/{tag}`, the GitHub
/// Actions issuer, and `https://github.com/{repository}` as its source
/// repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseIdentity {
    repository: String,
    workflow: String,
    tag: String,
}

fn invalid(message: String) -> VerifyError {
    VerifyError::InvalidIdentity(message)
}

fn name_chars(text: &str, extra: &[char]) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
}

/// `owner/name` as GitHub allows them.
fn valid_repository(repository: &str) -> bool {
    let Some((owner, name)) = repository.split_once('/') else {
        return false;
    };
    owner.len() <= 39
        && name_chars(owner, &['-'])
        && !owner.starts_with('-')
        && name.len() <= 100
        && name_chars(name, &['-', '_', '.'])
        && name != "."
        && name != ".."
}

/// `.github/workflows/<file>.yml` (or `.yaml`); workflows are never in
/// subdirectories.
fn valid_workflow(workflow: &str) -> bool {
    let Some(file) = workflow.strip_prefix(".github/workflows/") else {
        return false;
    };
    let stem = file
        .strip_suffix(".yml")
        .or_else(|| file.strip_suffix(".yaml"));
    stem.is_some_and(|stem| name_chars(stem, &['-', '_', '.']))
}

/// `vMAJOR.MINOR.PATCH`, ASCII digits only: no prereleases, no build data.
fn valid_tag(tag: &str) -> bool {
    let Some(version) = tag.strip_prefix('v') else {
        return false;
    };
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

impl ReleaseIdentity {
    /// A release identity, checked for form: `repository` is `owner/name`,
    /// `workflow` a file under `.github/workflows/`, and `tag` a stable
    /// release tag such as `v1.2.3`.
    pub fn new(repository: &str, workflow: &str, tag: &str) -> Result<Self, VerifyError> {
        if !valid_repository(repository) {
            return Err(invalid(format!(
                "{repository:?} is not a GitHub repository (owner/name)"
            )));
        }
        if !valid_workflow(workflow) {
            return Err(invalid(format!(
                "{workflow:?} is not a workflow file under .github/workflows/"
            )));
        }
        if !valid_tag(tag) {
            return Err(invalid(format!(
                "{tag:?} is not a release tag such as v1.2.3"
            )));
        }
        Ok(Self {
            repository: repository.to_owned(),
            workflow: workflow.to_owned(),
            tag: tag.to_owned(),
        })
    }

    /// The identity of `repository`'s default release workflow
    /// ([`DEFAULT_WORKFLOW`]) for `tag`.
    pub fn release(repository: &str, tag: &str) -> Result<Self, VerifyError> {
        Self::new(repository, DEFAULT_WORKFLOW, tag)
    }

    pub fn repository(&self) -> &str {
        &self.repository
    }

    pub fn workflow(&self) -> &str {
        &self.workflow
    }

    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// The certificate's expected subject alternative name.
    pub fn subject(&self) -> String {
        format!(
            "https://github.com/{}/{}@refs/tags/{}",
            self.repository, self.workflow, self.tag
        )
    }

    fn source_repository(&self) -> String {
        format!("https://github.com/{}", self.repository)
    }

    /// Checks the signing certificate's identity.
    pub(crate) fn check(&self, cert: &Certificate<'_>) -> Result<(), VerifyError> {
        let mismatch = VerifyError::IdentityMismatch;
        let unreadable = |what: &str| VerifyError::Certificate(format!("unreadable {what}"));

        let names = cert
            .subject_alt_names()
            .map_err(|_| unreadable("subject alternative name"))?;
        let expected = self.subject();
        match names.as_slice() {
            // A uniformResourceIdentifier, [6] IMPLICIT IA5String.
            [(kind, uri)] if *kind == tag::context_primitive(6) => {
                if *uri != expected.as_bytes() {
                    return Err(mismatch(format!(
                        "signed by {}, not {expected}",
                        String::from_utf8_lossy(uri)
                    )));
                }
            }
            _ => {
                return Err(mismatch(
                    "the certificate does not name exactly one workflow".into(),
                ))
            }
        }

        // The issuer: the current extension holds a UTF8String, the
        // deprecated one the raw text. Each one present must match.
        let v2 = cert
            .extension(oid::FULCIO_ISSUER_V2)
            .map(|ext| utf8_string(ext.value))
            .transpose()
            .map_err(|_| unreadable("issuer"))?;
        let v1 = cert.extension(oid::FULCIO_ISSUER_V1).map(|ext| ext.value);
        if v2.is_none() && v1.is_none() {
            return Err(mismatch("the certificate names no issuer".into()));
        }
        for issuer in v2.into_iter().chain(v1) {
            if issuer != GITHUB_ACTIONS_ISSUER.as_bytes() {
                return Err(mismatch(format!(
                    "issued for {}, not {GITHUB_ACTIONS_ISSUER}",
                    String::from_utf8_lossy(issuer)
                )));
            }
        }

        let source = cert
            .extension(oid::FULCIO_SOURCE_REPOSITORY_URI)
            .ok_or_else(|| mismatch("the certificate names no source repository".into()))
            .and_then(|ext| utf8_string(ext.value).map_err(|_| unreadable("source repository")))?;
        if source != self.source_repository().as_bytes() {
            return Err(mismatch(format!(
                "built from {}, not {}",
                String::from_utf8_lossy(source),
                self.source_repository()
            )));
        }

        if let Some(ext) = cert.extension(oid::FULCIO_SOURCE_REPOSITORY_REF) {
            let reference = utf8_string(ext.value).map_err(|_| unreadable("source reference"))?;
            let expected = format!("refs/tags/{}", self.tag);
            if reference != expected.as_bytes() {
                return Err(mismatch(format!(
                    "built from {}, not {expected}",
                    String::from_utf8_lossy(reference)
                )));
            }
        }
        Ok(())
    }
}

fn utf8_string(value: &[u8]) -> Result<&[u8], der::DerError> {
    der::single(value, tag::UTF8_STRING).map(|tlv| tlv.value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_release_identities() {
        let id = ReleaseIdentity::release("ttheekw/Neurowatch-Motion", "v0.3.2").unwrap();
        assert_eq!(
            id.subject(),
            "https://github.com/ttheekw/Neurowatch-Motion/.github/workflows/release.yml@refs/tags/v0.3.2"
        );
        assert_eq!(id.repository(), "ttheekw/Neurowatch-Motion");
        assert_eq!(id.workflow(), DEFAULT_WORKFLOW);
        assert_eq!(id.tag(), "v0.3.2");
        ReleaseIdentity::new("a/b.c_d-e", ".github/workflows/publish.yaml", "v10.20.30").unwrap();
    }

    #[test]
    fn refuses_other_refs_and_malformed_input() {
        let wf = DEFAULT_WORKFLOW;
        let repo = "ttheekw/Neurowatch-Motion";
        for tag in [
            "main",
            "refs/heads/main",
            "refs/tags/v0.3.2",
            "v0.3.2-rc.1",
            "v0.3.2+build",
            "v0.3",
            "v0.3.2.1",
            "0.3.2",
            "v0..2",
            "v٣.1.2",
            "",
        ] {
            assert!(
                matches!(
                    ReleaseIdentity::new(repo, wf, tag),
                    Err(VerifyError::InvalidIdentity(_))
                ),
                "{tag}"
            );
        }
        for repository in [
            "", "owner", "owner/", "/name", "a/b/c", "a/..", "-a/b", "a b/c", "a/b@c",
        ] {
            assert!(
                ReleaseIdentity::new(repository, wf, "v1.0.0").is_err(),
                "{repository}"
            );
        }
        for workflow in [
            "release.yml",
            ".github/workflows/",
            ".github/workflows/.yml",
            ".github/workflows/a/b.yml",
            ".github/workflows/release.yml@refs/heads/main",
            ".github/workflows/release.json",
            ".github/workflows/../x.yml",
        ] {
            assert!(
                ReleaseIdentity::new(repo, workflow, "v1.0.0").is_err(),
                "{workflow}"
            );
        }
    }
}
