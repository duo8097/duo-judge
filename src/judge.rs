use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{Notify, Semaphore};
use tokio::time::{timeout, Instant};

use crate::problems::{Problem, TestCase};
use crate::toolchain::Toolchain;

// The first compilation can be slow because Zig builds its C++ runtime into
// the local cache. Later submissions reuse the cache and compile in seconds.
const COMPILE_TIMEOUT: Duration = Duration::from_secs(90);
const COMPILE_MESSAGE_LIMIT: usize = 10 * 1024;
const OUTPUT_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Verdict {
    #[serde(rename = "AC")]
    Accepted,
    #[serde(rename = "WA")]
    WrongAnswer,
    #[serde(rename = "TLE")]
    TimeLimitExceeded,
    #[serde(rename = "RE")]
    RuntimeError,
    #[serde(rename = "CE")]
    CompilationError,
}

#[derive(Debug, Serialize)]
pub struct TestResult {
    pub test: u32,
    pub verdict: Verdict,
    pub time_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SubmitResult {
    pub verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compile_message: Option<String>,
    pub tests: Vec<TestResult>,
}

#[derive(Clone)]
pub struct Judge {
    toolchain: Toolchain,
    cache_dir: PathBuf,
    queue: Arc<Semaphore>,
}

impl Judge {
    pub fn new(toolchain: Toolchain) -> Self {
        let cache_dir = toolchain.cache_dir();
        Self {
            toolchain,
            cache_dir,
            // One submission at a time keeps timings stable.
            queue: Arc::new(Semaphore::new(1)),
        }
    }

    pub async fn submit(&self, problem: &Problem, code: String) -> Result<SubmitResult> {
        let _permit = self
            .queue
            .acquire()
            .await
            .context("Hàng đợi chấm bài đã đóng")?;
        let compiler = self
            .toolchain
            .compiler()
            .await
            .context("Toolchain Zig chưa sẵn sàng. Hãy chờ quá trình tải/kiểm tra hoàn tất.")?;
        self.submit_inner(compiler, problem, code).await
    }

    async fn submit_inner(
        &self,
        compiler: PathBuf,
        problem: &Problem,
        code: String,
    ) -> Result<SubmitResult> {
        let workdir = tempfile::Builder::new()
            .prefix("duo-judge-")
            .tempdir()
            .context("Không tạo được thư mục chấm tạm")?;
        let source = workdir.path().join("sol.cpp");
        let executable = workdir
            .path()
            .join(if cfg!(windows) { "sol.exe" } else { "sol" });
        tokio::fs::write(&source, code)
            .await
            .with_context(|| format!("Không ghi được {}", source.display()))?;
        tokio::fs::create_dir_all(&self.cache_dir)
            .await
            .with_context(|| format!("Không tạo được cache {}", self.cache_dir.display()))?;

        let compile = compile(
            &compiler,
            &self.cache_dir,
            workdir.path(),
            &source,
            &executable,
        )
        .await?;
        if let Some(message) = compile {
            return Ok(SubmitResult {
                verdict: Verdict::CompilationError,
                compile_message: Some(message),
                tests: Vec::new(),
            });
        }

        let mut overall = Verdict::Accepted;
        let mut results = Vec::with_capacity(problem.tests.len());
        for test in &problem.tests {
            let result = run_test(
                &executable,
                workdir.path(),
                test,
                problem.time_limit_ms,
                problem.memory_limit_mb,
            )
            .await?;
            if result.verdict != Verdict::Accepted && overall == Verdict::Accepted {
                overall = result.verdict;
            }
            let failed = result.verdict != Verdict::Accepted;
            results.push(result);
            if failed && problem.stop_on_first_failure {
                break;
            }
        }

        Ok(SubmitResult {
            verdict: overall,
            compile_message: None,
            tests: results,
        })
    }
}

async fn compile(
    compiler: &Path,
    cache_dir: &Path,
    workdir: &Path,
    source: &Path,
    executable: &Path,
) -> Result<Option<String>> {
    let mut command = Command::new(compiler);
    command
        .arg("c++")
        .arg("-O2")
        .arg("-std=c++17")
        .arg(source)
        .arg("-o")
        .arg(executable)
        .current_dir(workdir)
        .env("ZIG_LOCAL_CACHE_DIR", cache_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = command
        .spawn()
        .with_context(|| format!("Không chạy được compiler {}", compiler.display()))?;
    let stdout = child.stdout.take().context("Compiler không có stdout")?;
    let stderr = child.stderr.take().context("Compiler không có stderr")?;
    let stdout_task = tokio::spawn(read_capped(stdout, COMPILE_MESSAGE_LIMIT));
    let stderr_task = tokio::spawn(read_capped(stderr, COMPILE_MESSAGE_LIMIT));

    let waited = timeout(COMPILE_TIMEOUT, child.wait()).await;
    let status = match waited {
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            abort_and_join(stdout_task).await;
            abort_and_join(stderr_task).await;
            return Ok(Some(format!(
                "Biên dịch quá thời gian ({} giây).",
                COMPILE_TIMEOUT.as_secs()
            )));
        }
        Ok(status) => status.context("Không chờ được compiler")?,
    };

    let (stderr, stderr_truncated) = join_capped(stderr_task).await?;
    let (stdout, stdout_truncated) = join_capped(stdout_task).await?;

    if !status.success() {
        let (bytes, truncated) = if stderr.is_empty() {
            (stdout, stdout_truncated)
        } else {
            (stderr, stderr_truncated)
        };
        let mut message = String::from_utf8_lossy(&bytes).into_owned();
        if truncated {
            message.push_str("\n[... thông báo biên dịch đã bị cắt ...]");
        }
        if message.trim().is_empty() {
            message = format!("Trình biên dịch thoát với trạng thái {status}.");
        }
        return Ok(Some(message));
    }

    if !executable.is_file() {
        bail!(
            "Compiler báo thành công nhưng không tạo ra executable {}",
            executable.display()
        );
    }
    Ok(None)
}

async fn read_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut stored = Vec::new();
    let mut truncated = false;
    let mut buffer = [0_u8; 8192];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        if stored.len() < limit {
            let take = (limit - stored.len()).min(read);
            stored.extend_from_slice(&buffer[..take]);
            if take < read {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    Ok((stored, truncated))
}

async fn join_capped(
    handle: tokio::task::JoinHandle<std::io::Result<(Vec<u8>, bool)>>,
) -> Result<(Vec<u8>, bool)> {
    handle
        .await
        .context("Task đọc output của compiler dừng bất thường")?
        .context("Không đọc được output của compiler")
}

async fn abort_and_join<T>(handle: tokio::task::JoinHandle<T>) {
    handle.abort();
    let _ = handle.await;
}

enum CapturedOutput {
    Complete(Vec<u8>),
    TooLarge,
}

async fn run_test(
    executable: &Path,
    workdir: &Path,
    test: &TestCase,
    time_limit_ms: u64,
    memory_limit_mb: u64,
) -> Result<TestResult> {
    let input = tokio::fs::read(&test.input)
        .await
        .with_context(|| format!("Không đọc được input {}", test.input.display()))?;
    let expected = tokio::fs::read(&test.expected)
        .await
        .with_context(|| format!("Không đọc được đáp án {}", test.expected.display()))?;

    let mut command = Command::new(executable);
    command
        .current_dir(workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    configure_command_memory_limit(&mut command, memory_limit_mb)?;

    let started = Instant::now();
    let mut child = command
        .spawn()
        .with_context(|| format!("Không chạy được executable {}", executable.display()))?;
    let _memory_guard = attach_memory_guard(&child, memory_limit_mb)?;

    let stdin = child.stdin.take().context("Process không có stdin")?;
    let stdout = child.stdout.take().context("Process không có stdout")?;

    let mut writer = tokio::spawn(async move {
        let mut stdin = stdin;
        let _ = stdin.write_all(&input).await;
        let _ = stdin.shutdown().await;
    });

    let too_large = Arc::new(Notify::new());
    let too_large_reader = too_large.clone();
    let mut reader = tokio::spawn(async move {
        let result = read_output_limited(stdout, OUTPUT_LIMIT).await;
        if matches!(result, Ok(CapturedOutput::TooLarge)) {
            too_large_reader.notify_one();
        }
        result
    });

    let limit = Duration::from_millis(time_limit_ms);
    let too_large_wait = too_large.clone();
    enum WaitOutcome {
        Timeout,
        TooLarge,
        Exited(std::process::ExitStatus),
    }

    let outcome = tokio::select! {
        _ = tokio::time::sleep(limit) => WaitOutcome::Timeout,
        _ = async move { too_large_wait.notified().await } => WaitOutcome::TooLarge,
        status = child.wait() => WaitOutcome::Exited(status.context("Không chờ được process")?),
    };
    let elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

    match outcome {
        WaitOutcome::Timeout => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            abort_and_join(reader).await;
            abort_and_join(writer).await;
            Ok(TestResult {
                test: test.index,
                verdict: Verdict::TimeLimitExceeded,
                time_ms: time_limit_ms,
                message: Some(format!("Quá giới hạn {time_limit_ms} ms")),
            })
        }
        WaitOutcome::TooLarge => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            abort_and_join(reader).await;
            abort_and_join(writer).await;
            Ok(TestResult {
                test: test.index,
                verdict: Verdict::RuntimeError,
                time_ms: elapsed_ms,
                message: Some(format!(
                    "Output vượt giới hạn {} MB",
                    OUTPUT_LIMIT / 1024 / 1024
                )),
            })
        }
        WaitOutcome::Exited(status) => {
            let output = match timeout(Duration::from_secs(2), &mut reader).await {
                Ok(joined) => joined
                    .context("Task đọc stdout dừng bất thường")?
                    .context("Không đọc được stdout")?,
                Err(_) => {
                    reader.abort();
                    let _ = reader.await;
                    writer.abort();
                    let _ = writer.await;
                    return Ok(TestResult {
                        test: test.index,
                        verdict: Verdict::RuntimeError,
                        time_ms: elapsed_ms,
                        message: Some("Không đọc hết được stdout".to_owned()),
                    });
                }
            };
            if timeout(Duration::from_secs(1), &mut writer).await.is_err() {
                writer.abort();
                let _ = writer.await;
            }

            match output {
                CapturedOutput::TooLarge => Ok(TestResult {
                    test: test.index,
                    verdict: Verdict::RuntimeError,
                    time_ms: elapsed_ms,
                    message: Some(format!(
                        "Output vượt giới hạn {} MB",
                        OUTPUT_LIMIT / 1024 / 1024
                    )),
                }),
                CapturedOutput::Complete(_actual) if !status.success() => Ok(TestResult {
                    test: test.index,
                    verdict: Verdict::RuntimeError,
                    time_ms: elapsed_ms,
                    message: Some(format!("Chương trình thoát với trạng thái {status}")),
                }),
                CapturedOutput::Complete(actual) => {
                    if outputs_match(&expected, &actual) {
                        Ok(TestResult {
                            test: test.index,
                            verdict: Verdict::Accepted,
                            time_ms: elapsed_ms,
                            message: None,
                        })
                    } else {
                        Ok(TestResult {
                            test: test.index,
                            verdict: Verdict::WrongAnswer,
                            time_ms: elapsed_ms,
                            message: Some("Output không khớp đáp án".to_owned()),
                        })
                    }
                }
            }
        }
    }
}

async fn read_output_limited<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<CapturedOutput> {
    let mut stored = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(CapturedOutput::Complete(stored));
        }
        if stored.len() + read > limit {
            return Ok(CapturedOutput::TooLarge);
        }
        stored.extend_from_slice(&buffer[..read]);
    }
}

/// Compare outputs token by token. Trailing whitespace and different line
/// endings therefore do not matter.
pub fn outputs_match(expected: &[u8], actual: &[u8]) -> bool {
    let (Ok(expected), Ok(actual)) = (std::str::from_utf8(expected), std::str::from_utf8(actual))
    else {
        return false;
    };
    expected.split_whitespace().eq(actual.split_whitespace())
}

#[cfg(target_os = "linux")]
fn configure_command_memory_limit(command: &mut Command, memory_limit_mb: u64) -> Result<()> {
    use std::os::unix::process::CommandExt;

    let limit_bytes = memory_limit_mb.saturating_mul(1024 * 1024) as libc::rlim_t;
    // SAFETY: setrlimit is async-signal-safe, and the closure captures only Copy data.
    unsafe {
        command.as_std_mut().pre_exec(move || {
            let limit = libc::rlimit {
                rlim_cur: limit_bytes,
                rlim_max: limit_bytes,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn configure_command_memory_limit(_command: &mut Command, _memory_limit_mb: u64) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
struct MemoryGuard {
    _job: Option<windows_job::JobHandle>,
}

#[cfg(not(windows))]
struct MemoryGuard;

#[cfg(windows)]
fn attach_memory_guard(child: &Child, memory_limit_mb: u64) -> Result<MemoryGuard> {
    Ok(MemoryGuard {
        _job: windows_job::attach(child, memory_limit_mb)?,
    })
}

#[cfg(not(windows))]
fn attach_memory_guard(_child: &Child, _memory_limit_mb: u64) -> Result<MemoryGuard> {
    Ok(MemoryGuard)
}

#[cfg(windows)]
mod windows_job {
    use std::ffi::c_void;

    use anyhow::{Context, Result};
    use tokio::process::Child;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
    };

    // Store the handle as an integer so the guard (and therefore the judge
    // future) stays Send. Windows handles are kernel objects and may be closed
    // from any thread.
    pub struct JobHandle(usize);

    impl Drop for JobHandle {
        fn drop(&mut self) {
            // SAFETY: this handle was returned by CreateJobObjectW and is
            // closed exactly once, when JobHandle is dropped.
            unsafe {
                let _ = CloseHandle(HANDLE(self.0 as *mut c_void));
            }
        }
    }

    pub fn attach(child: &Child, memory_limit_mb: u64) -> Result<Option<JobHandle>> {
        let Some(raw_handle) = child.raw_handle() else {
            // A very short-lived process may already have exited.
            return Ok(None);
        };
        let process = HANDLE(raw_handle);

        // SAFETY: the process handle belongs to `child` and stays valid while
        // we call AssignProcessToJobObject. The job handle is owned by JobHandle.
        unsafe {
            let job = CreateJobObjectW(None, PCWSTR::null())
                .context("Không tạo được Job Object cho giới hạn bộ nhớ")?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            info.ProcessMemoryLimit = (memory_limit_mb as usize).saturating_mul(1024 * 1024);

            let set = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if let Err(err) = set {
                let _ = CloseHandle(job);
                return Err(err).context("Không đặt được giới hạn bộ nhớ cho Job Object");
            }
            if let Err(err) = AssignProcessToJobObject(job, process) {
                let _ = CloseHandle(job);
                return Err(err).context("Không gán được process vào Job Object");
            }
            Ok(Some(JobHandle(job.0 as usize)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_comparison_ignores_whitespace() {
        assert!(outputs_match(b"1 2\n3\n", b"1  2\r\n3"));
        assert!(outputs_match(b"5\n", b"5"));
        assert!(outputs_match(b"", b" \n\t"));
    }

    #[test]
    fn token_comparison_rejects_wrong_output() {
        assert!(!outputs_match(b"1 2", b"1 3"));
        assert!(!outputs_match(b"1 2", b"1 2 3"));
        assert!(!outputs_match(b"1 2 3", b"1 2"));
        assert!(!outputs_match(b"hello", b"HELLO"));
    }

    #[test]
    fn token_comparison_rejects_invalid_utf8() {
        assert!(!outputs_match(b"ok", &[0xff, 0xfe]));
    }
}
