use super::{print, AgentHarness, Args, ImageContent};
use std::collections::VecDeque;
use std::io::{self, BufRead, IsTerminal, Write};
use tokio::sync::mpsc;

// Budget read-ahead by memory, so a few short lines cannot hide /abort.
// Apply backpressure to large pipes without limiting individual prompts.
const READ_AHEAD_BYTES: usize = 8 * 1024 * 1024;

fn line_bytes(line: &io::Result<String>) -> usize {
    std::mem::size_of_val(line) + line.as_ref().map_or(0, String::capacity)
}

/// Line-oriented chat selected by `--console` or used when the TUI is unavailable.
pub async fn interactive_repl(
    harness: &AgentHarness,
    args: &Args,
    initial: Option<String>,
    extra_messages: &[String],
    initial_images: Vec<ImageContent>,
) -> i32 {
    match run(harness, args, initial, extra_messages, initial_images).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("console I/O error: {error}");
            crate::app::EXIT_RUNTIME
        }
    }
}

// A blocked Tokio stdin task would keep the runtime alive if a piped request
// failed while the producer still held stdin open. Use the Host bridge pattern.
fn input_lines() -> io::Result<mpsc::Receiver<io::Result<String>>> {
    let (tx, rx) = mpsc::channel(1);
    std::thread::Builder::new()
        .name("rpi-console-stdin".into())
        .spawn(move || {
            for line in io::stdin().lock().lines() {
                let done = match &line {
                    Ok(text) => matches!(text.trim(), "/exit" | "/quit"),
                    Err(_) => true,
                };
                if tx.blocking_send(line).is_err() || done {
                    break;
                }
            }
        })?;
    Ok(rx)
}

// /abort can arrive before the spawned prompt has entered the harness.
// Race this wait against the turn itself so cancellation never leaks to the
// next prompt, and always let the current turn finish its durable cleanup.
async fn interrupt(harness: &AgentHarness) {
    loop {
        match harness.stop_preserving_queue() {
            Ok(true) => return,
            Ok(false) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            Err(error) => {
                eprintln!("abort failed: {error}");
                return;
            }
        }
    }
}

async fn run(
    harness: &AgentHarness,
    args: &Args,
    initial: Option<String>,
    extra_messages: &[String],
    mut images: Vec<ImageContent>,
) -> io::Result<i32> {
    let mut out = io::stdout();
    let terminal_input = io::stdin().is_terminal();
    let interactive = terminal_input && out.is_terminal();
    if interactive {
        writeln!(
            out,
            "rpi console. Type /help for commands or /exit to quit.\n"
        )?;
    }

    let mut prompts = initial.into_iter().chain(extra_messages.iter().cloned());
    let mut input = input_lines()?;
    let mut pending = VecDeque::new();
    let mut pending_bytes = 0;
    let mut status = 0;
    loop {
        let prompt = if let Some(prompt) = prompts.next() {
            prompt
        } else {
            if interactive {
                write!(out, "> ")?;
                out.flush()?;
            }
            let line = match pending.pop_front() {
                Some(line) => {
                    pending_bytes -= line_bytes(&line);
                    line
                }
                None => match input.recv().await {
                    Some(line) => line,
                    None => break,
                },
            };
            let line = match line {
                Ok(line) => line,
                Err(error) => {
                    eprintln!("error reading console input: {error}");
                    return Ok(crate::app::EXIT_RUNTIME);
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            line.trim().to_owned()
        };

        if images.is_empty() {
            match prompt.trim() {
                "/exit" | "/quit" => break,
                "/abort" => {
                    eprintln!("No active request to abort.");
                    continue;
                }
                command if command.split_whitespace().next() == Some("/help") => {
                    writeln!(out, "Enter one message per line. /help shows this help. /abort cancels the active request. /exit or /quit closes the console.")?;
                    continue;
                }
                _ => {}
            }
        }

        // Keep driving the same prompt through cancellation and finalization.
        // Bound read-ahead so a pipe cannot enqueue an entire file in memory.
        let turn = print(
            harness,
            args,
            Some(prompt),
            &[],
            std::mem::take(&mut images),
        );
        tokio::pin!(turn);
        status = loop {
            tokio::select! {
                biased;
                code = &mut turn => break code,
                line = input.recv(), if terminal_input || pending_bytes < READ_AHEAD_BYTES => match line {
                    None => break turn.await,
                    Some(Ok(text)) if text.trim() == "/abort" => {
                        tokio::select! {
                            biased;
                            code = &mut turn => break code,
                            _ = interrupt(harness) => {}
                        }
                        break turn.await;
                    }
                    Some(Ok(text)) if text.trim().is_empty() => {}
                    // Keep reading terminal commands even when a large paste fills
                    // the queue. Never silently discard piped input.
                    Some(Ok(text)) if pending_bytes >= READ_AHEAD_BYTES
                        && !matches!(text.trim(), "/exit" | "/quit") => {
                        eprintln!("Console queue full. Line rejected. Wait for a reply or type /abort.");
                    }
                    Some(line) => {
                        pending_bytes += line_bytes(&line);
                        pending.push_back(line);
                    }
                }
            }
        };
        if status != 0 && !interactive {
            break;
        }
    }
    Ok(status)
}
