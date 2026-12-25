//! arro-jls: a small pure-Rust Java language server speaking LSP over stdio.

mod archive;
mod builtins;
mod classfile;
mod comments;
mod compat;
mod definite;
mod diagnostics;
mod formatter;
mod generate;
mod java;
mod javadoc;
mod jimage;
mod lombok;
mod model;
mod overrides;
mod project;
mod protocol;
mod resilient;
mod semantic;
mod server;
mod sourceparams;
mod text;
mod typeenv;
mod typeinfer;
mod types;
mod unresolved;

use std::io::{self, BufReader, BufWriter, Write};

use server::Server;

fn run_server() -> i32 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut input = BufReader::new(stdin.lock());
    let mut output = BufWriter::new(stdout.lock());
    let mut server = Server::new();
    eprintln!("arro-jls: started");

    loop {
        let message = match protocol::read_message(&mut input) {
            Ok(Some(message)) => message,
            Ok(None) => break,
            Err(error) => {
                eprintln!("arro-jls: cannot read message: {error}");
                return 1;
            }
        };
        let mut outgoing = Vec::new();
        let keep_running = server.handle(message, &mut |message| outgoing.push(message));
        for message in outgoing {
            if let Err(error) = protocol::write_message(&mut output, &message) {
                eprintln!("arro-jls: cannot write message: {error}");
                return 1;
            }
        }
        let _ = output.flush();
        if !keep_running {
            break;
        }
    }
    if server.was_shutdown() { 0 } else { 1 }
}

fn main() {
    // Parser and AST traversals are recursive; deeply nested expressions in
    // generated sources need more than the default thread stack.
    let worker = std::thread::Builder::new()
        .name("arro-jls".to_owned())
        .stack_size(32 * 1024 * 1024)
        .spawn(run_server);
    let code = match worker {
        Ok(handle) => handle.join().unwrap_or(1),
        Err(_) => run_server(),
    };
    std::process::exit(code);
}
