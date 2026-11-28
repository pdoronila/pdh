//! Names a script's tool calls carry: the tool name a `tools.*` path
//! spells, and the call id of each nested call.

/// The tool a `tools.<path>(...)` call names: `tools.fs.read` builds the
/// path `fs.read`, `tools["web-search"]` the path `web-search`. Refuses an
/// empty name or an empty segment (`tools.fs[""]`).
pub fn tool_name(path: &str) -> Result<String, String> {
    if path.is_empty() {
        return Err("call a tool by name: `tools.fs.read({...})`".into());
    }
    if path.split('.').any(str::is_empty) {
        return Err(format!("`{path}` is not a tool name (empty segment)"));
    }
    Ok(path.to_owned())
}

/// The `n`th call (from 1) a script makes, inside the `code.run` call
/// `parent`: `<parent>:<n>`.
pub fn call_id(parent: &str, n: usize) -> String {
    format!("{parent}:{n}")
}

/// The line a QuickJS error points at, from its `lineNumber` (when the
/// engine sets one) or its stack (`    at f (script:3:9)` or
/// `    at script:3:9`). Frames from other files (the prelude) are skipped.
pub fn error_line(line_number: Option<i64>, stack: Option<&str>) -> Option<u64> {
    if let Some(n) = line_number.filter(|n| *n > 0) {
        return u64::try_from(n).ok();
    }
    let stack = stack?;
    stack
        .match_indices(crate::SCRIPT_FILE)
        .find_map(|(at, file)| {
            let rest = stack[at + file.len()..].strip_prefix(':')?;
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok().filter(|n| *n > 0)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_from_paths() {
        assert_eq!(tool_name("fs.read").unwrap(), "fs.read");
        assert_eq!(tool_name("web-search").unwrap(), "web-search");
        assert!(tool_name("").is_err());
        assert!(tool_name("fs.").is_err());
        assert!(tool_name(".read").is_err());
        assert!(tool_name("fs..read").is_err());
    }

    #[test]
    fn call_ids_nest_under_the_parent() {
        assert_eq!(call_id("toolu_1", 1), "toolu_1:1");
        assert_eq!(call_id("c:2", 10), "c:2:10");
    }

    #[test]
    fn error_lines_from_line_numbers_and_stacks() {
        assert_eq!(error_line(Some(4), None), Some(4));
        assert_eq!(error_line(Some(0), Some("    at script:7:2\n")), Some(7));
        assert_eq!(
            error_line(
                None,
                Some("    at f (prelude:1:5)\n    at <anonymous> (script:3:9)\n")
            ),
            Some(3)
        );
        assert_eq!(
            error_line(None, Some("    at <eval> (prelude:2:1)\n")),
            None
        );
        assert_eq!(error_line(None, Some("script:x")), None);
        assert_eq!(error_line(None, None), None);
    }
}
