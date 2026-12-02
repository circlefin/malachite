# Contributing to Malachite

Thank you for your interest in contributing to Malachite, a Byzantine Fault Tolerant (BFT) consensus engine written in Rust.

This document provides guidelines and instructions to help you set up your development environment and contribute to the project.

## Table of Contents

- [Scope of Contributions](#scope-of-contribution)
- [Setup](#setup)
  - [Prerequisites](#prerequisites)
  - [Environment Setup](#environment-setup)
- [Building the Project](#building-the-project)
- [Running Tests](#running-tests)
  - [Unit Tests](#unit-tests)
  - [Integration Tests](#integration-tests)
  - [Model-Based Tests (MBT)](#model-based-tests-mbt)
- [Code Style and Guidelines](#code-style-and-guidelines)
- [Release Notes](#release-notes)
- [Breaking Changes](#breaking-changes)
- [Pull Request Process](#pull-request-process)
- [Continuous Integration](#continuous-integration)

## Scope of Contributions

Please make sure to [read the corresponding section in CONTRIBUTING.md](/CONTRIBUTING.md#scope-of-contribution).

## Setup

### Prerequisites

To build and test Malachite, you need the following tools:

- **Rust**: Install [rustup](https://rustup.rs/). The Rust version is pinned in [`rust-toolchain.toml`](rust-toolchain.toml), and rustup installs it on the first build.
- **Node.js**: Required for running [Quint](https://quint-lang.org)
- **Quint**: A formal specification language used for our model-based tests
- **cargo-nextest**: An improved test runner for Rust

### Environment Setup

1. **Install Rust**:

   Via [rustup.rs](https://rustup.rs):

   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   ```

2. **Install Node.js**: (only required for running model-based tests)

   Follow the instructions at [nodejs.org](https://nodejs.org/) or use a version manager:

   ```bash
   # Using nvm
   curl -o- https://raw.githubusercontent.com/nvm-sh/nvm/v0.40.1/install.sh | bash
   nvm install 21
   nvm use 21
   ```

3. **Install Quint**: (only required for running model-based tests)

   ```bash
   npm install -g @informalsystems/quint
   ```

4. **Install cargo-nextest**:

   ```bash
   cargo install cargo-nextest
   ```

5. **Fork and clone the repository**:

   ```bash
   git clone https://github.com/USERNAME/malachite.git
   cd malachite/code
   ```

> [!NOTE]
> If you do not intend to contribute code and just want to play around with the codebase,
> you can just clone the repository directly: `git clone https://github.com/circlefin/malachite.git`

## Building the Project

To build the project, run:

```bash
cargo build
```

## Running Tests

We have several categories of tests that help ensure the quality and correctness of our code.

### Unit and Integration Tests

```bash
cargo all-tests
```

Or run specific integration tests:

1. **Discovery**:

   ```bash
   cargo nextest run -p arc-malachitebft-discovery-test
   ```

2. **Test app**:

   ```bash
   cargo nextest run -p arc-malachitebft-test
   ```

> [!IMPORTANT]
> For the integration tests to run successfully it is important to ensure that only one integration test is running at a time,
> by supplying the `--test-threads=1` flag to `cargo-nextest`. This is done automatically via the `code/.config/nextest.toml` configuration file,
> but can be overridden from the command line if needed.

> [!TIP]
> If you are on a Linux-based system, you can use [`cargo-maelstrom`](https://github.com/maelstrom-software/maelstrom) to run each test in isolation, concurrently.
>
> ```bash
> cargo install cargo-maelstrom
> cargo maelstrom --slots 16
> ```

### Test Placement

Keep a self-contained test of a data structure, helper, or private implementation detail in an inline `#[cfg(test)]` module. Put tests that exercise public APIs across modules or components in the crate's `tests/` directory. Apply this convention to every new test and correct a mismatched test in any implementation area a PR touches. The [testing notes](docs/testing/README.md#test-placement) contain examples and more detail.

### Model-Based Tests (MBT)

Model-based tests use formal specifications to generate test scenarios and validate system behavior against them.

To run model-based tests:

```bash
cargo mbt
```

## Code Style and Guidelines

We follow Rust's official style guidelines. Before submitting your code, please ensure:

1. **Format your code** using `rustfmt`:

   ```bash
   cargo fmt
   ```

2. **Run Clippy** to catch common mistakes and ensure code quality:

   ```bash
   cargo lint
   ```

## Release Notes

Each user-visible change needs a release note. A release note is a small file in [`.release-notes/`](.release-notes/README.md). Do not edit `RELEASE_NOTES.md` directly. When we prepare a release, [Towncrier](https://towncrier.readthedocs.io/) builds `RELEASE_NOTES.md` from these files.

Changes to CI or documentation only, and refactors that do not change behavior, do not need a release note.

Run these commands from the repository root:

1. Install Towncrier:

   ```bash
   python3 -m pip install towncrier==25.8.0
   ```

2. Create the release note. Replace the ticket and the component:

   ```bash
   towncrier create -c "Describe the change for users of Malachite" PROJ-1234.engine.md
   ```

3. Preview the next release notes. This command does not change files:

   ```bash
   towncrier build --draft --version 0.0.0
   ```

4. Commit the new file together with your change.

The [release notes guide](.release-notes/README.md) explains how to name the file and what to write in it.

## Breaking Changes

If a change breaks the public API of a crate, also add a breaking change file in [`.breaking-changes/`](.breaking-changes/README.md). Do not edit `BREAKING_CHANGES.md` directly. Towncrier builds it from these files with its own configuration, `towncrier-breaking.toml`.

Use the same steps as for release notes, and add `--config towncrier-breaking.toml` to each `towncrier` command:

```bash
towncrier create --config towncrier-breaking.toml -c "Describe what users must change" PROJ-1234.core-types.md
towncrier build --config towncrier-breaking.toml --draft --version 0.0.0
```

The [breaking changes guide](.breaking-changes/README.md) explains how to name the file and what to write in it.

## Pull Request Process

1. **Fork the repository** and create your branch from `main`.
2. **Make your changes** and ensure all tests pass.
3. **Update documentation** as needed.
4. **Add a release note** if the change is visible to users, and a breaking change if it breaks the public API. See [Release Notes](#release-notes) and [Breaking Changes](#breaking-changes).
5. **Submit a pull request** with a clear description of the changes and any relevant issue numbers.
6. **Address any feedback** from code reviewers.

When submitting a PR, our CI will automatically run all tests, Clippy checks, and formatting verification.

## Continuous Integration

We use GitHub Actions for continuous integration. The following checks run on every PR:

- **Unit Tests**: Ensures individual components work correctly.
- **Integration Tests**: Validates component interactions.
- **Model-Based Tests**: Checks against formal specifications.
- **Clippy**: Catches common Rust mistakes and enforces best practices.
- **Formatting**: Ensures consistent code style with rustfmt.
- **Release Notes**: Renders the release notes and breaking changes with Towncrier when a PR changes them.

---

Thank you for contributing to Malachite! If you have any questions, feel free to open an issue or ask the maintainers.
