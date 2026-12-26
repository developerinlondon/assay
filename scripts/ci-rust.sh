#!/bin/sh
# usage: ci-rust.sh plan BASE [IGNORE_GLOB...] | clippy | test [NEXTEST_ARGS...] | has CRATE
# plan writes the selection to .ci-select: `--workspace`, `-p a -p b`, or NONE.
# An empty BASE selects the whole workspace.
set -eu
export CARGO_INCREMENTAL=0
# Agent-provided caches, when the mounts are present: the registry cache
# persists per agent, and sccache (binary + dir mounted by the agent)
# shares compiled dependency crates across jobs on the same agent.
if [ -d /opt/onedev-agent/cache/cargo-home ]; then
  export CARGO_HOME=/opt/onedev-agent/cache/cargo-home
fi
if command -v sccache >/dev/null; then
  export RUSTC_WRAPPER=sccache
  export SCCACHE_DIR="${SCCACHE_DIR:-/var/build/onedev-sccache}"
  mkdir -p "$SCCACHE_DIR"
fi

sel_file=.ci-select
nextest_version=0.9.154

selection() { cat "$sel_file"; }

skip_if_none() {
  if [ "$(selection)" = NONE ]; then
    echo "nothing affected: skipped"
    exit 0
  fi
}

install_nextest() {
  command -v cargo-nextest >/dev/null && return
  bin_dir=${CARGO_HOME:-$HOME/.cargo}/bin
  case "$(uname -m)" in
    x86_64) arch=x86_64; sha=20e8811cceb5e48aadaec635b5f8429933d358ab701891f2eebb31a8e1c080a1 ;;
    aarch64) arch=aarch64; sha=175cfa276c1a5f13e26ea45ff75fed7e97e22b38d06bcd1dd0645d9c420c6358 ;;
    *) echo "no nextest build for $(uname -m)" >&2; exit 1 ;;
  esac
  tgz=/tmp/nextest.tar.gz
  curl -fsSLo "$tgz" "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-$nextest_version/cargo-nextest-$nextest_version-$arch-unknown-linux-musl.tar.gz"
  echo "$sha  $tgz" | sha256sum -c -
  mkdir -p "$bin_dir"
  tar -xzf "$tgz" -C "$bin_dir"
  PATH="$bin_dir:$PATH"
}

stats() { if command -v sccache >/dev/null; then sccache --show-stats | grep -E "Cache hits rate|Cache misses|Compile requests"; fi; }

cmd=${1:?usage: $0 plan|clippy|test|has}
shift
case "$cmd" in
  plan)
    base=${1-}
    [ $# -gt 0 ] && shift
    if [ -z "$base" ]; then
      echo --workspace > "$sel_file"
    else
      args=""
      for g in "$@"; do args="$args --ignore $g"; done
      # Globs must reach ci-affected.py unexpanded.
      set -f
      # shellcheck disable=SC2086
      out=$(python3 scripts/ci-affected.py "$base" $args) || {
        echo "selection failed: testing the whole workspace" >&2
        out=ALL
      }
      set +f
      case "$out" in
        ALL) echo --workspace > "$sel_file" ;;
        *) echo "$out" > "$sel_file" ;;
      esac
    fi
    echo "selection: $(selection)"
    ;;
  clippy)
    skip_if_none
    rustup component add clippy
    sel=$(selection)
    # shellcheck disable=SC2086
    cargo clippy $sel --all-targets --locked -- -D warnings
    stats
    ;;
  test)
    skip_if_none
    install_nextest
    sel=$(selection)
    # shellcheck disable=SC2086
    cargo nextest run $sel --locked "$@"
    # shellcheck disable=SC2086
    cargo test --doc $sel --locked
    stats
    ;;
  has)
    sel=$(selection)
    [ "$sel" = --workspace ] || case " $sel " in *" -p ${1:?crate} "*) true ;; *) false ;; esac
    ;;
  *)
    echo "unknown command $cmd" >&2
    exit 2
    ;;
esac
