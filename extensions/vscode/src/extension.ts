import * as vscode from "vscode";
import { startClient, stopClient } from "./client";
import { registerIgnoredRoots } from "./ignoredRoots";
import { registerViews } from "./views";

/// We're setting programmatically so we can override any existing language config by other extensions
/// In particular we rely on "tintinweb.vscode-solidty-language" which ships its own config.
function registerLanguageConfiguration(context: vscode.ExtensionContext): void {
    const notIn = [vscode.SyntaxTokenType.String, vscode.SyntaxTokenType.Comment];
    context.subscriptions.push(
        vscode.languages.setLanguageConfiguration("solidity", {
            autoClosingPairs: [
                { open: "{", close: "}" },
                { open: "[", close: "]" },
                { open: "(", close: ")" },
                { open: '"', close: '"' },
                { open: "'", close: "'", notIn },
                { open: "/*", close: " */", notIn },
            ],
        }),
    );
}

export async function activate(context: vscode.ExtensionContext): Promise<void> {
    const output = vscode.window.createOutputChannel("SolRepr");
    const trace = vscode.window.createOutputChannel("SolRepr Trace", { log: true });
    context.subscriptions.push(output, trace);

    registerLanguageConfiguration(context);

    const client = await startClient(context, { output, trace });
    if (!client) {
        return;
    }

    registerViews(context, client);
    registerIgnoredRoots(context, client);
}

export async function deactivate(): Promise<void> {
    await stopClient();
}
