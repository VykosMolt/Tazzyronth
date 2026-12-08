//! Amounts shown in economy receipts and sale menus.

use crate::menu::parse_number;

#[derive(Debug, PartialEq)]
pub struct Receipt<'a> {
    pub kind: &'static str,
    pub amount: Option<f64>,
    pub tax: Option<f64>,
    pub text: &'a str,
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn dollar_amount(line: &str) -> Option<f64> {
    let value = line.trim().strip_prefix('$')?.trim_start();
    let number = value.strip_suffix(['k', 'K', 'm', 'M', 'b', 'B', 't', 'T']).unwrap_or(value);
    let whole = match number.split_once('.') {
        Some((whole, decimal)) if digits(decimal) => whole,
        Some(_) => return None,
        None => number,
    };
    let mut groups = whole.split(',');
    let first = groups.next()?;
    if !digits(first) || (whole.contains(',') && first.len() > 3) || !groups.all(|part| part.len() == 3 && digits(part)) {
        return None;
    }
    let value = parse_number(value)?;
    value.is_finite().then_some(value)
}

/// A whole line containing only a positive dollar amount, as in a spawner sale receipt.
pub fn bare_amount(line: &str) -> Option<f64> {
    dollar_amount(line).filter(|amount| *amount > 0.0)
}

/// The amount on a matched sale button, including approximate quotes prefixed with `~`.
pub fn quoted_amount(line: &str) -> Option<f64> {
    let line = line.trim();
    bare_amount(line.strip_prefix('~').unwrap_or(line))
}

fn word(line: &str) -> (&str, &str) {
    line.split_once(char::is_whitespace).map_or((line, ""), |(first, rest)| (first, rest.trim_start()))
}

fn player(name: &str) -> bool {
    (1..=16).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn amount_and_tax(line: &str) -> Option<(f64, Option<f64>)> {
    let Some((price, suffix)) = line.split_once('(') else {
        return Some((bare_amount(line)?, None));
    };
    let fee = suffix.strip_suffix(')')?.trim().strip_prefix('+')?;
    let (fee, label) = fee.rsplit_once(char::is_whitespace)?;
    if label != "tax" {
        return None;
    }
    let tax = dollar_amount(fee)?;
    Some((bare_amount(price)?, (tax > 0.0).then_some(tax)))
}

fn item_price(line: &str) -> Option<&str> {
    let (item_and_for, price) = line.split_at(line.find('$')?);
    let (item, connector) = item_and_for.trim_end().rsplit_once(char::is_whitespace)?;
    (connector == "for" && !item.trim().is_empty()).then_some(price)
}

/// Recognize account-local economy messages. The caller verifies the system-chat packet.
pub fn receipt(line: &str) -> Option<Receipt<'_>> {
    let message = line.trim();
    let message = message.strip_suffix('.').unwrap_or(message);
    // Strip an optional single-token server plugin tag like "[ExampleSMP] " before "You ...".
    let message = message
        .strip_prefix('[')
        .and_then(|rest| rest.split_once("] "))
        .filter(|(tag, after)| !tag.is_empty() && !tag.contains(char::is_whitespace) && after.starts_with("You "))
        .map(|(_, after)| after)
        .unwrap_or(message);
    let (subject, rest) = word(message);
    let (verb, rest) = word(rest);
    let (kind, amount, tax) = match (subject, verb) {
        ("You", "paid") => {
            let (to, price) = word(rest);
            if !player(to) {
                return None;
            }
            let (amount, tax) = amount_and_tax(price)?;
            ("payment_out", Some(-amount), tax)
        }
        ("You", "received") => {
            let (price_and_from, sender) = rest.rsplit_once(char::is_whitespace)?;
            if !player(sender) {
                return None;
            }
            let (price, from) = price_and_from.trim_end().rsplit_once(char::is_whitespace)?;
            if from != "from" {
                return None;
            }
            ("payment_in", Some(bare_amount(price)?), None)
        }
        ("You", "bought") => {
            let (amount, tax) = amount_and_tax(item_price(rest)?)?;
            ("purchase", Some(-amount), tax)
        }
        ("You", "listed") => {
            let (_, tax) = amount_and_tax(item_price(rest)?)?;
            ("listing", tax.map(|amount| -amount), tax)
        }
        (name, "paid") if player(name) => {
            let (to, price) = word(rest);
            if to != "you" {
                return None;
            }
            ("payment_in", Some(bare_amount(price)?), None)
        }
        (name, "bought") if player(name) => {
            let (whose, item) = word(rest);
            if whose != "your" {
                return None;
            }
            let (amount, tax) = amount_and_tax(item_price(item)?)?;
            ("sale", Some(amount), tax)
        }
        _ => return None,
    };
    Some(Receipt { kind, amount, tax, text: line })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_local_receipts_show_principal_and_tax() {
        let cases = [
            ("Alice paid you $ 7.1M", "payment_in", Some(7_100_000.0), None),
            ("You paid Bob $ 7.1M (+$ 142K tax)", "payment_out", Some(-7_100_000.0), Some(142_000.0)),
            ("You bought 1 Acacia Boat for $ 4.8K", "purchase", Some(-4_800.0), None),
            ("Someone bought your Netherite Hoe for $ 2M", "sale", Some(2_000_000.0), None),
            ("You listed 1 Netherite Hoe for $ 5M (+$ 100K tax)", "listing", Some(-100_000.0), Some(100_000.0)),
            ("You listed 1 Netherite Hoe for $ 5M", "listing", None, None),
            ("[ExampleSMP] You received $20,000,000 from SenderTwo.", "payment_in", Some(20_000_000.0), None),
            ("Player paid\u{00a0}you $\u{202f}4.5K", "payment_in", Some(4_500.0), None),
        ];
        for (text, kind, amount, tax) in cases {
            assert_eq!(receipt(text), Some(Receipt { kind, amount, tax, text }));
        }
    }

    #[test]
    fn rejects_broadcasts_chat_and_malformed_amounts() {
        for line in [
            "$ 7M",
            "Alice was paid $ 18 by Sender",
            "Alice paid Bob $ 7.1M",
            "Alice bought 64 Deepslate for $ 1K",
            "Alice sold multiple items for $ 7M",
            "[TRADE] User: Someone paid you $ 7M",
            "Someone paid you $ 18 for spawners",
            "You paid Someone $ 2,10 (+$ 40 tax)",
            "You paid Someone $ 18oops",
        ] {
            assert!(receipt(line).is_none(), "{line}");
        }
        assert_eq!(bare_amount("$ 1,234.50"), Some(1_234.50));
        assert_eq!(bare_amount("$ 1.2M"), Some(1_200_000.0));
        assert_eq!(bare_amount("$ 0"), None);
        assert_eq!(bare_amount("Balance: $ 1.2M"), None);
        assert_eq!(bare_amount("~$ 1.2M"), None);
        assert_eq!(quoted_amount("~$ 1m"), Some(1_000_000.0));
        assert_eq!(quoted_amount("~$ 3.7k"), Some(3_700.0));
        assert_eq!(quoted_amount("Click to sell 32 items"), None);
    }
}
