# SolRepr

A semantic analyzer and language server for Solidity.

SolRepr does its own parsing(tree-sitter), name resolution, semantic analysis and type inference in-process, on an incremental engine. 
Compared with a language server that wraps the compiler, there is nothing to run, no compiler round-trip per keystroke, no project rebuild per change. 
Hover, completion and diagnostics stay fast and light on files that have not yet been compiled, no `solc` presence/configuration needed.

`solc` is planned as a completeness layer for what the analyzer deliberately leaves to the
compiler — invoked on demand, never per edit.

## Features

### Hover

Resolved types and signatures, with NatSpec and inline `///` docs rendered as markdown.

![Hover on an override whose documentation comes from its base through @inheritdoc](https://raw.githubusercontent.com/Honour-d-dev/SolRepr/master/docs/gifs/hover.gif)

`@inheritdoc` is expanded against the matching base member, so an override shows the documentation its base wrote, not the tag.

Documentation is rendered: NatSpec tags and fenced Solidity blocks reformatted and intact.

![Hover showing a library's NatSpec with a rendered code block](https://raw.githubusercontent.com/Honour-d-dev/SolRepr/master/docs/gifs/hover-docs.gif)

### Go to definition

Declarations, inherited members, and imports across packages.

![Go to definition from an override to its base declaration](https://raw.githubusercontent.com/Honour-d-dev/SolRepr/master/docs/gifs/definition.gif)

### Find references

Every spelling that denotes the symbol at the cursor, across the workspace: imports, dependency
roots and inherited members. The same engine backs rename.

### Rename

Rename a declaration and every spelling that denotes it, with `prepareRename` so the editor shows
the identifier before you commit. Declarations in dependencies stay read-only.

### Editor configuration

Comments toggle, brackets and quotes auto-close, and surrounding pairs work — from
`language-configuration.json`, contributed with the extension.

### Outline and folding

The outline and breadcrumbs come from the item tree: contracts, interfaces and libraries nest their
members, structs their fields, enums their values, in source order.

Folding covers declarations, statement blocks, import lists and multi-line comments. It reads the
syntax tree only, so a file that does not currently parse still folds.

### Completions

Scope-, type- and member-aware: locals, inherited members, builtins, `using ... for` functions
and call options. Answered from the inference tables with low latency.

Completion is also position-aware. It offers only what fits in the cursor position:

- **expressions** — values and type names (for casts)
- **types** — parameters, return parameters, `using … for`, struct fields
- **headers** — modifiers after a function's parameters; base constructors and modifiers in a
  constructor
- **inheritance** — contracts and interfaces only, never the one being declared
- **`emit` / `revert`** — events and errors respectively
- **declaration slots** — declaration snippets plus types, per container (interfaces exclude
  `constructor`/`fallback`/`receive`/`modifier`/`mapping`, libraries exclude the first four)
- **name slots** — after a complete type, nothing is offered: only a fresh identifier can follow
- **import symbols** — `import { … } from "./Dep.sol"` lists the dependency's exported symbols,
  including what it re-exports
- **import paths** — one directory level at a time, through the project's remappings, with the
  trailing `/` left to you so typing it opens the next level
- **override lists** — `override(…)` offers only the base contracts that define the member


![Completion of a contract's members and a call's named arguments](https://raw.githubusercontent.com/Honour-d-dev/SolRepr/master/docs/gifs/completion.gif)

Builtins and inherited members come from the same tables — `push` and `pop` on an array:

![Builtin completion on an array](https://raw.githubusercontent.com/Honour-d-dev/SolRepr/master/docs/gifs/completion-builtins.gif)

### Diagnostics

Semantic errors in real time as you type: unresolved names, failed conversions, mutability and
payability violations etc.

![A missing override reported with its related locations, then resolved](https://raw.githubusercontent.com/Honour-d-dev/SolRepr/master/docs/gifs/diagnostics.gif)

An error names the related locations it was decided from — here the two base declarations that
must appear in the override list — and clears as soon as the list matches.

### Inspection

The lowered HIR and the parsed AST for the current selection, from the command palette.


## Framework support

SolRepr discovers the project from the files already there and resolves imports the way the
framework does — no configuration.

| Layout | Support |
| --- | --- |
| Foundry (`foundry.toml`, `lib/`, remappings) | yes |
| Hardhat (`hardhat.config.*`, `node_modules`) | yes |
| Hybrid Foundry + Hardhat | yes |
| npm / `remappings.txt` | yes |
| Multi-root workspaces | yes |
| Standalone `.sol` files | yes |

## Not yet

Planned:

- Signature help
- Workspace symbols
- `solc` as a completeness layer — on demand, never per edit

## Semantic highlighting

The server emits tokens for 23 kinds, resolved from the analysis rather than the syntax, so a
shadowed parameter is coloured apart from the state variable of the same name.

`library`, `error`, `builtin` and `udvt` are outside the LSP vocabulary. The extension declares them
in `contributes.semanticTokenTypes` with a `superType`, and maps them to `entity.name.type.library`,
`entity.name.type.error`, `entity.name.function` and `entity.name.type`.

## Grammar

`syntaxes/solidity.json` is the TextMate grammar, vendored from
[juanfranblanco/vscode-solidity](https://github.com/juanfranblanco/vscode-solidity) under the MIT
licence in `syntaxes/LICENSE.txt` (© 2015-2025 Juan Blanco).

## Requirements

- VS Code 1.91 or newer.
- **Ships the Solidity language**, grammar and language configuration, so highlighting works without
  another extension. VS Code keeps one grammar per language id, so an extension that also provides
  `solidity` competes with this one for it, and only one of them is used.
- **The universal package ships no server binary.** Install the platform package for
  `linux-x64`, `darwin-arm64` or `win32-x64`, or build the server yourself with the command in
  [Build server binary from source](https://github.com/Honour-d-dev/SolRepr#build-server-binary-from-source)
  — it lands in `~/.cargo/bin`, which SolRepr probes directly.

## Settings

| Setting | Default | Description |
| --- | --- | --- |
| `solrepr.serverPath` | `""` | Path to the server binary. Overrides the bundled copy, `PATH`, and `~/.cargo/bin`. |
| `solrepr.trace.server` | `"verbose"` | LSP trace level: `off`, `messages`, `verbose`. |

## Commands

- **SolRepr: View HIR (Lowered)** — show the lowered HIR for the selection.
- **SolRepr: View AST (Named Tree)** — show the tree-sitter AST for the selection.

## Source

https://github.com/Honour-d-dev/SolRepr
