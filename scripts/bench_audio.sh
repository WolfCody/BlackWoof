#!/usr/bin/env bash
# Reproduce host-only PCM measurements on a trusted BlackWoof revision.
# No checkout changes, no device access. Requires Rust, git and ffmpeg.
set -euo pipefail
cd "$(dirname "$0")/.."
rev="$(git rev-parse --verify --end-of-options "${1:-HEAD}^{commit}")"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
git archive "$rev" Cargo.toml Cargo.lock rust-toolchain.toml src xtask | tar -xC "$work"
cp scripts/audio_probe.rs "$work/src/"
printf '\n#[cfg(test)]\nmod audio_probe;\n' >>"$work/src/lib.rs"
# The baseline had only read(f64) + final cast. Use exactly that on older revisions.
if ! grep -q 'fn read_f32(' "$work/src/decoder.rs"; then
    sed -i 's/dec.read_f32(\&mut pcm, 4096)/read_and_cast(\&mut dec, \&mut wide, \&mut pcm)/' "$work/src/audio_probe.rs"
fi
export CARGO_TARGET_DIR="$PWD/target/audio-probe"
echo "Revision $rev"
(
    cd "$work"
    ffmpeg -loglevel error -f lavfi -i 'sine=frequency=440:duration=3:sample_rate=44100' -ac 2 tone.wav
    ffmpeg -loglevel error -i tone.wav -c:a flac tone.flac
    ffmpeg -loglevel error -i tone.wav -c:a libmp3lame -b:a 128k tone.mp3
    cargo test --release --lib --locked audio_probe::measure -- --nocapture --test-threads=1
)
