//! Running a command for a gate or a check: in a directory, with a
//! timeout, its output streamed line by line to a [`Sink`] and kept for the
//! answer. Shared by `self.*` (selfhost) and the factory's project checks.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

/// The last `max` characters of `text`.
pub(crate) fn tail(text: &str, max: usize) -> String {
    let n = text.chars().count();
    if n <= max {
        return text.to_owned();
    }
    let skip = n - max;
    format!("…{}", text.chars().skip(skip).collect::<String>())
}

pub(crate) struct Ran {
    pub ok: bool,
    pub output: String,
}

/// Where command output goes as it arrives: `(stream, line)`, where `stream`
/// is `"stdout"` or `"stderr"` and `line` keeps its trailing newline.
pub type Sink<'a> = &'a (dyn Fn(&'static str, &str) + Send + Sync);

/// A [`Sink`] that drops everything.
pub fn quiet(_stream: &'static str, _line: &str) {}

/// Runs `command` in `dir` with a timeout, capturing combined output and
/// passing each line to `sink` as it arrives (after a `$ <command>` header).
pub(crate) async fn run(
    command: &[String],
    dir: &Path,
    env: &[(&str, Option<OsString>)],
    timeout: Duration,
    sink: Sink<'_>,
) -> Ran {
    let Some((program, args)) = command.split_first() else {
        return Ran {
            ok: false,
            output: "empty command".into(),
        };
    };
    sink("stdout", &format!("$ {}\n", command.join(" ")));
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Its own process group, killed whole on timeout or drop: a test
    // command's cargo must not outlive it holding the build lock.
    pdh_native::own_process_group(&mut cmd);
    for (k, v) in env {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            return Ran {
                ok: false,
                output: format!("{program}: {e}"),
            };
        }
    };
    let mut group = pdh_native::GroupKill::new(child.id());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    if let Some(out) = child.stdout.take() {
        tokio::spawn(forward_lines(out, "stdout", tx.clone()));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(forward_lines(err, "stderr", tx.clone()));
    }
    drop(tx);
    let mut output = String::new();
    let collect = async {
        while let Some((stream, line)) = rx.recv().await {
            sink(stream, &line);
            output.push_str(&line);
        }
        child.wait().await
    };
    let outcome = tokio::time::timeout(timeout, collect).await;
    match outcome {
        Ok(Ok(status)) => {
            group.disarm();
            Ran {
                ok: status.success(),
                output,
            }
        }
        Ok(Err(e)) => Ran {
            ok: false,
            output: format!("{program}: {e}"),
        },
        Err(_) => {
            group.kill();
            Ran {
                ok: false,
                output: format!(
                    "{} timed out after {}s",
                    command.join(" "),
                    timeout.as_secs()
                ),
            }
        }
    }
}

async fn forward_lines(
    reader: impl tokio::io::AsyncRead + Unpin,
    stream: &'static str,
    tx: tokio::sync::mpsc::UnboundedSender<(&'static str, String)>,
) {
    use tokio::io::AsyncBufReadExt;
    // Bytes, not `lines()`: invalid UTF-8 must not stop the reader (and
    // close the pipe under the child).
    let mut reader = tokio::io::BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => break,
            Ok(_) => {
                if buf.last() == Some(&b'\n') {
                    buf.pop();
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                }
                let line = format!("{}\n", String::from_utf8_lossy(&buf));
                if tx.send((stream, line)).is_err() {
                    break;
                }
            }
            Err(error) => {
                tracing::warn!(%error, stream, "reading command output");
                break;
            }
        }
    }
}
