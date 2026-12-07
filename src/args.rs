//! Checks shared by the command-line parsers.

/// The value that must follow option `flag`. A missing, empty or `--option`-looking
/// value is a usage error, so the next option is never taken as a value.
pub fn need_value(flag: &str, next: Option<&String>, usage: &str) -> Result<String, String> {
    match next {
        Some(v) if !v.is_empty() && !v.starts_with("--") => Ok(v.clone()),
        _ => Err(format!("{flag} needs a value; {usage}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_must_be_present_and_not_an_option() {
        let s = |x: &str| x.to_string();
        assert_eq!(need_value("--only", Some(&s("a,b")), "usage").unwrap(), "a,b");
        assert_eq!(need_value("--file", Some(&s("-x")), "usage").unwrap(), "-x");
        assert_eq!(need_value("--only", None, "usage").unwrap_err(), "--only needs a value; usage");
        assert_eq!(need_value("--only", Some(&s("")), "usage").unwrap_err(), "--only needs a value; usage");
        assert_eq!(need_value("--only", Some(&s("--write")), "usage").unwrap_err(), "--only needs a value; usage");
    }
}
