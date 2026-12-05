# Changelog

## 0.1.6 — 2026-12-05

- Semantic tokens: 23 kinds resolved from the analysis, so a parameter reads apart from the state
  variable it shadows, and `constant`/`immutable` apart from mutable storage.
- Hover, definition, references and rename resolve the word under the cursor, so they keep working on
  a half-typed line and on a name that recovery swallowed.
- Completion in a `using` directive: libraries for `using L for`, functions for `using {f, L.f}`, and
  an empty target is a type slot.
- Namespace prefixes: `contract C is ns.` offers the namespace's contracts, and a dangling `ns.` or
  `ns.D.` in a declaration list completes.
- A written `0x` plus 40 hex digits is `address`, not the integer with the same bits; uppercase `0X`
  is rejected as `solc` rejects it.
- Named arguments are refused for a modifier invocation and a base constructor, where `solc` refuses
  them.
- Ships a TextMate grammar and the language configuration, so highlighting works without another
  extension; the four custom token types are declared with their scopes.

## 0.1.5 — 2026-12-01

First release.

- Completion, hover, definition, references, rename, document symbols, folding and diagnostics, from
  in-process parsing, name resolution and type inference — no `solc` process runs as you type.
- Workspace discovery for Foundry, Hardhat, npm and `remappings.txt`, multi-root included.
- Named arguments resolve to the parameter, field or call option they name, and rename follows them
  into every importing file.
- Position encoding is negotiated with the client (`utf-8`, `utf-16`, `utf-32`) instead of assumed.
