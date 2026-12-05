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
- **Semantic tokens** — names are coloured by what they resolve to, so a parameter reads apart from
  the state variable it shadows, and \`constant\`/\`immutable\` apart from mutable storage. 23 kinds,
  four of them outside the LSP vocabulary (\`library\`, \`error\`, \`builtin\`, \`udvt\`).
- **Hover, definition, references and rename on unfinished code** — all four resolve the word under
  the cursor instead of the enclosing node, so they survive a half-typed line and a name that
  recovery swallowed.
- **Completion in a \`using\` directive** — \`using L for\` offers libraries, \`using {f, L.f}\` offers
  functions, and an empty \`for\` target is a type slot rather than a name slot.
- **Namespace prefixes** — \`contract C is ns.\` offers the namespace's contracts, and a dangling
  \`ns.\` or \`ns.D.\` in a declaration list completes instead of offering nothing.
- **Address literals** — a written \`0x\` plus 40 hex digits is \`address\`, not the integer holding the
  same bits, and uppercase \`0X\` is rejected the way \`solc\` rejects it.
- **Named arguments where \`solc\` refuses them** — a modifier invocation and a base constructor now
  report the braced form instead of binding its keys.
- **VS Code: ships its own grammar** — syntax highlighting works without another extension, and the
  four custom token types are declared with their scopes.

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

Requires VS Code 1.91 or newer. The extension ships the Solidity grammar and language
configuration, so highlighting works without another extension.

---

${dist.trim()}

---

See the [README](https://github.com/${repository}#readme) for what each feature looks like.
`;

process.stdout.write(body);
