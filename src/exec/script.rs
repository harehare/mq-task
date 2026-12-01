//! Writing a code block to a temporary script file.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Error, Result};

/// The bytes written for a script. Windows PowerShell reads a file without a
/// byte-order mark in the system ANSI code page, which corrupts non-ASCII
/// text, so its scripts get a UTF-8 BOM. Other interpreters are unchanged.
fn script_bytes(lang: &str, code: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(code.len() + 3);
    if lang == "powershell" {
        bytes.extend_from_slice(b"\xEF\xBB\xBF");
    }
    bytes.extend_from_slice(code.as_bytes());
    bytes
}

pub(super) fn write_temp_file(lang: &str, code: &str) -> Result<PathBuf> {
    let file_ext = match lang {
        "go" | "golang" => "go",
        "python" => "py",
        "ruby" => "rb",
        "javascript" | "js" => "js",
        "typescript" | "ts" => "ts",
        "powershell" | "pwsh" => "ps1",
        "cmd" => "cmd",
        _ => lang,
    };

    // Nanosecond timestamps alone can collide under concurrent execution
    // (clock resolution varies by platform), so mix in the process id and a
    // per-process counter.
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = format!(
        "mx_temp_{}_{}_{}.{}",
        timestamp,
        std::process::id(),
        counter,
        file_ext
    );
    let temp_file = std::env::temp_dir().join(file_name);
    // Owner-only from creation: the script may embed secrets.
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let fail = |e: std::io::Error| Error::Execution(format!("Failed to write temp file: {}", e));
    // Only a file this call created may be removed on failure; if `create_new`
    // lost a race, the existing file belongs to someone else.
    let mut file = options.open(&temp_file).map_err(fail)?;
    std::io::Write::write_all(&mut file, &script_bytes(lang, code)).map_err(|e| {
        fs::remove_file(&temp_file).ok();
        fail(e)
    })?;
    Ok(temp_file)
}

#[cfg(test)]
mod script_bytes_tests {
    use super::script_bytes;

    #[test]
    fn windows_powershell_scripts_start_with_a_utf8_bom() {
        let bytes = script_bytes("powershell", "Get-Content './café.txt'");
        assert_eq!(&bytes[..3], b"\xEF\xBB\xBF");
        assert_eq!(&bytes[3..], "Get-Content './café.txt'".as_bytes());
    }

    #[test]
    fn other_interpreters_are_written_unchanged() {
        for lang in ["sh", "bash", "pwsh", "cmd", "python"] {
            assert_eq!(script_bytes(lang, "é"), "é".as_bytes(), "{lang}");
        }
    }
}
