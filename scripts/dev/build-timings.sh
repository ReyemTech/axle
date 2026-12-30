#!/usr/bin/env bash
# Build-time measurements for docs/superpowers/specs/2026-12-25-build-time-and-workspace-split.md.
# Run on a quiet machine (no other cargo), from a clean checkout. Results append to
# $OUT/results.tsv (step, config, seconds); cargo --timings HTML lands in each target dir.
#
#   scripts/dev/build-timings.sh all            # every step below, in order
#   scripts/dev/build-timings.sh cold           # cold build + cold test build (incremental on)
#   scripts/dev/build-timings.sh edits          # warm one-line edits, 3 runs each
#   scripts/dev/build-timings.sh incr-off       # the ui and store edits with CARGO_INCREMENTAL=0
#   scripts/dev/build-timings.sh cranelift      # cold + ui edit with the Cranelift dev backend (nightly)
#   scripts/dev/build-timings.sh passes         # nightly -Ztime-passes: frontend vs codegen vs link
#   scripts/dev/build-timings.sh threads        # nightly -Zthreads=1/4/8 on the axle-mcp lib (M10)
#   scripts/dev/build-timings.sh edits ui store # only some edit areas
#
# Env: OUT (default target/build-timings), RUNS (default 3), FORCE=1 to run beside other cargo.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"
OUT=${OUT:-$PWD/target/build-timings}
RUNS=${RUNS:-3}
mkdir -p "$OUT"
RESULTS=$OUT/results.tsv

# One-line edit per area: a file and the crate layer it stands for.
EDITS=(
  "core:src/domain.rs"
  "store:src/store/sqlite/tasks.rs"
  "service:src/service/tasks.rs"
  "ui:src/ui/home.rs"
  "template:templates/home.html"
  "cli:src/cli/status.rs"
)

if [[ ${FORCE:-0} != 1 ]] && pgrep -x cargo >/dev/null; then
  echo "another cargo is running; timings would be noise (FORCE=1 to run anyway)" >&2
  exit 1
fi
for e in "${EDITS[@]}"; do
  f=${e#*:}
  [[ -z $(git status --porcelain -- "$f") ]] || { echo "$f has local changes; refusing to edit it" >&2; exit 1; }
done
# An interrupted run must not leave a probe behind; only the file probed right now is restored.
PROBED=
trap 'if [[ -n $PROBED ]]; then git checkout -- "$PROBED"; fi' EXIT

# use_target <tag>: one target dir per configuration. build-dir too, or a global
# `build.build-dir` (e.g. ~/.cargo/config.toml) keeps the intermediates and "cold" is warm.
# Incremental follows the tag, never the caller's env (builder shells export CARGO_INCREMENTAL=0).
use_target() {
  export CARGO_TARGET_DIR=$OUT/target-$1 CARGO_BUILD_BUILD_DIR=$OUT/target-$1/build
  if [[ $1 == incr-off* ]]; then export CARGO_INCREMENTAL=0; else export CARGO_INCREMENTAL=1; fi
}

note_env() {
  {
    echo "# $(date -u +%FT%TZ) $(git rev-parse --short HEAD) $(uname -sm) cpus=$(getconf _NPROCESSORS_ONLN)"
    echo "# $(rustc -V) | $(cargo -V) | nightly: $(rustc +nightly -V 2>/dev/null || echo none)"
    echo "# load: $(uptime | sed 's/.*load averages*: //') | other cargo: $(pgrep -x cargo | wc -l | tr -d ' ')"
    env | grep -E '^(CARGO_|RUSTFLAGS|RUSTC_WRAPPER)' | sed 's/^/# /' || true
  } >>"$RESULTS"
}

# time_it <step> <config> <command...>: wall seconds of one command, appended to results.
time_it() {
  local step=$1 cfg=$2; shift 2
  local t0 s
  t0=$(python3 -c 'import time; print(time.time())')
  "$@" >"$OUT/last.log" 2>&1 || { echo "failed: $* (see $OUT/last.log)" >&2; return 1; }
  s=$(python3 -c "import time; print(round(time.time() - $t0, 1))")
  printf '%s\t%s\t%s\n' "$step" "$cfg" "$s" | tee -a "$RESULTS"
}

# probe <file> <n>: a real code change the compiler must re-check (an unused const), or a
# whitespace change in a template; restore puts the file back from git.
probe() {
  local f=$1 n=$2
  PROBED=$f
  if [[ $f == *.html ]]; then printf '\n' >>"$f"; else
    printf '\n#[allow(dead_code)]\nconst _BUILD_TIMING_PROBE_%s: u32 = %s;\n' "$n" "$n" >>"$f"
  fi
}
restore() { git checkout -- "$1"; PROBED=; }

cold() {
  local tag=${1:-incr-on}
  use_target "$tag"
  rm -rf "$CARGO_TARGET_DIR"
  time_it cold-build "$tag" cargo build --timings
  time_it cold-test-build "$tag" cargo test --no-run --timings
  time_it cold-thin-build "$tag" cargo build -p axl --timings
}

# edits [tag] [areas...]: each edit, RUNS times: build, all test binaries, the ui test binary.
edits() {
  local tag=${1:-incr-on}; shift || true
  use_target "$tag"
  # warm; a failure here would make every edit timing a cold build
  cargo build >/dev/null 2>&1 || { echo "warm-up build failed" >&2; return 1; }
  cargo test --no-run >/dev/null 2>&1 || { echo "warm-up test build failed" >&2; return 1; }
  local e area f i
  for e in "${EDITS[@]}"; do
    area=${e%%:*} f=${e#*:}
    [[ $# -gt 0 && " $* " != *" $area "* ]] && continue
    for ((i = 1; i <= RUNS; i++)); do
      probe "$f" "$i"
      time_it "edit-$area-build" "$tag" cargo build || { restore "$f"; return 1; }
      time_it "edit-$area-test-all" "$tag" cargo test --no-run || { restore "$f"; return 1; }
      restore "$f"
      probe "$f" "$((i + 100))"
      time_it "edit-$area-test-ui" "$tag" cargo test --no-run --test ui || { restore "$f"; return 1; }
      restore "$f"
    done
  done
  cargo build >/dev/null 2>&1  # leave the target matching the clean tree
}

incr_off() {
  cold incr-off
  edits incr-off ui store
  du -sh "$OUT"/target-incr-* | sed 's/^/# du /' | tee -a "$RESULTS"
}

cranelift() {
  rustup component add rustc-codegen-cranelift-preview --toolchain nightly
  export CARGO_PROFILE_DEV_CODEGEN_BACKEND=cranelift CARGO_UNSTABLE_CODEGEN_BACKEND=true
  export RUSTUP_TOOLCHAIN=nightly
  cold cranelift
  edits cranelift ui store service
}

# Where the time goes inside the axle-mcp crate and in the ui test binary's link.
passes() {
  export RUSTUP_TOOLCHAIN=nightly
  use_target passes
  rm -rf "$CARGO_TARGET_DIR"
  # cold: the clean front end / codegen split of the whole lib
  cargo rustc --lib -- -Ztime-passes >"$OUT/passes-lib-cold.txt" 2>&1
  cargo rustc --profile test --test ui -- -Ztime-passes >"$OUT/passes-ui-cold.txt" 2>&1
  local f=src/service/tasks.rs i
  for ((i = 1; i <= RUNS; i++)); do
    probe "$f" "$i"
    time_it passes-edit-lib passes cargo rustc --lib -- -Ztime-passes || { restore "$f"; return 1; }
    cp "$OUT/last.log" "$OUT/passes-lib-edit-$i.txt"
    time_it passes-edit-ui passes cargo rustc --profile test --test ui -- -Ztime-passes || { restore "$f"; return 1; }
    cp "$OUT/last.log" "$OUT/passes-ui-edit-$i.txt"
    restore "$f"
  done
  touch src/lib.rs
  cargo rustc --lib -- -Zmacro-stats >"$OUT/macro-stats.txt" 2>&1 || true
  grep -E '^time: .*(total|type_check|MIR_borrow|codegen_crate|LLVM_passes|link_binary|expand_crate)' \
    "$OUT"/passes-{lib,ui}-*.txt | tee -a "$RESULTS"
}

# M10: the parallel front end on the axle-mcp lib alone; a flag change rebuilds only it.
threads() {
  export RUSTUP_TOOLCHAIN=nightly
  use_target threads
  rm -rf "$CARGO_TARGET_DIR"
  # Untimed: build the dependencies once, so every timed config rebuilds only the lib.
  cargo rustc --lib >"$OUT/threads-warm.txt" 2>&1 || return 1
  local n i f=src/service/tasks.rs
  for n in 1 4 8; do
    touch src/lib.rs
    time_it threads-lib-rebuild "threads-$n" cargo rustc --lib -- -Zthreads=$n -Ztime-passes
    cp "$OUT/last.log" "$OUT/threads-$n-rebuild.txt"
    for ((i = 1; i <= RUNS; i++)); do
      probe "$f" "$i"
      time_it threads-edit-lib "threads-$n" cargo rustc --lib -- -Zthreads=$n -Ztime-passes || { restore "$f"; return 1; }
      cp "$OUT/last.log" "$OUT/threads-$n-edit-$i.txt"
      restore "$f"
    done
  done
}

case ${1:-all} in cold | edits | incr-off | cranelift | passes | threads | all) note_env ;; esac
case ${1:-all} in
  cold) cold ;;
  edits) edits incr-on "${@:2}" ;;
  incr-off) incr_off ;;
  cranelift) cranelift ;;
  passes) passes ;;
  threads) threads ;;
  # One stage per line: `set -e` is off inside functions called from an && list.
  all)
    cold
    edits
    incr_off
    passes
    threads
    cranelift
    ;;
  *) sed -n '2,15p' "$0"; exit 2 ;;
esac
echo "results: $RESULTS"
