import * as vscode from "vscode";
import {
  LanguageClient,
  type LanguageClientOptions,
  type ServerOptions,
} from "vscode-languageclient/node";

let client: LanguageClient | undefined;

function serverPath(): string {
  const configured = vscode.workspace
    .getConfiguration("nib.server")
    .get<string>("path", "nib")
    .trim();
  return configured === "" ? "nib" : configured;
}

async function start(): Promise<void> {
  const command = serverPath();
  const serverOptions: ServerOptions = { command, args: ["lsp"] };
  const clientOptions: LanguageClientOptions = {
    documentSelector: [
      { scheme: "file", language: "nix" },
      { scheme: "untitled", language: "nix" },
    ],
  };
  const next = new LanguageClient("nib", "nib", serverOptions, clientOptions);
  try {
    await next.start();
    client = next;
  } catch (error) {
    client = undefined;
    const reason = error instanceof Error ? error.message : String(error);
    void vscode.window.showErrorMessage(
      `nib: could not start "${command} lsp": ${reason}. Set "nib.server.path" if nib is not on PATH.`,
    );
  }
}

async function stop(): Promise<void> {
  const current = client;
  client = undefined;
  if (current?.needsStop()) {
    await current.stop();
  }
}

async function restart(): Promise<void> {
  await stop();
  await start();
}

export async function activate(
  context: vscode.ExtensionContext,
): Promise<void> {
  context.subscriptions.push(
    vscode.commands.registerCommand("nib.restartServer", restart),
    vscode.workspace.onDidChangeConfiguration((event) => {
      if (event.affectsConfiguration("nib.server.path")) {
        void restart();
      }
    }),
  );
  await start();
}

export async function deactivate(): Promise<void> {
  await stop();
}
