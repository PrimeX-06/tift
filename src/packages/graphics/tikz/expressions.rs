//! Literal arithmetic and coordinate calculations from the PGF manual.

/// Takes the expression body without braces or dollar signs. Reject the entire
/// edit if any token has unknown syntax or could expand before parsing.
pub(super) fn format_expression(source: &str, calc: bool) -> Option<String> {
    if !source
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b" \t.,()+-*/^!".contains(&byte))
    {
        return None;
    }
    let mut output = String::with_capacity(source.len());
    if calc {
        coordinates(source.trim(), &mut output)?;
    } else {
        arithmetic(source.trim(), &mut output)?;
    }
    Some(output)
}

fn digits(input: &str) -> &str {
    input.trim_start_matches(|c: char| c.is_ascii_digit())
}

fn number(input: &str) -> Option<&str> {
    let mut rest = digits(input);
    if let Some(fraction) = rest.strip_prefix('.') {
        rest = digits(fraction);
    }
    let literal = &input[..input.len() - rest.len()];
    if literal.is_empty() || literal == "." {
        return None;
    }
    // The e in em and ex is part of the unit.
    if let Some(exponent) = rest.strip_prefix(['e', 'E']) {
        let magnitude = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        if magnitude.starts_with(|c: char| c.is_ascii_digit()) {
            rest = digits(magnitude);
        }
    }
    let tail = rest.trim_start_matches(|c: char| c.is_ascii_alphabetic());
    match &rest[..rest.len() - tail.len()] {
        "" | "pt" | "cm" | "mm" | "in" | "bp" | "pc" | "dd" | "cc" | "sp" | "em" | "ex" => {
            Some(tail)
        }
        _ => None,
    }
}

fn arithmetic(mut input: &str, output: &mut String) -> Option<()> {
    let mut operand = true;
    let mut calls = Vec::new();
    while let Some(&byte) = input.as_bytes().first() {
        let rest = match byte {
            b'+' | b'-' if operand => &input[1..],
            b'+' | b'-' | b'*' | b'/' | b'^' if !operand => {
                operand = true;
                &input[1..]
            }
            b'(' if operand => {
                calls.push(false);
                &input[1..]
            }
            b')' if !operand => {
                calls.pop()?;
                &input[1..]
            }
            b',' if !operand && calls.last() == Some(&true) => {
                operand = true;
                &input[1..]
            }
            b'a'..=b'z' if operand => {
                let tail = input.trim_start_matches(|c: char| c.is_ascii_alphanumeric());
                match &input[..input.len() - tail.len()] {
                    "pi" | "e" => {
                        operand = false;
                        tail
                    }
                    "sin" | "cos" | "tan" | "sqrt" | "abs" | "pow" | "min" | "max" | "mod"
                    | "atan2" | "round" | "int" | "floor" | "ceil" | "deg" | "rad" | "exp"
                    | "ln" => {
                        calls.push(true);
                        tail.strip_prefix('(')?
                    }
                    _ => return None,
                }
            }
            _ if operand => {
                operand = false;
                number(input)?
            }
            _ => return None,
        };
        output.push_str(&input[..input.len() - rest.len()]);
        input = rest.trim_start();
    }
    (!operand && calls.is_empty()).then_some(())
}

fn point<'a>(input: &'a str, output: &mut String) -> Option<&'a str> {
    let (body, rest) = input.strip_prefix('(')?.split_once(')')?;
    if body.trim().is_empty() || body.contains(['(', '!']) {
        return None;
    }
    // Node names, anchors and coordinate components are opaque.
    output.push_str(&input[..input.len() - rest.len()]);
    Some(rest)
}

fn coordinates(mut input: &str, output: &mut String) -> Option<()> {
    loop {
        if !input.starts_with('(') {
            // TikZ delimits the factor with the literal pair *(.
            let factor = &input[..input.find("*(")?];
            if factor.contains(['(', ')', '!']) {
                return None;
            }
            arithmetic(factor.trim(), output)?;
            output.push('*');
            input = &input[factor.len() + 1..];
        }
        input = point(input, output)?.trim_start();
        while let Some(modifier) = input.strip_prefix('!') {
            output.push('!');
            let modifier = modifier.trim_start();
            if modifier.starts_with('(') {
                // The projection scanner requires a literal ! immediately after ).
                input = point(modifier, output)?.strip_prefix('!')?;
            } else {
                let (amount, rest) = modifier.split_once('!')?;
                arithmetic(amount.trim(), output)?;
                input = rest;
            }
            output.push('!');
            input = point(input.trim_start(), output)?.trim_start();
        }
        match input.as_bytes().first() {
            None => return Some(()),
            Some(b'+') => output.push_str(" + "),
            Some(b'-') => output.push_str(" - "),
            _ => return None,
        }
        input = input[1..].trim_start();
    }
}
