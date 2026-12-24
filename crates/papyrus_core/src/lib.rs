//! Pure-Rust Papyrus parser, AST, resolver, emitter and script DB. Every module is plain Rust with no FFI layer.
//! The `session` pool and `script_db` handles are process-wide state for the LSP server and the conversion pipeline.

pub mod api;
pub mod ast;
pub mod codegen;
pub mod compiler;
pub mod corpus;
pub mod decompiler;
pub mod emitter;
pub mod headers;
pub mod lexer;
pub mod lsp;
pub mod parser;
pub mod pex;
pub mod pex_source;
pub mod pex_writer;
pub mod profile;
pub mod resolver;
pub mod script_db;
pub mod session;
pub mod source_resolver;
pub mod source_set;
pub mod typeck;
