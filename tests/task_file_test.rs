//! Task files from arbitrary text: parsing never panics, hangs or uses memory
//! out of proportion to the file.

use mq_task::{Config, Error, Runner};
use proptest::prelude::*;
use rstest::rstest;

fn parse(markdown: &str) -> mq_task::Result<Vec<mq_task::section::Section>> {
    Runner::new(Config::default()).extract_sections(markdown)
}

fn with_meta(meta: &str) -> String {
    format!("# t\n\n```meta\n{meta}\n```\n\n```bash\ntrue\n```\n")
}

/// Lines and fragments of a task file, in any order.
fn markdown() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        prop::sample::select(vec![
            "# a\n",
            "## _b\n",
            "Title\n===\n",
            "```meta\n",
            "```bash\n",
            "```bash no-run\n",
            "```\n",
            "~~~\n",
            "````\n",
            "> ",
            "- ",
            "1. ",
            "    ",
            "\t",
            "\n",
            "\r\n",
            "---\n",
            "<!--",
            "-->",
            "<div>\n",
            "|a|b|\n|-|-|\n",
            "[a]: b\n",
            "[^1]",
            "`",
            "**",
            "![",
            "](",
            "depends = [\"a\"]\n",
            "for = [1, 2]\n",
            "timeout = \"1s\"\n",
            "\0",
            "\u{feff}",
        ])
        .prop_map(str::to_string),
        "[ -~]{0,12}",
        any::<char>().prop_map(String::from),
    ];
    prop::collection::vec(piece, 0..24).prop_map(|v| v.concat())
}

/// A TOML value of any type, as text.
fn toml_value() -> impl Strategy<Value = String> {
    let leaf = prop_oneof![
        any::<i64>().prop_map(|n| n.to_string()),
        any::<bool>().prop_map(|b| b.to_string()),
        prop::sample::select(vec!["1.5", "nan", "-inf", "1979-05-27", "\"\"", "\"  \""])
            .prop_map(str::to_string),
        "[ !#-\\[\\]-~é]{0,10}".prop_map(|s| format!("\"{s}\"")),
    ];
    leaf.prop_recursive(3, 16, 4, |inner| {
        let key = prop::sample::select(vec![
            "glob",
            "matrix",
            "from",
            "sh",
            "mq",
            "name",
            "default",
            "choices",
            "desc",
            "path",
            "as",
            "optional",
            "flatten",
            "command",
            "execution_mode",
            "other",
        ]);
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(|v| format!("[{}]", v.join(", "))),
            prop::collection::btree_map(key, inner, 0..3).prop_map(|m| {
                let entries: Vec<_> = m.iter().map(|(k, v)| format!("{k} = {v}")).collect();
                format!("{{ {} }}", entries.join(", "))
            }),
        ]
    })
}

/// A `meta` block whose keys are mostly real ones, with values of any type.
fn meta() -> impl Strategy<Value = String> {
    let key = prop::sample::select(vec![
        "depends",
        "params",
        "alias",
        "private",
        "env",
        "dir",
        "parallel",
        "if",
        "retries",
        "retry_delay",
        "timeout",
        "capture",
        "sources",
        "outputs",
        "for",
        "as",
        "defer",
        "ignore_error",
        "prompt",
        "dotenv",
        "status",
        "vars",
        "once",
        "requires",
        "imports",
        "runtimes",
        "default_task",
        "retires",
    ]);
    prop::collection::btree_map(key, toml_value(), 1..4).prop_map(|m| {
        let lines: Vec<_> = m.iter().map(|(k, v)| format!("{k} = {v}")).collect();
        lines.join("\n")
    })
}

proptest! {
    #[test]
    fn any_text_parses_or_is_an_error(text in markdown()) {
        if let Ok(sections) = parse(&text) {
            prop_assert!(sections.len() <= text.lines().count());
            for s in &sections {
                prop_assert!(s.block_lines.is_empty() || s.block_lines.len() == s.codes.len());
                prop_assert!(s.codes.iter().all(|c| c.lang != "meta"));
            }
        }
    }

    #[test]
    fn any_meta_block_is_accepted_or_invalid(meta in meta(), document in any::<bool>()) {
        let text = if document {
            format!("```meta\n{meta}\n```\n\n# t\n")
        } else {
            with_meta(&meta)
        };
        match parse(&text) {
            Ok(sections) => prop_assert_eq!(sections.len(), 1),
            Err(e) => prop_assert!(!e.to_string().is_empty()),
        }
    }

    #[test]
    fn any_text_in_a_meta_block_is_accepted_or_invalid(text in "[ -~\n]{0,60}") {
        let _ = parse(&with_meta(&text));
    }
}

// Each of these overflows the stack or takes minutes if some step recurses
// per level or rescans the rest of the text.
#[rstest]
#[case::quotes("> ", 20_000)]
#[case::lists("- ", 2_000)]
#[case::emphasis("*a **a ", 20_000)]
#[case::links("[", 50_000)]
#[case::images("![", 20_000)]
#[case::html("<div>", 20_000)]
#[case::headings("# a\n", 20_000)]
#[case::fences("```\n", 20_000)]
fn repeated_markup_is_parsed(#[case] unit: &str, #[case] times: usize) {
    parse(&unit.repeat(times)).unwrap();
}

#[test]
fn deeply_nested_meta_values_are_errors() {
    for meta in [
        format!("for = {}1{}", "[".repeat(50_000), "]".repeat(50_000)),
        format!("vars{} = 1", ".a".repeat(50_000)),
        format!("{} = 1", "a".repeat(50_000)),
    ] {
        let err = parse(&with_meta(&meta)).unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
    }
}

#[test]
fn a_matrix_that_multiplies_out_of_bounds_is_an_error() {
    let matrix = |axes: usize, extra: &str| {
        let axes: Vec<_> = (0..axes)
            .map(|i| format!("a{i:02} = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]"))
            .collect();
        with_meta(&format!(
            "for = {{ matrix = {{ {}{extra} }} }}",
            axes.join(", ")
        ))
    };
    assert!(parse(&matrix(5, "")).is_ok());
    // 30 axes overflow a 64-bit count as well.
    for axes in [6, 30] {
        let err = parse(&matrix(axes, "")).unwrap_err().to_string();
        assert!(err.contains("more than 100000 combinations"), "{err}");
    }
    assert!(parse(&matrix(30, ", none = []")).is_ok());
}
