//! The sandbox the `test` job runs a plugin's own code in (its `npm test` and
//! a smoke run of its server: `initialize`, `tools/list` over stdio).
//!
//! bwrap, always (there is no unsandboxed fallback): no network
//! (--unshare-all), a read-only view of the system directories and of Node,
//! nothing of the runner's home or workspace, a fresh /tmp, the plugin's own
//! copy at /work (writable only for its tests) and a data directory at /data
//! for the server. It is a CI gate, not Octipus's sandbox.

use crate::safe_fs::mkdtemp;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Where Node lives (its prefix: bin/node, bin/npm, lib/node_modules/npm).
pub static NODE_PREFIX: LazyLock<PathBuf> = LazyLock::new(|| {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|d| d.join("node"))
        .find(|p| p.is_file())
        .and_then(|p| p.canonicalize().ok())
        .and_then(|p| p.parent()?.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("/usr"))
});

/// Whether bwrap can start a sandbox here (installed, and user namespaces allowed).
pub fn bwrap_works() -> bool {
    let child = Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--unshare-all", "--die-with-parent", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        Ok(mut c) => wait_for(&mut c, Duration::from_secs(10)).is_some_and(|s| s.success()),
        Err(_) => false,
    }
}

const SYSTEM: [&str; 16] = [
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/etc/alternatives",
    "/etc/ssl",
    "/etc/ca-certificates",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/localtime",
    "/etc/passwd",
    "/etc/group",
    "/etc/nsswitch.conf",
];

/// The bwrap command line: `work` at /work (read-only unless `writable`),
/// `data` (if any) at /data, then `command args…` in /work.
pub fn sandbox_args(work: &Path, writable: bool, data: Option<&Path>, command: &str, args: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in SYSTEM {
        if Path::new(p).exists() {
            out.extend(["--ro-bind".into(), p.into(), p.into()]);
        }
    }
    out.extend(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--dir", "/tmp/home"].map(String::from));
    let prefix = NODE_PREFIX.display().to_string();
    if !SYSTEM.iter().any(|p| prefix == *p || prefix.starts_with(&format!("{p}/"))) {
        out.extend(["--ro-bind".into(), prefix.clone(), prefix]);
    }
    out.extend([if writable { "--bind" } else { "--ro-bind" }.into(), work.display().to_string(), "/work".into()]);
    if let Some(d) = data {
        out.extend(["--bind".into(), d.display().to_string(), "/data".into()]);
    }
    out.extend(["--unshare-all", "--die-with-parent", "--new-session", "--clearenv", "--chdir", "/work", "--"].map(String::from));
    out.push(command.into());
    out.extend(args.iter().cloned());
    out
}

/// `/usr/bin/env K=V… command args…` inside the sandbox, so the environment survives --clearenv.
fn with_env(extra: &[(&str, &str)], command: &str, args: &[String]) -> Vec<String> {
    let path = format!("PATH={}/bin:/usr/local/bin:/usr/bin:/bin", NODE_PREFIX.display());
    let mut env: Vec<(String, String)> = vec![];
    for (k, v) in [("HOME", "/tmp/home"), ("LANG", "C.UTF-8"), ("TMPDIR", "/tmp"), ("CI", "true")].iter().chain(extra) {
        env.retain(|(ek, _)| ek != k);
        env.push((k.to_string(), v.to_string()));
    }
    let mut out = vec![path];
    out.extend(env.into_iter().map(|(k, v)| format!("{k}={v}")));
    out.push(command.into());
    out.extend(args.iter().cloned());
    out
}

fn wait_for(c: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let start = Instant::now();
    loop {
        if let Ok(Some(s)) = c.try_wait() {
            return Some(s);
        }
        if start.elapsed() > limit {
            let _ = c.kill();
            let _ = c.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn signal_name(n: i32) -> String {
    const NAMES: [&str; 32] = [
        "",
        "SIGHUP",
        "SIGINT",
        "SIGQUIT",
        "SIGILL",
        "SIGTRAP",
        "SIGABRT",
        "SIGBUS",
        "SIGFPE",
        "SIGKILL",
        "SIGUSR1",
        "SIGSEGV",
        "SIGUSR2",
        "SIGPIPE",
        "SIGALRM",
        "SIGTERM",
        "SIGSTKFLT",
        "SIGCHLD",
        "SIGCONT",
        "SIGSTOP",
        "SIGTSTP",
        "SIGTTIN",
        "SIGTTOU",
        "SIGURG",
        "SIGXCPU",
        "SIGXFSZ",
        "SIGVTALRM",
        "SIGPROF",
        "SIGWINCH",
        "SIGIO",
        "SIGPWR",
        "SIGSYS",
    ];
    NAMES.get(n as usize).filter(|s| !s.is_empty()).map_or_else(|| format!("signal {n}"), |s| s.to_string())
}

/// How a sandboxed command ended: its exit code, or the signal that killed it.
pub struct Ran {
    pub code: Option<i32>,
    pub signal: Option<String>,
    /// The last 64 KB of stdout and stderr.
    pub output: String,
}

/// Run `command args…` in the sandbox.
pub fn sandbox_run(work: &Path, writable: bool, env: &[(&str, &str)], timeout: Duration, command: &str, args: &[String]) -> Ran {
    let argv = sandbox_args(work, writable, None, "/usr/bin/env", &with_env(env, command, args));
    let mut child = match Command::new("bwrap").args(&argv).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => {
            return Ran {
                code: None,
                signal: None,
                output: format!("cannot start bwrap: {e}"),
            }
        }
    };
    let output = Arc::new(Mutex::new(Vec::<u8>::new()));
    let keep = |r: Box<dyn Read + Send>| {
        let output = output.clone();
        std::thread::spawn(move || {
            let mut r = r;
            let mut buf = [0u8; 8192];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut o = output.lock().unwrap();
                o.extend_from_slice(&buf[..n]);
                let len = o.len();
                if len > 65536 {
                    o.drain(..len - 65536);
                }
            }
        })
    };
    let t1 = keep(Box::new(child.stdout.take().unwrap()));
    let t2 = keep(Box::new(child.stderr.take().unwrap()));
    let status = wait_for(&mut child, timeout);
    let _ = (t1.join(), t2.join());
    let output = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
    match status {
        Some(s) => Ran {
            code: s.code(),
            signal: s.signal().map(signal_name),
            output,
        },
        None => Ran {
            code: None,
            signal: Some("SIGKILL".into()),
            output,
        },
    }
}

/// What a smoke run found.
pub struct Smoke {
    pub ok: bool,
    pub tools: Vec<String>,
    pub server_info: Value,
    pub error: Option<String>,
    pub stderr: String,
}

/// Start the server of the package in `dir` (manifest `server.command`/`args`)
/// and ask it `initialize` and `tools/list`.
pub fn smoke_run(dir: &Path, manifest: &Value, timeout: Duration) -> Smoke {
    let fail = |error: String, stderr: String| Smoke {
        ok: false,
        tools: vec![],
        server_info: Value::Null,
        error: Some(error),
        stderr,
    };
    let command = manifest.get("server").and_then(|s| s.get("command")).and_then(Value::as_str).filter(|c| !c.is_empty());
    let Some(command) = command else {
        return fail("the manifest names no server.command".into(), String::new());
    };
    let args: Vec<String> = manifest["server"]["args"].as_array().map(|a| a.iter().map(|x| crate::js::tl(Some(x))).collect()).unwrap_or_default();
    let data = match mkdtemp("octipus-smoke-data-") {
        Ok(d) => d,
        Err(e) => return fail(e.to_string(), String::new()),
    };
    let argv = sandbox_args(dir, false, Some(&data), "/usr/bin/env", &with_env(&[("OCTIPUS_PLUGIN_DATA_DIR", "/data")], command, &args));
    let r = converse(&argv, timeout);
    let _ = std::fs::remove_dir_all(&data);
    r
}

fn converse(argv: &[String], timeout: Duration) -> Smoke {
    let stderr = Arc::new(Mutex::new(String::new()));
    let err_text = || stderr.lock().unwrap().clone();
    let mut child = match Command::new("bwrap").args(argv).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => {
            return Smoke {
                ok: false,
                tools: vec![],
                server_info: Value::Null,
                error: Some(format!("cannot start bwrap: {e}")),
                stderr: String::new(),
            }
        }
    };
    {
        let stderr = stderr.clone();
        let mut r = child.stderr.take().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut s = stderr.lock().unwrap();
                if s.len() < 20_000 {
                    s.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
            }
        });
    }
    let (tx, rx) = mpsc::channel::<Option<Value>>();
    let out = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines() {
            let Ok(line) = line else { break };
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if tx.send(Some(v)).is_err() {
                    return;
                }
            }
        }
        let _ = tx.send(None);
    });
    let mut stdin = child.stdin.take();
    let mut exited: Option<ExitStatus> = None;
    let request = |child: &mut Child, stdin: &mut Option<std::process::ChildStdin>, exited: &mut Option<ExitStatus>, id: i64, method: &str, params: Value| -> Result<Value, String> {
        send(stdin, json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(Some(msg)) if msg.get("id") == Some(&json!(id)) => return Ok(msg),
                Ok(Some(_)) => {}
                Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let s = child.wait().map_err(|e| e.to_string())?;
                    *exited = Some(s);
                    let how = s.signal().map(signal_name).unwrap_or_else(|| format!("code {}", s.code().unwrap_or(-1)));
                    return Err(format!("the server exited ({how}) before answering"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let secs = timeout.as_millis() as f64 / 1000.0;
                    return Err(format!("no answer to {method} within {secs} s"));
                }
            }
        }
    };
    let result = (|| {
        let init = request(
            &mut child,
            &mut stdin,
            &mut exited,
            1,
            "initialize",
            json!({ "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "octipus-plugins-check", "version": "1.0.0" } }),
        )?;
        if let Some(e) = init.get("error") {
            return Err(format!(
                "initialize failed: {}",
                e.get("message").and_then(Value::as_str).map_or_else(|| crate::util::json(e), str::to_string)
            ));
        }
        send(&mut stdin, json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        let list = request(&mut child, &mut stdin, &mut exited, 2, "tools/list", json!({}))?;
        if let Some(e) = list.get("error") {
            return Err(format!(
                "tools/list failed: {}",
                e.get("message").and_then(Value::as_str).map_or_else(|| crate::util::json(e), str::to_string)
            ));
        }
        let tools = crate::js::arr(list.get("result").and_then(|r| r.get("tools")))
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str).map(String::from))
            .collect();
        Ok((tools, init.get("result").and_then(|r| r.get("serverInfo")).cloned().unwrap_or(Value::Null)))
    })();
    drop(stdin);
    if exited.is_none() {
        // SAFETY: kill(2) on our own child's pid.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        if wait_for(&mut child, Duration::from_secs(2)).is_none() {
            let _ = child.kill();
        }
    }
    match result {
        Ok((tools, server_info)) => Smoke {
            ok: true,
            tools,
            server_info,
            error: None,
            stderr: err_text(),
        },
        Err(e) => Smoke {
            ok: false,
            tools: vec![],
            server_info: Value::Null,
            error: Some(e),
            stderr: err_text(),
        },
    }
}

fn send(stdin: &mut Option<std::process::ChildStdin>, v: Value) {
    if let Some(s) = stdin.as_mut() {
        // EPIPE when the server is gone: reported as "exited" instead.
        let _ = writeln!(s, "{v}");
    }
}
