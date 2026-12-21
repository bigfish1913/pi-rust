//! Tokio broadcasts SIGCHLD process-wide. Keep this single test in its own
//! executable so another test's runtime cannot accidentally wake our child.
#![cfg(target_os = "macos")]

use rpi_tools::{os_env::wait_for_child, OsExecutionEnv, Shell, ShellExecOptions};
use std::time::Duration;
use tokio::runtime::Builder;

#[test]
fn reaps_without_signal_wakeups_and_without_a_tokio_timer() {
    let driver = Builder::new_current_thread().enable_io().build().unwrap();
    let timer = Builder::new_current_thread().enable_time().build().unwrap();
    // The child belongs to the unpolled I/O driver. Force the initial wait
    // to park before allowing the shell to exit, even on an overloaded runner.
    for terminate in [false, true] {
        let mut child = {
            let _guard = driver.enter();
            tokio::process::Command::new("/bin/sh")
                .stdin(std::process::Stdio::piped())
                .args(["-c", "read line; exit 17"])
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        };
        let input = child.stdin.take().unwrap();
        timer.block_on(async {
            let pid = child.id().unwrap();
            // Poll the deadline first so it cannot rescue a stalled wait. Release
            // the child only after the waiter has returned Pending, without
            // scheduling another poll of the parent task.
            let status = tokio::select! {
                biased;
                () = tokio::time::sleep(Duration::from_secs(3)) => panic!("missed child exit"),
                result = wait_for_child(&mut child) => result.unwrap(),
                () = async {
                    if terminate {
                        use nix::sys::signal::{kill, Signal};
                        kill(nix::unistd::Pid::from_raw(pid as i32), Signal::SIGKILL).unwrap();
                    } else {
                        drop(input);
                    }
                    std::future::pending::<()>().await
                } => unreachable!(),
            };
            if terminate {
                use std::os::unix::process::ExitStatusExt;
                assert_eq!(status.signal(), Some(nix::libc::SIGKILL));
            } else {
                assert_eq!(status.code(), Some(17));
            }
            assert_eq!(child.id(), None);
        });
    }

    // No explicit deadline: embedders need only the I/O driver. Exercise a
    // pipe retained by a background descendant as well as ordinary exit.
    driver.block_on(async {
        let env = OsExecutionEnv::new();
        for command in ["exit 17", "sleep 0.4 & exit 17"] {
            let output = env
                .exec(command, ShellExecOptions::default())
                .await
                .unwrap();
            assert_eq!(output.exit_code, 17);
        }
    });
}
