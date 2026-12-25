//! Reading a workflow file's YAML.

use anyhow::Result;
use serde_json::Value;

/// `text`'s one document. A plain value that only some YAML takes for a
/// number or a boolean stays text: `yes`, `1_000`, `0XFF`, and digits after
/// a 0, as in a digest that has no letters. A key given twice is an error, as
/// it is to GitHub.
pub fn parse(text: &str) -> Result<Value> {
    let options = serde_saphyr::options! {
        strict_booleans: true,
        allow_numeric_underscores: false,
        lowercase_radix_prefixes_only: true,
        leading_zero_numbers_as_strings: true,
        // An error goes in one line of forge's output.
        with_snippet: false,
    };
    Ok(serde_saphyr::from_str_with_options(text, options)?)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn keeps_as_text_what_only_looks_like_a_number_or_boolean() {
        for text in ["yes", "on", "1_000", "0XFF", "0755", &"0".repeat(64)] {
            assert_eq!(
                parse(&format!("on: {text}")).unwrap(),
                json!({ "on": text })
            );
        }
        assert_eq!(
            parse("a: true\nb: 12\nc: 1.5\nd:").unwrap(),
            json!({ "a": true, "b": 12, "c": 1.5, "d": null })
        );
    }

    #[test]
    fn a_key_given_twice_is_an_error() {
        let error = parse("on: push\njobs:\non: pull_request").unwrap_err();
        assert!(error.to_string().contains("duplicate"), "{error}");
    }

    #[test]
    fn an_error_is_one_line_that_says_where() {
        let error = parse("jobs:\n  ci: [\n").unwrap_err().to_string();
        assert!(error.contains("line 2"), "{error}");
        assert!(!error.contains('\n'), "{error}");
    }
}
