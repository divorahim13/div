// Official DIV Language VS Code Extension — Zero-Dependency Native LSP Bridge!
// Spawns `div lsp` over stdio JSON-RPC 2.0 with < 5ms real-time VRA diagnostics,
// Hover Types, Go-to-Definition, Smart Autocomplete, and Document Outline.

const vscode = require('vscode');
const cp = require('child_process');
const fs = require('fs');
const path = require('path');

class DivLspClient {
  constructor(outputChannel, diagCollection, statusBar) {
    this.output = outputChannel;
    this.diags = diagCollection;
    this.statusBar = statusBar;
    this.proc = null;
    this.nextId = 1;
    this.pending = new Map();
    this.recvBuf = Buffer.alloc(0);
    this.ready = false;
  }

  resolveBinary() {
    const cfg = vscode.workspace.getConfiguration('div').get('compilerPath', '').trim();
    if (cfg && fs.existsSync(cfg)) {
      return cfg;
    }
    const exeName = process.platform === 'win32' ? 'div.exe' : 'div';
    for (const folder of vscode.workspace.workspaceFolders || []) {
      const root = folder.uri.fsPath;
      const candidates = [
        path.join(root, 'target', 'release', exeName),
        path.join(root, 'target', 'debug', exeName),
        path.join(root, 'DIV LANG', 'code', 'divc', 'target', 'release', exeName),
        path.join(root, 'code', 'divc', 'target', 'release', exeName),
      ];
      for (const c of candidates) {
        if (fs.existsSync(c)) {
          return c;
        }
      }
    }
    return exeName;
  }

  async start() {
    this.stop();
    const bin = this.resolveBinary();
    this.output.appendLine(`[DIV LSP] Starting: ${bin} lsp`);
    this.statusBar.text = '$(sync~spin) DIV LSP';
    this.statusBar.show();

    try {
      this.proc = cp.spawn(bin, ['lsp'], { stdio: ['pipe', 'pipe', 'pipe'] });
    } catch (err) {
      this.output.appendLine(`[DIV LSP] Failed to spawn: ${err.message}`);
      this.statusBar.text = '$(error) DIV LSP (not found)';
      return;
    }

    this.proc.stdout.on('data', (chunk) => this._onData(chunk));
    this.proc.stderr.on('data', (chunk) => {
      this.output.appendLine(`[DIV LSP stderr] ${chunk.toString('utf8')}`);
    });
    this.proc.on('exit', (code) => {
      this.output.appendLine(`[DIV LSP] Exited with code ${code}`);
      this.ready = false;
      this.statusBar.text = '$(warning) DIV LSP (stopped)';
      for (const { reject } of this.pending.values()) {
        reject(new Error('DIV LSP exited'));
      }
      this.pending.clear();
    });

    try {
      const res = await this.sendRequest('initialize', {
        processId: process.pid,
        rootUri: vscode.workspace.workspaceFolders?.[0]?.uri.toString() || null,
        capabilities: {},
      });
      this.sendNotification('initialized', {});
      this.ready = true;
      const ver = res?.serverInfo?.version || '0.3';
      this.statusBar.text = `$(zap) DIV LSP v${ver}`;
      this.statusBar.tooltip = `DIV Language Server active (${bin})`;
      this.output.appendLine(`[DIV LSP] Ready (${res?.serverInfo?.name} v${ver})`);

      // Sync all currently open `.div` documents immediately
      for (const doc of vscode.workspace.textDocuments) {
        if (doc.languageId === 'div') {
          this.didOpen(doc);
        }
      }
    } catch (err) {
      this.output.appendLine(`[DIV LSP] Initialize failed: ${err.message}`);
      this.statusBar.text = '$(error) DIV LSP';
    }
  }

  stop() {
    if (this.proc) {
      try {
        this.sendNotification('exit', {});
        this.proc.kill();
      } catch (_) {}
      this.proc = null;
    }
    this.ready = false;
    this.recvBuf = Buffer.alloc(0);
    this.pending.clear();
  }

  _writeFrame(obj) {
    if (!this.proc || !this.proc.stdin.writable) return;
    const body = Buffer.from(JSON.stringify(obj), 'utf8');
    const header = Buffer.from(`Content-Length: ${body.length}\r\n\r\n`, 'ascii');
    this.proc.stdin.write(Buffer.concat([header, body]));
  }

  sendRequest(method, params) {
    return new Promise((resolve, reject) => {
      if (!this.proc) {
        return reject(new Error('LSP not running'));
      }
      const id = this.nextId++;
      this.pending.set(id, { resolve, reject });
      this._writeFrame({ jsonrpc: '2.0', id, method, params });
    });
  }

  sendNotification(method, params) {
    this._writeFrame({ jsonrpc: '2.0', method, params });
  }

  _onData(chunk) {
    this.recvBuf = Buffer.concat([this.recvBuf, chunk]);
    while (true) {
      const headerEnd = this.recvBuf.indexOf('\r\n\r\n');
      if (headerEnd === -1) break;
      const headerStr = this.recvBuf.slice(0, headerEnd).toString('ascii');
      const match = /Content-Length:\s*(\d+)/i.exec(headerStr);
      if (!match) {
        this.recvBuf = this.recvBuf.slice(headerEnd + 4);
        continue;
      }
      const len = parseInt(match[1], 10);
      const totalLen = headerEnd + 4 + len;
      if (this.recvBuf.length < totalLen) break;

      const bodyStr = this.recvBuf.slice(headerEnd + 4, totalLen).toString('utf8');
      this.recvBuf = this.recvBuf.slice(totalLen);
      try {
        this._handleMessage(JSON.parse(bodyStr));
      } catch (err) {
        this.output.appendLine(`[DIV LSP] JSON parse error: ${err.message}`);
      }
    }
  }

  _handleMessage(msg) {
    if (msg.id !== undefined && this.pending.has(msg.id)) {
      const { resolve } = this.pending.get(msg.id);
      this.pending.delete(msg.id);
      resolve(msg.result);
      return;
    }
    if (msg.method === 'textDocument/publishDiagnostics' && msg.params) {
      const uri = vscode.Uri.parse(msg.params.uri);
      const list = (msg.params.diagnostics || []).map((d) => {
        const range = toVsRange(d.range);
        const sev =
          d.severity === 2
            ? vscode.DiagnosticSeverity.Warning
            : vscode.DiagnosticSeverity.Error;
        const diag = new vscode.Diagnostic(range, d.message, sev);
        diag.code = d.code;
        diag.source = d.source || 'divc';
        return diag;
      });
      this.diags.set(uri, list);
    }
  }

  didOpen(doc) {
    if (!this.ready) return;
    this.sendNotification('textDocument/didOpen', {
      textDocument: {
        uri: doc.uri.toString(),
        languageId: 'div',
        version: doc.version,
        text: doc.getText(),
      },
    });
  }

  didChange(doc) {
    if (!this.ready) return;
    this.sendNotification('textDocument/didChange', {
      textDocument: { uri: doc.uri.toString(), version: doc.version },
      contentChanges: [{ text: doc.getText() }],
    });
  }

  didSave(doc) {
    if (!this.ready) return;
    this.sendNotification('textDocument/didSave', {
      textDocument: { uri: doc.uri.toString() },
      text: doc.getText(),
    });
  }

  didClose(doc) {
    if (!this.ready) return;
    this.sendNotification('textDocument/didClose', {
      textDocument: { uri: doc.uri.toString() },
    });
  }
}

function toVsRange(r) {
  if (!r || !r.start || !r.end) return new vscode.Range(0, 0, 0, 0);
  return new vscode.Range(
    new vscode.Position(r.start.line, r.start.character),
    new vscode.Position(r.end.line, r.end.character)
  );
}

function mapCompletionKind(k) {
  const map = {
    2: vscode.CompletionItemKind.Method,
    3: vscode.CompletionItemKind.Function,
    5: vscode.CompletionItemKind.Field,
    6: vscode.CompletionItemKind.Variable,
    8: vscode.CompletionItemKind.Interface,
    9: vscode.CompletionItemKind.Module,
    13: vscode.CompletionItemKind.Enum,
    14: vscode.CompletionItemKind.Keyword,
    20: vscode.CompletionItemKind.EnumMember,
    22: vscode.CompletionItemKind.Struct,
  };
  return map[k] || vscode.CompletionItemKind.Text;
}

function mapSymbolKind(k) {
  const map = {
    6: vscode.SymbolKind.Method,
    10: vscode.SymbolKind.Enum,
    11: vscode.SymbolKind.Interface,
    12: vscode.SymbolKind.Function,
    23: vscode.SymbolKind.Struct,
  };
  return map[k] || vscode.SymbolKind.Variable;
}

let client = null;

function activate(context) {
  const output = vscode.window.createOutputChannel('DIV Language Server');
  const diags = vscode.languages.createDiagnosticCollection('div');
  const statusBar = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
  statusBar.command = 'div.restartLsp';

  client = new DivLspClient(output, diags, statusBar);
  client.start();

  context.subscriptions.push(
    output,
    diags,
    statusBar,
    vscode.commands.registerCommand('div.restartLsp', () => client.start()),
    vscode.workspace.onDidOpenTextDocument((doc) => {
      if (doc.languageId === 'div') client.didOpen(doc);
    }),
    vscode.workspace.onDidChangeTextDocument((e) => {
      if (e.document.languageId === 'div') client.didChange(e.document);
    }),
    vscode.workspace.onDidSaveTextDocument((doc) => {
      if (doc.languageId === 'div') client.didSave(doc);
    }),
    vscode.workspace.onDidCloseTextDocument((doc) => {
      if (doc.languageId === 'div') client.didClose(doc);
    }),
    vscode.languages.registerHoverProvider('div', {
      async provideHover(doc, pos) {
        if (!client?.ready) return null;
        const res = await client.sendRequest('textDocument/hover', {
          textDocument: { uri: doc.uri.toString() },
          position: { line: pos.line, character: pos.character },
        });
        if (!res || !res.contents) return null;
        const md = new vscode.MarkdownString(res.contents.value || '');
        return new vscode.Hover(md, res.range ? toVsRange(res.range) : undefined);
      },
    }),
    vscode.languages.registerDefinitionProvider('div', {
      async provideDefinition(doc, pos) {
        if (!client?.ready) return null;
        const res = await client.sendRequest('textDocument/definition', {
          textDocument: { uri: doc.uri.toString() },
          position: { line: pos.line, character: pos.character },
        });
        if (!res || !res.uri) return null;
        return new vscode.Location(vscode.Uri.parse(res.uri), toVsRange(res.range));
      },
    }),
    vscode.languages.registerCompletionItemProvider(
      'div',
      {
        async provideCompletionItems(doc, pos) {
          if (!client?.ready) return [];
          const res = await client.sendRequest('textDocument/completion', {
            textDocument: { uri: doc.uri.toString() },
            position: { line: pos.line, character: pos.character },
          });
          if (!Array.isArray(res)) return [];
          return res.map((it) => {
            const ci = new vscode.CompletionItem(it.label, mapCompletionKind(it.kind));
            if (it.detail) ci.detail = it.detail;
            return ci;
          });
        },
      },
      '.',
      '@'
    ),
    vscode.languages.registerDocumentSymbolProvider('div', {
      async provideDocumentSymbols(doc) {
        if (!client?.ready) return [];
        const res = await client.sendRequest('textDocument/documentSymbol', {
          textDocument: { uri: doc.uri.toString() },
        });
        if (!Array.isArray(res)) return [];
        return res.map(
          (s) =>
            new vscode.DocumentSymbol(
              s.name,
              '',
              mapSymbolKind(s.kind),
              toVsRange(s.range),
              toVsRange(s.selectionRange)
            )
        );
      },
    }),
    vscode.languages.registerDocumentFormattingEditProvider('div', {
      async provideDocumentFormattingEdits(doc) {
        if (!client?.ready) return [];
        const res = await client.sendRequest('textDocument/formatting', {
          textDocument: { uri: doc.uri.toString() },
          options: { tabSize: 4, insertSpaces: true },
        });
        if (!Array.isArray(res)) return [];
        return res.map((e) => vscode.TextEdit.replace(toVsRange(e.range), e.newText));
      },
    })
  );
}

function deactivate() {
  if (client) {
    client.stop();
  }
}

module.exports = { activate, deactivate };
