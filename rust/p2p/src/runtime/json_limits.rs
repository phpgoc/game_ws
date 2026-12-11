const MAX_JSON_STRUCTURE_TOKENS: usize = 16 * 1024;

/// Reject highly fragmented JSON before `Value` allocates a node for each field or item.
pub(super) fn within_structure_limit(input: &str) -> bool {
    let mut in_string = false;
    let mut escaped = false;
    let mut tokens = 0;

    for byte in input.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }

        match byte {
            b'"' => in_string = true,
            b'{' | b'[' | b',' | b':' => {
                tokens += 1;
                if tokens > MAX_JSON_STRUCTURE_TOKENS {
                    return false;
                }
            }
            _ => {}
        }
    }

    true
}

#[cfg(test)]
#[path = "json_limits/tests.rs"]
mod tests;
