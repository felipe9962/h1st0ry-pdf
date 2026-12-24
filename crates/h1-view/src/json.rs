//! Writing JSON.

/// Appends `s` as a JSON string.
pub fn string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Appends a number with as many decimals as anybody can see; anything that is no number is zero.
pub fn number(out: &mut String, v: f64) {
    if !v.is_finite() {
        out.push('0');
        return;
    }
    let text = format!("{v:.2}");
    let text = if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.') } else { &text };
    out.push_str(if text == "-0" { "0" } else { text });
}

/// Appends `items` between brackets, each written by `each`.
pub fn list<T>(out: &mut String, items: impl IntoIterator<Item = T>, mut each: impl FnMut(&mut String, T)) {
    out.push('[');
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        each(out, item);
    }
    out.push(']');
}

/// Appends a list of numbers.
pub fn numbers(out: &mut String, items: impl IntoIterator<Item = f64>) {
    list(out, items, number);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values() {
        let mut s = String::new();
        string(&mut s, "a\"b\\c\n\u{1}ñ");
        assert_eq!(s, "\"a\\\"b\\\\c\\n\\u0001ñ\"");
        s.clear();
        numbers(&mut s, [1.0, -0.001, 2.5, 1234.567, f64::NAN, 100.0, f64::INFINITY]);
        assert_eq!(s, "[1,0,2.5,1234.57,0,100,0]");
    }
}
