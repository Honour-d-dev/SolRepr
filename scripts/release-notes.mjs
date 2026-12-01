#!/usr/bin/env node
// Assembles a release body: what the release contains, how to install the extension, then
// cargo-dist's generated server notes. Idempotent — dist's body comes from the release's own
// manifest, so re-running the workflow rewrites rather than appends.
// usage: scripts/release-notes.mjs <version> <tag> <dist-manifest.json>
import { readFileSync } from "node:fs";

const [version, tag, manifestPath] = process.argv.slice(2);
if (!version || !tag || !manifestPath) {
    console.error(
        "usage: scripts/release-notes.mjs <version> <tag> <dist-manifest.json>",
    );
    process.exit(1);
}

const repository = process.env.GITHUB_REPOSITORY ?? "Honour-d-dev/SolRepr";
const base = `https://github.com/${repository}/releases/download/${tag}`;

let dist = "";
try {
    dist = JSON.parse(readFileSync(manifestPath, "utf8")).announcement_github_body ?? "";
} catch (error) {
    console.error(`could not read ${manifestPath}: ${error.message}`);
    process.exit(1);
}

const vsix = (target, platform) => {
    const name = `solrepr-${version}-${target}.vsix`;
    return `| [${name}](${base}/${name}) | ${platform} |`;
};

const body = `## SolRepr ${version}

A semantic analyzer and language server for Solidity. Parsing, name resolution and type
inference run in-process, so nothing is compiled and no \`solc\` process runs as you type.

### What's in this release
- **Named arguments** — the keys of \`f({x: 1})\` and \`S({a: 1})\` now resolve to the parameter, field
  or call option they name, so hover, definition, references and rename all follow them.
- **Rename across files** — renaming a parameter edits its named-argument keys in every importing
  file, not only in the declaration's own file.
- **Position encoding** — the server negotiates \`utf-8\`, \`utf-16\` or \`utf-32\` with the client
  instead of assuming \`utf-16\`, so positions stay correct for every client and non-ASCII source.
- **Dot completion in type paths** — \`Lib.\` offers the prefix's members in parameters, return types,
  state variables, mapping values, array elements, \`using … for\` and base lists.
- **position-aware member filtering** — a type position offers only types and a base list only contracts
  and interfaces, so a prefix's functions no longer crowd the list.

### VS Code extension

| File | Platform |
| --- | --- |
${vsix("linux-x64", "Linux x64")}
${vsix("darwin-arm64", "Apple Silicon macOS")}
${vsix("win32-x64", "x64 Windows")}
${vsix("universal", "Universal — set `solrepr.serverPath`, or put `solrepr` on `PATH`")}

Install it either way:

- **From the UI** — open the Extensions view, open the **More Actions** menu (the \`...\` button
  at the top of the view), choose **Install from VSIX…**, then pick the file for your platform.
- **From the command line**:

\`\`\`bash
code --install-extension solrepr-${version}-<platform>.vsix
\`\`\`

Requires VS Code 1.91 or newer. SolRepr ships no grammar and no colours — pair it with
[Solidity Language & Themes](https://marketplace.visualstudio.com/items?itemName=tintinweb.vscode-solidity-language)
for syntax highlighting.

---

${dist.trim()}

---

See the [README](https://github.com/${repository}#readme) for what each feature looks like.
`;

process.stdout.write(body);
