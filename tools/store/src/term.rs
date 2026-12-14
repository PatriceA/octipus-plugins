//! The terminal of the key holder: questions on stderr, answers from a TTY.

use crate::util::Result;
use anyhow::bail;
use std::io::{BufRead, Read, Write};

/// A line typed on the terminal (stdin must be a TTY); with `hidden`, not echoed.
pub fn ask_line(prompt: &str, hidden: bool) -> Result<String> {
    // SAFETY: isatty only inspects the descriptor.
    if unsafe { libc::isatty(0) } != 1 {
        bail!("no terminal to ask: {}", prompt.trim());
    }
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    // SAFETY: a zeroed termios is a valid out-buffer for tcgetattr.
    let mut saved: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: fd 0 is a TTY (checked above); `saved` is a valid termios.
    let restore = hidden && unsafe { libc::tcgetattr(0, &mut saved) } == 0;
    if restore {
        let mut quiet = saved;
        quiet.c_lflag &= !libc::ECHO;
        // SAFETY: as above.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &quiet) };
    }
    let mut line = String::new();
    let r = std::io::stdin().lock().read_line(&mut line);
    if restore {
        // SAFETY: restores the attributes read above.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &saved) };
        eprintln!();
    }
    if r? == 0 {
        bail!("cancelled");
    }
    Ok(line.trim_end_matches(['\n', '\r']).to_string())
}

/// All of stdin, as text.
pub fn read_stdin() -> Result<String> {
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s)?;
    Ok(s)
}

/// Lines framed in `!` for what must not be missed.
pub fn loud(lines: &[String]) -> String {
    let bar = "!".repeat(78);
    let mut out = vec![String::new(), bar.clone()];
    out.extend(lines.iter().map(|l| format!("!!  {l}")));
    out.extend([bar, String::new()]);
    out.join("\n")
}
