# Memory use with 1,000 idle agents in one Host

Two fresh `rpi host serve` processes ran in sequence on macOS 27.2.1 (arm64, 16 GiB) using the [v1.2.1 release](https://github.com/bigfish1913/pi-rust/releases/tag/v1.2.1). In each run, `rpi host status` reported **1,000 registered, 1,000 resident and 1,000 owners**. Each agent had its own empty JSONL session. All shared one workspace. No extensions, tools or model requests were involved.

## Measurements

Each sample is the entire foreground Host process’s `phys_footprint` in bytes, including the shared runtime. The README reports the two run medians rounded to one decimal place (1 MiB = 1,048,576 bytes). macOS accounts for compressed memory differently in `phys_footprint` and RSS.

| Run | +2 s | +3 s | +4 s | +5 s | +6 s | Median |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 63,799,872 | 63,799,872 | 63,799,872 | 63,799,872 | 63,799,872 | 60.84 MiB |
| 2 | 61,997,632 | 61,997,632 | 61,112,896 | 61,112,896 | 61,112,896 | 58.28 MiB |

These idle samples exclude startup peaks and the client process. Active requests, tool processes and longer histories can increase memory use. The Unix `rpi --host` broker runs separate session processes and has a different memory profile.

## Reproduction

1. Use the `rpi-v1.2.1-aarch64-apple-darwin.tar.gz` release archive (SHA-256 `de11beceff33663b8787e59bd9e3484118480cf149c3d38aa903ee928dedead6`). The test shell used a soft file descriptor limit of 1,024.
2. Create a fresh private directory (0700) with a short absolute path. Generate 1,000 private profiles (0600) following the [offline profile fixture](../../crates/rpi-cli/tests/host_control/administration.rs#L2). Use unique UUIDs, names and session IDs (names and session IDs `agent-0` through `agent-999`), distinct session paths and the same directory for `cwd` and `HOME`. Use short numeric profile filenames so the configuration fits in 64 KiB.
3. Use a [private Host configuration](../../crates/rpi-cli/tests/host_control.rs#L171) with a fresh Host UUID, random token, `host.max_agents` set to 1,000 and all 1,000 absolute profile paths in `agents`. Start `rpi host serve --config "$config"` in the foreground and retain its PID.
4. After the readiness message, run `rpi host status --config "$config"` and check all three counts. Starting two seconds after the status client exits, call [`darwin_footprint(pid)`](../../scripts/bench-shared-host.py#L107) once per second for five samples. Read `hostFootprintBytes`. The sampler uses macOS `proc_pid_rusage`.
5. Send SIGTERM to that Host, wait for a clean exit and repeat in a new directory. Both measured processes exited with status 0.
