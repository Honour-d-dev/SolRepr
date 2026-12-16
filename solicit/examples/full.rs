use std::path::PathBuf;

use semver::Version;
use solicit::schema::{
    BytecodeHash, DebugSettings, EvmVersion, MetadataSettings, Optimizer, OutputSelector, RevertStrings, StandardJSONInput,
};
use solicit::{Solc, Stores, installed};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let stores = Stores::from_env();

    println!("discovered compilers:");
    for compiler in installed(&stores) {
        println!("  {}  {}  ({})", compiler.version, compiler.path.display(), compiler.store.name());
    }

    let mut solc = Solc::new(&stores, &Version::new(0, 8, 28))?;
    println!("using {} at {}", solc.version(), solc.path().display());

    // Configuration happens once. Everything set here applies to every
    // compile this compiler runs.
    let root = std::env::current_dir()?;
    configure(&mut solc, root, false);

    // Sources are the per-compile input; building the map is the schema
    // crate's job, so the input builder is the convenient way in.
    let source = |greeting: &str| {
        format!(
            r#"
            pragma solidity ^0.8.28;

            contract Greeter {{
                string public greeting = "{greeting}";
            }}
            "#
        )
    };
    let sources = |content: String| StandardJSONInput::new().add_source("src/Greeter.sol", content).sources;

    let result = solc.compile(sources(source("hello")))?;
    report(&result);

    // The second compile changes only the sources; nothing is reconfigured.
    let result = solc.compile(sources(source("goodbye")))?;
    report(&result);

    Ok(())
}

// `allow_paths` grants disk reads and `no_import_callback` forbids them, so
// one configuration chooses one policy rather than carrying both flags.
fn configure(solc: &mut Solc, root: PathBuf, allow_disk_reads: bool) {
    let config = solc.config_mut();
    config.root = Some(root.clone());
    config.include_paths = vec![root.clone()];
    if allow_disk_reads {
        config.allow_paths = vec![root];
    } else {
        config.no_import_callback = true;
    }

    // The output-selection builder lives on the schema crate's input type,
    // so the settings are built there and moved into the configuration.
    let mut settings = StandardJSONInput::new()
        .output_selection(
            vec![
                OutputSelector::Abi,
                OutputSelector::Metadata,
                OutputSelector::StorageLayout,
                OutputSelector::EvmBytecodeObject,
            ],
            vec![OutputSelector::Ast],
        )
        .settings;

    settings.optimizer = Some(Optimizer {
        enabled: Some(true),
        runs: Some(200),
        details: None,
    });
    settings.evm_version = Some(EvmVersion::Cancun);
    settings.via_ir = Some(false);
    settings.metadata = Some(MetadataSettings {
        append_cbor: Some(true),
        use_literal_content: Some(false),
        bytecode_hash: Some(BytecodeHash::Ipfs),
    });
    settings.debug = Some(DebugSettings {
        revert_strings: Some(RevertStrings::Default),
        debug_info: None,
    });
    settings.remappings = Some(vec!["forge-std/=lib/forge-std/src/".to_owned()]);

    config.settings = settings;
}

fn report(result: &solicit::CompileOutput) {
    println!("exit status: {:?}", result.status);
    if !result.stderr.trim().is_empty() {
        eprintln!("stderr:\n{}", result.stderr);
    }

    if let Some(errors) = &result.output.errors {
        for diagnostic in errors {
            print!("{}: {}", diagnostic.severity.as_str(), diagnostic.message);
            if let Some(location) = &diagnostic.source_location {
                print!(" [{}:{}:{}]", location.file.display(), location.start, location.end);
            }
            println!();
        }
    }

    for (file, contracts) in &result.output.contracts {
        for (name, contract) in contracts {
            let abi_items = contract.abi.as_ref().map_or(0, |abi| abi.items.len());
            let bytecode_hex = contract
                .evm
                .as_ref()
                .and_then(|evm| evm.bytecode.as_ref())
                .and_then(|bytecode| bytecode.object.as_ref())
                .map_or(0, |object| object.len());
            println!(
                "{}::{name}: {abi_items} ABI items, {bytecode_hex} bytecode hex characters",
                file.display()
            );
        }
    }
}
