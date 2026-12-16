#!/usr/bin/env bash
# Check the Unraid template folder (packaging/unraid/README.md) without Docker:
#   scripts/unraid_lint.sh [DIR]        lint DIR (default: packaging/unraid/ of this checkout)
#   scripts/unraid_lint.sh --self-test  also show that broken copies are refused
# DIR holds neurowatch.xml, ca_profile.xml and README.md. Checks: both XML files
# are well formed (xmllint); the template keeps the container's safety options
# (--user 99:100, --cap-drop ALL, no-new-privileges, 30 s stop), host
# networking, the headless image and the image's two volumes; its WebUI is
# NeuroWatch Cloud, its Description matches its Overview, its Category is the
# one NVR templates use; the README's `docker exec` lines use the template's
# name and user and its linking step uses the project README's words; links
# stay on the project's public addresses; the icon names a file in this
# repository; the template URL is the published copy in ttheekw/unraid-templates
# (neurowatch/neurowatch.xml) and the README says where the files are copied;
# the README's manual install downloads this repository's copy, which must
# exist; ca_profile.xml keeps its <CommunityApplications> root.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

lint() {
    local dir="$1" file
    for file in neurowatch.xml ca_profile.xml README.md; do
        [[ -f "$dir/$file" ]] || { echo "FAIL: $dir/$file is missing" >&2; return 1; }
    done
    xmllint --noout "$dir/neurowatch.xml" "$dir/ca_profile.xml" || { echo "FAIL: XML is not well formed" >&2; return 1; }
    python3 -I - "$dir" "$ROOT" <<'PY'
import re
import shlex
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

folder, root = Path(sys.argv[1]), Path(sys.argv[2])
problems: list[str] = []


def bad(text: str) -> None:
    problems.append(text)


template = ET.parse(folder / "neurowatch.xml").getroot()
profile = ET.parse(folder / "ca_profile.xml").getroot()
readme = (folder / "README.md").read_text(encoding="utf-8")


def text(tag: str) -> str:
    node = template.find(tag)
    return "" if node is None or node.text is None else node.text.strip()


# --- the template's shape -------------------------------------------------
if template.tag != "Container" or template.get("version") != "2":
    bad('the template root must be <Container version="2">')
for tag in ("Name", "Repository", "Registry", "Network", "Privileged", "Support",
            "Project", "Overview", "Description", "Category", "WebUI", "Icon",
            "TemplateURL", "ExtraParams", "Requires"):
    if not text(tag):
        bad(f"<{tag}> is missing or empty")
for tag in {child.tag for child in template}:
    if len(template.findall(tag)) > 1 and tag != "Config":
        bad(f"<{tag}> appears more than once")

name = text("Name")
if name != "NeuroWatch":
    bad(f"<Name> must be NeuroWatch (Unraid names the container after it; the README uses it), not {name!r}")
if text("Repository") != "ghcr.io/ttheekw/neurowatch:latest":
    bad("<Repository> must be the headless image ghcr.io/ttheekw/neurowatch:latest")
if text("Network") != "host":
    bad("<Network> must be host (ONVIF discovery and the camera event port)")
if text("Privileged") != "false":
    bad("<Privileged> must be false")
if text("WebUI") != "https://neurowatch.app":
    bad("<WebUI> must be https://neurowatch.app: the headless image has no web page; "
        "the recorder is watched and managed in NeuroWatch Cloud")
if text("Description") != text("Overview"):
    bad("<Description> must match <Overview> (older Community Applications views show Description)")
if not re.fullmatch(r"[A-Za-z]+:(?:[A-Za-z]+)?(?: [A-Za-z]+:(?:[A-Za-z]+)?)*", text("Category")):
    bad(f"<Category> is not in the 'Main: Main:Sub' form: {text('Category')!r}")
elif text("Category") != "HomeAutomation: MediaApp:Video":
    bad(f"<Category> must be 'HomeAutomation: MediaApp:Video' (as other NVR templates), not {text('Category')!r}")

# --- Extra Parameters: the container's safety options ---------------------
try:
    params = shlex.split(text("ExtraParams"))
except ValueError as exc:
    params = []
    bad(f"<ExtraParams> cannot be split: {exc}")


def option(flag: str) -> list[str]:
    """Values of `--flag VALUE` and `--flag=VALUE`."""
    values = []
    for index, word in enumerate(params):
        if word == flag and index + 1 < len(params):
            values.append(params[index + 1])
        elif word.startswith(flag + "="):
            values.append(word.split("=", 1)[1])
    return values


user = option("--user") or option("-u")
if user != ["99:100"]:
    bad(f"<ExtraParams> must run the container as --user 99:100 (nobody:users), not {user}")
if option("--cap-drop") != ["ALL"]:
    bad("<ExtraParams> must keep --cap-drop ALL")
if "no-new-privileges" not in option("--security-opt") and "no-new-privileges:true" not in option("--security-opt"):
    bad("<ExtraParams> must keep --security-opt no-new-privileges")
if option("--stop-timeout") != ["30"]:
    bad("<ExtraParams> must keep --stop-timeout 30 (time to finish recordings)")
for word in params:
    flag = word.split("=", 1)[0]
    if flag in ("--privileged", "--cap-add", "--net", "--network", "--pid", "--ipc", "--userns"):
        bad(f"<ExtraParams> must not contain {flag}")
    if flag in ("--device", "--group-add", "--gpus", "--runtime"):
        bad(f"<ExtraParams> must not contain {flag}: a GPU is the user's choice (README)")

# --- folders --------------------------------------------------------------
volumes = re.search(r'^VOLUME \[(.*)\]$', (root / "docker/Dockerfile").read_text(), re.MULTILINE)
image_volumes = re.findall(r'"([^"]+)"', volumes.group(1)) if volumes else []
if not image_volumes:
    bad("docker/Dockerfile has no VOLUME line")
configs = template.findall("Config")
paths = {}
for config in configs:
    kind = config.get("Type", "")
    label = config.get("Name") or "(no name)"
    if kind not in ("Path", "Port", "Variable", "Device", "Label"):
        bad(f"Config {label!r}: unknown Type {kind!r}")
    for attribute in ("Name", "Description", "Display", "Required", "Mask"):
        if not config.get(attribute):
            bad(f"Config {label!r}: {attribute} is empty")
    if config.get("Display") not in ("always", "always-hide", "advanced", "advanced-hide"):
        bad(f"Config {label!r}: Display {config.get('Display')!r}")
    if config.get("Required") not in ("true", "false") or config.get("Mask") not in ("true", "false"):
        bad(f"Config {label!r}: Required and Mask must be true or false")
    if kind == "Port":
        bad(f"Config {label!r}: no ports with host networking")
    if kind == "Device":
        bad(f"Config {label!r}: no Device fields (GPU options go in Extra Parameters, README)")
    if kind == "Path":
        target = config.get("Target", "")
        value = (config.text or "").strip()
        paths[target] = config
        if config.get("Required") != "true" or config.get("Mode") != "rw":
            bad(f"Config {label!r}: a folder must be Required and rw")
        if not value or value != config.get("Default"):
            bad(f"Config {label!r}: its value must equal its Default")
        if not value.startswith("/mnt/user/"):
            bad(f"Config {label!r}: default {value!r} is not under /mnt/user/")
        if value not in readme:
            bad(f"Config {label!r}: the README does not mention {value}")
if sorted(paths) != sorted(image_volumes):
    bad(f"the template's folders {sorted(paths)} are not the image's volumes {sorted(image_volumes)}")

# --- the README's commands ------------------------------------------------
execs = re.findall(r"docker exec [^\n`]+", readme)
if not execs:
    bad("the README has no docker exec command")
for line in execs:
    words = line.split()
    if "--user" not in words or words[words.index("--user") + 1 : words.index("--user") + 2] != ["99:100"]:
        bad(f"README: {line!r} must pass --user 99:100")
    rest = [w for i, w in enumerate(words[2:], 2) if not w.startswith("-") and words[i - 1] != "--user"]
    if not rest or rest[0] != name:
        bad(f"README: {line!r} must name the container {name}")
if not re.search(r"not from the container's\s+\*\*Console\*\*", readme):
    bad("README: the warning against the container Console is missing")
if "--group-add" not in readme:
    bad("README: the GPU --group-add note is missing")
# The linking step uses the project README's words for the portal.
if not re.search(r"one-time enrollment code on the \*\*Recorders\*\*\s+page of", readme):
    bad("README: the link step must say 'Create a one-time enrollment code on the **Recorders** page' (project README)")
for invented in ("**Nodes**", "Create enrollment"):
    if invented in readme:
        bad(f"README: {invented!r} is not the portal's wording (project README: the Recorders page)")

# --- links stay on public project addresses -------------------------------
# The published template's address: the template repository Community
# Applications reads (README: Submitting to Community Applications).
TEMPLATES_REPO = "https://github.com/ttheekw/unraid-templates"
TEMPLATE_URL = "https://raw.githubusercontent.com/ttheekw/unraid-templates/main/neurowatch/neurowatch.xml"
# The source copy the README's manual install downloads (this repository).
SOURCE_URL = "https://raw.githubusercontent.com/ttheekw/Neurowatch/main/packaging/unraid/neurowatch.xml"
allowed = (
    "https://neurowatch.app",
    "https://github.com/ttheekw/Neurowatch/",
    "https://raw.githubusercontent.com/ttheekw/Neurowatch/main/",
    TEMPLATE_URL,
)
# The template repository and the maintainer's submission page (README.md only).
allowed_readme = allowed + (TEMPLATES_REPO, "https://ca.unraid.net/submit")
files = {
    "neurowatch.xml": (folder / "neurowatch.xml").read_text(encoding="utf-8"),
    "ca_profile.xml": (folder / "ca_profile.xml").read_text(encoding="utf-8"),
    "README.md": readme,
}
for file, body in files.items():
    for url in re.findall(r"[a-z][a-z0-9+.-]*://[^\s<>\"')\]]+", body):
        if not url.startswith(allowed_readme if file == "README.md" else allowed):
            bad(f"{file}: link {url} is not on a public project address")
    for local in re.findall(r"(?:/home/|/workspace/|/Users/|/tmp/)\S*", body):
        bad(f"{file}: local path {local}")


def repository_file(url: str, field: str) -> None:
    prefix = "https://raw.githubusercontent.com/ttheekw/Neurowatch/main/"
    if not url.startswith(prefix):
        bad(f"{field} {url} is not a file of this repository's main branch")
        return
    if not (root / url[len(prefix):]).is_file():
        bad(f"{field} {url} names {url[len(prefix):]}, which is not in this checkout")


repository_file(text("Icon"), "<Icon>")
if not text("Icon").endswith(".png"):
    bad("<Icon> must be a PNG")
if text("TemplateURL") != TEMPLATE_URL:
    bad(f"<TemplateURL> must be the published copy {TEMPLATE_URL} "
        f"(ttheekw/unraid-templates, neurowatch/neurowatch.xml), not {text('TemplateURL')!r}")
# The README's manual install: a wget of this repository's copy, which exists.
# Shell lines continued with a trailing backslash are joined first.
wgets = re.findall(r"\bwget\b[^\n]*", re.sub(r"\\\n", " ", readme))
fetched = [url for line in wgets for url in re.findall(r"https://\S+", line)]
if fetched != [SOURCE_URL]:
    bad(f"README: the manual install must download {SOURCE_URL} (this repository's copy), "
        f"not {fetched}")
repository_file(SOURCE_URL, "README's wget")
# Where the files are copied for Community Applications.
flat_readme = " ".join(readme.split())
for copied in ("ttheekw/unraid-templates", "`neurowatch/neurowatch.xml`", "`ca_profile.xml` to its root"):
    if copied not in flat_readme:
        bad(f"README: it must say where the files are copied ({copied!r} is missing)")
if "/packaging/unraid/README.md" not in text("Requires"):
    bad("<Requires> must link the setup guide packaging/unraid/README.md")

# --- the Community Applications profile -----------------------------------
if profile.tag != "CommunityApplications":
    bad(f"ca_profile.xml: the root must be <CommunityApplications>, not <{profile.tag}>")
for tag in ("Profile", "Icon"):
    node = profile.find(tag)
    if node is None or not (node.text or "").strip():
        bad(f"ca_profile.xml: <{tag}> is missing or empty")
if (profile.findtext("Icon") or "").strip() != text("Icon"):
    bad("ca_profile.xml: <Icon> differs from the template's")

if problems:
    for problem in problems:
        print(f"FAIL: {problem}", file=sys.stderr)
    sys.exit(1)
print(f"ok: {folder}")
PY
}

# Broken copies of the folder, each of which lint must refuse: "file|old|new"
# (the first occurrence of old replaced by new; old empty = truncate the file).
CASES=(
    "neurowatch.xml||"
    "ca_profile.xml|<CommunityApplications>|<Maintainer>"
    "neurowatch.xml|--user 99:100 |--user 0:0 "
    "neurowatch.xml|--user 99:100 |"
    "neurowatch.xml|--cap-drop ALL |"
    "neurowatch.xml|--security-opt no-new-privileges |"
    "neurowatch.xml|--stop-timeout 30 |--stop-timeout 5 "
    "neurowatch.xml|--restart unless-stopped|--restart unless-stopped --cap-add NET_ADMIN"
    "neurowatch.xml|--restart unless-stopped|--restart unless-stopped --device /dev/dri"
    "neurowatch.xml|<Network>host<|<Network>bridge<"
    "neurowatch.xml|<Privileged>false<|<Privileged>true<"
    "neurowatch.xml|<Name>NeuroWatch<|<Name>neurowatch<"
    "neurowatch.xml|neurowatch:latest<|neurowatch:gui<"
    "neurowatch.xml|Target=\"/data\"|Target=\"/config\""
    "neurowatch.xml|Mode=\"rw\"|Mode=\"ro\""
    "neurowatch.xml|/mnt/user/appdata/neurowatch</Config>|/mnt/cache/appdata/neurowatch</Config>"
    "neurowatch.xml|main/scripts/installer/linux/icons/neurowatch-256.png|main/scripts/installer/linux/icons/missing.png"
    "neurowatch.xml|raw.githubusercontent.com/ttheekw/unraid-templates/|raw.githubusercontent.com/someone/unraid-templates/"
    "neurowatch.xml|unraid-templates/main/neurowatch/neurowatch.xml<|unraid-templates/main/templates/neurowatch.xml<"
    "neurowatch.xml|ttheekw/unraid-templates/main/neurowatch/neurowatch.xml<|ttheekw/Neurowatch/main/packaging/unraid/neurowatch.xml<"
    "README.md|Neurowatch/main/packaging/unraid/neurowatch.xml|Neurowatch/main/unraid/neurowatch.xml"
    "README.md|https://raw.githubusercontent.com/ttheekw/Neurowatch/main/packaging/unraid/neurowatch.xml|https://raw.githubusercontent.com/ttheekw/unraid-templates/main/templates/neurowatch.xml"
    "README.md|ttheekw/Neurowatch/main/packaging/unraid/neurowatch.xml|ttheekw/unraid-templates/main/neurowatch/neurowatch.xml"
    "README.md|\`neurowatch/neurowatch.xml\`|\`templates/neurowatch.xml\`"
    "neurowatch.xml|blob/main/packaging/unraid/README.md|blob/main/unraid/README.md"
    "neurowatch.xml|<Support>https://github.com/ttheekw/Neurowatch/issues<|<Support>https://example.com/issues<"
    "neurowatch.xml|<WebUI>https://neurowatch.app</WebUI>|<WebUI>http://[IP]:8080/</WebUI>"
    "neurowatch.xml|<WebUI>https://neurowatch.app</WebUI>|<WebUI/>"
    "neurowatch.xml|<Description>NeuroWatch is an|<Description>NeuroWatch was an"
    "neurowatch.xml|HomeAutomation: MediaApp:Video|Security: MediaServer:Video"
    "README.md|on the **Recorders**|on the **Nodes**"
    "README.md|Create a one-time enrollment code on the|Choose Create enrollment: a one-time enrollment code on the"
    "README.md|https://ca.unraid.net/submit|https://example.com/submit"
    "README.md|docker exec -it --user 99:100 NeuroWatch|docker exec -it NeuroWatch"
    "README.md|docker exec --user 99:100 NeuroWatch neurowatch-docker cloud status|docker exec --user 99:100 neurowatch neurowatch-docker cloud status"
    "README.md|not from the container's|from the container's"
    "README.md|More about the images|See /workspace/notes.md. More about the images"
)

WORK=""
trap '[[ -z "$WORK" ]] || rm -rf "$WORK"' EXIT

self_test() {
    local work case file old new failed=0 output
    WORK="$(mktemp -d)"
    work="$WORK"
    lint "$ROOT/packaging/unraid" || { echo "FAIL: the folder itself does not pass" >&2; return 1; }
    for case in "${CASES[@]}"; do
        IFS='|' read -r file old new <<<"$case"
        rm -rf "$work/unraid"
        cp -r "$ROOT/packaging/unraid" "$work/unraid"
        OLD="$old" NEW="$new" python3 -I - "$work/unraid/$file" <<'PY' || { echo "FAIL: case not applicable: $case" >&2; failed=1; continue; }
import os
import sys
from pathlib import Path

path = Path(sys.argv[1])
body = path.read_text(encoding="utf-8")
old, new = os.environ["OLD"], os.environ["NEW"]
if not old:
    path.write_text(body[: len(body) // 2], encoding="utf-8")
    sys.exit(0)
if old not in body:
    sys.exit(1)
path.write_text(body.replace(old, new, 1), encoding="utf-8")
PY
        if output="$(lint "$work/unraid" 2>&1)"; then
            echo "FAIL: lint accepted: $case" >&2
            failed=1
        else
            echo "refused as expected: $case"
            printf '    %s\n' "$(grep -m1 -E 'FAIL|error' <<<"$output")"
        fi
    done
    (( failed == 0 )) || return 1
    echo "ok: ${#CASES[@]} broken copies refused"
}

case "${1:-}" in
    --self-test) self_test ;;
    -h|--help) sed -n '2,16p' "$0" ;;
    "") lint "$ROOT/packaging/unraid" ;;
    *) lint "$1" ;;
esac
