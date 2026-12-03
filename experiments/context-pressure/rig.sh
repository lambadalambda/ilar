#!/usr/bin/env bash
# Context-pressure evaluation rig. Runs on the podman host, from the
# rig's workspace: $ROOT/src is an ilar source tree, everything else is
# made here. Everything it creates is named ctxp-*.
#
#   rig.sh build TAG              build $ROOT/src into image ctxp:TAG
#   rig.sh test [CARGO ARGS]      cargo test in the builder container
#   rig.sh task NAME [GEN ARGS]   generate audit task NAME (gen_task.py args)
#   rig.sh buildtask NAME         install the build task (build/) as NAME
#   rig.sh run ARM TAG TASK N [EXTRA_TOML_FILE]
#                                 N runs of TASK on image ctxp:TAG
#   rig.sh report                 score table over all runs
#   rig.sh clean                  remove containers, images, volumes
#
# Environment: WINDOW (tokens, default 64000), MODEL, JOBS (default 4),
# TIMEOUT (seconds per run, default 2400).
set -euo pipefail

ROOT=${CTXP_ROOT:-$HOME/workspaces/ilar-ctxp}
HERE=$ROOT/src/experiments/context-pressure
RUST_IMAGE=docker.io/library/rust:1.98-slim-trixie
WINDOW=${WINDOW:-64000}
MODEL=${MODEL:-opencode-go/deepseek-v4.1-flash}
JOBS=${JOBS:-4}
TIMEOUT=${TIMEOUT:-2400}

builder() {
    podman run --rm --name "ctxp-build-$$" --memory 8g \
        -v "$ROOT/src:/src:ro" -v ctxp-target:/target -v ctxp-cargo:/usr/local/cargo/registry \
        -e CARGO_TARGET_DIR=/target -w /src "$RUST_IMAGE" "$@"
}

# The provider section of the user's own config, and nothing else of it.
provider_toml() {
    awk '/^\[/{keep = ($0 == "[providers.opencode-go]")} keep' "$HOME/.config/ilar/ilar.toml"
}

one_run() {
    local arm=$1 tag=$2 task=$3 index=$4 extra=${5:-}
    local run=$ROOT/runs/$task/$arm/$index
    [ -e "$run/score.json" ] && return 0
    rm -rf "$run" && mkdir -p "$run/state" "$run/config"
    cp -r "$ROOT/tasks/$task/work" "$run/work"
    (
        umask 077
        {
            provider_toml
            printf '\n[compaction]\nmax_context = %s\n' "$WINDOW"
            if [ -n "$extra" ]; then cat "$extra"; fi
        }>"$run/config/ilar.toml"
    )
    timeout "$TIMEOUT" podman run --rm --name "ctxp-$task-$arm-$index" --memory 2g \
        -v "$run/work:/work" -v "$run/state:/state" -v "$run/config:/config:ro" \
        -e ILAR_CONFIG_DIR=/config -e ILAR_STATE_DIR=/state -e HOME=/state -w /work \
        "ctxp:$tag" sh -c 'ilar exec --json --no-project-instructions --model "$0" <TASK.md' \
        "$MODEL" >"$run/events.ndjson" 2>"$run/stderr.log" || echo "exit $?" >>"$run/stderr.log"
    rm -f "$run/config/ilar.toml"
    # A build task is scored by tests the agent never saw. Its code is
    # untrusted, so the tests run in a container too, without network.
    if [ -d "$ROOT/tasks/$task/tests" ]; then
        timeout 600 podman run --rm --name "ctxp-$task-$arm-$index-tests" --memory 2g \
            --network none -v "$run/work:/work" -v "$ROOT/tasks/$task/tests:/tests:ro" \
            "ctxp:$tag" python3 /tests/run_tests.py /work >"$run/tests.out" 2>"$run/tests.err" || true
    fi
    python3 "$HERE/score.py" "$run" "$ROOT/tasks/$task/truth.json" "$WINDOW" |
        jq -c --arg arm "$arm" --arg task "$task" '{arm: $arm, task: $task} + .' >"$run/score.json"
    cat "$run/score.json"
}

case ${1:-} in
build)
    builder cargo build --release --locked -p ilar-tui
    mkdir -p "$ROOT/image"
    podman run --rm -v ctxp-target:/target:ro -v "$ROOT/image:/out" "$RUST_IMAGE" \
        cp /target/release/ilar /out/ilar
    cp "$HERE/Containerfile" "$ROOT/image/"
    podman build -q -t "ctxp:$2" "$ROOT/image"
    ;;
test)
    shift
    builder cargo test --locked "$@"
    ;;
task)
    name=$2
    shift 2
    mkdir -p "$ROOT/tasks/$name"
    python3 "$HERE/gen_task.py" "$ROOT/tasks/$name/work" "$ROOT/tasks/$name/truth.json" "$@"
    du -sh "$ROOT/tasks/$name/work"
    ;;
buildtask)
    mkdir -p "$ROOT/tasks/$2/work"
    cp "$HERE/build/SPEC.md" "$ROOT/tasks/$2/work/TASK.md"
    cp -r "$HERE/build/tests" "$ROOT/tasks/$2/tests"
    ;;
run)
    arm=$2 tag=$3 task=$4 count=$5 extra=${6:-}
    for index in $(seq 1 "$count"); do
        while [ "$(jobs -rp | wc -l)" -ge "$JOBS" ]; do wait -n; done
        one_run "$arm" "$tag" "$task" "$index" "$extra" &
    done
    wait
    ;;
report)
    cat "$ROOT"/runs/*/*/*/score.json | jq -s -r '
        group_by([.task, .arm])[] |
        [.[0].task, .[0].arm, length,
         (map(.score) | join("/")), .[0].total,
         (map(.compactions) | join("/")),
         (map(.over_window) | join("/")),
         (map(.steps) | add / length | floor),
         (map(.input + .cached) | add / length / 1000 | floor),
         (map(.output) | add / length / 1000 | floor)] | @tsv' |
        column -t -N task,arm,runs,scores,of,compactions,over_window,steps,in_k,out_k
    ;;
clean)
    podman ps -a --format '{{.Names}}' | grep '^ctxp-' | xargs -r podman rm -f
    podman images --format '{{.Repository}}:{{.Tag}}' | grep '^localhost/ctxp:' | xargs -r podman rmi
    podman volume rm -f ctxp-target ctxp-cargo
    ;;
*)
    sed -n '2,16p' "$0"
    exit 2
    ;;
esac
