# A CI pipeline in one file

````markdown
## format

```bash
cargo fmt --check
```

## lint

```meta
sources = ["src/**/*.rs"]
```

```bash
cargo clippy -- -D warnings
```

## test

```meta
sources = ["src/**/*.rs", "tests/**/*.rs"]
retries = 1
```

```bash
cargo test
```

## ci

```meta
depends = ["format", "lint", "test"]
parallel = true
```

```bash
echo ok
```
````

Run it with `mq-task ci -k` to see every failure at once, or `mq-task ci -j 2` to limit concurrency.

## Untrusted task files in CI

Running mq-task in CI executes whatever the task file says. Do not run it on task files from untrusted pull requests (for example from forks) in a job where secrets are available. Review changes with `check` and `--dry-run` first, and pin imported files to a reviewed revision. See [Task files from untrusted sources](../guide/index.md#task-files-from-untrusted-sources).
