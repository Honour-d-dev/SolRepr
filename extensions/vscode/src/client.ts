import * as fs from "fs";
import * as path from "path";
import * as vscode from "vscode";
import {
    LanguageClient,
    LanguageClientOptions,
    ServerOptions,
    Trace,
} from "vscode-languageclient/node";

type ServerSource = "setting" | "bundled" | "path" | "cargo" | "dev";

export interface ResolvedServer {
    path: string;
    source: ServerSource;
}

export interface ClientChannels {
    output: vscode.OutputChannel;
    trace: vscode.LogOutputChannel;
}

let client: LanguageClient | undefined;

function executableName(): string {
    return process.platform === "win32" ? "solrepr.exe" : "solrepr";
}

function platformKey(): string | undefined {
    const arch =
        process.arch === "x64" ? "x64" : process.arch === "arm64" ? "arm64" : undefined;
    if (!arch) {
        return undefined;
    }
    switch (process.platform) {
        case "linux":
            return `linux-${arch}`;
        case "darwin":
            return `darwin-${arch}`;
        case "win32":
            return `win32-${arch}`;
        default:
            return undefined;
    }
}

function findOnPath(name: string): string | undefined {
    const mode = process.platform === "win32" ? fs.constants.F_OK : fs.constants.X_OK;
    for (const dir of (process.env.PATH ?? "").split(path.delimiter)) {
        if (!dir) {
            continue;
        }
        const candidate = path.join(dir, name);
        try {
            fs.accessSync(candidate, mode);
            return candidate;
        } catch {
            // Not executable or not present; keep looking.
        }
    }
    return undefined;
}

/// `cargo install` writes here, and a GUI-launched editor frequently does not
/// inherit the shell `PATH` that would otherwise make it visible — macOS from
/// the Dock, Windows from Start.
function findInCargoBin(name: string): string | undefined {
    const home = process.env.CARGO_HOME ?? process.env.HOME ?? process.env.USERPROFILE;
    if (!home) {
        return undefined;
    }
    const candidate = path.join(home, "bin", name);
    const mode = process.platform === "win32" ? fs.constants.F_OK : fs.constants.X_OK;
    try {
        fs.accessSync(candidate, mode);
        return candidate;
    } catch {
        return undefined;
    }
}

/// The workspace build a development host runs, debug first — the profile
/// `cargo build` writes there.
function findDevBuild(context: vscode.ExtensionContext): string | undefined {
    const root = path.resolve(context.extensionPath, "..", "..");
    const candidates = [
        path.join(root, "target", "debug", executableName()),
        path.join(root, "target", "release", executableName()),
        path.join(root, "solrepr", "target", "debug", executableName()),
    ];
    return candidates.find((candidate) => fs.existsSync(candidate));
}

///@notice Resolves the server binary: explicit setting, a development build in a
/// development host, bundled copy, PATH, then the cargo bin directory. Throws
/// with instructions when none is found. Version skew is reported after the
/// handshake, not here, so an out-of-date binary still starts and can say so.
function resolveServerPath(context: vscode.ExtensionContext): ResolvedServer {
    const version = context.extension.packageJSON.version as string;
    const executable = executableName();

    const configuredPath = vscode.workspace
        .getConfiguration("solrepr")
        .get<string>("serverPath");
    if (configuredPath && configuredPath.trim().length > 0) {
        return { path: configuredPath, source: "setting" };
    }

    const isDev = context.extensionMode === vscode.ExtensionMode.Development;
    // The workspace build is the one being edited, so it outranks an installed
    // copy on PATH or a bundled binary.
    const devBuild = isDev ? findDevBuild(context) : undefined;
    if (devBuild) {
        return { path: devBuild, source: "dev" };
    }

    const key = platformKey();
    if (key) {
        const bundled = context.asAbsolutePath(
            path.join("bin", key, executable),
        );
        if (fs.existsSync(bundled)) {
            return { path: bundled, source: "bundled" };
        }
    }

    const onPath = findOnPath(executable);
    const fallback = onPath ?? findInCargoBin(executable);
    if (fallback) {
        return { path: fallback, source: onPath ? "path" : "cargo" };
    }

    throw new Error(
        isDev
            ? `solrepr binary not found. Run \`cargo build\` at the repo root, set "solrepr.serverPath", or put "${executable}" on PATH.`
            : `solrepr has no binary for ${key ?? process.platform}, and no ${executable} on PATH or in ~/.cargo/bin.\n\nInstall the platform package for this machine, or build the server from source:\n\ncargo install --git https://github.com/Honour-d-dev/SolRepr --tag v${version} --locked\n\nThis needs Rust (https://rustup.rs); the binary lands in ~/.cargo/bin, which SolRepr probes directly. Or set "solrepr.serverPath".`,
    );
}

/// The language client writes server stderr through `outputChannel.error`, and
/// a `LogOutputChannel` decorates every line with a timestamp and a severity.
/// Routing each level through `appendLine` keeps the server's own formatting.
function asLogChannel(channel: vscode.OutputChannel): vscode.LogOutputChannel {
    const line = (message: string) => channel.appendLine(message);
    return Object.assign(channel, {
        logLevel: vscode.LogLevel.Trace,
        onDidChangeLogLevel: new vscode.EventEmitter<vscode.LogLevel>().event,
        trace: line,
        debug: line,
        info: line,
        warn: line,
        error: line,
    });
}

/// Warn when the server build version does not match the installed extension version.
function warnOnVersionSkew(
    context: vscode.ExtensionContext,
    resolved: ResolvedServer,
    serverVersion: string | undefined,
    channels: ClientChannels,
): void {
    const extensionVersion = context.extension.packageJSON.version as string;
    if (serverVersion === extensionVersion) {
        return;
    }

    const message = `SolRepr ${serverVersion ?? "unknown version"} at ${resolved.path} (${resolved.source}) does not match extension ${extensionVersion}.`;
    channels.output.appendLine(message);
    if (context.extensionMode === vscode.ExtensionMode.Development) {
        return;
    }
    void vscode.window.showWarningMessage(message, "Show Output").then((choice) => {
        if (choice) {
            channels.output.show();
        }
    });
}

export async function startClient(
    context: vscode.ExtensionContext,
    channels: ClientChannels,
): Promise<LanguageClient | undefined> {
    let resolved: ResolvedServer;
    try {
        resolved = resolveServerPath(context);
    } catch (error) {
        const msg = String(error);
        channels.output.appendLine(msg);
        vscode.window.showErrorMessage(msg);
        return undefined;
    }

    const serverPath = resolved.path;
    const config = vscode.workspace.getConfiguration("solrepr");
    const traceSetting = config.get<"off" | "messages" | "verbose">(
        "trace.server",
        "verbose",
    );
    channels.output.appendLine("Activating SolRepr extension...");
    channels.output.appendLine(`Resolved server path: ${serverPath} (${resolved.source})`);
    channels.output.appendLine(`Configured trace.server: ${traceSetting}`);
    // The channel stays in the Output dropdown; activating the extension must
    // not steal the panel from whatever the user was reading.

    if (!fs.existsSync(serverPath)) {
        const msg = `SolRepr server not found at ${serverPath}. Build it first (cargo build).`;
        channels.output.appendLine(msg);
        vscode.window.showErrorMessage(msg);
        return undefined;
    }

    const isDev = context.extensionMode === vscode.ExtensionMode.Development;
    // The level is the only cache-logging knob: `debug` shows misses, `trace`
    // adds hits and blocks. A release binary installs no subscriber at all, so
    // this only has an effect on a development build.
    const env = { ...process.env };
    env.RUST_LOG = isDev ? "solrepr=debug" : "solrepr=info";

    const serverOptions: ServerOptions = {
        command: serverPath,
        args: [],
        options: { env },
    };

    const clientOptions: LanguageClientOptions = {
        documentSelector: [
            { scheme: "file", language: "solidity" },
            { scheme: "file", pattern: "**/*.sol" },
        ],
        outputChannel: asLogChannel(channels.output),
        traceOutputChannel: channels.trace,
    };

    client = new LanguageClient(
        "solrepr",
        "SolRepr",
        serverOptions,
        clientOptions,
    );

    try {
        await client.start();
        const traceLevel =
            traceSetting === "verbose"
                ? Trace.Verbose
                : traceSetting === "messages"
                  ? Trace.Messages
                  : Trace.Off;
        await client.setTrace(traceLevel);
        // The handshake is the first moment the server's own version is known,
        // and the only place it can be compared with the manifest's.
        const serverVersion = client.initializeResult?.serverInfo?.version;
        channels.output.appendLine(
            `SolRepr started: ${serverPath} (${resolved.source}), server version ${serverVersion ?? "unknown"}`,
        );
        channels.output.appendLine(`Server env RUST_LOG=${env.RUST_LOG}`);
        warnOnVersionSkew(context, resolved, serverVersion, channels);
        return client;
    } catch (error) {
        const msg = `Failed to start SolRepr: ${String(error)}`;
        channels.output.appendLine(msg);
        vscode.window.showErrorMessage(msg);
        client = undefined;
        return undefined;
    }
}

export async function stopClient(): Promise<void> {
    if (!client) {
        return;
    }
    await client.stop();
    client = undefined;
}
