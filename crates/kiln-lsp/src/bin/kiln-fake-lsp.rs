//! The scripted LSP server, for kiln-lsp's own tests: `kiln-fake-lsp <script.json>`.
fn main() {
    std::process::exit(kiln_lsp::fake::main(std::env::args().skip(1)));
}
