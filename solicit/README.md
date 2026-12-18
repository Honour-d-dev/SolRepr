# SOLiCit

A small Rust driver for the Solidity compiler.

`solicit` finds compiler binaries, verifies the exact version they report, optionally installs a
missing version, runs `solc --standard-json`, and returns typed compiler output together with the
process status and stderr.

## Description

solc is a batch compiler: a binary that reads `--standard-json` from stdin, writes the result to
stdout, and exits. `solicit` adapts that process interface into an ordinary Rust library call —
binary discovery, exact-version verification, process spawning, and output decoding — so solc can
be used in Rust like a library. Hence the name SOLiCit — soliciting solc.

It owns the invocation boundary and nothing else.

## Finding a compiler

Discovery checks, in order: svm/Foundry, solc-select, Hardhat's compiler cache, and `PATH`.

- `Stores::from_env()` reads those locations.
- `installed(&stores)` lists discovered compilers, newest first.
- `Solc::new(&stores, &version)` selects one exact version and verifies it with `--version`.
- `Solc::at_path(path)` verifies one explicit executable.

The default build never downloads anything: a missing version is `Error::NotFound`. Enabling the
`install` feature allows `Solc::new` to download a missing compiler through `svm-rs`.

## Compiling

```rust
use semver::Version;
use solicit::schema::{OutputSelector, StandardJSONInput};
use solicit::{Solc, Stores};

fn compile(source_text: &str, project_root: std::path::PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let stores = Stores::from_env();
    let mut solc = Solc::new(&stores, &Version::new(0, 8, 28))?;

    // Configuration is set once and applies to every compile.
    solc.config_mut().root = Some(project_root);
    solc.config_mut().no_import_callback = true;
    solc.config_mut().settings =
        StandardJSONInput::new().output_selection(vec![OutputSelector::Abi], vec![]).settings;

    // Sources are the only per-compile input.
    let sources = StandardJSONInput::new().add_source("src/C.sol", source_text).sources;
    let output = solc.compile(sources)?;

    if let Some(errors) = &output.output.errors {
        for diagnostic in errors {
            eprintln!("{}: {}", diagnostic.severity.as_str(), diagnostic.message);
        }
    }

    Ok(())
}
```

Standard JSON types are re-exported under `solicit::schema`. The configuration is a plain struct
of public fields — language, settings, root, include paths, allow paths, and the import-callback
policy — tuned one field at a time through `solc.config_mut()`. When the same binary serves two
projects or two configurations, clone the `Solc`; cloning does not re-verify it.

## Cancellation

For finer control, `Solc::start_compile(sources)` returns a `CompileHandle`.
`cancel()` can be used to kill the process if its still running thread. 
`wait()` waits and returns the output, or `Error::Cancelled` if the process is killed.
`handle_token()` clones cancel-token.

[`examples/full.rs`](examples/full.rs) shows the public API end to end: discovery, exact-version
selection, compiler settings, output selection, include paths, `allow_paths` /
`no_import_callback`, diagnostics, and artifacts.

## Behavior

- The default configuration compiles Solidity with the optimizer enabled at 200 runs and requests
  no artifacts — diagnostics only. Output selection, the EVM version, and everything else are
  solc's own per-release defaults unless set; nothing is silently rewritten before the input is
  sent.
- Versions are exact: the API takes `semver::Version`, never a range or alias.
- Compilation errors are data; only process failures are `Error`s.
- Solicit does not install a missing solc unless `install` was enabled.
