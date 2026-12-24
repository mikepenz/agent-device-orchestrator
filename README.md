<h1 align="center">devq</h1>

<p align="center">
  <a href="https://github.com/mikepenz/agent-device-orchestrator/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/mikepenz/agent-device-orchestrator?include_prereleases"></a>
  <a href="LICENSE"><img alt="License: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-blue"></a>
  <a href="https://scorecard.dev/viewer/?uri=github.com/mikepenz/agent-device-orchestrator"><img alt="OpenSSF Scorecard" src="https://img.shields.io/ossf-scorecard/github.com/mikepenz/agent-device-orchestrator?label=Scorecard"></a>
  <a href="https://www.rust-lang.org/"><img alt="Rust" src="https://img.shields.io/badge/rust-CLI-orange?logo=rust"></a>
  <img alt="Platforms: macOS, Linux, Windows (compile-checked)" src="https://img.shields.io/badge/platforms-macOS%20%C2%B7%20Linux%20%C2%B7%20Windows*-lightgrey">
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="art/hero-dark.svg">
    <img src="art/hero-light.svg" width="100%" alt="Agents (Claude, Codex, Gemini, subagents) ask devq for a slot. A FIFO queue in one SQLite file hands out exclusive slots to devices such as emulator-5554, a phone and a static resource. devq live watches it all.">
  </picture>
</p>

<p align="center">
  <a href="#install">Install</a> &bull;
  <a href="#quickstart">Quickstart</a> &bull;
  <a href="#live-dashboard">Live dashboard</a> &bull;
  <a href="#documentation">Documentation</a>
</p>

**devq lets several AI agents share a few devices without getting in each other's way.** An agent asks for a device, waits its turn in a fair queue, and holds the device exclusively until its work is done.

- **Android, iOS and more.** Emulators, phones, booted iOS simulators, and [anything else you name](https://mikepenz.github.io/agent-device-orchestrator/devices.html#static).
- **No daemon.** All processes coordinate through one SQLite file in `~/.devq`.
- **Built for agents.** A bundled skill teaches them to queue. An optional hook blocks raw `adb` calls that skip it.
- **Live dashboard.** An optional desktop app shows who holds what, and who is waiting.

## Install

devq has two parts. You need the CLI; the dashboard is optional.

| | macOS | Linux | Windows |
|---|---|---|---|
| **`devq`** (CLI) | `brew install mikepenz/tap/devq` | `brew install mikepenz/tap/devq` | [`.zip`](https://github.com/mikepenz/agent-device-orchestrator/releases/latest)* |
| **`devq-live`** (dashboard app) | `brew install --cask mikepenz/tap/devq-live` | [`.deb`](https://github.com/mikepenz/agent-device-orchestrator/releases/latest), see [below](#live-dashboard) | not available |

No Homebrew? See [all install options](https://mikepenz.github.io/agent-device-orchestrator/install.html): prebuilt archives, `cargo`, and the Claude Code plugin.

## Quickstart

```sh
# 1. Teach your agents to use devq (Claude Code; see the docs for other tools)
devq skills add

# 2. See which devices are in the pool
devq devices

# 3. Run a command on the next free Android device
devq run --agent me --purpose "read model" --platform android -- adb shell getprop ro.product.model
```

`devq run` waits for a device, runs the command with `ANDROID_SERIAL` set, and releases the device afterwards.

For several steps by hand, take a slot and give it back yourself:

```sh
devq request --agent me --purpose "manual testing"   # prints "<slot> <serial>", e.g. "2 emulator-5554"
devq release 2
```

## Live dashboard

`devq-live` is a desktop app that shows devices, the queue, a timeline and past runs.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="art/dashboard-dark.png">
    <img src="art/dashboard-light.png" width="100%" alt="devq-live: three devices with holders and progress bars, a two-entry queue, a one-hour timeline, stats and the run log">
  </picture>
</p>

**macOS** (also installs the CLI if it is missing):

```sh
brew install --cask mikepenz/tap/devq-live
open -a devq-live
```

**Debian and Ubuntu:** download the `devq-live-….deb` for your CPU from the [latest release](https://github.com/mikepenz/agent-device-orchestrator/releases/latest), then:

```sh
sudo apt install ./devq-live-*.deb
devq-live
```

There is nothing to configure. The app reads the same `~/.devq` database as the CLI. More in the [dashboard guide](https://mikepenz.github.io/agent-device-orchestrator/dashboard.html).

## Documentation

| Page | What it covers |
|---|---|
| [Install](https://mikepenz.github.io/agent-device-orchestrator/install.html) | Every install option, updating, platform support |
| [Commands](https://mikepenz.github.io/agent-device-orchestrator/commands.html) | Commands, flags, exit codes |
| [Devices and config](https://mikepenz.github.io/agent-device-orchestrator/devices.html) | Android, iOS simulators, static resources, `config.toml` |
| [Live dashboard](https://mikepenz.github.io/agent-device-orchestrator/dashboard.html) | Install, reading the screen, troubleshooting, SQL |
| [Agent setup](https://mikepenz.github.io/agent-device-orchestrator/agents.html) | Skill, `AGENTS.md` snippet, enforcement hook |
| [How it works](https://mikepenz.github.io/agent-device-orchestrator/how-it-works.html) | Queue, timeouts, orphan detection |

## Development

```sh
cargo test
scripts/e2e.sh        # needs a running emulator (emulator-5554)
scripts/linux-container.sh  # Linux build, tests and smoke test (Apple `container`)
cargo run -p devq-live      # the dashboard app
python3 site/build.py       # the docs site, into site/_site
```

Contracts and phase history: [`docs/TASKS.md`](docs/TASKS.md). Dashboard design rules: [`design/NOTES.md`](design/NOTES.md).

### Supply chain

Every dependency is pinned and gated in CI (`.github/workflows/ci.yml`):

- Direct dependencies are exact pins (`=x.y.z`), checked by `scripts/check-exact-pins.sh`; `Cargo.lock` pins the rest and every build runs `--locked`.
- No crate version younger than 7 days: `scripts/check-dependency-age.sh` (diff mode on PRs, `--all` weekly). Renovate bumps pins after the same cooldown.
- `cargo deny check`: crates.io only, permissive licenses only, RustSec advisories, no wildcards (`deny.toml`). `cargo audit` runs as well.
- The Rust toolchain is pinned in `rust-toolchain.toml`, every GitHub Action is pinned to a commit SHA, and gitleaks scans for secrets.

```sh
scripts/check-exact-pins.sh && scripts/check-dependency-age.sh --all && cargo deny check && cargo audit
```

The art in `art/` is generated, not hand-captured:

```sh
python3 scripts/readme-art/hero.py        # art/hero-light.svg, art/hero-dark.svg
scripts/readme-art/screenshots.sh         # art/dashboard-*.png (needs Chrome; CHROME=... to override)
```

\* Windows is compile-checked only, see [platform support](https://mikepenz.github.io/agent-device-orchestrator/install.html#platforms).
