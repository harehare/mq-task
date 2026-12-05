# Run Reports

A run can describe itself after it ends in two forms, which can be combined: JSON (`--report`) for scripts, and a Markdown table in GitHub Actions' job summary (`--step-summary`).

## JSON

`--report <FILE>` writes what happened in a run to `FILE` as JSON when the run ends, whether it succeeded or not, so a CI step that follows can read it. The terminal output does not change. `MQ_TASK_REPORT` sets the same thing from the environment.

```bash
mq-task ci -k --report target/mq-task-report.json
```

```json
{
  "version": 1,
  "requested": ["after"],
  "success": false,
  "exit_code": 3,
  "error": "Task exited with status code 3 (in task 'boom', tasks.md:46)",
  "started_at": 1796440991,
  "elapsed_ms": 35,
  "tasks": [
    { "name": "base", "outcome": "succeeded", "dependency": true, "elapsed_ms": 8, "attempts": 1 },
    { "name": "boom", "outcome": "failed", "dependency": true, "elapsed_ms": 27, "attempts": 1,
      "error": "Task exited with status code 3" },
    { "name": "after", "outcome": "cancelled", "dependency": false, "attempts": 0,
      "reason": "a dependency failed" }
  ]
}
```

| Field | Description |
|---|---|
| `version` | Layout version, `1`. It goes up only when a field changes meaning or goes away; new fields can appear without it changing |
| `requested` | The tasks named on the command line |
| `success`, `exit_code` | How the run ended; `exit_code` is the code `mq-task` exits with ([Exit codes](../reference/exit-codes.md)) |
| `error` | The error that ended the run, when it failed |
| `started_at` | When the run started, in seconds since the Unix epoch |
| `elapsed_ms` | How long the run took |
| `tasks` | Each task of the run, in the order it was first reported |

Each task has:

| Field | Description |
|---|---|
| `name` | The task, or `task[item]` for one call of a task with arguments |
| `outcome` | `succeeded`, `failed`, `skipped` (its `if` was false, or it was up to date) or `cancelled` (not run because of a failure or a stop) |
| `dependency` | `true` when it ran only as a dependency of a requested task |
| `elapsed_ms` | How long it ran; absent when it never started |
| `attempts` | How many times it was tried: more than `1` after [`retries`](retries-timeouts.md), `0` when it did not run |
| `reason` | Why it was skipped or cancelled |
| `error` | What went wrong, for a failed task |

A run that fails before any task starts (a missing parameter, an unknown task) still writes a report, with an empty `tasks`. A task that needed a retry to pass shows `"outcome": "succeeded"` with `"attempts"` above `1`, so flaky tasks can be found in the report.

In GitHub Actions, keep the report with the run:

```yaml
- run: mq-task ci -k --report mq-task-report.json
- uses: actions/upload-artifact@v4
  if: always()
  with:
    name: mq-task-report
    path: mq-task-report.json
```

## GitHub Actions job summary

`--step-summary` appends a section to the job's summary page (`$GITHUB_STEP_SUMMARY`): whether the run passed, the error that ended it, and a row per task with its result, time and attempts. Requested tasks are in bold, dependencies are marked _(dep)_, and a task that needed a retry shows ⚠️.

```yaml
- run: mq-task ci -k --step-summary
```

```markdown
### mq-task `ci`: ✅ passed in 92ms

| Task | Result | Time | Attempts |
|---|---|---|---:|
| base _(dep)_ | ✅ passed | 21ms | 1 |
| flaky _(dep)_ | ⚠️ passed after retry | 43ms | 2 |
| skipped _(dep)_ | ⏭️ skipped: if: flag("DEPLOY") | – | 0 |
| **ci** | ✅ passed | 14ms | 1 |
```

Each run adds its own section, so several `mq-task` steps in one job each show up. Outside GitHub Actions the variable is not set: the flag then prints a warning and the run goes on, so the same command works on a laptop.
