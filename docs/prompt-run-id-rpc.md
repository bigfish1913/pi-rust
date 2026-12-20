# Prompt admission and targeted stop

A controller can request an ID for the exact run admitted by a prompt. Check `ready.promptRunIdVersion == 1` and `ready.supportedCommands` for `stop_run_if_current` separately. The existing `prompt` and `stop_run` defaults remain unchanged.

```jsonl
{"type":"prompt","id":1,"message":"Review the pending changes","returnRunId":true}
{"type":"response","id":1,"command":"prompt","success":true,"data":{"accepted":true,"disposition":"started","runId":"example-id"}}
{"type":"stop_run_if_current","id":2,"runId":"example-id"}
{"type":"response","id":2,"command":"stop_run_if_current","success":true,"data":{"stopped":true,"runId":"example-id"}}
```

`returnRunId` requires an idle lane and cannot be combined with `streamingBehavior`. Validation and lane reservation precede the success response. The ID identifies that admission even when processing finishes before the response reaches the caller. If a legacy runtime omits the ID, a subsequent state query may already describe a different run.

`stop_run_if_current` compares the supplied ID and signals the current run under one lock. It preserves pending steer and follow-up messages. A missing or empty ID fails validation. A stale ID, idle lane, finishing or cancelled run, compaction, or direct session tool returns `stopped:false`. Direct tools use `cancel_session_tool` with their own `callId`. `stopped:true` acknowledges the signal. Wait for settlement before assuming the lane is idle. Never retry a targeted stop as an unconditional `stop_run`.
