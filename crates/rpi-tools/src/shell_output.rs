//! Shared shell capture for Bash, PowerShell, and interactive commands.
//!
//! Native stdout and stderr feed a bounded channel. The consumer sanitizes
//! the combined stream and retains a rolling preview. If output exceeds
//! either preview limit, the complete sanitized stream is written to a temp
//! file in batches. A terminal result advertises its path after the last
//! captured bytes have been written.
//!
//! With `return_execution_errors`, the result carries the execution error
//! together with any captured output so the caller can render both.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::env::{ExecutionEnv, FileContent, ShellExecOptions};
use crate::error::{ExecutionError, ExecutionErrorCode};
use crate::truncate::{
    trim_to_last_utf8_bytes, truncate_tail, TruncationLimit, TruncationOptions, TruncationResult,
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES,
};

const MAX_TAIL_BYTES: usize = DEFAULT_MAX_BYTES * 2;
const SPILL_BATCH_BYTES: usize = 64 * 1024;
const NATIVE_OUTPUT_QUEUE: usize = 16;

/// Mirrors `ShellCaptureProgress`.
#[derive(Clone)]
pub struct ShellCaptureProgress {
    pub output: String,
    pub truncation: TruncationResult,
    pub full_output_path: Option<PathBuf>,
    pub last_line_bytes: usize,
}

/// Mirrors `ShellCaptureResult`.
#[derive(Clone)]
pub struct ShellCaptureResult {
    pub output: String,
    pub truncation: TruncationResult,
    pub full_output_path: Option<PathBuf>,
    pub last_line_bytes: usize,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub truncated: bool,
    pub execution_error: Option<ExecutionError>,
}

/// Mirrors `ShellCaptureOptions`.
pub struct ShellCaptureOptions<'a> {
    pub shell: Option<crate::env::ShellOverride>,
    pub cwd: Option<PathBuf>,
    pub env: Option<HashMap<String, String>>,
    pub inherit_env: bool,
    pub timeout: Option<f64>,
    pub cancel: Option<&'a CancellationToken>,
    pub on_chunk: Option<Box<dyn FnMut(&str, &dyn Fn() -> ShellCaptureProgress) + Send + 'a>>,
    pub return_execution_errors: bool,
}

impl<'a> Default for ShellCaptureOptions<'a> {
    fn default() -> Self {
        Self {
            shell: None,
            cwd: None,
            env: None,
            inherit_env: true,
            timeout: None,
            cancel: None,
            on_chunk: None,
            return_execution_errors: false,
        }
    }
}

#[derive(Default)]
struct CaptureState {
    tail_output: String,
    total_bytes: usize,
    completed_lines: usize,
    current_line_bytes: usize,
    last_completed_line_bytes: usize,
}

impl CaptureState {
    fn ingest_chunk(&mut self, text: &str) {
        self.total_bytes += text.len();
        self.completed_lines += text.matches('\n').count();
        if let Some((complete, tail)) = text.rsplit_once('\n') {
            self.last_completed_line_bytes = complete
                .rsplit_once('\n')
                .map_or(self.current_line_bytes + complete.len(), |(_, line)| {
                    line.len()
                });
            self.current_line_bytes = tail.len();
        } else {
            self.current_line_bytes += text.len();
        }
        if text.len() >= MAX_TAIL_BYTES {
            self.tail_output.clear();
            self.tail_output
                .push_str(trim_to_last_utf8_bytes(text, MAX_TAIL_BYTES));
        } else {
            self.tail_output.push_str(text);
            if self.tail_output.len() > MAX_TAIL_BYTES {
                // Drop extra history once so the next few reads can append
                // without shifting the same tail for every new chunk.
                let keep = trim_to_last_utf8_bytes(
                    &self.tail_output,
                    MAX_TAIL_BYTES - DEFAULT_MAX_BYTES / 2,
                )
                .len();
                self.tail_output.drain(..self.tail_output.len() - keep);
            }
        }
    }

    fn total_lines(&self) -> usize {
        self.completed_lines + usize::from(self.current_line_bytes > 0)
    }

    fn is_truncated(&self) -> bool {
        self.total_lines() > DEFAULT_MAX_LINES || self.total_bytes > DEFAULT_MAX_BYTES
    }

    fn create_progress(&self, full_output_path: Option<PathBuf>) -> ShellCaptureProgress {
        let tail = truncate_tail(&self.tail_output, TruncationOptions::default());
        let truncated = self.is_truncated();
        let truncated_by = if truncated {
            tail.truncated_by
                .or(if self.total_bytes > DEFAULT_MAX_BYTES {
                    Some(TruncationLimit::Bytes)
                } else {
                    Some(TruncationLimit::Lines)
                })
        } else {
            None
        };
        let truncation = TruncationResult {
            truncated,
            truncated_by,
            total_lines: self.total_lines(),
            total_bytes: self.total_bytes,
            ..tail
        };
        ShellCaptureProgress {
            output: truncation.content.clone(),
            truncation,
            full_output_path,
            last_line_bytes: if self.current_line_bytes > 0 {
                self.current_line_bytes
            } else {
                self.last_completed_line_bytes
            },
        }
    }
}

struct OutputSpill {
    env: Arc<dyn ExecutionEnv>,
    path: Option<PathBuf>,
    pending: String,
    failed: bool,
}

impl OutputSpill {
    async fn record(&mut self, text: &str, truncated: bool) {
        if self.failed {
            return;
        }
        self.pending.push_str(text);
        if truncated && (self.path.is_none() || self.pending.len() >= SPILL_BATCH_BYTES) {
            self.flush().await;
        }
    }

    async fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        // Flushing what has already arrived is part of settling the command.
        // It also preserves diagnostics after the execution token is cancelled.
        let result = async {
            let path = match &self.path {
                Some(path) => path,
                None => self
                    .path
                    .insert(self.env.create_temp_file("bash-", ".log", None).await?),
            };
            self.env
                .append_file(
                    &path.to_string_lossy(),
                    FileContent::Text(std::mem::take(&mut self.pending)),
                    None,
                )
                .await
        }
        .await;
        if let Err(error) = result {
            tracing::warn!("shell full-output file unavailable: {error}");
            self.failed = true;
            self.pending.clear();
            if let Some(path) = self.path.take() {
                let _ = self
                    .env
                    .remove(&path.to_string_lossy(), false, true, None)
                    .await;
            }
        }
    }

    async fn finish(mut self) -> Option<PathBuf> {
        if self.path.is_some() {
            self.flush().await;
        }
        self.path.take()
    }
}

impl Drop for OutputSpill {
    fn drop(&mut self) {
        if let (Some(path), Ok(runtime)) = (self.path.take(), tokio::runtime::Handle::try_current())
        {
            let env = self.env.clone();
            runtime.spawn(async move {
                let _ = env.remove(&path.to_string_lossy(), false, true, None).await;
            });
        }
    }
}

/// Sanitize a chunk: drop C0 controls (except TAB/LF/CR) and interlinear
/// annotation chars (U+FFF9..U+FFFB), then strip all CR. Mirrors
/// `sanitizeBinaryOutput` + the per-chunk `.replace(/\r/g, "")`.
///
/// ANSI escape sequences are consumed whole rather than having just their
/// leading ESC byte (a C0 control) dropped: dropping only ESC left the
/// sequence body behind, so colored output (e.g. `vite` build logs) surfaced
/// as literal `[36m`-style garbage in the tool response.
pub(crate) fn sanitize_and_strip_cr(chunk: &str) -> String {
    let mut out = String::with_capacity(chunk.len());
    let mut chars = chunk.chars().peekable();
    while let Some(c) = chars.next() {
        let u = c as u32;
        if c == '\x1b' {
            skip_escape_sequence(&mut chars);
        } else if u == 0x09 || u == 0x0a || u == 0x0d {
            out.push(c);
        } else if u <= 0x1f {
            // other C0 controls → drop
        } else if (0xfff9..=0xfffb).contains(&u) {
            // interlinear annotation → drop
        } else {
            out.push(c);
        }
    }
    out.replace('\r', "")
}

/// Consume one ANSI escape sequence, starting just after the ESC byte the
/// caller already read. Handles CSI (`ESC [ … final`), OSC (`ESC ] … BEL |
/// `ESC \`), and charset designators (`ESC ( X`); any other escape swallows a
/// single following char.
fn skip_escape_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek() {
        Some('[') => {
            chars.next();
            // CSI: parameter/intermediate bytes, terminated by a final byte in
            // the 0x40..=0x7E range.
            while let Some(c) = chars.next() {
                if (0x40..=0x7e).contains(&(c as u32)) {
                    break;
                }
            }
        }
        Some(']') => {
            chars.next();
            // OSC: terminated by BEL (0x07) or ST (ESC \).
            while let Some(c) = chars.next() {
                if c == '\x07' {
                    break;
                }
                if c == '\x1b' {
                    if let Some('\\') = chars.peek() {
                        chars.next();
                    }
                    break;
                }
            }
        }
        Some('(') | Some(')') => {
            // Charset designator: ESC ( or ESC ) followed by one char.
            chars.next();
            chars.next();
        }
        Some(_) => {
            chars.next();
        }
        None => {}
    }
}

/// Applies a tool-specific transformation per chunk before capture
/// bookkeeping (preview, truncation counters, full-output spill). Keeping the
/// transform here means a decoded stream cannot leave the returned preview and
/// the spill file disagreeing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CaptureStream {
    Stdout,
    Stderr,
}

pub(crate) trait ChunkFilter: Send {
    /// Transform one sanitized chunk. Text the filter does not recognize must
    /// pass through unchanged.
    fn push(&mut self, stream: CaptureStream, chunk: String) -> String;
    /// Flush bytes buffered across chunks at end of stream.
    fn finish(&mut self) -> String;
    /// Whether the filter needs per-stream chunk framing. Filters that keep
    /// stdout and stderr records separate return `true` and run over
    /// [`crate::env::Shell::exec_streamed_tagged`]; ordinary capture keeps
    /// [`crate::env::Shell::exec_streamed`] so custom shells that override it
    /// are not bypassed.
    fn requires_stream_tags(&self) -> bool {
        false
    }
}

struct PassThrough;

impl ChunkFilter for PassThrough {
    fn push(&mut self, _stream: CaptureStream, chunk: String) -> String {
        chunk
    }
    fn finish(&mut self) -> String {
        String::new()
    }
}

/// Run the shell and consume its output while the process is running.
pub async fn execute_shell_with_capture(
    env: &Arc<dyn ExecutionEnv>,
    command: &str,
    options: ShellCaptureOptions<'_>,
) -> Result<ShellCaptureResult, ExecutionError> {
    execute_shell_with_capture_filtered(env, command, options, &mut PassThrough).await
}

/// Chunk receiver for either streamed dispatch mode.
enum ChunkStream {
    Tagged(mpsc::Receiver<(bool, String)>),
    Untagged(mpsc::Receiver<String>),
}

impl ChunkStream {
    async fn recv(&mut self) -> Option<(bool, String)> {
        match self {
            Self::Tagged(receiver) => receiver.recv().await,
            // Merged chunks have no stream tag; only tag-aware filters read it.
            Self::Untagged(receiver) => receiver.recv().await.map(|chunk| (false, chunk)),
        }
    }
}

async fn collect_chunks(
    env: &Arc<dyn ExecutionEnv>,
    mut chunks: ChunkStream,
    mut on_chunk: Option<Box<dyn FnMut(&str, &dyn Fn() -> ShellCaptureProgress) + Send + '_>>,
    filter: &mut dyn ChunkFilter,
) -> ShellCaptureProgress {
    let mut state = CaptureState::default();
    let mut spill = OutputSpill {
        env: env.clone(),
        path: None,
        pending: String::new(),
        failed: false,
    };
    while let Some((is_stderr, chunk)) = chunks.recv().await {
        let text = sanitize_and_strip_cr(&chunk);
        let stream = if is_stderr {
            CaptureStream::Stderr
        } else {
            CaptureStream::Stdout
        };
        let text = filter.push(stream, text);
        state.ingest_chunk(&text);
        spill.record(&text, state.is_truncated()).await;
        if let Some(callback) = on_chunk.as_mut() {
            callback(&chunk, &|| state.create_progress(None));
        }
    }
    let tail = filter.finish();
    if !tail.is_empty() {
        state.ingest_chunk(&tail);
        spill.record(&tail, state.is_truncated()).await;
    }
    state.create_progress(spill.finish().await)
}

/// [`execute_shell_with_capture`] with a crate-private [`ChunkFilter`].
pub(crate) async fn execute_shell_with_capture_filtered(
    env: &Arc<dyn ExecutionEnv>,
    command: &str,
    options: ShellCaptureOptions<'_>,
    filter: &mut dyn ChunkFilter,
) -> Result<ShellCaptureResult, ExecutionError> {
    let ShellCaptureOptions {
        shell,
        cwd,
        env: env_vars,
        inherit_env,
        timeout,
        cancel,
        on_chunk,
        return_execution_errors,
    } = options;
    let exec_options = ShellExecOptions {
        shell,
        cwd,
        env: env_vars,
        inherit_env,
        timeout,
        cancel,
        ..Default::default()
    };
    let (exec_result, progress) = if filter.requires_stream_tags() {
        let (sender, receiver) = mpsc::channel::<(bool, String)>(NATIVE_OUTPUT_QUEUE);
        let exec = env.exec_streamed_tagged(command, exec_options, sender);
        let collect = collect_chunks(env, ChunkStream::Tagged(receiver), on_chunk, filter);
        tokio::join!(exec, collect)
    } else {
        let (sender, receiver) = mpsc::channel::<String>(NATIVE_OUTPUT_QUEUE);
        let exec = env.exec_streamed(command, exec_options, sender);
        let collect = collect_chunks(env, ChunkStream::Untagged(receiver), on_chunk, filter);
        tokio::join!(exec, collect)
    };
    let cancelled = cancel.is_some_and(CancellationToken::is_cancelled)
        || exec_result
            .as_ref()
            .is_err_and(|error| error.code == ExecutionErrorCode::Aborted);
    let (exit_code, execution_error) = match exec_result {
        _ if cancelled => (None, None),
        Ok(code) => (Some(code), None),
        Err(error) if return_execution_errors => (None, Some(error)),
        Err(error) => {
            if let Some(path) = progress.full_output_path {
                let _ = env.remove(&path.to_string_lossy(), false, true, None).await;
            }
            return Err(error);
        }
    };
    Ok(ShellCaptureResult {
        output: progress.output,
        truncated: progress.truncation.truncated,
        truncation: progress.truncation,
        full_output_path: progress.full_output_path,
        last_line_bytes: progress.last_line_bytes,
        exit_code,
        cancelled,
        execution_error,
    })
}

/// Re-export `format_size` for the bash tool's truncation footer messages.
pub use crate::truncate::format_size;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_controls_keeps_tab_lf() {
        let s = "a\x01b\tc\nd\x0be";
        let out = sanitize_and_strip_cr(&s);
        assert_eq!(out, "ab\tc\nde");
    }

    #[test]
    fn sanitize_strips_cr() {
        let s = "a\r\nb\rc";
        let out = sanitize_and_strip_cr(&s);
        assert_eq!(out, "a\nbc");
    }

    #[test]
    fn sanitize_strips_interlinear_annotation() {
        let s = "a\u{fff9}b\u{fffb}c";
        let out = sanitize_and_strip_cr(&s);
        assert_eq!(out, "abc");
    }

    #[test]
    fn sanitize_strips_full_ansi_sequences() {
        // Regression: dropping only the ESC byte used to leave `[36m`-style
        // literal garbage in the captured/output text.
        let s = "\x1b[36mvite v6.4.3\x1b[39m \x1b[32m\u{2713}\x1b[39m built\n";
        assert_eq!(sanitize_and_strip_cr(s), "vite v6.4.3 \u{2713} built\n");
        let s = "a\x1b[1m\x1b[2mX\x1b[22m\x1b[22mb";
        assert_eq!(sanitize_and_strip_cr(s), "aXb");
    }

    #[test]
    fn sanitize_strips_osc_sequences() {
        assert_eq!(sanitize_and_strip_cr("a\x1b]0;title\x07b"), "ab");
        assert_eq!(sanitize_and_strip_cr("a\x1b]8;;http://x\x1b\\b"), "ab");
    }

    /// A custom shell that overrides only `exec_streamed`; `exec` emits a
    /// different callback stream. Ordinary capture must call the streaming
    /// override instead of falling back to `exec`.
    struct StreamOverrideEnv {
        inner: Arc<crate::in_memory::InMemoryExecutionEnv>,
    }

    #[async_trait::async_trait]
    impl crate::env::FileSystem for StreamOverrideEnv {
        fn cwd(&self) -> &std::path::Path {
            self.inner.cwd()
        }
        async fn absolute_path(
            &self,
            p: &str,
            c: Option<&CancellationToken>,
        ) -> Result<PathBuf, crate::error::FileError> {
            self.inner.absolute_path(p, c).await
        }
        async fn join_path(
            &self,
            p: &[&str],
            c: Option<&CancellationToken>,
        ) -> Result<PathBuf, crate::error::FileError> {
            self.inner.join_path(p, c).await
        }
        async fn read_text_file(
            &self,
            p: &str,
            c: Option<&CancellationToken>,
        ) -> Result<String, crate::error::FileError> {
            self.inner.read_text_file(p, c).await
        }
        async fn read_text_lines(
            &self,
            p: &str,
            m: Option<usize>,
            c: Option<&CancellationToken>,
        ) -> Result<Vec<String>, crate::error::FileError> {
            self.inner.read_text_lines(p, m, c).await
        }
        async fn read_binary_file(
            &self,
            p: &str,
            c: Option<&CancellationToken>,
        ) -> Result<Vec<u8>, crate::error::FileError> {
            self.inner.read_binary_file(p, c).await
        }
        async fn write_file(
            &self,
            p: &str,
            content: FileContent,
            c: Option<&CancellationToken>,
        ) -> Result<(), crate::error::FileError> {
            self.inner.write_file(p, content, c).await
        }
        async fn append_file(
            &self,
            p: &str,
            content: FileContent,
            c: Option<&CancellationToken>,
        ) -> Result<(), crate::error::FileError> {
            self.inner.append_file(p, content, c).await
        }
        async fn rename_file(
            &self,
            from: &str,
            to: &str,
            c: Option<&CancellationToken>,
        ) -> Result<(), crate::error::FileError> {
            self.inner.rename_file(from, to, c).await
        }
        async fn file_info(
            &self,
            p: &str,
            c: Option<&CancellationToken>,
        ) -> Result<crate::env::FileInfo, crate::error::FileError> {
            self.inner.file_info(p, c).await
        }
        async fn list_dir(
            &self,
            p: &str,
            c: Option<&CancellationToken>,
        ) -> Result<Vec<crate::env::FileInfo>, crate::error::FileError> {
            self.inner.list_dir(p, c).await
        }
        async fn canonical_path(
            &self,
            p: &str,
            c: Option<&CancellationToken>,
        ) -> Result<PathBuf, crate::error::FileError> {
            self.inner.canonical_path(p, c).await
        }
        async fn exists(
            &self,
            p: &str,
            c: Option<&CancellationToken>,
        ) -> Result<bool, crate::error::FileError> {
            self.inner.exists(p, c).await
        }
        async fn create_dir(
            &self,
            p: &str,
            recursive: bool,
            c: Option<&CancellationToken>,
        ) -> Result<(), crate::error::FileError> {
            self.inner.create_dir(p, recursive, c).await
        }
        async fn remove(
            &self,
            p: &str,
            recursive: bool,
            force: bool,
            c: Option<&CancellationToken>,
        ) -> Result<(), crate::error::FileError> {
            self.inner.remove(p, recursive, force, c).await
        }
        async fn create_temp_dir(
            &self,
            prefix: Option<&str>,
            c: Option<&CancellationToken>,
        ) -> Result<PathBuf, crate::error::FileError> {
            self.inner.create_temp_dir(prefix, c).await
        }
        async fn create_temp_file(
            &self,
            prefix: &str,
            suffix: &str,
            c: Option<&CancellationToken>,
        ) -> Result<PathBuf, crate::error::FileError> {
            self.inner.create_temp_file(prefix, suffix, c).await
        }
        async fn cleanup(&self) {
            let inner: &dyn crate::env::FileSystem = &*self.inner;
            inner.cleanup().await;
        }
    }

    #[async_trait::async_trait]
    impl crate::env::Shell for StreamOverrideEnv {
        async fn exec<'a>(
            &'a self,
            _command: &str,
            mut options: ShellExecOptions<'a>,
        ) -> Result<crate::env::ShellOutput, ExecutionError> {
            if let Some(callback) = options.on_stdout.as_mut() {
                callback("line-0\n");
            }
            Ok(crate::env::ShellOutput {
                stdout: "line-0\n".into(),
                stderr: String::new(),
                exit_code: 0,
            })
        }
        async fn exec_streamed<'a>(
            &'a self,
            _command: &str,
            _options: ShellExecOptions<'a>,
            output: mpsc::Sender<String>,
        ) -> Result<i32, ExecutionError> {
            let _ = output.send("stream override\n".to_owned()).await;
            Ok(0)
        }
        async fn cleanup(&self) {}
    }

    impl ExecutionEnv for StreamOverrideEnv {}

    #[tokio::test]
    async fn ordinary_capture_uses_the_exec_streamed_override() {
        let inner = Arc::new(crate::in_memory::InMemoryExecutionEnv::with_cwd(
            "/tmp/work".into(),
        ));
        let env: Arc<dyn ExecutionEnv> = Arc::new(StreamOverrideEnv { inner });
        let capture = execute_shell_with_capture(&env, "probe", ShellCaptureOptions::default())
            .await
            .expect("capture");
        assert_eq!(capture.output, "stream override\n");
    }

    #[test]
    fn capture_state_ingest_and_progress() {
        let mut s = CaptureState::default();
        s.ingest_chunk("line1\nline2\n");
        s.ingest_chunk("line3");
        let p = s.create_progress(None);
        // 3 lines total (line1, line2, line3-open).
        assert_eq!(p.truncation.total_lines, 3);
        assert!(!p.truncation.truncated);
        assert_eq!(p.output, "line1\nline2\nline3");
    }
}
