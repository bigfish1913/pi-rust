//! The `pi` binary entry point. Mirrors the TS
//! `packages/coding-agent/src/cli.ts` (the `#!/usr/bin/env node` shebang file
//! whose `bin` entry in `package.json` resolves to `dist/cli.js`, which just
//! calls `main(process.argv.slice(2))`).
//!
//! Rust's analogue: a thin wrapper that boots the multi-thread runtime the
//! harness needs (the harness's `StreamFn` bridge uses `block_in_place`, which
//! requires the multi-thread flavor) and hands control to
//! [`rpi_cli::app::run`], exiting with its returned code.

use std::process::ExitCode;

// Global mimalloc allocator: thread-local heaps avoid glibc arena contention and
// retain far less freed memory across long-lived multi-session hosts.
// `no_thp` avoids 2 MiB transparent-hugepage mapping residency on idle heaps.
#[cfg(unix)]
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

// Configure mimalloc for immediate purging/decommit of free pages so idle
// resident memory stays at the physical boundary (especially in multi-session
// shared Host daemons and lightweight CLI/TUI processes).
#[cfg(unix)]
fn configure_mimalloc_low_residency() {
    unsafe extern "C" {
        fn mi_option_set(option: core::ffi::c_int, value: core::ffi::c_long);
    }
    // Enum indices from libmimalloc-sys 0.1.49 (mimalloc v3) `mi_option_e`:
    //   mi_option_purge_delay = 15, mi_option_page_full_retain = 36.
    unsafe {
        mi_option_set(15, 0);
        mi_option_set(36, 1);
    }
}

/// Windows debug 构建下主线程的栈大小。
///
/// Windows 给主线程的默认栈只有 1MB，而 debug 构建下的启动路径
/// （harness 构建 + 首帧全量布局）会把它撑爆，进程直接 stack overflow。
/// release 的栈帧小得多；其他平台的主线程默认就是 8MB。
#[cfg(all(windows, debug_assertions))]
const MAIN_STACK: usize = 8 * 1024 * 1024;

/// 启动入口（Windows debug 构建）。
///
/// 换到一个显式大栈的线程上跑：主线程默认只有 1MB，`app::run()` 展开后的
/// async 状态机会把它撑爆。
#[cfg(all(windows, debug_assertions))]
fn main() -> ExitCode {
    std::thread::Builder::new()
        .name("rpi-main".to_string())
        .stack_size(MAIN_STACK)
        .spawn(run)
        .expect("failed to spawn rpi-main")
        .join()
        .unwrap_or(ExitCode::FAILURE)
}

/// 启动入口（其余平台与 release 构建）。
///
/// 主线程默认 8MB，release 的栈帧也小得多，直接在当前线程跑。
#[cfg(not(all(windows, debug_assertions)))]
fn main() -> ExitCode {
    run()
}

/// 创建多线程 tokio runtime 并驱动整个 CLI，返回进程退出码。
fn run() -> ExitCode {
    #[cfg(unix)]
    configure_mimalloc_low_residency();
    #[cfg(unix)]
    configure_mimalloc_low_residency();
    // Read and consume this process's opt-in before starting any runtime
    // threads. Tool and extension subprocesses must not inherit it.
    const CANCEL_ON_EOF_ENV: &str = "RPI_RPC_CANCEL_ON_EOF";
    let controller = std::env::var_os(CANCEL_ON_EOF_ENV);
    if controller.is_some() {
        std::env::remove_var(CANCEL_ON_EOF_ENV);
    }
    let controller_gone = rpi_cli::modes::capture_rpc_controller(controller.as_deref());
    // `block_in_place`（provider 流的同步桥）要求多线程 runtime，和原来的
    // `#[tokio::main(flavor = "multi_thread")]` 保持一致。
    #[cfg(target_os = "macos")]
    let detached_supervisor = std::env::args_os()
        .skip(1)
        .take(2)
        .eq(["host", "__supervisor"]);
    #[cfg(not(target_os = "macos"))]
    let detached_supervisor = false;
    // A launcher can block these signals before exec. Restore delivery only in
    // dedicated Host processes, before Tokio threads inherit the same mask.
    #[cfg(target_os = "macos")]
    if detached_supervisor
        || std::env::args_os()
            .nth(1)
            .is_some_and(|arg| arg == "__rpi_local_host")
        || std::env::args_os().skip(1).take(2).eq(["host", "__worker"])
    {
        use nix::sys::signal::{SigSet, Signal};
        let mut signals = SigSet::empty();
        signals.add(Signal::SIGCHLD);
        signals.add(Signal::SIGTERM);
        if let Err(error) = signals.thread_unblock() {
            eprintln!("error: could not unblock Host signals: {error}");
            return ExitCode::FAILURE;
        }
    }
    let mut builder = if detached_supervisor {
        tokio::runtime::Builder::new_current_thread()
    } else {
        tokio::runtime::Builder::new_multi_thread()
    };
    if !detached_supervisor
        && std::env::var_os("TOKIO_WORKER_THREADS").is_none()
        && std::env::args_os().skip(1).any(|arg| arg == "--mini")
    {
        builder.worker_threads(1);
    }
    let runtime = builder
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");
    let code = runtime.block_on(rpi_cli::app::run());
    if controller_gone.is_cancelled() {
        // The RPC loop and session teardown are complete, but an inherited
        // pipe can still keep Tokio's blocking stdin reader open indefinitely.
        runtime.shutdown_background();
    }
    ExitCode::from(code as u8)
}

