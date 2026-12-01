//! Money and count formatting shared by the services and the UI.

/// `1234567` as "1,234,567".
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Micro-dollars as "$0.00", "<$0.01", "$3.40", "$1,234.56".
pub fn usd(micros: f64) -> String {
    let micros = micros.max(0.0);
    if micros == 0.0 {
        return "$0.00".into();
    }
    if micros < 10_000.0 {
        return "<$0.01".into();
    }
    let cents = (micros / 10_000.0).round() as u64;
    format!("${}.{:02}", thousands(cents / 100), cents % 100)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_dollars_and_thousands() {
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(thousands(999), "999");
        assert_eq!(usd(0.0), "$0.00");
        assert_eq!(usd(5_000.0), "<$0.01");
        assert_eq!(usd(3_400_000.0), "$3.40");
        assert_eq!(usd(1_234_560_000.0), "$1,234.56");
    }
}
