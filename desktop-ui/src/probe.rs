//! Shared cancellation and bounded output for read-only subprocess queries.
use std::{
    io::Read,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Dropping a job cancels its workers. Match the token before accepting
/// results so an earlier query cannot overwrite a newer one.
#[derive(Default)]
pub struct Job(Arc<AtomicBool>);

impl Drop for Job {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

impl Job {
    pub fn matches(&self, id: &AtomicBool) -> bool {
        std::ptr::eq(self.0.as_ref(), id)
    }

    pub fn token(&self) -> Arc<AtomicBool> {
        self.0.clone()
    }
}

/// Terminate the child on cancellation, timeout, or excessive output.
/// Commands that mutate data must use a separate, non-interruptible runner.
pub(crate) fn run(
    cmd: &mut Command,
    seconds: u64,
    stop: &AtomicBool,
) -> Result<(i32, Vec<u8>), String> {
    if stop.load(Relaxed) {
        return Err("已取消".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    const LIMIT: u64 = 4 * 1024 * 1024;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_remove("LANHUB_TOKEN")
        .env_remove("LANHUB_PORT")
        .spawn()
        .map_err(|_| "启动查询失败，请检查系统命令。")?;
    let input = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let result = input
            .take(LIMIT + 1)
            .read_to_end(&mut buffer)
            .map(|_| buffer);
        let _ = tx.send(result);
    });
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut output = None;
    let error = loop {
        if stop.load(Relaxed) {
            break "已取消";
        }
        if Instant::now() >= deadline {
            break "查询超时，请稍后重试。";
        }
        if output.is_none()
            && let Ok(message) = rx.try_recv()
        {
            match message {
                Ok(bytes) if bytes.len() <= LIMIT as usize => output = Some(bytes),
                Ok(_) => break "查询返回的数据过多。",
                Err(_) => break "读取结果失败。",
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some(bytes) = output {
                    return Ok((status.code().unwrap_or(-1), bytes));
                }
            }
            Ok(None) => (),
            Err(_) => break "查询进程异常退出。",
        }
        thread::sleep(Duration::from_millis(40));
    };
    let _ = child.kill();
    let _ = child.wait();
    Err(error.into())
}
