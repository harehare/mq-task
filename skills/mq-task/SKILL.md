---
name: mq-task
description: Discover, validate and run project tasks defined in Markdown with mq-task (tasks.md or README.md headings with code blocks). Use when a repository has a tasks.md or mq-task.toml, when the user asks to build, test, lint, deploy or run a named task, or when editing a task file.
---

# mq-task

`mq-task` runs the code blocks under a Markdown heading. Each heading with code is a task; an optional ```` ```meta ```` (TOML) block sets `depends`, `params`, `prompt`, `if`, `sources` and so on. By default the file is the nearest `tasks.md`, else `README.md`; use `-f <file>` for another one.

Prefer running a project's task over retyping its commands: the task carries its dependencies, env and working directory.

## 1. Discover tasks

```sh
mq-task list --json        # add --all to include private tasks (_name or private = true)
```

Each entry has:

| Field | Use |
|---|---|
| `name` | what to pass to `mq-task` |
| `description` | the paragraph under the heading: what the task does |
| `aliases` | other names that work too |
| `depends` | tasks that run first, automatically |
| `params` | `name`, `default`, `required`, `choices`, `description` |
| `languages` | languages of its code blocks |

To see one task in detail (params, prompt, conditions, caching) without running it:

```sh
mq-task <task> --summary
```

Read the task's section in the Markdown file when the summary is not enough; it is the source of truth.

## 2. Validate

Run this after editing a task file, and before relying on one you have not used:

```sh
mq-task check --json       # --strict to fail on warnings too
```

The output is `{ "file", "tasks", "diagnostics": [{ "severity", "task", "message" }] }`, and the exit code is `1` when there are errors. Messages name the task and often suggest a fix (`did you mean ...`). A `meta` block that does not parse stops the check early, so run it again after fixing to see the remaining problems.

## 3. Pass parameters

Arguments go after `--`:

```sh
mq-task deploy -- env=prod region=eu   # named (preferred: order-independent)
mq-task deploy -- prod eu              # positional, in declaration order
mq-task deploy -- region=eu            # omitted params use their default
```

- A param with `required: true` must be given.
- When `choices` is set, the value must be one of them.
- An unknown `name=` is an error for tasks that declare `params`.
- Inside the task, the values are `MX_PARAM_<NAME>`.
- Use `--env KEY=VALUE` (repeatable) for extra environment variables and `--dir <path>` for the working directory.

Check the params against `list --json` before running: a missing required param is reported only when its task is reached, after its `depends` have already run.

## 4. Choose how to run

| Situation | Command |
|---|---|
| Preview the commands, params and prompts without running anything | `mq-task <task> --dry-run -- ...` |
| Normal run; you want progress lines | `mq-task <task> -- ...` |
| Only the task's own output and errors (less noise to read) | `mq-task <task> -q -- ...` |
| Ask whether a run would do anything (exit `1` = would run) | `mq-task <task> --status` |
| Only this task, not its `depends` | `mq-task <task> --no-deps` |
| Several tasks in order | `mq-task lint test` |

### Prompts and `-y`

A task with `prompt` asks `[y/N]` before it runs. You are not a terminal, so:

- **Do not pass `-y` on your own.** A prompt guards something the author wanted confirmed (deploys, deletions, releases). Check with `--dry-run`, ask the user, and add `-y` only after they approve that run.
- **Without `-y`, close stdin** (`< /dev/null`). The prompt then reads "no" and the run stops with `Task '<task>' was not confirmed` (exit `1`). If stdin is an open pipe, `mq-task` waits for an answer and hangs.

Do not use `--watch` or `mq-task tui`: both wait for input and never return.

## 5. Read failures

- **The exit code is the task's.** `0` means success. `124` means the task was killed by its `timeout`. `128+n` means it was stopped by a signal. `1` is also used for mq-task's own errors (bad file, unknown task, missing param, declined prompt).
- **Errors start with `Error:` on stderr.** A failing code block names the task and the line of its fence:

  ```text
  Error: Task exited with status code 3 (in task 'build', tasks.md:21)
  Error: Task exited with status code 5 (in task 'each[b]', tasks.md:30)   # for-loop item b
  ```

  Open `file:line` to see the code block that failed. The output printed just above the error is that block's stdout/stderr.
- **Common mq-task errors:**

  | Message | What to do |
  |---|---|
  | `Section not found: X (did you mean ...)` | use a name from `list --json` |
  | `Missing required parameter 'p' for task 't'` | pass `-- p=value` |
  | `Invalid value 'v' for parameter 'p' ... (one of: ...)` | use one of the listed choices |
  | `Unknown parameter 'p' ... (did you mean ...)` | fix the param name |
  | `Task 't' requires A, B to be set` | set the variables (`--env A=...`) or ask the user |
  | `Task 't' was not confirmed` | the task has a `prompt`; see above |

- With `-k/--keep-going`, independent tasks keep running after a failure, and the first failure's exit code is returned.
- A task that is skipped as up to date (`sources` unchanged) does not run. Use `--no-cache` when you need it to run anyway.

## Editing task files

- A task is a heading followed by one or more code blocks. A heading with no code (such as the document title) is not a task.
- Put options in a ```` ```meta ```` TOML block under the heading. The full list of keys is at https://task.mqlang.org/book/reference/meta.html.
- Run `mq-task check` afterwards.
