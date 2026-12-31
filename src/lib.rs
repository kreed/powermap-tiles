pub mod history;
pub(crate) mod meta;
pub mod worker;

/// Append a JSON-escaped double-quoted string to `out`.
pub(crate) fn write_json_string(out: &mut String, s: &str) {
    use std::fmt::Write as _;
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Verify that a child process exited successfully, surfacing signal numbers
/// when terminated abnormally.
pub(crate) fn check_exit_status(
    label: &str,
    status: std::process::ExitStatus,
) -> anyhow::Result<()> {
    if status.success() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            anyhow::bail!("{label} killed by signal {sig} (status: {status})");
        }
    }
    anyhow::bail!("{label} failed with status: {status}")
}

/// Escape a string for PostgreSQL `COPY` text / TSV output (stripping NUL bytes).
pub(crate) fn copy_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => {}
            _ => out.push(ch),
        }
    }
    out
}
