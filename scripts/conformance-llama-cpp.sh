#!/usr/bin/env bash
# Runs Betty's conformance checks against llama.cpp's server, over all three APIs, with a tiny test model.
#
# This is what CI runs on every pull request, and anyone can run it by hand from the top of the repository:
#
#     scripts/conformance-llama-cpp.sh
#
# What it does, step by step:
#   1. Builds llama.cpp's server (llama-server) at a pinned commit, unless it is already built in .llama.cpp/.
#      Building needs git, cmake and a C++ compiler, and takes a few minutes the first time.
#   2. Makes the tiny test model (scripts/test-model/make_test_model.py) in a Python virtual environment.
#   3. Starts the server on port 8089, runs `betty check` over chat completions, Anthropic Messages and Responses,
#      and stops the server again.
#
# It fails if any check fails. A check that is "unproven" (the model didn't show the feature) doesn't fail it.
# Set LLAMA_DIR to use a llama.cpp checkout you have already built, and LLAMA_CPP_COMMIT to try another commit.

set -euo pipefail

cd "$(dirname "$0")/.."
LLAMA_CPP_COMMIT="${LLAMA_CPP_COMMIT:-18e1bd7e513971330432b4d0f5b217cf5237dbc1}"
LLAMA_DIR="${LLAMA_DIR:-.llama.cpp}"
PORT="${PORT:-8089}"
WORK=".conformance"
mkdir -p "$WORK"

if [ ! -x "$LLAMA_DIR/build/bin/llama-server" ]; then
    echo "== Building llama.cpp's server at $LLAMA_CPP_COMMIT"
    mkdir -p "$LLAMA_DIR"
    git -C "$LLAMA_DIR" init -q
    git -C "$LLAMA_DIR" fetch -q --depth 1 https://github.com/ggml-org/llama.cpp "$LLAMA_CPP_COMMIT"
    git -C "$LLAMA_DIR" checkout -q FETCH_HEAD
    # GGML_NATIVE=OFF builds for any x86-64 machine, so a cached build still runs on a different CI machine.
    cmake -S "$LLAMA_DIR" -B "$LLAMA_DIR/build" -DGGML_NATIVE=OFF -DLLAMA_CURL=OFF -DLLAMA_BUILD_TESTS=OFF \
        -DCMAKE_BUILD_TYPE=Release > "$WORK/cmake.log"
    cmake --build "$LLAMA_DIR/build" -j "$(nproc)" --target llama-server > "$WORK/build.log"
fi

MODEL="$WORK/test-model.gguf"
if [ ! -f "$MODEL" ]; then
    echo "== Making the tiny test model"
    python3 -m venv "$WORK/venv"
    "$WORK/venv/bin/pip" install -q gguf numpy
    "$WORK/venv/bin/python" -I scripts/test-model/make_test_model.py \
        "$LLAMA_DIR/models/ggml-vocab-qwen2.gguf" scripts/test-model/chat-template.jinja "$MODEL"
fi

echo "== Building betty"
cargo build --quiet --locked
BETTY=target/debug/betty

echo "== Starting llama-server on port $PORT"
"$LLAMA_DIR/build/bin/llama-server" -m "$MODEL" --jinja --ctx-size 16384 --host 127.0.0.1 --port "$PORT" \
    > "$WORK/server.log" 2>&1 &
SERVER=$!
trap 'kill "$SERVER" 2>/dev/null || true' EXIT
for _ in $(seq 1 60); do
    if curl -sf --noproxy '*' "http://127.0.0.1:$PORT/health" > /dev/null; then
        break
    fi
    sleep 1
done
"$LLAMA_DIR/build/bin/llama-server" --version 2>&1 | grep -i version || true

URL="http://127.0.0.1:$PORT/v1"
status=0
for api in chat messages responses; do
    echo
    echo "== Conformance checks over the $api API"
    "$BETTY" check --url "$URL" --api "$api" --model test-model --context 16384 || status=1
done
exit "$status"
