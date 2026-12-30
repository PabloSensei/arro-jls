//! arro-jls: a small pure-Rust Java language server speaking LSP over stdio.

mod archive;
mod background;
mod builtins;
mod classfile;
mod comments;
mod compat;
mod debug;
mod definite;
mod diagnostics;
mod foreign;
mod formatter;
mod generate;
mod inspections;
mod java;
mod javadoc;
mod jimage;
mod lombok;
mod model;
mod overrides;
mod panic_guard;
mod postfix;
mod project;
mod protocol;
mod publication;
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
use std::sync::mpsc;

use server::{Event, Server};

fn run_server() -> i32 {
    let stdout = io::stdout();
    let mut output = BufWriter::new(stdout.lock());
    // One channel carries client messages and all background results, so an
    // idle server sleeps in a blocking receive without any wake-ups.
    let (events_tx, events) = mpsc::channel::<Event>();
    let mut server = Server::new(events_tx.clone());
    eprintln!("arro-jls: started");

    // Read stdin on its own thread so the main loop can also publish background
    // diagnostics while the client is idle.
    let _reader = std::thread::Builder::new()
        .name("arro-stdin".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            let mut input = BufReader::new(stdin.lock());
            loop {
                match protocol::read_message(&mut input) {
                    Ok(Some(message)) => {
                        if events_tx.send(Event::Client(Ok(message))).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {
                        let _ = events_tx.send(Event::InputClosed);
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                        eprintln!("arro-jls: ignoring malformed message: {error}");
                        continue;
                    }
                    Err(error) => {
                        let _ = events_tx.send(Event::Client(Err(error.to_string())));
                        break;
                    }
                }
            }
        });

    loop {
        let event = match server.next_verify_timeout() {
            Some(timeout) => match events.recv_timeout(timeout) {
                Ok(event) => Some(event),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match events.recv() {
                Ok(event) => Some(event),
                Err(_) => break,
            },
        };
        let mut outgoing = Vec::new();
        let mut keep_running = true;
        match event {
            None => {
                server.fire_due_verifications();
            }
            Some(Event::Client(Ok(message))) => {
                keep_running = server.handle(message, &mut |message| outgoing.push(message));
                outgoing.extend(server.poll_background());
            }
            Some(Event::Client(Err(error))) => {
                eprintln!("arro-jls: cannot read message: {error}");
                return 1;
            }
            Some(Event::InputClosed) => break,
            Some(Event::ScanReady) => {
                outgoing.extend(server.poll_background());
            }
            Some(Event::Background(result)) => {
                outgoing.extend(server.on_background_result(result));
                outgoing.extend(server.poll_background());
            }
            Some(Event::Verified(result)) => {
                outgoing.extend(server.on_verified_result(result));
                outgoing.extend(server.poll_background());
            }
        }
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
    panic_guard::install_hook();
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
