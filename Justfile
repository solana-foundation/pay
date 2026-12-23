mod rs 'rust/Justfile'
mod ts 'typescript/Justfile'

default:
    @just --list --unsorted

# Run a workspace binary, forwarding subcommands.
# Examples:
#   just run pay whoami
#   just run pay accounts
#   just run pay account new ludo
run BIN *ARGS:
    cd rust && cargo run -p {{BIN}} -- {{ARGS}}

# Install a target: `just install pay`, `just install pay <cargo install args...>`, `just install deps`
[positional-arguments]
install *args:
    #!/usr/bin/env bash
    set -euo pipefail

    if [ "$#" -eq 0 ]; then
        target='deps'
    else
        target="$1"
        shift
    fi

    build_webui() {
        if [ -n "${PAY_PDB_DIST:-}" ]; then
            echo "Using prebuilt web UI assets from PAY_PDB_DIST=${PAY_PDB_DIST}"
            return
        fi
        cd web-ui
        pnpm install --frozen-lockfile
        pnpm build
        cd ..
    }

    case "${target}" in
        pay)
            {{ just_executable() }} _check-native-build-deps
            build_webui
            if [ "$#" -gt 0 ]; then
                cargo install "$@"
            else
                cd rust && cargo cli-install
            fi
            ;;
        deps)
            if [ "$#" -gt 0 ]; then
                echo "install deps does not accept extra arguments"
                exit 1
            fi
            cd typescript && pnpm install
            cd ../rust && cargo fetch
            ;;
        *)
            echo "Unknown target: ${target}"
            echo "Usage: just install pay [cargo install args...] | just install deps"
            exit 1
            ;;
    esac

# Update a target: `just update pay`
update target:
    #!/usr/bin/env bash
    set -euo pipefail

    case "{{ target }}" in
        pay)
            git pull
            just install pay
            pay setup --update
            ;;
        *)
            echo "Unknown update target: {{ target }}"
            echo "Usage: just update pay"
            exit 1
            ;;
    esac

# Lint everything
lint:
    cd typescript && pnpm --filter @solana/pay lint
    cd rust && cargo clippy --workspace --all-targets -- -D warnings
    node agent-plugins/build.mjs check

# Package the hosted connector for every marketplace: `just connectors sync`,
# `just connectors check`, `just connectors dist <dir>`
connectors *ARGS:
    node agent-plugins/build.mjs {{ARGS}}

# Test everything
test:
    cd typescript && pnpm --filter @solana/pay test
    cd rust && cargo test --workspace

# Build the pinned local payment-program fixture (downloads source, no deployment).
deployment-test-program:
    python3 -B rust/crates/integration/scripts/build_payment_channels.py

# Check local runner isolation and timeout cleanup without a validator.
deployment-test-safety:
    python3 -B -m unittest discover -s rust/crates/integration/scripts -p 'test_*.py'

# Exercise deployment payments on disposable loopback Surfpool and Redis.
deployment-test:
    python3 -B rust/crates/integration/scripts/run_deployment_e2e.py

# Build a target: `just build`, `just build pay`, `just build web-ui`
build target='all':
    #!/usr/bin/env bash
    set -euo pipefail

    build_webui() {
        if [ -n "${PAY_PDB_DIST:-}" ]; then
            echo "Using prebuilt web UI assets from PAY_PDB_DIST=${PAY_PDB_DIST}"
            return
        fi
        cd web-ui
        pnpm install --frozen-lockfile
        pnpm build
        cd ..
    }

    case "{{ target }}" in
        all)
            cd typescript && pnpm --filter @solana/pay build && cd ..
            {{ just_executable() }} _check-native-build-deps
            build_webui
            cd rust && cargo build --release
            ;;
        pay)
            {{ just_executable() }} _check-native-build-deps
            build_webui
            cd rust && cargo build --release
            ;;
        web-ui|pdb)
            build_webui
            ;;
        rust)
            {{ just_executable() }} _check-native-build-deps
            cd rust && cargo build --release
            ;;
        typescript|ts)
            cd typescript && pnpm --filter @solana/pay build
            ;;
        *)
            echo "Unknown build target: {{ target }}"
            echo "Usage: just build [all|pay|web-ui|rust|typescript]"
            exit 1
            ;;
    esac

_check-native-build-deps:
    #!/usr/bin/env bash
    set -euo pipefail

    missing=()
    for tool in cc make cmake; do
        if ! command -v "${tool}" >/dev/null 2>&1; then
            missing+=("${tool}")
        fi
    done

    if [ "${#missing[@]}" -eq 0 ]; then
        exit 0
    fi

    echo "Missing native build tool(s): ${missing[*]}"
    echo
    echo "pay currently builds native TLS/compression dependencies through Pingora/rustls."
    case "$(uname -s)" in
        Darwin)
            echo "Install Xcode Command Line Tools for cc/make:"
            echo "  xcode-select --install"
            echo "Install CMake with Homebrew:"
            echo "  brew install cmake"
            ;;
        Linux)
            echo "Debian/Ubuntu:"
            echo "  sudo apt-get install build-essential cmake pkg-config"
            echo "Fedora:"
            echo "  sudo dnf install gcc gcc-c++ make cmake pkgconf-pkg-config"
            ;;
        *)
            echo "Install a C compiler, make, and cmake for your platform."
            ;;
    esac
    exit 1

# Format everything
fmt:
    cd typescript && pnpm --filter @solana/pay fmt
    cd rust && cargo fmt --check

# Full CI — lint, typecheck, test, build
ci: lint test build
    cd typescript && pnpm --filter @solana/pay typecheck
    cd typescript && pnpm --filter @solana/pay test:types
