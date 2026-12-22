# Variables
CRATE_NAME := "feluda"
VERSION := `cargo pkgid | cut -d# -f2 | cut -d: -f2`
GITHUB_REPO := "anistark/feluda"

# Setup development environment
setup:
    @echo "🔧 Setting up development environment..."
    @echo ""
    @echo "📝 Making hooks executable..."
    chmod +x .githooks/*
    @echo "✅ Hooks are now executable"
    @echo ""
    @echo "⚙️  Configuring git hooks path..."
    git config core.hooksPath .githooks
    @echo "✅ Git configured to use .githooks"
    @echo ""
    @echo "🎉 Setup complete!"
    @echo ""
    @echo "You can now:"
    @echo "  • Commit code (pre-commit checks will run automatically)"
    @echo "  • Run 'just test-ci' anytime to check before committing"
    @echo ""

# Build the crate
build: format lint test
    @echo "🚀 Building release version..."
    cargo build --release

# Install feluda system-wide
install: build
    @echo "📥 Installing {{CRATE_NAME}} to /usr/local/bin..."
    sudo cp target/release/{{CRATE_NAME}} /usr/local/bin/
    @echo "✅ Installation complete!"
    @echo ""
    @echo "{{CRATE_NAME}} is now available globally. Verify with:"
    @echo "  feluda --version"

# Create the crate package (to validate before publishing)
package:
    @echo "📦 Creating package for validation..."
    cargo package

# Test the release build
test-release:
    @echo "🧪 Testing the release build..."
    cargo test --release

# Create a release on GitHub
gh-release:
    @echo "📢 Creating GitHub release for version v{{VERSION}}"
    gh release create v{{VERSION}}

# Release the crate to Homebrew
homebrew-release:
    @echo "🍺 Releasing {{CRATE_NAME}} to Homebrew..."
    brew tap-new {{GITHUB_REPO}}
    brew create --tap {{GITHUB_REPO}} https://github.com/{{GITHUB_REPO}}/archive/refs/tags/{{VERSION}}.tar.gz
    brew install --build-from-source {{GITHUB_REPO}}/{{CRATE_NAME}} --formula

# Release the crate to Debian APT
debian-release:
    @echo "📦 Releasing {{CRATE_NAME}} to Debian APT..."
    debmake -b -u {{VERSION}} -n {{CRATE_NAME}}
    dpkg-buildpackage -us -uc
    dput ppa:your-ppa-name ../{{CRATE_NAME}}_{{VERSION}}_source.changes

# Sync the docs version in conf.py from Cargo.toml
sync-version:
    @echo "🔄 Syncing docs version to v{{VERSION}}..."
    sed -i.bak "s/^release = .*/release = 'v{{VERSION}}'/" "{{DOCS_SOURCE}}/conf.py"
    @rm -f "{{DOCS_SOURCE}}/conf.py.bak"
    @grep -n "^release = " "{{DOCS_SOURCE}}/conf.py"
    @echo "✅ Docs version synced. Commit the change before publishing."

SPDX_IDS := "config/spdx_license_ids.txt"
SPDX_IDS_SOURCE := "https://raw.githubusercontent.com/CycloneDX/specification/master/schema/spdx.schema.json"

# Refresh the SPDX license list SBOM writers check ids against (needs curl and jq)
update-spdx-ids:
    @echo "🔄 Fetching the SPDX license list from CycloneDX's schema..."
    @tmp=$(mktemp) && trap 'rm -f "$tmp"' EXIT && \
        grep '^#' "{{SPDX_IDS}}" > "$tmp" && \
        curl -fsSL "{{SPDX_IDS_SOURCE}}" | jq -er '.enum[]' >> "$tmp" && \
        echo "   $(grep -vc '^#' "{{SPDX_IDS}}") ids before, $(grep -vc '^#' "$tmp") after" && \
        cp "$tmp" "{{SPDX_IDS}}"
    @git diff --stat -- "{{SPDX_IDS}}"
    @echo "✅ {{SPDX_IDS}} updated. Run 'just test' before committing it."

SPDX_NAMES := "config/spdx_license_names.txt"
SPDX_NAMES_SOURCE := "https://raw.githubusercontent.com/spdx/license-list-data/main/json/licenses.json"

# Refresh the SPDX license titles registry wording is matched against (needs curl and jq)
update-spdx-names:
    @echo "🔄 Fetching the SPDX license titles from spdx/license-list-data..."
    @tmp=$(mktemp) && trap 'rm -f "$tmp"' EXIT && \
        grep '^#' "{{SPDX_NAMES}}" > "$tmp" && \
        curl -fsSL "{{SPDX_NAMES_SOURCE}}" | jq -er '.licenses | map(select(.isDeprecatedLicenseId | not)) | sort_by(.licenseId)[] | "\(.licenseId)\t\(.name)"' >> "$tmp" && \
        echo "   $(grep -vc '^#' "{{SPDX_NAMES}}") titles before, $(grep -vc '^#' "$tmp") after" && \
        cp "$tmp" "{{SPDX_NAMES}}"
    @git diff --stat -- "{{SPDX_NAMES}}"
    @echo "✅ {{SPDX_NAMES}} updated. Run 'just test' before committing it."

# Publish the crate to crates.io
publish RELEASE_TYPE="": build test-release package
    cargo publish
    @if [ -z "{{RELEASE_TYPE}}" ]; then git tag v{{VERSION}}; else git tag v{{VERSION}}-{{RELEASE_TYPE}}; fi
    @if [ -z "{{RELEASE_TYPE}}" ]; then git push origin v{{VERSION}}; else git push origin v{{VERSION}}-{{RELEASE_TYPE}}; fi

# Clean up the build artifacts
clean:
    @echo "🧹 Cleaning up build artifacts..."
    cargo clean

# Login to crates.io
login:
    @echo "🔑 Logging in to crates.io..."
    cargo login

# Run unit tests
test:
    @echo "🧪 Running unit tests..."
    cargo test

# Format code and check for lint issues
format:
    @echo "🎨 Formatting code with rustfmt..."
    cargo fmt --all
    @echo "✅ Format complete!"

# Check for lint issues without making changes
lint:
    @echo "🧹 Cleaning build artifacts to mimic CI..."
    cargo clean
    @echo "🔍 Checking code style with rustfmt..."
    cargo fmt --all -- --check
    @echo "🔬 Running clippy lints..."
    cargo clippy --all-targets --all-features -- -D warnings

# Run all checks before submitting code
check-all: format lint test
    @echo "🎉 All checks passed! Code is ready for submission."

# Benchmark harness (bench/README.md). Charts pin matplotlib so the same data draws the same SVGs.
BENCH_MATPLOTLIB := "matplotlib==3.11.2"

# Run the whole benchmark: ladder, real repositories, flags, polyglot (hours; needs BENCH_WORK)
bench:
    #!/usr/bin/env bash
    set -euo pipefail
    : "${BENCH_WORK:?set BENCH_WORK to a scratch directory outside the repository (see bench/README.md)}"
    mkdir -p "$BENCH_WORK"
    # The binary under test stays fixed for the whole study, so a resumed run measures the same build.
    if [ -z "${BENCH_BIN:-}" ] && [ ! -x "$BENCH_WORK/feluda" ]; then
        echo "⏱️ Building the release binary to benchmark..."
        cargo build --release
        cp target/release/feluda "$BENCH_WORK/feluda"
    fi
    echo "⏱️ Benchmarking ${BENCH_BIN:-$BENCH_WORK/feluda} (delete it to benchmark a new build)"
    bench/harness/setup.sh
    bench/harness/envinfo.sh
    for phase in ladder real flags polyglot; do
        echo "⏱️ Phase: $phase"
        python3 -I bench/harness/run_matrix.py "$phase"
    done
    just bench-page

# Run one benchmark cell, e.g. `just bench-cell synthetic/ruby/n10 cold`
bench-cell subject scenario *flags:
    bench/harness/run_cell.sh {{subject}} {{scenario}} {{flags}}

# Rebuild the benchmark data, charts and docs/source/performance.rst (no network)
bench-page:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ -n "$(ls -A bench/results/raw 2>/dev/null)" ]; then
        python3 -I bench/harness/collect.py
        python3 -I bench/harness/tools_summary.py
    else
        echo "📊 No bench/results/raw, using the committed results"
    fi
    uv run --quiet --no-project --with "{{BENCH_MATPLOTLIB}}" python -I bench/harness/charts.py > /dev/null
    python3 -I bench/harness/docs_page.py

# Run example projects for testing
examples:
    @echo "🧪 Running example projects for testing..."
    @echo "\n📦 Rust Example:"
    cargo run --example rust-example
    @echo "\n📦 Node.js Example:"
    @echo "Run: feluda --path examples/node-example"
    @echo "\n📦 Go Example:"
    @echo "Run: feluda --path examples/go-example"
    @echo "\n📦 Python Example:"
    @echo "Run: feluda --path examples/python-example"
    @echo "\n📦 C Example:"
    @echo "Run: feluda --path examples/c-example"
    @echo "\n📦 C++ Example:"
    @echo "Run: feluda --path examples/cpp-example"
    @echo "\n📦 Ruby Example:"
    @echo "Run: feluda --path examples/ruby-example"
    @echo "\n📦 Julia Example:"
    @echo "Run: feluda --path examples/julia-example"

# Test Feluda on all example projects
test-examples:
    @echo "🧪 Testing Feluda on all example projects..."
    @echo "\n📦 Testing Rust Example:"
    ./target/debug/feluda --path examples/rust-example || cargo run -- --path examples/rust-example
    @echo "\n📦 Testing Node.js Example:"
    ./target/debug/feluda --path examples/node-example || cargo run -- --path examples/node-example
    @echo "\n📦 Testing Go Example:"
    ./target/debug/feluda --path examples/go-example || cargo run -- --path examples/go-example
    @echo "\n📦 Testing Python Example:"
    ./target/debug/feluda --path examples/python-example || cargo run -- --path examples/python-example
    @echo "\n📦 Testing C Example:"
    ./target/debug/feluda --path examples/c-example || cargo run -- --path examples/c-example
    @echo "\n📦 Testing C++ Example:"
    ./target/debug/feluda --path examples/cpp-example || cargo run -- --path examples/cpp-example
    @echo "\n📦 Testing Ruby Example:"
    ./target/debug/feluda --path examples/ruby-example || cargo run -- --path examples/ruby-example
    @echo "\n📦 Testing Julia Example:"
    ./target/debug/feluda --path examples/julia-example || cargo run -- --path examples/julia-example

# Documentation variables
DOCS_DIR := "docs"
DOCS_SOURCE := DOCS_DIR / "source"
DOCS_BUILD := DOCS_DIR / "build"
DOCS_VENV := DOCS_DIR / ".venv"
DOCS_PYTHON := DOCS_VENV / "bin/python"
# Sphinx calls locale.setlocale(LC_ALL, "") on startup and dies if the shell
# locale isn't one macOS ships (e.g. en_IN.UTF-8). Override for docs commands only.
DOCS_LANG := env_var_or_default("FELUDA_DOCS_LANG", "en_US.UTF-8")

# Build HTML documentation
docs-build:
    @echo "📚 Building documentation..."
    LANG="{{DOCS_LANG}}" uv run --python "{{DOCS_PYTHON}}" sphinx-build -M dirhtml "{{DOCS_SOURCE}}" "{{DOCS_BUILD}}"
    @echo "✅ Documentation built at {{DOCS_BUILD}}/dirhtml/index.html"

# Serve documentation locally with live reload
docs-serve:
    @echo "🌐 Serving documentation with live reload..."
    LANG="{{DOCS_LANG}}" uv run --python "{{DOCS_PYTHON}}" sphinx-autobuild "{{DOCS_SOURCE}}" "{{DOCS_BUILD}}/dirhtml" --open-browser -b dirhtml

# Serve documentation on all interfaces (LAN / Tailscale access)
docs-host port="8000":
    @echo "🌐 Serving documentation on all interfaces (port {{port}})..."
    @echo "   Local:     http://localhost:{{port}}"
    @ipconfig getifaddr en0 2>/dev/null | sed 's|^|   LAN:       http://|;s|$|:{{port}}|' || true
    @tailscale ip -4 2>/dev/null | head -1 | sed 's|^|   Tailscale: http://|;s|$|:{{port}}|' || true
    LANG="{{DOCS_LANG}}" uv run --python "{{DOCS_PYTHON}}" sphinx-autobuild "{{DOCS_SOURCE}}" "{{DOCS_BUILD}}/dirhtml" --host 0.0.0.0 --port {{port}} -b dirhtml

# Clean documentation build artifacts
docs-clean:
    @echo "🧹 Cleaning documentation build..."
    rm -rf "{{DOCS_BUILD}}"
    @echo "✅ Documentation build cleaned"

# Install documentation dependencies
docs-setup:
    @echo "📦 Installing documentation dependencies..."
    uv venv "{{DOCS_VENV}}"
    uv pip install --python "{{DOCS_PYTHON}}" -r "{{DOCS_DIR}}/requirements.txt" sphinx-autobuild
    @echo "🩹 Patching sphinx-autobuild live reload to use the page host..."
    @# autobuild hardcodes its bind host into the reload websocket URL, so pages
    @# served via `docs-host` (0.0.0.0) try ws://0.0.0.0 and fail. Point it at
    @# window.location.host instead. Idempotent; no-op if upstream changes.
    "{{DOCS_PYTHON}}" -c "import sphinx_autobuild.middleware as m, pathlib; p = pathlib.Path(m.__file__); p.write_text(p.read_text().replace('ws://{ws_url}/websocket-reload', 'ws://\" + window.location.host + \"/websocket-reload'))"
    @echo "✅ Documentation dependencies installed"

# Check documentation for issues (lint, build warnings, links)
docs-check:
    @echo "📚 Checking documentation..."
    @echo "\n📋 1️⃣ Linting RST files with doc8..."
    LANG="{{DOCS_LANG}}" uv run --python "{{DOCS_PYTHON}}" doc8 "{{DOCS_SOURCE}}" --ignore D001
    @echo "\n✅ RST lint check passed!"
    @echo "\n🔨 2️⃣ Building docs with strict warnings..."
    LANG="{{DOCS_LANG}}" uv run --python "{{DOCS_PYTHON}}" sphinx-build -W -b html "{{DOCS_SOURCE}}" "{{DOCS_BUILD}}/html"
    @echo "\n✅ Documentation build passed!"
    @echo "\n🔗 3️⃣ Checking for broken links..."
    LANG="{{DOCS_LANG}}" uv run --python "{{DOCS_PYTHON}}" sphinx-build -b linkcheck "{{DOCS_SOURCE}}" "{{DOCS_BUILD}}/linkcheck"
    @echo "\n✅ Link check passed!"
    @echo "\n🎉 All documentation checks passed!"

# Mimic CI checks exactly as they run on GitHub Actions
test-ci:
    @echo "🔍 Running CI checks locally (format, lint, test)..."
    @echo "\n📋 1️⃣ Format check..."
    cargo fmt --all -- --check
    @echo "\n✅ Format check passed!"
    @echo "\n🔬 2️⃣ Clippy linting (with warnings as errors)..."
    cargo clippy --all-targets --all-features -- -D warnings
    @echo "\n✅ Clippy check passed!"
    @echo "\n🧪 3️⃣ Running all tests..."
    cargo test
    @echo "\n✅ All tests passed!"
    @echo "\n🎉 All CI checks passed! Ready for submission."
