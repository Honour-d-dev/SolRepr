#!/usr/bin/env node
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";

const extensionRoot = resolve(import.meta.dirname, "..");
const repoRoot = resolve(extensionRoot, "..", "..");
const npm = process.platform === "win32" ? "npm.cmd" : "npm";
// The same vsce the workflow runs, run through this node so a Windows shell is not needed.
const vsce = resolve(extensionRoot, "node_modules", "@vscode", "vsce", "vsce");

function platformKey() {
    if (process.platform === "linux" && process.arch === "x64") {
        return "linux-x64";
    }
    if (process.platform === "darwin" && process.arch === "arm64") {
        return "darwin-arm64";
    }
    if (process.platform === "win32" && process.arch === "x64") {
        return "win32-x64";
    }
    return undefined;
}

const key = platformKey();
if (!key) {
    console.error(
        `unsupported platform: ${process.platform}-${process.arch}; use \`npm run package\` for the universal package`,
    );
    process.exit(1);
}

const executable = process.platform === "win32" ? "solrepr.exe" : "solrepr";
const source = resolve(repoRoot, "target", "release", executable);
if (!existsSync(source)) {
    console.error(
        `missing ${source}; run \`cargo build --release\` from the repo root first`,
    );
    process.exit(1);
}

execFileSync(npm, ["run", "compile"], { cwd: extensionRoot, stdio: "inherit" });

const version = JSON.parse(
    readFileSync(resolve(extensionRoot, "package.json"), "utf8"),
).version;
const out = resolve(extensionRoot, `solrepr-${version}-${key}.vsix`);

// Stage the set `vsce ls` reports plus the binary, exactly as CI does. Packaging from the
// extension root would sweep in whatever a previous run left behind; staging means a local
// build and a release build contain the same files.
const listed = execFileSync(
    process.execPath,
    [vsce, "ls", "--no-dependencies"],
    { cwd: extensionRoot, encoding: "utf8" },
)
    .split("\n")
    .filter(Boolean);
const stage = join(mkdtempSync(join(tmpdir(), "solrepr-vsix-")), "extension");
for (const path of listed) {
    const target = resolve(stage, path);
    mkdirSync(dirname(target), { recursive: true });
    copyFileSync(resolve(extensionRoot, path), target);
}
mkdirSync(resolve(stage, "bin", key), { recursive: true });
copyFileSync(source, resolve(stage, "bin", key, executable));

// `vsce ls` never lists .vscodeignore, so without this the staged copy makes vsce
// warn that neither .vscodeignore nor a package.json "files" entry exists. Mirror
// the root rules and re-include bin/, which is the one thing this package adds.
writeFileSync(
    resolve(stage, ".vscodeignore"),
    `${readFileSync(resolve(extensionRoot, ".vscodeignore"), "utf8")}\n!bin/**\n`,
);

execFileSync(
    process.execPath,
    [vsce, "package", "--target", key, "--no-dependencies", "--out", out],
    { cwd: stage, stdio: "inherit" },
);

console.log(`packaged ${out}`);
console.log(`install with: code --install-extension "${out}" --force`);
