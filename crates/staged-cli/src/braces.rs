//! Repairs braces that a glob does not need, which `lint-staged` accepts with a warning.

/// Strip lint-staged-style single-value braces (`*.{js}` -> `*.js`, `*.{js,{ts}}` -> `*.{js,ts}`,
/// `*.{js\,ts}` -> `*.js\,ts`) and redundant double braces (`*.{{js,ts}}` -> `*.{js,ts}`), while
/// leaving escaped braces (`*.\{js\}`) and `${var}` untouched.
///
/// `validateBraces` in `lint-staged` does the same.
#[must_use]
pub fn fix(pattern: &str) -> String {
    let mut output = strip_single_value_braces(pattern);
    output = strip_double_braces(&output);
    output
}

fn strip_single_value_braces(pattern: &str) -> String {
    let mut output = pattern.to_owned();
    while let Some((open, close)) = find_innermost_single_value_brace(&output) {
        let mut next = String::with_capacity(output.len().saturating_sub(2));
        next.push_str(&output[..open]);
        next.push_str(&output[open + 1..close]);
        next.push_str(&output[close + 1..]);
        output = next;
    }
    output
}

fn find_innermost_single_value_brace(s: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let preceded_by_escape_or_dollar = i > 0 && matches!(bytes[i - 1], b'\\' | b'$');
            if !preceded_by_escape_or_dollar {
                let mut j = i + 1;
                let mut valid_inner = true;
                while j < bytes.len() {
                    match bytes[j] {
                        b'{' => break,
                        b'}' if bytes[j - 1] != b'\\' => {
                            if valid_inner {
                                return Some((i, j));
                            }
                            break;
                        }
                        b',' if bytes[j - 1] != b'\\' => {
                            valid_inner = false;
                        }
                        b'.' if j + 1 < bytes.len() && bytes[j + 1] == b'.' => {
                            valid_inner = false;
                        }
                        _ => {}
                    }
                    j += 1;
                }
            }
        }
        i += 1;
    }
    None
}

fn strip_double_braces(pattern: &str) -> String {
    let mut output = pattern.to_owned();
    while let Some((open, close)) = find_double_braces(&output) {
        let mut next = String::with_capacity(output.len().saturating_sub(2));
        next.push_str(&output[..open]);
        next.push('{');
        next.push_str(&output[open + 2..close]);
        next.push('}');
        next.push_str(&output[close + 2..]);
        output = next;
    }
    output
}

fn find_double_braces(s: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        let preceded = i > 0 && matches!(bytes[i - 1], b'\\' | b'$');
        if !preceded && bytes[i] == b'{' && bytes[i + 1] == b'{' {
            let mut j = i + 2;
            while j + 1 < bytes.len() && bytes[j] != b'{' && bytes[j] != b'}' {
                j += 1;
            }
            if j + 1 < bytes.len() && bytes[j] == b'}' && bytes[j + 1] == b'}' {
                return Some((i, j));
            }
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixes_incorrect_braces_like_lint_staged() {
        assert_eq!(fix("*.{js}"), "*.js");
        assert_eq!(fix("*.{js,{ts}}"), "*.{js,ts}");
        assert_eq!(fix("*.{{js,ts}}"), "*.{js,ts}");
        assert_eq!(fix("{{src,lib}}/*.{{js,ts}}"), "{src,lib}/*.{js,ts}");
        assert_eq!(fix("*.{js,ts}"), "*.{js,ts}");
        assert_eq!(fix("file_{1..10}.css"), "file_{1..10}.css");
        assert_eq!(fix(r"*.\{js\}"), r"*.\{js\}");
        assert_eq!(fix("*.${js}"), "*.${js}");
        assert_eq!(fix(r"*.{js\,ts}"), r"*.js\,ts");
    }
}
