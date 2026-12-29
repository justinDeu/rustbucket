# Scheduled prompts

```text
/loop 5m Check CI for the current branch. Report any failure and stop when the build finishes.
/loop Check for new review comments every 2 hours
/loop list
/loop cancel 1
/loop cancel all
```

Each loop repeats a prompt in the current top-level session. The model sees
the prompt and the loop ID and can use its usual tools to investigate. Shell
commands still go through the session’s permission checks. Each run uses model
tokens. If the prompt gives a stopping condition, the agent can call
`loop_cancel` with the ID once it observes that condition.

Specify a positive whole number with `s`, `m`, `h` or `d`. Seconds round up
to whole minutes. A trailing `every` clause also accepts units written out.
Intervals are fixed and can be up to 30 days. The first check is due after
one interval. A session can have 16 loops with prompts up to 2,000 characters
each. Bare `/loop` also lists them.

User messages have priority. Checks wait for a free turn and for tool approvals
to finish. For example, a five-minute loop starts at 10:00. If the session is
busy until 10:17, it runs one check at 10:17 for the three missed intervals.
The next check is due at 10:20. Each loop has its own pending check.
Cancelling a loop removes its pending check and future runs. Interrupt an
already running turn separately.

Timers run while the session has an input owner and share the session’s
automatic wake limit (`rb.opt.inject.max_wakes_per_hour`, default 60).
Checks above that limit can be skipped. Closing the session or restarting the
daemon removes the schedules. They do not resume with the transcript.
