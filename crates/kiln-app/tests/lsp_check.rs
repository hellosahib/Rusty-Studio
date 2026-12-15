//! `kiln-app --lsp-check` end to end against kiln-lsp's scripted fake server.

use std::process::Command;

#[test]
fn lsp_check_with_the_fake_server() {
    let dir = std::env::temp_dir().join(format!("kiln-app-lsp-check-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("Main.kt");
    std::fs::write(&file, "fun main() {\n    greet()\n}\n").unwrap();
    let uri = format!("file://{}", file.canonicalize().unwrap().display());
    let range = r#"{"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 9}}"#;
    let moved = r#"{"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 9}}"#;
    let script = format!(
        r#"{{"steps": [
        {{"on": "initialize", "reply": {{"capabilities": {{"textDocumentSync": 2}}}}}},
        {{"on": "textDocument/didOpen", "notify": [{{"method": "textDocument/publishDiagnostics",
          "params": {{"uri": "{uri}", "diagnostics": [{{"range": {range}, "severity": 1, "message": "Unresolved reference: greet"}}]}}}}]}},
        {{"on": "textDocument/didChange", "notify": [{{"method": "textDocument/publishDiagnostics",
          "params": {{"uri": "{uri}", "diagnostics": [{{"range": {moved}, "severity": 1, "message": "Unresolved reference: greet"}}]}}}}]}},
        {{"on": "textDocument/hover", "reply": {{"contents": {{"kind": "markdown", "value": "fun greet(): Unit"}}}}}},
        {{"on": "textDocument/completion", "reply": [{{"label": "greet"}}, {{"label": "green()", "insertText": "green"}}]}},
        {{"on": "shutdown", "reply": null}}]}}"#
    );
    std::fs::write(dir.join("script.json"), script).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_kiln-app"))
        .args(["--project", dir.to_str().unwrap(), "--lsp-check", "Main.kt:2:7", "--lsp-fake"])
        .arg(dir.join("script.json"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("1 item(s)\n  2:5 Unresolved reference: greet"), "{stdout}");
    assert!(stdout.contains("fun greet(): Unit"), "{stdout}");
    assert!(stdout.contains("2 item(s): greet, green() → \"green\""), "{stdout}");
    assert!(stdout.contains("Indexing") || stdout.contains("Ready"), "{stdout}");
    assert!(stdout.contains("diagnostics on lines [3]"), "{stdout}");
    assert!(stdout.contains("pid gone"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}
