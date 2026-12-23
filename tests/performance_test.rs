//! Regression benchmark: `check` and `list` must stay close to linear in the
//! number of tasks. The limit is far above what they take, so that slow
//! machines pass, and far below what a quadratic lookup costs.

use std::fmt::Write;
use std::time::{Duration, Instant};

use mq_task::check::check_file;
use mq_task::runner::Runner;

const TASKS: usize = 5000;
const LIMIT: Duration = Duration::from_secs(10);

/// Tasks that each depend on the one before.
fn chain() -> tempfile::NamedTempFile {
    let mut markdown = String::new();
    for i in 0..TASKS {
        write!(markdown, "## t{i}\n\n").unwrap();
        if i > 0 {
            write!(markdown, "```meta\ndepends = [\"t{}\"]\n```\n\n", i - 1).unwrap();
        }
        markdown.push_str("```bash\ntrue\n```\n\n");
    }
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), markdown).unwrap();
    file
}

#[test]
fn check_and_list_scale_with_a_long_dependency_chain() {
    let file = chain();

    let start = Instant::now();
    let report = check_file(&mut Runner::with_default_config(), file.path(), &[]);
    let check = start.elapsed();
    assert_eq!((report.tasks, report.errors()), (TASKS, 0));

    let start = Instant::now();
    let sections = Runner::with_default_config()
        .list_task_sections(file.path())
        .unwrap();
    let list = start.elapsed();
    assert_eq!(sections.len(), TASKS);

    println!("{TASKS} tasks: check {check:?}, list {list:?}");
    assert!(check < LIMIT, "check took {check:?}");
    assert!(list < LIMIT, "list took {list:?}");
}
