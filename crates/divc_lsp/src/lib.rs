pub mod analysis;
pub mod json;
pub mod protocol;

use analysis::WorkspaceState;
use json::Json;
use protocol::{read_message, write_message};
use std::io::{self, BufRead, BufReader, BufWriter, Write};

/// Starts the DIV Language Server (`div lsp`) over standard input/output (JSON-RPC 2.0).
pub fn run_stdio() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let reader = BufReader::new(stdin.lock());
    let writer = BufWriter::new(stdout.lock());
    run_io(reader, writer)
}

/// Runs the LSP server event loop over any `BufRead` / `Write` pair (directly unit-testable!).
pub fn run_io<R: BufRead, W: Write>(mut reader: R, mut writer: W) -> io::Result<()> {
    let mut state = WorkspaceState::new();
    let mut shutdown_requested = false;

    while let Some(msg) = read_message(&mut reader)? {
        let method = msg.get("method").and_then(Json::as_str).unwrap_or("");
        let id = msg.get("id").cloned();
        let params = msg.get("params");

        match method {
            "initialize" => {
                let result = Json::obj(vec![
                    (
                        "serverInfo",
                        Json::obj(vec![
                            ("name", Json::s("div-lsp")),
                            ("version", Json::s("0.3.2")),
                        ]),
                    ),
                    (
                        "capabilities",
                        Json::obj(vec![
                            ("textDocumentSync", Json::Int(1)), // Full text sync
                            ("hoverProvider", Json::Bool(true)),
                            ("definitionProvider", Json::Bool(true)),
                            ("documentSymbolProvider", Json::Bool(true)),
                            ("documentFormattingProvider", Json::Bool(true)),
                            (
                                "completionProvider",
                                Json::obj(vec![(
                                    "triggerCharacters",
                                    Json::Array(vec![Json::s("."), Json::s("@")]),
                                )]),
                            ),
                        ]),
                    ),
                ]);
                if let Some(req_id) = id {
                    send_response(&mut writer, req_id, result)?;
                }
            }
            "initialized" => {}
            "shutdown" => {
                shutdown_requested = true;
                if let Some(req_id) = id {
                    send_response(&mut writer, req_id, Json::Null)?;
                }
            }
            "exit" => {
                break;
            }
            "textDocument/didOpen" => {
                if let Some(td) = params.and_then(|p| p.get("textDocument")) {
                    if let (Some(uri), Some(text)) = (
                        td.get("uri").and_then(Json::as_str),
                        td.get("text").and_then(Json::as_str),
                    ) {
                        let diags = state.open_or_update(uri, text.to_string());
                        publish_diagnostics(&mut writer, uri, diags)?;
                    }
                }
            }
            "textDocument/didChange" => {
                if let Some(p) = params {
                    let uri = p
                        .get("textDocument")
                        .and_then(|td| td.get("uri"))
                        .and_then(Json::as_str);
                    let text = p
                        .get("contentChanges")
                        .and_then(Json::as_array)
                        .and_then(|arr| arr.last())
                        .and_then(|c| c.get("text"))
                        .and_then(Json::as_str);
                    if let (Some(uri), Some(text)) = (uri, text) {
                        let diags = state.open_or_update(uri, text.to_string());
                        publish_diagnostics(&mut writer, uri, diags)?;
                    }
                }
            }
            "textDocument/didSave" => {
                if let Some(p) = params {
                    let uri = p
                        .get("textDocument")
                        .and_then(|td| td.get("uri"))
                        .and_then(Json::as_str);
                    let text = p.get("text").and_then(Json::as_str);
                    if let (Some(uri), Some(text)) = (uri, text) {
                        let diags = state.open_or_update(uri, text.to_string());
                        publish_diagnostics(&mut writer, uri, diags)?;
                    }
                }
            }
            "textDocument/didClose" => {
                if let Some(uri) = params
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(Json::as_str)
                {
                    state.close_doc(uri);
                    publish_diagnostics(&mut writer, uri, Vec::new())?;
                }
            }
            "textDocument/hover" => {
                if let Some(req_id) = id {
                    let res = extract_text_pos(params)
                        .map(|(uri, line, col)| state.hover(uri, line, col))
                        .unwrap_or(Json::Null);
                    send_response(&mut writer, req_id, res)?;
                }
            }
            "textDocument/definition" => {
                if let Some(req_id) = id {
                    let res = extract_text_pos(params)
                        .map(|(uri, line, col)| state.goto_definition(uri, line, col))
                        .unwrap_or(Json::Null);
                    send_response(&mut writer, req_id, res)?;
                }
            }
            "textDocument/completion" => {
                if let Some(req_id) = id {
                    let res = extract_text_pos(params)
                        .map(|(uri, line, col)| state.completion(uri, line, col))
                        .unwrap_or_else(|| Json::Array(Vec::new()));
                    send_response(&mut writer, req_id, res)?;
                }
            }
            "textDocument/documentSymbol" => {
                if let Some(req_id) = id {
                    let res = params
                        .and_then(|p| p.get("textDocument"))
                        .and_then(|td| td.get("uri"))
                        .and_then(Json::as_str)
                        .map(|uri| state.document_symbols(uri))
                        .unwrap_or_else(|| Json::Array(Vec::new()));
                    send_response(&mut writer, req_id, res)?;
                }
            }
            "textDocument/formatting" => {
                if let Some(req_id) = id {
                    let res = params
                        .and_then(|p| p.get("textDocument"))
                        .and_then(|td| td.get("uri"))
                        .and_then(Json::as_str)
                        .map(|uri| state.format_document(uri))
                        .unwrap_or_else(|| Json::Array(Vec::new()));
                    send_response(&mut writer, req_id, res)?;
                }
            }
            _ => {
                // Unknown request with an id -> return null cleanly (notifications are ignored)
                if let Some(req_id) = id {
                    if !shutdown_requested {
                        send_response(&mut writer, req_id, Json::Null)?;
                    }
                }
            }
        }
    }

    Ok(())
}

fn extract_text_pos(params: Option<&Json>) -> Option<(&str, usize, usize)> {
    let p = params?;
    let uri = p.get("textDocument")?.get("uri")?.as_str()?;
    let pos = p.get("position")?;
    let line = pos.get("line")?.as_i64()? as usize;
    let col = pos.get("character")?.as_i64()? as usize;
    Some((uri, line, col))
}

fn send_response<W: Write>(writer: &mut W, id: Json, result: Json) -> io::Result<()> {
    let resp = Json::obj(vec![
        ("jsonrpc", Json::s("2.0")),
        ("id", id),
        ("result", result),
    ]);
    write_message(writer, &resp)
}

fn publish_diagnostics<W: Write>(
    writer: &mut W,
    uri: &str,
    diagnostics: Vec<Json>,
) -> io::Result<()> {
    let notif = Json::obj(vec![
        ("jsonrpc", Json::s("2.0")),
        ("method", Json::s("textDocument/publishDiagnostics")),
        (
            "params",
            Json::obj(vec![
                ("uri", Json::s(uri)),
                ("diagnostics", Json::Array(diagnostics)),
            ]),
        ),
    ]);
    write_message(writer, &notif)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn frame(msg: &Json) -> Vec<u8> {
        let mut out = Vec::new();
        write_message(&mut out, msg).unwrap();
        out
    }

    #[test]
    fn lsp_end_to_end_diagnostics_hover_definition_completion_and_symbols() {
        let uri = "file:///C:/virtual_div_lsp_test.div";
        let valid_src = concat!(
            "struct Point {\n",
            "    x: i64,\n",
            "    y: i64,\n",
            "}\n",
            "impl Point {\n",
            "    fn sum(self) -> i64 { return self.x + self.y }\n",
            "}\n",
            "fn compute(p: Point) -> i64 {\n",
            "    let total = p.sum()\n",
            "    return total\n",
            "}\n",
        );
        // Line 8: `    let total = p.sum()` -> `p` is at col 16, `sum` is at col 18

        let broken_vra_src = concat!(
            "struct Node { val: i64 }\n",
            "fn leak() -> i64 {\n",
            "    let bad = region r {\n",
            "        @r Node { val: 7 }\n",
            "    }\n",
            "    return bad.val\n",
            "}\n",
        );

        let mut input = Vec::new();
        // 1. initialize
        input.extend(frame(&Json::obj(vec![
            ("jsonrpc", Json::s("2.0")),
            ("id", Json::Int(1)),
            ("method", Json::s("initialize")),
            ("params", Json::obj(vec![])),
        ])));
        // 2. didOpen (valid code -> 0 diagnostics)
        input.extend(frame(&Json::obj(vec![
            ("jsonrpc", Json::s("2.0")),
            ("method", Json::s("textDocument/didOpen")),
            (
                "params",
                Json::obj(vec![(
                    "textDocument",
                    Json::obj(vec![("uri", Json::s(uri)), ("text", Json::s(valid_src))]),
                )]),
            ),
        ])));
        // 3. hover on `compute` (line 7, col 5)
        input.extend(frame(&Json::obj(vec![
            ("jsonrpc", Json::s("2.0")),
            ("id", Json::Int(2)),
            ("method", Json::s("textDocument/hover")),
            (
                "params",
                Json::obj(vec![
                    ("textDocument", Json::obj(vec![("uri", Json::s(uri))])),
                    (
                        "position",
                        Json::obj(vec![("line", Json::Int(7)), ("character", Json::Int(5))]),
                    ),
                ]),
            ),
        ])));
        // 4. definition on `Point` at line 7, col 15 (should jump to line 0!)
        input.extend(frame(&Json::obj(vec![
            ("jsonrpc", Json::s("2.0")),
            ("id", Json::Int(3)),
            ("method", Json::s("textDocument/definition")),
            (
                "params",
                Json::obj(vec![
                    ("textDocument", Json::obj(vec![("uri", Json::s(uri))])),
                    (
                        "position",
                        Json::obj(vec![("line", Json::Int(7)), ("character", Json::Int(15))]),
                    ),
                ]),
            ),
        ])));
        // 5. completion right after `p.` on line 8, col 18
        input.extend(frame(&Json::obj(vec![
            ("jsonrpc", Json::s("2.0")),
            ("id", Json::Int(4)),
            ("method", Json::s("textDocument/completion")),
            (
                "params",
                Json::obj(vec![
                    ("textDocument", Json::obj(vec![("uri", Json::s(uri))])),
                    (
                        "position",
                        Json::obj(vec![("line", Json::Int(8)), ("character", Json::Int(18))]),
                    ),
                ]),
            ),
        ])));
        // 6. documentSymbol
        input.extend(frame(&Json::obj(vec![
            ("jsonrpc", Json::s("2.0")),
            ("id", Json::Int(5)),
            ("method", Json::s("textDocument/documentSymbol")),
            (
                "params",
                Json::obj(vec![(
                    "textDocument",
                    Json::obj(vec![("uri", Json::s(uri))]),
                )]),
            ),
        ])));
        // 7. didChange with VRA region escape bug -> must publish E0305 diagnostic!
        input.extend(frame(&Json::obj(vec![
            ("jsonrpc", Json::s("2.0")),
            ("method", Json::s("textDocument/didChange")),
            (
                "params",
                Json::obj(vec![
                    ("textDocument", Json::obj(vec![("uri", Json::s(uri))])),
                    (
                        "contentChanges",
                        Json::Array(vec![Json::obj(vec![("text", Json::s(broken_vra_src))])]),
                    ),
                ]),
            ),
        ])));
        // 8. shutdown + exit
        input.extend(frame(&Json::obj(vec![
            ("jsonrpc", Json::s("2.0")),
            ("id", Json::Int(6)),
            ("method", Json::s("shutdown")),
        ])));
        input.extend(frame(&Json::obj(vec![
            ("jsonrpc", Json::s("2.0")),
            ("method", Json::s("exit")),
        ])));

        let mut out_bytes = Vec::new();
        run_io(Cursor::new(input), &mut out_bytes).unwrap();

        let mut out_cursor = Cursor::new(out_bytes);
        let mut msgs = Vec::new();
        while let Some(m) = read_message(&mut out_cursor).unwrap() {
            msgs.push(m);
        }

        // Expect: init resp, diag(0), hover resp, def resp, completion resp, symbols resp, diag(E0305), shutdown resp = 8
        assert_eq!(msgs.len(), 8, "messages: {:?}", msgs);

        // 1. initialize succeeded
        assert_eq!(
            msgs[0]
                .get("result")
                .and_then(|r| r.get("serverInfo"))
                .and_then(|s| s.get("name"))
                .and_then(Json::as_str),
            Some("div-lsp")
        );

        // 2. initial valid file has 0 diagnostics
        let init_diags = msgs[1]
            .get("params")
            .and_then(|p| p.get("diagnostics"))
            .and_then(Json::as_array)
            .unwrap();
        assert!(init_diags.is_empty(), "expected 0 diagnostics, got {:?}", init_diags);

        // 3. hover shows `fn compute(p: Point) -> i64`
        let hover_val = msgs[2]
            .get("result")
            .and_then(|r| r.get("contents"))
            .and_then(|c| c.get("value"))
            .and_then(Json::as_str)
            .unwrap();
        assert!(hover_val.contains("fn compute(p: Point) -> i64"), "hover: {hover_val}");

        // 4. definition of `Point` jumps to line 0
        let def_line = msgs[3]
            .get("result")
            .and_then(|r| r.get("range"))
            .and_then(|r| r.get("start"))
            .and_then(|s| s.get("line"))
            .and_then(Json::as_i64);
        assert_eq!(def_line, Some(0));

        // 5. completion after `p.` includes fields `x`, `y` and method `sum`!
        let comp_labels: Vec<&str> = msgs[4]
            .get("result")
            .and_then(Json::as_array)
            .unwrap()
            .iter()
            .filter_map(|c| c.get("label").and_then(Json::as_str))
            .collect();
        assert!(comp_labels.contains(&"x"), "completions: {:?}", comp_labels);
        assert!(comp_labels.contains(&"y"), "completions: {:?}", comp_labels);
        assert!(comp_labels.contains(&"sum"), "completions: {:?}", comp_labels);

        // 6. documentSymbol lists Point, sum, compute
        let sym_names: Vec<&str> = msgs[5]
            .get("result")
            .and_then(Json::as_array)
            .unwrap()
            .iter()
            .filter_map(|s| s.get("name").and_then(Json::as_str))
            .collect();
        assert!(sym_names.contains(&"Point"), "symbols: {:?}", sym_names);
        assert!(sym_names.contains(&"compute"), "symbols: {:?}", sym_names);

        // 7. VRA region escape bug published in real-time with code E0305!
        let vra_diags = msgs[6]
            .get("params")
            .and_then(|p| p.get("diagnostics"))
            .and_then(Json::as_array)
            .unwrap();
        assert_eq!(vra_diags.len(), 1, "expected 1 VRA diag, got {:?}", vra_diags);
        assert_eq!(
            vra_diags[0].get("code").and_then(Json::as_str),
            Some("E0305")
        );
    }
}
