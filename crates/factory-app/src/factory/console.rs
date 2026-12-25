//! Short-lived, read-only command previews. Never replace the check's evidence
//! or the agent's tool report with the (possibly truncated) display tail.
use crate::factory_api::ConsoleOutput;
use factory_core::WorkItemId;
use std::collections::{HashMap, VecDeque};
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};

const MAX_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(crate) struct Preview {
    bytes: VecDeque<u8>,
    last: Option<Instant>,
}

impl Preview {
    pub fn append(&mut self, chunk: &[u8]) {
        let chunk = &chunk[chunk.len().saturating_sub(MAX_BYTES)..];
        self.bytes
            .drain(..(self.bytes.len() + chunk.len()).saturating_sub(MAX_BYTES));
        self.bytes.extend(chunk);
        self.last = Some(Instant::now());
    }

    pub fn snapshot(&mut self, running: bool) -> ConsoleOutput {
        let bytes = self.bytes.make_contiguous();
        let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        let start = body
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, b)| **b == b'\n')
            .nth(199)
            .map_or(0, |(i, _)| i + 1);
        ConsoleOutput {
            text: String::from_utf8_lossy(&bytes[start..]).into_owned(),
            running,
            quiet_ms: self.last.map(|t| t.elapsed().as_millis() as i64),
        }
    }
}

type Key = (WorkItemId, i64);
type Checks = HashMap<Key, Arc<Mutex<Preview>>>;
fn checks() -> &'static Mutex<Checks> {
    static CHECKS: OnceLock<Mutex<Checks>> = OnceLock::new();
    CHECKS.get_or_init(Default::default)
}

pub fn preview(item: &WorkItemId, started: i64) -> Option<Arc<Mutex<Preview>>> {
    checks().lock().ok()?.get(&(item.clone(), started)).cloned()
}

/// Keep the last frame for a final poll, including on timeout/cancellation.
struct Recording(Key);
impl Drop for Recording {
    fn drop(&mut self) {
        let key = self.0.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            checks().lock().unwrap().remove(&key);
        });
    }
}

async fn drain(
    mut pipe: impl AsyncRead + Unpin,
    preview: &Mutex<Preview>,
) -> std::io::Result<Vec<u8>> {
    let mut saved = Vec::new();
    let mut buf = [0; 8192];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            return Ok(saved);
        }
        saved.extend_from_slice(&buf[..n]);
        preview.lock().unwrap().append(&buf[..n]);
    }
}

/// Kills the process group a child leads, if it is dropped before the child
/// has ended. Killing only the child would leave whatever it had started.
struct EndGroup(Option<i32>);
impl Drop for EndGroup {
    fn drop(&mut self) {
        let Some(pid) = self.0 else { return };
        // SAFETY: plain calls on a child not yet waited for, so the number is
        // still its own. One in this server's group is left to `kill_on_drop`.
        unsafe {
            if libc::getpgid(pid) == pid {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
    }
}

pub async fn capture(
    item: &WorkItemId,
    started: i64,
    command: &mut tokio::process::Command,
) -> std::io::Result<Output> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut group = EndGroup(child.id().map(|pid| pid as i32));
    let preview = Arc::new(Mutex::new(Preview::default()));
    let key = (item.clone(), started);
    checks()
        .lock()
        .unwrap()
        .insert(key.clone(), preview.clone());
    let _recording = Recording(key);
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (status, stdout, stderr) = tokio::try_join!(
        async {
            let status = child.wait().await;
            group.0 = None;
            status
        },
        drain(stdout, &preview),
        drain(stderr, &preview)
    )?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_bounds_lines_and_unterminated_output() {
        let mut tail = Preview::default();
        assert_eq!(tail.snapshot(true).quiet_ms, None);
        tail.append(&vec![b'x'; MAX_BYTES + 1]);
        assert_eq!(tail.snapshot(true).text.len(), MAX_BYTES);
        for n in 0..201 {
            tail.append(format!("{n}\n").as_bytes());
        }
        assert!(tail.snapshot(true).text.starts_with("1\n"));
        tail.append(b"progress");
        let frame = tail.snapshot(true);
        assert!(frame.text.starts_with("2\n") && frame.text.ends_with("progress"));
        assert!(frame.quiet_ms.is_some());
    }

    /// As a check in a namespace is run: the shell is `nsenter`'s child there.
    #[tokio::test]
    async fn a_timed_out_check_ends_what_it_started() {
        let mut command = tokio::process::Command::new("bash");
        command
            .args(["-c", "sleep 30 & echo $!; wait"])
            .process_group(0)
            .kill_on_drop(true);
        let item = WorkItemId::new("WO-9984");
        let ran = tokio::time::timeout(Duration::from_secs(1), capture(&item, 1, &mut command));
        assert!(ran.await.is_err());

        let tail = preview(&item, 1).unwrap().lock().unwrap().snapshot(false);
        let started = tail.text.trim().parse::<u32>().unwrap();
        for _ in 0..100 {
            // Gone, or a zombie nobody has collected yet.
            match std::fs::read_to_string(format!("/proc/{started}/stat")) {
                Ok(stat) if !stat.contains(") Z ") => {}
                _ => return,
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the check's own child {started} is still running");
    }

    #[tokio::test]
    async fn timed_out_check_retains_a_final_preview() {
        let item = WorkItemId::new("WO-9983");
        let mut command = tokio::process::Command::new("bash");
        command
            .args(["-c", "echo started; exec sleep 30"])
            .kill_on_drop(true);
        let result =
            tokio::time::timeout(Duration::from_secs(1), capture(&item, 1, &mut command)).await;
        assert!(result.is_err());
        let tail = preview(&item, 1).unwrap();
        let frame = tail.lock().unwrap().snapshot(false);
        assert!(!frame.running);
        assert_eq!(frame.text, "started\n");
    }

    #[tokio::test]
    async fn preview_is_scoped_and_live_without_changing_evidence() {
        let item = WorkItemId::new("WO-9981");
        let mut command = tokio::process::Command::new("bash");
        command.args(["-c", "printf first; sleep 0.3; printf second >&2; exit 3"]);
        let watch = async {
            for _ in 0..40 {
                if let Some(p) = preview(&item, 42) {
                    if p.lock().unwrap().snapshot(true).text == "first" {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("did not see partial output before exit");
        };
        let (out, _) = tokio::join!(capture(&item, 42, &mut command), watch);
        let out = out.unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout, b"first");
        assert_eq!(out.stderr, b"second");
        assert!(preview(&item, 43).is_none());
        assert!(preview(&WorkItemId::new("WO-9982"), 42).is_none());
        assert_eq!(
            preview(&item, 42)
                .unwrap()
                .lock()
                .unwrap()
                .snapshot(false)
                .text,
            "firstsecond"
        );
    }
}
