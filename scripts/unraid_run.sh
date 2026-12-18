#!/usr/bin/env bash
# Run the Unraid template (packaging/unraid/neurowatch.xml) with Docker or Podman, the way
# Unraid's Docker manager turns it into a `docker run` line:
#   scripts/unraid_run.sh command            print the line Unraid would run
#   scripts/unraid_run.sh test [options]     run it on temporary folders and check it
# Options (test):
#   --engine podman|docker   default: podman when installed, else docker
#   --image IMAGE            instead of the template's image (e.g. neurowatch:headless)
#   --render-node PATH       also pass this render node with --device and its
#                            group with --group-add, as the README's GPU section
#                            says, and check that the recorder (the nw-backend
#                            process) has that group and can open it, and that
#                            uid 99 cannot open it without --group-add
#   --tz ZONE                Unraid's time zone (default Europe/Berlin); the
#                            container's offset and printed times must match
#                            the host's for that zone
#   --keep                   leave the container and folders for a look
# NW_UNRAID_VOLUME_SUFFIX adds a suffix to each -v (e.g. ":Z" on SELinux hosts).
# The folders are given to 99:100 (nobody:users), as the README's setup does;
# the container runs as that user with no capabilities. Nothing touches /mnt.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TEMPLATE="$ROOT/packaging/unraid/neurowatch.xml"
SUFFIX="${NW_UNRAID_VOLUME_SUFFIX:-}"

usage() { sed -n '2,20p' "$0" >&2; exit 2; }

# The template as `run` arguments, NUL-separated: like Unraid's xmlToCommand
# (name, network, the variables and labels it adds, folders, Extra Parameters,
# image, Post Arguments). Folders whose target is in MAP go to the given host
# folder instead of their /mnt/user default.
template_args() {
    local name="$1" tz="$2" image="$3"
    shift 3
    python3 -I - "$TEMPLATE" "$name" "$tz" "$image" "$SUFFIX" "$@" <<'PY'
import shlex
import sys
import xml.etree.ElementTree as ET

path, name, tz, image, suffix, *mapped = sys.argv[1:]
host_for = dict(item.split("=", 1) for item in mapped)
template = ET.parse(path).getroot()


def text(tag: str) -> str:
    return (template.findtext(tag) or "").strip()


name = name or text("Name")
args = [f"--name={name}", f"--net={text('Network')}"]
if text("Privileged") == "true":
    args.append("--privileged=true")
args += ["-e", f"TZ={tz}", "-e", "HOST_OS=Unraid", "-e", "HOST_HOSTNAME=Tower",
         "-e", f"HOST_CONTAINERNAME={name}",
         "-l", "net.unraid.docker.managed=dockerman",
         "-l", f"net.unraid.docker.icon={text('Icon')}"]
for config in template.findall("Config"):
    kind, target = config.get("Type"), config.get("Target", "")
    value = (config.text or "").strip() or config.get("Default", "")
    if kind == "Path":
        host = host_for.get(target, value)
        mode = config.get("Mode")
        args += ["-v", f"{host}:{target}" + (f":{mode}" if mode else "") + suffix]
    elif kind == "Variable":
        args += ["-e", f"{target}={value}"]
    elif kind == "Device" and value:
        args.append(f"--device={value}")
    elif kind == "Port":
        args += ["-p", f"{value}:{target}"]
args += shlex.split(text("ExtraParams"))
args.append(image or text("Repository"))
args += shlex.split(text("PostArgs"))
sys.stdout.write("\0".join(args) + "\0")
PY
}

print_command() {
    local -a args
    mapfile -d '' args < <(template_args "" "${TZ_ZONE:-Europe/Berlin}" "")
    printf 'docker run -d'
    printf ' %q' "${args[@]}"
    printf '\n'
}

ENGINE=""
IMAGE=""
NODE=""
TZ_ZONE="Europe/Berlin"
KEEP=0
NAME="nw-unraid-test-$$"
WORK=""
FAILED=0
WARNED=0

pass() { echo "PASS: $*"; }
fail() { echo "FAIL: $*"; FAILED=$((FAILED + 1)); }
warn() { echo "WARN: $*"; WARNED=$((WARNED + 1)); }

engine() { "$ENGINE" "$@"; }
as_nobody() { engine exec --user 99:100 "$NAME" "$@"; }
# A short root container on the work folder: chown/rm files of uid 99 (with
# rootless Podman they belong to a sub-uid the caller can't change directly).
as_root_on_work() {
    local tool="$1"
    shift
    engine run --rm --user 0 --network none --entrypoint "$tool" \
        -v "$WORK:/w$SUFFIX" "$IMAGE" "$@"
}

cleanup() {
    if (( KEEP )); then
        [[ -z "$WORK" ]] || echo "kept: container $NAME, folders in $WORK"
        return
    fi
    engine rm --force "$NAME" >/dev/null 2>&1 || true
    if [[ -n "$WORK" && -d "$WORK" ]]; then
        as_root_on_work rm -rf /w/data /w/recordings >/dev/null 2>&1 || true
        rm -rf "$WORK" 2>/dev/null || echo "note: could not remove $WORK" >&2
    fi
}

running() {
    [[ "$(engine container inspect --format '{{.State.Running}}' "$NAME" 2>/dev/null)" == true ]]
}

# The supplementary groups of the recorder itself (the nw-backend process), from
# its /proc status. `exec --user 99:100` does not show them: Podman drops the
# container's added groups for an exec with --user.
backend_groups() {
    # shellcheck disable=SC2016  # expanded by the container's shell
    engine exec "$NAME" sh -c '
        for status in /proc/[0-9]*/status; do
            [ "$(cat "${status%/status}/comm" 2>/dev/null)" = nw-backend ] || continue
            sed -n "s/^Groups:[[:space:]]*//p" "$status"
            exit 0
        done
        exit 1'
}

run_test() {
    while (( $# )); do
        case "$1" in
            --engine) ENGINE="${2:?}"; shift 2 ;;
            --image) IMAGE="${2:?}"; shift 2 ;;
            --render-node) NODE="${2:?}"; shift 2 ;;
            --tz) TZ_ZONE="${2:?}"; shift 2 ;;
            --keep) KEEP=1; shift ;;
            *) usage ;;
        esac
    done
    if [[ -z "$ENGINE" ]]; then
        if command -v podman >/dev/null; then ENGINE=podman; else ENGINE=docker; fi
    fi
    [[ -n "$IMAGE" ]] || IMAGE="$(python3 -I -c 'import sys, xml.etree.ElementTree as ET; print(ET.parse(sys.argv[1]).getroot().findtext("Repository").strip())' "$TEMPLATE")"
    if [[ -n "$NODE" ]]; then
        [[ -c "$NODE" ]] || { echo "$NODE is not a character device" >&2; exit 2; }
    fi
    # The TZ check compares with the host's offset for the zone.
    [[ -f "${TZDIR:-/usr/share/zoneinfo}/$TZ_ZONE" ]] \
        || { echo "this host has no time zone data for $TZ_ZONE (install tzdata)" >&2; exit 2; }

    engine image inspect "$IMAGE" >/dev/null 2>&1 || engine pull "$IMAGE"
    echo "Image: $IMAGE, engine: $ENGINE"

    WORK="$(mktemp -d)"
    trap cleanup EXIT
    mkdir -p "$WORK/data" "$WORK/recordings"
    as_root_on_work chown 99:100 /w/data /w/recordings

    local -a args extra=()
    mapfile -d '' args < <(template_args "$NAME" "$TZ_ZONE" "$IMAGE" \
        "/data=$WORK/data" "/recordings=$WORK/recordings")
    if [[ -n "$NODE" ]]; then
        # What the README asks the user to add to Extra Parameters.
        extra=(--device "$NODE" --group-add "$(stat -c %g "$NODE")")
    fi
    # Extra Parameters come last before the image; put the GPU options there too.
    local image_at=$(( ${#args[@]} - 1 ))
    while (( image_at > 0 )) && [[ "${args[$image_at]}" != "$IMAGE" ]]; do image_at=$((image_at - 1)); done
    [[ "${args[$image_at]}" == "$IMAGE" ]] || { echo "the image is not in the run arguments" >&2; exit 1; }
    args=("${args[@]:0:$image_at}" "${extra[@]}" "${args[@]:$image_at}")

    echo "Running: $ENGINE run -d$(printf ' %q' "${args[@]}")"
    engine run -d "${args[@]}" >/dev/null

    echo "Waiting for the backend (up to 120 s)"
    local waited=0
    until as_nobody neurowatch-docker health >/dev/null 2>&1; do
        running || { fail "the container exited"; engine logs "$NAME" 2>&1 | tail -n 40; return; }
        (( waited++ < 120 )) || { fail "the backend did not answer within 120 s"; engine logs "$NAME" 2>&1 | tail -n 40; return; }
        sleep 1
    done
    pass "the backend answers as 99:100 after ${waited} s"

    local status
    if status="$(as_nobody neurowatch-docker service status --json)"; then
        if STATUS_JSON="$status" python3 -I -c '
import json, os
info = json.loads(os.environ["STATUS_JSON"])
status = info["status"]
assert info["running"] is True and status["headless"] is True, info
print("version", status.get("version"), "edition", status.get("edition"))
'; then pass "service status: running, headless"; else fail "service status: $status"; fi
    else
        fail "service status --json failed"
    fi

    local ids
    ids="$(engine exec "$NAME" id -u):$(engine exec "$NAME" id -g)"
    if [[ "$ids" == 99:100 ]]; then
        pass "exec without --user runs as 99:100"
    else
        fail "exec without --user runs as $ids"
    fi

    local out
    if out="$(as_nobody neurowatch-docker cloud status 2>&1)"; then
        pass "README: docker exec --user 99:100 $NAME neurowatch-docker cloud status ($out)"
    else
        fail "cloud status as 99:100: $out"
    fi

    # The README's link command reads the code from a prompt or standard input.
    local code=0
    out="$(printf 'not-a-code\n' | engine exec -i --user 99:100 "$NAME" neurowatch-docker cloud link --name Unraid 2>&1)" || code=$?
    if (( code == 2 )) && [[ "$out" == *"not an enrollment code"* ]]; then
        pass "README: cloud link --name reads the code from standard input"
    else
        fail "cloud link with a code on standard input: exit $code: $out"
    fi

    # Why the README says not to use the Console (a root shell).
    if out="$(engine exec --user 0 "$NAME" neurowatch-docker cloud status 2>&1)"; then
        warn "as root, cloud status worked; the README's Console warning may be wrong: $out"
    else
        pass "as root (the Console), cloud status fails: $(tail -n 1 <<<"$out")"
    fi

    local owners
    owners="$(as_nobody stat -c '%u:%g %n' /data/config /data/share /data/state 2>&1 || true)"
    if [[ -n "$owners" && "$(grep -cv '^99:100 ' <<<"$owners")" == 0 ]]; then
        pass "the recorder's folders in /data belong to 99:100"
    else
        fail "folders in /data: $owners"
    fi
    if as_nobody sh -c 'touch /recordings/.nw-unraid-test && rm /recordings/.nw-unraid-test'; then
        pass "/recordings is writable by 99:100"
    else
        fail "/recordings is not writable by 99:100"
    fi

    local caps
    caps="$(as_nobody sh -c 'grep -E "^(CapEff|CapPrm|NoNewPrivs):" /proc/1/status' 2>&1 || true)"
    if grep -q '^CapEff:[[:space:]]*0*$' <<<"$caps" && grep -q '^NoNewPrivs:[[:space:]]*1$' <<<"$caps"; then
        pass "no capabilities, no new privileges"
    else
        fail "capabilities: $caps"
    fi

    local policy
    policy="$(engine container inspect --format '{{.HostConfig.RestartPolicy.Name}}' "$NAME" 2>/dev/null || true)"
    if [[ "$policy" == unless-stopped ]]; then
        pass "restart policy unless-stopped"
    else
        fail "restart policy: $policy"
    fi

    # Unraid passes its time zone as TZ; the image's time zone data makes it
    # the recorder's (README: Time zone). The container's UTC offset for the
    # zone must be the host's, from the zone's data in the image (without it
    # glibc silently keeps UTC).
    local offset expected zoneinfo
    offset="$(as_nobody date +%z 2>&1 || true)"
    expected="$(TZ="$TZ_ZONE" date +%z)"
    # shellcheck disable=SC2016  # $1 is the container shell's argument
    zoneinfo="$(as_nobody sh -c 'test -f "/usr/share/zoneinfo/$1" && echo yes || echo no' sh "$TZ_ZONE" 2>&1 || true)"
    if [[ "$zoneinfo" == yes && "$offset" == "$expected" ]]; then
        pass "TZ=$TZ_ZONE: the container's UTC offset is $offset, as on the host, from the image's time zone data"
    else
        fail "TZ=$TZ_ZONE gives UTC offset $offset in the container, the host $expected (time zone data in the image: $zoneinfo)"
    fi
    if [[ "$expected" == +0000 ]]; then
        warn "$TZ_ZONE is at UTC now: this run cannot tell the zone from UTC (try --tz Asia/Tokyo)"
    fi
    # The times the recorder's commands print (events, cloud status) are local
    # times: the stamp on `cloud status` must fall between the host's clock in
    # the zone just before and just after it.
    local before after stamp
    before="$(TZ="$TZ_ZONE" date '+%Y-%m-%d %H:%M:%S')"
    out="$(as_nobody neurowatch-docker cloud status 2>&1 || true)"
    after="$(TZ="$TZ_ZONE" date '+%Y-%m-%d %H:%M:%S')"
    stamp="$(grep -m1 -oE '^[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9]{2}:[0-9]{2}:[0-9]{2}' <<<"$out" || true)"
    if [[ -z "$stamp" ]]; then
        fail "cloud status printed no time stamp: $out"
    elif [[ ! "$stamp" < "$before" && ! "$stamp" > "$after" ]]; then
        pass "cloud status is stamped $stamp, the time in $TZ_ZONE (host: $before to $after)"
    else
        fail "cloud status is stamped $stamp, not the time in $TZ_ZONE (host: $before to $after; UTC: $(date -u '+%H:%M:%S'))"
    fi
    # The cloud inventory reads /etc/localtime, not TZ: the image has none, so
    # a recorder in a container reports no zone rather than Etc/UTC beside a TZ.
    if as_nobody test -e /etc/localtime; then
        warn "the image has /etc/localtime ($(as_nobody readlink /etc/localtime 2>&1 || true)): the cloud inventory reports that zone whatever TZ says"
    else
        pass "no /etc/localtime in the image (the cloud inventory reports no zone)"
    fi

    if [[ -n "$NODE" ]]; then
        local gid groups
        gid="$(stat -c %g "$NODE")"
        if groups="$(backend_groups)"; then
            if [[ " $groups " == *" $gid "* ]]; then
                pass "the recorder (nw-backend) has the render node's group $gid (groups: $groups)"
            else
                fail "the recorder (nw-backend) lacks the render node's group $gid (groups: ${groups:-none})"
            fi
        else
            fail "no nw-backend process found to read its groups"
        fi
        if [[ "$gid" == 100 ]]; then
            warn "$NODE belongs to group 100 (users), which 99:100 has anyway: this run cannot show that --group-add is needed"
        fi
        # `exec` without --user runs as the container's user with its added
        # groups, like the recorder.
        if engine exec "$NAME" sh -c "test -r '$NODE' && test -w '$NODE'"; then
            pass "with --group-add, the container's user can open $NODE"
        else
            fail "with --group-add, the container's user cannot open $NODE"
        fi
        if engine logs "$NAME" 2>&1 | grep -q "is not accessible to uid"; then
            fail "the log warns about the render node although its group was added"
        fi
        if engine run --rm --user 99:100 --cap-drop ALL --security-opt no-new-privileges \
            --device "$NODE" --entrypoint sh "$IMAGE" -c "test -r '$NODE' && test -w '$NODE'"; then
            warn "without --group-add, uid 99 can open $NODE too (README's note not needed on this host)"
        else
            pass "without --group-add, uid 99 cannot open $NODE (README's note is needed)"
        fi
    fi

    # The image's health check, run now rather than waiting for the engine's
    # timer (Podman runs none without a systemd timer; Docker's first one comes
    # after the 60 s interval). Podman: `podman healthcheck run`. Docker has no
    # such command, so run the configured test the way Docker does (`exec` as
    # the container's user).
    local check health_cmd=()
    check="$(engine container inspect --format '{{json .Config.Healthcheck}}' "$NAME" 2>/dev/null || true)"
    mapfile -d '' health_cmd < <(CHECK_JSON="$check" python3 -I -c '
import json, os, sys
try:
    test = (json.loads(os.environ["CHECK_JSON"]) or {}).get("Test") or []
except ValueError:
    test = []
if test[:1] == ["CMD"] and len(test) > 1:
    args = test[1:]
elif test[:1] == ["CMD-SHELL"] and len(test) == 2:
    args = ["sh", "-c", test[1]]
else:
    sys.exit(0)
sys.stdout.write("\0".join(args) + "\0")
')
    if (( ${#health_cmd[@]} == 0 )); then
        fail "the container has no health check (inspect: ${check:-nothing})"
    elif [[ "$ENGINE" == podman ]]; then
        if out="$(engine healthcheck run "$NAME" 2>&1)"; then
            pass "health check (podman healthcheck run: ${health_cmd[*]}): healthy"
        else
            fail "health check (podman healthcheck run: ${health_cmd[*]}): ${out:-unhealthy}"
        fi
    else
        if out="$(engine exec "$NAME" "${health_cmd[@]}" 2>&1)"; then
            pass "health check (its test run with exec: ${health_cmd[*]}): healthy"
        else
            fail "health check (its test run with exec: ${health_cmd[*]}): ${out:-exit non-zero}"
        fi
        echo "note: $ENGINE's own health status now: $(engine container inspect --format '{{.State.Health.Status}}' "$NAME" 2>/dev/null || echo unknown) (its first timed check comes after the 60 s interval)"
    fi

    local started stopped exit_code
    started=$(date +%s)
    engine stop "$NAME" >/dev/null
    stopped=$(date +%s)
    exit_code="$(engine container inspect --format '{{.State.ExitCode}}' "$NAME" 2>/dev/null || echo '?')"
    if [[ "$exit_code" == 0 ]] && (( stopped - started < 35 )); then
        pass "stop: exit code 0 after $((stopped - started)) s"
    else
        fail "stop: exit code $exit_code after $((stopped - started)) s"
        engine logs "$NAME" 2>&1 | tail -n 20
    fi
}

case "${1:-}" in
    command) shift; [[ $# == 0 ]] || usage; print_command ;;
    test)
        shift
        run_test "$@"
        echo "Result: $FAILED failed, $WARNED warnings"
        (( FAILED == 0 ))
        ;;
    *) usage ;;
esac
