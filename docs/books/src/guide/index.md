# Guide

Each page covers one feature, from the basics to scheduling, caching and tooling. Task behaviour is configured with a `meta` code block (TOML) inside the task's section. See the [Meta keys reference](../reference/meta.md) for the full list.

## Task files from untrusted sources

A task file runs arbitrary code: code blocks, `sh` variables, `status` commands, and `imports` can all execute commands on your machine. Treat a task file like a shell script — do not run mq-task on files from untrusted sources, and never in CI with secrets available (for example on pull requests from forks).

Review first with `check` and `--dry-run`, and pin imported files to a reviewed revision instead of a moving branch.
