//! `nw-release-verify`: checks offline that a release's `SHA256SUMS` was signed
//! by a repository's release workflow for a tag. Prints `OK` and exits 0, or
//! prints the reason and exits 1.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nw_release_verify::{
    verify_sums, ReleaseIdentity, TrustRoot, BUNDLE_LIMIT, DEFAULT_WORKFLOW, SUMS_LIMIT,
};

const USAGE: &str = "\
usage: nw-release-verify --repository OWNER/NAME --tag vX.Y.Z [--workflow PATH] SHA256SUMS SHA256SUMS.sigstore.json

Checks, offline, that SHA256SUMS was signed by the repository's release
workflow (default .github/workflows/release.yml) for the tag, using the
Sigstore bundle published beside it and the pinned Sigstore trust root.";

struct Args {
    repository: String,
    workflow: String,
    tag: String,
    sums: PathBuf,
    bundle: PathBuf,
}

enum Command {
    Help,
    Verify(Args),
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
    let mut repository = None;
    let mut workflow = None;
    let mut tag = None;
    let mut files = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let slot = match arg.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--repository" => Some(&mut repository),
            "--workflow" => Some(&mut workflow),
            "--tag" => Some(&mut tag),
            "--" => {
                files.extend(args.by_ref().map(PathBuf::from));
                break;
            }
            option if option.starts_with('-') => {
                return Err(format!("unknown option {option}"));
            }
            _ => None,
        };
        let Some(slot) = slot else {
            files.push(PathBuf::from(arg));
            continue;
        };
        if slot.is_some() {
            return Err(format!("{arg} given twice"));
        }
        *slot = Some(args.next().ok_or_else(|| format!("{arg} needs a value"))?);
    }
    let (Some(repository), Some(tag)) = (repository, tag) else {
        return Err("--repository and --tag are required".into());
    };
    let [sums, bundle]: [PathBuf; 2] = files
        .try_into()
        .map_err(|_| "give the SHA256SUMS file and its Sigstore bundle".to_string())?;
    Ok(Command::Verify(Args {
        repository,
        workflow: workflow.unwrap_or_else(|| DEFAULT_WORKFLOW.to_string()),
        tag,
        sums,
        bundle,
    }))
}

/// Reads at most `limit + 1` bytes, so an oversized file is refused without
/// reading all of it.
fn read_limited(path: &Path, limit: usize) -> Result<Vec<u8>, String> {
    let file =
        std::fs::File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut data = Vec::new();
    file.take(u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1))
        .read_to_end(&mut data)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    Ok(data)
}

fn verify(args: &Args) -> Result<String, String> {
    let identity = ReleaseIdentity::new(&args.repository, &args.workflow, &args.tag)
        .map_err(|e| e.to_string())?;
    let sums = read_limited(&args.sums, SUMS_LIMIT)?;
    let bundle = read_limited(&args.bundle, BUNDLE_LIMIT)?;
    let root = TrustRoot::embedded().map_err(|e| e.to_string())?;
    let signed = verify_sums(&sums, &bundle, &identity, &root).map_err(|e| e.to_string())?;
    Ok(format!(
        "OK: {} lists {} files, signed by {} at {}",
        args.sums.display(),
        signed.entries().count(),
        identity.subject(),
        signed.signed_at_utc()
    ))
}

fn main() -> ExitCode {
    // `std::env::args` panics on an argument that is not Unicode; refuse it.
    let args: Result<Vec<String>, _> = std::env::args_os()
        .skip(1)
        .map(std::ffi::OsString::into_string)
        .collect();
    let Ok(args) = args else {
        eprintln!("nw-release-verify: arguments must be valid Unicode\n\n{USAGE}");
        return ExitCode::FAILURE;
    };
    match parse_args(args) {
        Ok(Command::Help) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(Command::Verify(args)) => match verify(&args) {
            Ok(message) => {
                println!("{message}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("nw-release-verify: {error}");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("nw-release-verify: {error}\n\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}
